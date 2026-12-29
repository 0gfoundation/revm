use alloy_primitives::IntoLogData;
use crate::host::PerpHost;
use primitives::{Address, Log};

use super::{finish_order_cancellation, remove_from_book_during_match};
use crate::{
        errors::{perp_err, perp_invariant_err, perp_overflow},
    interface::IPerpDex,
    math::{
        calc_trading_fee,
        calc_value, calc_value_i64, checked_u64_to_i64, is_above_maintenance_margin,
        max_leverage_for_notional,
    },
    storage,
    types::{AccountUpdateReason, OrderStatus, Side},
    PERP_DEX_ADDRESS,
    PerpError,
};

// ── Position settlement ───────────────────────────────────────────────────────

/// The place path's refusal of an open that would leave the position larger than the market
/// admits — Binance's `-2027`. Two causes share it: the margin-tier table's terminal
/// `notionalCap` (no leverage admits that notional at the mark), and the market's position-size
/// bound (`math::position_fits_market`: the position must be worth at most `i64::MAX` quote units
/// at `max(maxPrice, mark)`). Raised by the taker's opening fill; a maker fill it refuses is
/// cancelled `MakerInsolvent`. A resting order is not judged when it rests (the TODO in
/// `resting::rest_in_book`).
pub(crate) const POSITION_LIMIT_REJECT: &str =
    "placeOrder: -2027 position exceeds the market's maximum notional";

/// The place path's per-open margin-tier refusal: the position's notional sits in a tier whose
/// leverage cap is below the account's stored leverage for the market. Raised by the taker's opening
/// fill; a maker fill it refuses is cancelled `MakerInsolvent`. A resting order is not judged when
/// it rests (the TODO in `resting::rest_in_book`).
pub(crate) const TIER_LEVERAGE_REJECT: &str =
    "placeOrder: leverage exceeds the margin tier for this position size";

/// The taker refusal of J6: an ISOLATED open whose silo cash the wallet does not hold (only cross
/// unrealized profit backs it). See the J6 block in [`TakerSettlement::finalize_compute`].
/// Binance's code for an order the account cannot margin is `-2019`.
pub(crate) const ISOLATED_SILO_CASH_REJECT: &str =
    "placeOrder: -2019 Margin is insufficient. An ISOLATED position is funded from the wallet \
     balance, never from cross unrealized profit";

/// The taker refusal of J1: an open the available balance admits, but after which an account with
/// cross exposure would have its cross margin balance below its cross maintenance margin. See the
/// J1 block in [`TakerSettlement::finalize_compute`]. Binance's code for an order the account
/// cannot margin is `-2019`.
pub(crate) const CROSS_MAINTENANCE_REJECT: &str =
    "placeOrder: -2019 Margin is insufficient. The open would leave the cross margin balance \
     below the cross maintenance margin";

/// Accumulates fill data for a taker across multiple partial fills, then
/// commits the net effect to storage in a single [`finalize`] call.
///
/// A single taker order may be matched against several maker levels; each
/// level produces one `record_fill` call. Batching lets us charge one fee,
/// perform one margin check, and emit one `PositionChanged` log for the
/// entire order, regardless of how many makers filled it.
///
/// Lifecycle: [`load`] → one or more [`record_fill`] → [`finalize`].
pub(super) struct TakerSettlement {
    user: Address,
    market_id: u64,
    fills: Vec<RecordedFill>,
    taker_fee_ppm: u64,
    /// `C_k`: the summed notional `Σ calc_value(price_j, qty_j)` of the fills recorded so far —
    /// the running total [`Self::fee_share_of_next_fill`] differences against. After the last
    /// fill it is exactly the `fee_notional` [`finalize_core`] charges the ONE taker fee on (both
    /// sum the same per-fill `calc_value` terms).
    fee_notional: u64,
}

struct RecordedFill {
    price: u64,
    quantity: u64,
    taker_side: Side,
    /// OUTPUT, not input: this fill's share of the taker's close PnL, written by
    /// [`finalize_core`]'s apportionment and read by
    /// [`MatchRegistry::backfill_taker_realized_pnl`] to fill in `Trade.takerRealizedPnl`.
    ///
    /// It lives on the recorded fill rather than in a returned `Vec<i64>` so the apportionment
    /// costs ZERO extra allocation — this vector already exists, one slot per fill.
    ///
    /// `0` until `finalize_core` runs, and legitimately `0` afterwards for any fill whose leg was
    /// purely opening (see the apportionment note).
    realized_pnl: i64,
    /// This fill's share of the order's taker fee (`Trade.takerFee`), fixed when the fill is
    /// recorded — see [`TakerSettlement::fee_share_of_next_fill`]. Carried so `finalize_core` can
    /// assert the shares sum to the fee it charges, exactly.
    fee_share: u64,
}

impl TakerSettlement {
    /// Snapshots the taker's fee rate into the accumulator.
    ///
    /// The rate is the account's own taker rate when it is non-zero, else `market`'s default
    /// (freeze-round spec F3 / Q5, [`crate::types::Market::effective_taker_fee_ppm`]) — the ONE
    /// place a taker rate is resolved, for every taker path (plain, batch item, signed, fired
    /// conditional / trailing, the liquidation close's book leg). `market` is the caller's threaded
    /// `Market`, so the market half costs no read.
    pub(super) fn load<H: PerpHost>(
        context: &mut H,
        user: Address,
        market_id: u64,
        market: &crate::types::Market,
        waive_taker_fee: bool,
    ) -> Result<Self, PerpError> {
        let rates = storage::load_user_fee_rates(context, user)?;
        Ok(Self {
            user,
            market_id,
            fills: Vec::new(),
            // A forced liquidation close pays no taker trading fee — the liquidated
            // user is already charged the liquidation clearance fee (to the IF). This
            // also keeps the close from reverting on `ensure_taker_wallet_can_cover_margin`
            // when the underwater user has no free wallet to cover a taker fee. The waiver beats
            // the market default too: a liquidation close pays 0 whatever the market's rate.
            taker_fee_ppm: if waive_taker_fee {
                0
            } else {
                let ppm = market.effective_taker_fee_ppm(rates.taker_fee_ppm);
                #[cfg(feature = "test-fork")]
                let ppm = crate::fork::test_rules::taker_fee_ppm(context.fork(), ppm);
                ppm
            },
            fee_notional: 0,
        })
    }

    /// The share of the order's ONE taker fee that the NEXT fill carries, if it is recorded with
    /// `fill_notional` (its `calc_value(price, qty)`). PURE — it reads the running total and
    /// changes nothing, so the walk can price a fill before it knows whether the maker accepts it;
    /// only [`Self::record_fill`] advances the total.
    ///
    /// # Differences of cumulative floors, not a per-fill floor
    ///
    /// The taker is charged once, in [`finalize_core`]: `F = floor(Σ n_i · t / D)`. The share of
    /// fill `k` is
    ///
    /// ```text
    /// share_k = floor(C_k · t / D) − floor(C_{k−1} · t / D),      C_k = Σ_{j≤k} n_j
    /// ```
    ///
    /// and the sum TELESCOPES: `Σ share_k = floor(C_N · t / D) = F`, with zero residual however
    /// each floor truncates — the same technique, for the same reason, as the `takerRealizedPnl`
    /// apportionment in [`finalize_core`]. The independent per-fill floor `floor(n_k · t / D)` this
    /// replaces is SUPERADDITIVE: its fills sum to `F` minus up to `N − 1` units, so
    /// `Σ Trade.takerFee` under-reported the fee the taker actually paid. `floor` is monotone, so
    /// every share is `≥ 0`.
    pub(super) fn fee_share_of_next_fill(&self, fill_notional: u64) -> Result<u64, PerpError> {
        let next = self
            .fee_notional
            .checked_add(fill_notional)
            .ok_or_else(|| perp_overflow("placeOrder: taker fee notional"))?;
        calc_trading_fee(next, self.taker_fee_ppm)?
            .checked_sub(calc_trading_fee(self.fee_notional, self.taker_fee_ppm)?)
            .ok_or_else(|| perp_invariant_err("taker fee share: cumulative floor decreased"))
    }

    /// Accumulates one partial fill into the running closing/opening totals.
    ///
    /// The matcher may call this multiple times for a single taker order (one
    /// call per maker level that gets consumed). State is only committed to
    /// storage once [`finalize`] is called, so `self.pos` is intentionally
    /// **not** mutated here — that is also why closing capacity is tracked via
    /// `remaining_closing_qty` rather than re-reading `pos.amount` on each
    /// call (which would still reflect the pre-trade position for every fill).
    ///
    /// # Closing vs opening split
    ///
    /// A fill reduces an existing opposite-side position first (closing), then
    /// any remainder opens a new position (opening). The two legs have
    /// different PnL treatment in `finalize`:
    /// - closing leg → realises PnL against entry price (`v_quote_balance`)
    /// - opening leg → locks fresh margin at the current leverage
    ///
    /// Notional values (not just quantities) are accumulated here because fee
    /// calculation uses the total traded notional across all partial fills.
    ///
    /// `fill_notional` / `fee_share` are the values the walk priced this fill with BEFORE settling
    /// its maker (`calc_value(fill_price, fill_qty)` and [`Self::fee_share_of_next_fill`] of it).
    /// Recording advances the running total by exactly that notional, so the next fill's share is
    /// taken against it.
    pub(super) fn record_fill(
        &mut self,
        fill_price: u64,
        fill_qty: u64,
        taker_side: Side,
        fill_notional: u64,
        fee_share: u64,
        market: &crate::types::Market,
    ) -> Result<(), PerpError> {
        debug_assert_eq!(
            calc_value(fill_price, fill_qty, market.base_decimals, market.price_decimals).ok(),
            Some(fill_notional),
            "record_fill: the walk priced the fill on a different notional"
        );
        debug_assert_eq!(
            self.fee_share_of_next_fill(fill_notional).ok(),
            Some(fee_share),
            "record_fill: the taker fee share changed between pricing and recording the fill"
        );
        self.fee_notional = self
            .fee_notional
            .checked_add(fill_notional)
            .ok_or_else(|| perp_overflow("placeOrder: taker fee notional"))?;
        self.fills.push(RecordedFill {
            price: fill_price,
            quantity: fill_qty,
            taker_side,
            // Apportioned later, in `finalize_core` — nothing here knows the entry basis yet.
            realized_pnl: 0,
            fee_share,
        });
        Ok(())
    }

    /// Commits all accumulated fills to storage in a single atomic sequence.
    ///
    /// # Settlement order
    ///
    /// 1. **Apply position fill** — mutates `pos` and credits realised PnL from
    ///    the closing leg to the wallet.
    /// 2. **Compute fee** — based solely on traded notional; the opening leg's pro-rata share is
    ///    charged out of the margin that leg funds, capped at it, and the remainder (a flip's
    ///    closing-leg share, a pure close's whole fee) from the wallet as far as its headroom goes,
    ///    the margin paying what it cannot ([`split_fee`], v45).
    /// 3. **Save** — persists all position and PnL changes in one write so that
    ///    the next step reads the correct wallet balance from storage.
    /// 4. **Ensure the AVAILABLE balance covers opening margin + fee** — if short, same-side open
    ///    orders are auto-cancelled (LIFO). Cancelling frees no cash (nothing is escrowed); it
    ///    lowers `Bid`/`Ask` and so lowers `Σ ooIM`, which raises the available.
    /// 5. **Deduct the opening margin and the wallet's part of the fee from the wallet** — the
    ///    margin's part already left `pos.margin` in step 2.
    /// 6. **Emit log** — single `PositionChanged` event for the full order.
    ///
    /// The old step 2, "recompute `margin_reserved`", is gone with the escrow: the fill's effect
    /// on the taker's remaining open-order requirement is picked up on the next `ooIM` evaluation
    /// from the new `pos.amount`, with no stored field to reconcile.
    ///
    /// # Why the taker leg carries NO `Last × 1.0015` markup
    ///
    /// Binance gates a MARKET order at `Last Price × 1.0015` on both sides, but escrows nothing
    /// against it: the measured debit is `Ne / L` at the FILL price, digit for digit, so the markup
    /// 「过闸即消失」 and its only function is a SLIPPAGE ALLOWANCE
    /// (`misc/binance-flip-and-admission.md` §3.8). It exists because their admission runs before
    /// the match, against an unknown fill price.
    ///
    /// Ours does not. Every taker path — market, IOC, FOK, and a GTC's crossing portion — matches
    /// FIRST and gates SECOND, on `core.total_required`, which is the realised draw at the realised
    /// fill prices, inside the same call. There is no window between the gate and the fill for
    /// slippage to open, so a 15 bps allowance on top of a number we already know exactly would only
    /// refuse orders we can see are affordable. It is deliberately NOT implemented; the markup lives
    /// solely on the RESTING side, where the fill price genuinely is unknown at admission
    /// (`margin::view::assuming_price_floor`). Market/IOC/FOK remainders never rest
    /// (`rest_remainder = false`), so they contribute nothing to `Bid`/`Ask` either.
    ///
    /// **Re-verified path by path (2026-08-18), because "matches first" is the whole argument and a
    /// single pre-match affordability decision would break it.** The walk itself performs ZERO
    /// storage writes (`trading::mod.rs`, the "#23 L2b" note after the match loop), so
    /// gating after it is free of the leak that would otherwise force an earlier gate:
    ///
    /// ```text
    /// path                pre-match gates                             taker affordability gate
    /// Market              validate (qty/tick) + market-index count cap  finalize_compute, realised
    /// IOC                 same                                          finalize_compute, realised
    /// FOK                 same + check_fok_feasibility                   finalize_compute, realised
    /// GTC (crossing)      same                                          finalize_compute, realised
    /// GTC (remainder)     —                                             rest_delta, LIMIT price
    /// PostOnly            cross test against the BBO                    no taker portion exists
    /// ```
    ///
    /// `check_fok_feasibility` is the one that looks like a counterexample and is not: it walks the
    /// book before matching, but its accumulator is a `u64` of fillable BASE QUANTITY and it reads no
    /// account, no position and no wallet — the limit price appears only as a bound on which levels
    /// count. It answers "can this be filled in full", never "can this be afforded". So no path
    /// decides affordability before the fill prices are known, and there is nothing here for a
    /// `Last × 1.0015` slippage allowance to protect. **Do not add one**: it would refuse orders
    /// whose exact cost is already in hand, and on Binance the uplift is not even escrowed on this
    /// path (§3.8 「过闸即消失」).
    pub(super) fn finalize_compute<H: PerpHost>(
        mut self,
        context: &mut H,
        reg: &mut MatchRegistry,
        taker_side: Side,
        market: &crate::types::Market,
        // The order is reduce-only (or a liquidation close): exempt from the quarantine gate.
        taker_reduces_only: bool,
        // Part of the order may REST after these fills (a GTC limit with quantity left): its fee
        // split then takes no headroom (`taker_cash_at_hand`), exactly v44's.
        remainder_may_rest: bool,
        // The order carries TP/SL (v47): no headroom either, its legs will be conditional orders
        // (`taker_reserve`).
        taker_has_tpsl: bool,
    ) -> Result<Option<TakerPlan>, PerpError> {
        // ── An EMPTY fill set has nothing to gate, and no longer pre-validates the REST ─────────
        //
        // It used to. `match_order` flushed immediately after this call and the walk records writes
        // even when nothing filled (a `SaveLevel` for every level it entered, plus the
        // `DeleteOrder`/`OrderCancelled`/`RemovePrice`/`SaveBest` of a maker the K9 guard rejected),
        // so a rest that `rest_in_book` would later refuse HAD to be refused here — with
        // `rest_is_affordable`, which was written to be `rest_in_book`'s own formula on the same
        // state, precisely so it could not diverge.
        //
        // It diverged anyway (val0 block 1,098,719), and the reason is instructive: the two were
        // algebraically identical and differed in ONE INPUT, because `save_last_traded_price` ran
        // between them and moved the Assuming-Price floor `T`. **An exact second evaluation is the
        // bug, not the fix** — it can only ever be as correct as the state it reads, and there is no
        // way to keep two read points in step by inspection.
        //
        // So it is gone, and with it `RestReq`, `with_rest_entry` and `rest_is_affordable`. The
        // caller no longer flushes after this call: it hands the unwritten `MatchOutcome` to
        // `rest_in_book`, which decides ONCE, above the barrier. There is nothing here for a second
        // opinion to be right or wrong about.
        if self.fills.is_empty() {
            // A rebate is paid only on a recorded fill, so a fill-less match holds none — and if it
            // did, nothing would fund it.
            if reg.rebate_total != 0 {
                return Err(perp_invariant_err("maker rebate credited on a match with no fills"));
            }
            return Ok(None);
        }

        // The taker joins the registry: funding computed on the copy (event pushed after all
        // maker events — the same stream position finalize applied it at), and on a self-match
        // the fills' maker-side effects are already in these copies.
        // The fills' signed sum (they share the order's side): whether they reduce the position
        // decides the silo mode of the taker's funding settle (H2).
        let net_fill = self.fills.iter().fold(0i128, |n, f| match f.taker_side {
            Side::Buy => n + i128::from(f.quantity),
            Side::Sell => n - i128::from(f.quantity),
        });
        let i = reg.get_or_load(
            context,
            self.user,
            self.market_id,
            market,
            Joins::AsTaker { net_fill },
        )?;
        let mark = market.mark_price; // field of the threaded Market — no storage read
        let w = &mut reg.users[i].1;
        // ── A QUARANTINED isolated position trades reduce-only (T4, amendment A1) ──
        //
        // `-2023`'s rule for the order's market, where the place path first holds the taker's
        // position — this working copy, already loaded: no extra read. Pre-write (nothing of the
        // walk is flushed yet), so the refusal is write-clean. See
        // `order::refuse_unless_reducing_in_liquidation`.
        if w.pos.liq_quarantined && !taker_reduces_only {
            return Err(perp_err(crate::trading::IN_LIQUIDATION_REJECT));
        }

        let legs = finalize_core(
            &mut w.pos,
            &mut w.account,
            &mut self.fills,
            taker_side,
            mark,
            self.taker_fee_ppm,
            market,
        )?;

        // ── The post-fill state the gates decide on, and its ONE account fold ────────────────────
        //
        // Taken BEFORE the fee split (v45 review): the split's `cash_at_hand` reads this fold's
        // `has_cross` (any cross position → no headroom) and checks `W − R ≤ A` against its `A`
        // (`taker_cash_at_hand`). Neither depends on the split: the fold prices this ISOLATED leg
        // by its `ooIM` (`amount`, `Bid`/`Ask`, mark, leverage), never by `pos.margin`, and the
        // wallet it is given is the post-close wallet before any debit. `after_fills.margin` is
        // brought up to date once the split has run (below).
        //
        // `Bid`/`Ask` come off the WORKING order lists, which are the authoritative record of what
        // the walk has consumed — each surviving entry still at its own frozen assuming price —
        // less the reduce-only orders the flush's own pass will evict from them (see
        // [`post_flush_snapshot`]: the apply-phase cover loop runs AFTER that pass, so the fills
        // gate and the cover simulation below must not count them either).
        let (mut after_fills, evicted_lists) = post_flush_snapshot(w, market)?;
        let evicted_own_side = own_side_evicted(w, evicted_lists.as_ref(), taker_side);
        let wallet = w.account.perp_wallet_balance;
        // ONE fold of the post-fill account: its `A` is the available-balance gate below
        // (`derived_available_balance_with` is exactly this fold's `a`), and its `E` / `Σ_C MM` are
        // J1's — so the account-level check costs no load beyond the walk the gate always made.
        //
        // ── …and ONLY where a decision below reads it (J4) ───────────────────────────────────────
        //
        // Every fill set that OPENS needs it (the split's `cash_at_hand`, the gate's `A`, J1's `E` /
        // `Σ_C MM`), and so does a pure reduce of an ISOLATED position that draws from the wallet
        // (its gate's `A`, and whether the account holds cross exposure — see `FillsGate`). A pure
        // reduce funds no silo, so its draw is its whole fee (`TakerLegs::fee`) whatever the split.
        // The two left need nothing from it, and skipping it is what keeps them TOTAL:
        // * a pure reduce of a position CROSSED in force is not margin-gated at all
        //   (`FillsGate::CrossWalletReduce`);
        // * a pure reduce that draws nothing (`total_required == 0`) passes B1 at any `A`.
        // The second is EVERY liquidation close (the taker fee is waived and a close moves no silo
        // cash), and inside the liquidation sweep an `Err` after the candidate's writes skips and
        // QUARANTINES it (T4; it used to panic the node). This fold is the CHECKED one — a cross
        // leg whose arithmetic leaves the representable range (a notional past `i64`, say; its
        // pending funding is `i128` and total since T2) is an `Err` here — so walking it on a mixed
        // account's isolated liquidation close would hand a cross leg's arithmetic a way to make an
        // isolated position unliquidatable, for a number the close does not use. Skipped, the close
        // reads no other market.
        let fold = if legs.opens() || (legs.fee() != 0 && !legs.cross()) {
            Some(crate::margin::view::cross_fold_checked(
                context,
                self.user,
                Some(wallet),
                Some((self.market_id, &after_fills)),
                None,
            )?)
        } else {
            None
        };

        // The split's headroom (v45). Only a fill set that FLIPS an isolated position reads it:
        // every other split — a pure open, a pure close, a crossed fill, a zero fee — is v44's at
        // any headroom, so it gets none (`i128::MIN`). A flip opens, so it has the fold. Its
        // reserve — what the taker's own RESTING orders can still draw as maker fills — is O(1)
        // per market (`taker_reserve`): this market's position as the flush leaves it, the
        // others' from storage, cached by the fold just taken; `None` for a resting order on a
        // cross market, or a conditional order anywhere, armed or still to come from an entry's
        // TP/SL (this market's entries are read off the working lists).
        let flips = legs.flips();
        let cash_at_hand = match fold.as_ref().filter(|_| flips) {
            Some(f) => {
                let w = &reg.users[i].1;
                let reserve = if taker_has_tpsl
                    || holds_attached_legs(&w.buy_entries)
                    || holds_attached_legs(&w.sell_entries)
                {
                    None
                } else {
                    taker_reserve(context, self.user, (self.market_id, &after_fills))?
                };
                taker_cash_at_hand(wallet, f, remainder_may_rest, reserve)
            }
            None => i128::MIN,
        };

        // The fee split (bounded by the reserve), K9 and the tier guard.
        let w = &mut reg.users[i].1;
        let core = finalize_core_fee(&mut w.pos, legs, cash_at_hand, mark, market)?;
        // Debug-only: a flip whose wallet paid part of its closing share has its debit inside the
        // fold's `A` (`W − R ≤ A`); `finalize_apply` asserts that storage, after the flush,
        // reproduces that `A` exactly — the post-flush cover check is decided on it.
        let a_bound = fold
            .as_ref()
            .filter(|_| flips && core.total_required > core.opening_margin)
            .map(|f| f.a);
        debug_assert_eq!(
            fold.is_some(),
            core.opens || (core.total_required != 0 && !core.cross),
            "the fold decision taken before the split must be the one the gates need"
        );
        // The split moved `pos.margin` and nothing else of the position.
        after_fills.margin = w.pos.margin;
        #[cfg(debug_assertions)]
        {
            let (fresh, _) = post_flush_snapshot(w, market)?;
            debug_assert!(fresh == after_fills, "the post-fill snapshot drifted across the split");
        }

        // ── The maker rebates are paid out of THIS taker fee ─────────────────────────────────
        //
        // Every rebate the walk credited is capped at its own fill's share of the taker fee
        // (`entry_fill_plan`), and the shares sum to `core.fee` exactly (`finalize_core`'s
        // telescoping assertion), so `Σ rebates ≤ fee` by construction and the fee recipient's
        // credit cannot go negative. Checked here, pre-write, so on an ordinary order match a
        // violation is a clean reject of the whole match rather than a post-flush failure. On a
        // liquidation close it is unreachable — the waived taker fee zeroes every share, hence
        // every rebate (asserted below) — and if it ever fired there it would be a mid-apply
        // failure of the liquidation, not a clean reject. The taker is still debited the FULL
        // fee (`total_required` below); the rebated part of it is already in the makers' wallets.
        // A zero taker rate — a zero-fee account, or a liquidation close's waiver — prices every
        // share at 0, so no rebate can have been credited. Caught where a regression would start.
        debug_assert!(
            self.taker_fee_ppm != 0 || reg.rebate_total == 0,
            "a match with a zero taker rate credited {} of maker rebate",
            reg.rebate_total
        );
        let fee_recipient_credit = MatchRegistry::fee_net_of_rebates(core.fee, reg.rebate_total)?;
        // The recipient of that credit, resolved HERE — pre-write — through the registry's
        // per-match cache (freeze-round spec Q35): a maker fee of this match may already have
        // resolved it, and if not this is the one read of the match. With no recipient at all
        // (before `initAdmin`) the refusal is now a clean reject of the whole match; it used to be
        // raised by `credit_fee_recipient` AFTER the flush. A zero credit needs no recipient.
        let fee_recipient = if fee_recipient_credit > 0 {
            reg.fee_recipient(context)?
        } else {
            Address::ZERO
        };

        // `finalize_core` has apportioned each fill's share of the taker's close PnL; stamp it onto
        // the `Trade` rows the walk queued with a `0` placeholder. Done HERE, at the first point
        // where both the apportionment and the event queue are in hand, and still comfortably
        // before `apply` replays the queue. `w` is re-borrowed below because this needs `reg`
        // whole.
        reg.backfill_taker_realized_pnl(&self.fills)?;
        let w = &mut reg.users[i].1;

        // ── Derived-ooIM gate for the FILLS, and the basis the REST will be decided against ──
        // `core.total_required` (real cash — the opening margin plus the part of the fee the
        // opening leg's margin does not pay, [`split_fee`]) must come out of the available
        // balance. Nothing is escrowed. The split kept that part within `W − R − opening_margin
        // ≤ A − opening_margin` (`taker_cash_at_hand`), so this verdict — fast path and cover loop
        // alike — is exactly v44's, `A ≥ opening_margin + max(0, fee − opening_margin)`.
        //
        // Everything is measured on the POST-FILL state the flush is about to write:
        // `after_fills` is `w.pos` with `Bid`/`Ask` taken from the working lists the walk has
        // already consumed entries from, and the wallet is `w.account`'s, which already carries
        // this fill's close proceeds. That is exactly what `finalize_apply` will re-derive from
        // storage after the flush, so the pre-flush decision and the post-flush one agree.
        //
        // ── The REST is NOT gated here any more (atomic match+rest) ───────────────────────────
        // This function used to take a `RestReq` and add the remainder's marginal `ooIM` to `need`,
        // because `rest_in_book` ran AFTER the flush and its own refusal would therefore have
        // leaked the fills (val0 block 1,098,719). It no longer does: `match_order` returns the
        // UNFLUSHED registry and this plan, and the caller lets `rest_in_book` DECIDE before the
        // write barrier. So there is exactly ONE evaluation of the rest's affordability, which is
        // the property the val0 leak was the absence of — two algebraically identical checks
        // diverged because `save_last_traded_price` ran between them and moved the Assuming-Price
        // floor `T`. What this function owes the rest decision is not a second opinion but the
        // STATE to decide on: [`RestBasis`], the taker's position + wallet exactly as the flush and
        // `finalize_apply` will leave them (`after_fills`, the fold and the wallet, taken above).
        let gate = FillsGate::of(&core, fold.as_ref());

        // LEVEL 1 fast path (the common case): the available already covers the fills with NO
        // cover cancels → produce the plan with ZERO order-list clones. Only a genuinely tight
        // taker falls through. No fold ⇒ nothing to cover (see above).
        let covered = match &fold {
            Some(f) => fills_are_covered(f.a, core.total_required, gate),
            None => {
                debug_assert!(
                    gate == FillsGate::CrossWalletReduce || core.total_required == 0,
                    "the fold was skipped for a fill set whose gate reads it"
                );
                true
            }
        };
        let (rest_pos, cover_cancelled, rest_lists) = if covered {
            (after_fills, false, evicted_lists)
        } else {
            // Cover needed (rare): simulate the LIFO same-side cancels on clones, reusing
            // `release_open_order_margin_core` so the sim cannot diverge from `finalize_apply`'s
            // real loop. A cancel frees no cash now — it lowers `Bid`/`Ask` and therefore
            // `Σ ooIM`, which is what raises the available. The loop's own test is
            // `available >= total_required`, a straight money-out amount and NOT a delta, so
            // `rest_in_book`'s post-state restatement does not apply to it — `available >=
            // amount` is already the right form (the same class as `transferFromPerp` /
            // `addPositionMargin`).
            //
            // ⚠️ The loop's break condition covers `total_required` ONLY, and always did: it
            // has never cancelled orders to make room for a REST (whenever the fills alone were
            // affordable it broke on the first iteration with zero cancels). So dropping the
            // rest term from the fast-path test above changes WHICH branch a fills-affordable /
            // rest-unaffordable taker takes, and nothing about how many of its orders are
            // cancelled — that taker now reaches `rest_in_book`, which refuses, and the whole
            // order rejects cleanly pre-flush instead of rejecting from in here.
            //
            // The simulation starts from the lists AS THE FLUSH LEAVES THEM — after its reduce-only
            // pass — because that is what the real loop pops from: `finalize_apply` runs after the
            // flush, so LIFO over the pre-eviction lists could pick an order that is already gone.
            let mut sim_pos = after_fills.clone();
            let (mut sim_buy, mut sim_sell) = match evicted_lists {
                Some(lists) => lists,
                None => (w.buy_entries.clone(), w.sell_entries.clone()),
            };
            let mut cancelled_any = false;
            loop {
                // No re-fold: `release_open_order_margin_core` below subtracts each cancelled
                // entry's frozen term from `sim_pos`, so its aggregates ARE `Bid`/`Ask` for the
                // simulated book.
                let avail = crate::margin::view::derived_available_balance_with(
                    context,
                    self.user,
                    Some(wallet),
                    Some((self.market_id, &sim_pos)),
                )?;
                if fills_are_covered(avail, core.total_required, gate) {
                    break;
                }
                let next = match taker_side {
                    Side::Buy => sim_buy.back().map(|e| (e.order_id, e.price)),
                    Side::Sell => sim_sell.back().map(|e| (e.order_id, e.price)),
                };
                let Some((oid, price)) = next else {
                    // `-2019` for a cross open (the only cross fill set this gate can refuse).
                    return Err(perp_err(super::insufficient_margin_reject(core.cross)));
                };
                super::release_open_order_margin_core(
                    &mut sim_pos,
                    &mut sim_buy,
                    &mut sim_sell,
                    taker_side,
                    &oid,
                    price,
                    market,
                )?;
                cancelled_any = true;
            }
            (sim_pos, cancelled_any, Some((sim_buy, sim_sell)))
        };

        // ── J6: an ISOLATED silo is funded with WALLET CASH, never with cross unrealized profit ──
        //
        // The gate above admits the fills against `A`, and for an account holding positions
        // CROSSED in force `A` counts their unrealized PnL. That is right for what `A` is for — a
        // cross position's initial margin is a derived requirement, and Binance lets cross profit
        // back it — but an ISOLATED open MOVES CASH: `core.opening_margin` leaves the wallet for
        // this position's silo. Funded past the wallet, the silo would hold cross profit converted
        // into isolated collateral, and the wallet would carry the hole (cross report J6, deviation
        // D16). So the cash that moves must be in the wallet: `opening_margin ≤ max(W, 0)`, `W`
        // being the wallet after this order's own close proceeds and before its debit — exactly
        // the cash at hand the MAKER's M1 cap reads (`apply_position_fill`'s
        // `CappedAtCashAtHand`), so the two sides follow one rule: the maker's silo is capped to
        // the cash, the taker (whose draw is decided here, not capped) is refused beyond it.
        //
        // The fee is not part of it: it is not silo cash, and like every fee it may be backed by
        // `A` (a cross account's fee can take `W` below zero).
        //
        // HERE, after the available-balance decision, so it only ever binds where that gate let
        // the fills through: for an account with no cross position `A = W − Σ ooIM ≤ W`, so
        // passing the gate already implies `W ≥ total_required ≥ opening_margin` and this can never
        // fire — every isolated-only refusal keeps its existing message, byte for byte. Pre-write,
        // like every other reject in this function.
        if core.opening_margin > 0 && i128::from(core.opening_margin) > wallet.max(0) {
            return Err(perp_err(ISOLATED_SILO_CASH_REJECT));
        }

        // ── J1: an open must leave the ACCOUNT at or above cross maintenance ────────────────────
        //
        // The available-balance gate does not imply it (cross report §3.0 J1). Passing it gives
        // `E − total_required ≥ Σ_C PIM + Σ ooIM`, which covers `Σ_C MM` only while every cross leg
        // has `PIM_k ≥ MM_k` — and the per-open tier guard (after `finalize_core_fee`'s K9) checks the
        // ONE market being filled. A cross leg whose notional the mark has carried into a
        // higher-MMR tier than its leverage was chosen for has `MM > PIM`, so an account the gate
        // still admits can already sit under maintenance and keep adding to it. So the post-fill
        // account is held to the liquidation predicate itself, on the gate's own fold:
        // `E_post − total_required ≥ Σ_C MM_post`, `E` taken on the post-fill wallet (this order's
        // realized PnL in it, its draw not yet out of it — hence the subtraction) and the post-fill
        // position (whose `uPnL` already prices the fill against the mark: Binance's Open Loss).
        //
        // WHICH fills: every OPENING / increasing one (`opens` — a flip's new leg included) of an
        // account that holds cross exposure after it (`has_cross`). A cross open is the case the
        // report names; an ISOLATED open is held to it too, because its silo cash leaves `W` and so
        // lowers `E` by exactly `total_required` — draining the cross wallet under maintenance into
        // a silo the cross positions cannot reach is the same hole by another door. A pure reduce
        // is never held to it (nor, on a cross wallet, to the gate above — `FillsGate`).
        //
        // HERE, after the available-balance decision (and the cover simulation, which moves
        // `Σ ooIM` only, never `E` or `Σ_C MM`, so the fold's two are still the post-cover ones):
        // * an account with no cross exposure can never reach it (`has_cross` is false), so every
        //   isolated-only outcome — refusal strings included — is exactly what it was. (It could
        //   not fire there anyway once the gate has passed: `A = W − Σ ooIM ≤ W`, `Σ_C MM = 0`.)
        // * never on an oracle path: a fired conditional is reduce-only.
        // * v45: an account that reaches it holds cross exposure, so its flip took no headroom
        //   (`taker_cash_at_hand`): `total_required` is v44's and so is this verdict.
        // Pre-write, like every other reject in this function.
        if let Some(f) = fold.filter(|_| core.opens) {
            if f.has_cross && !f.covers_cross_maintenance_after(core.total_required as i128) {
                return Err(perp_err(CROSS_MAINTENANCE_REJECT));
            }
        }

        // The wallet `finalize_apply`'s debit will leave. For an account with no position CROSSED
        // in force it cannot go below zero: both branches above exit with
        // `derived_can_afford(available, total_required)` true, and there
        // `available = wallet − Σ ooIM ≤ wallet` because `Σ ooIM ≥ 0`. A cross account's
        // available also counts its cross unrealized PnL, so its fee may legitimately take the
        // wallet negative (backed by that PnL), and so may the fee of a pure reduce on a cross
        // wallet, which is not gated at all (`FillsGate::CrossWalletReduce` — the account is
        // judged on `E`, which the fee lowers by exactly itself). NOT a v45 flip's closing-leg
        // share: [`split_fee`] pays it only out of `taker_cash_at_hand`'s headroom, which exists
        // only for an isolated-only account and is bounded by the wallet less its reserve, so on a
        // flip the wallet goes below zero only where v44 took it there. The wallet is `i128`, so
        // the subtraction is exact and cannot fail.
        //
        // ⚠️ The `total_required ≤ i64::MAX` check STAYS, here and pre-write: `finalize_apply`
        // debits exactly this amount AFTER the flush (`debit_perp`, whose one refusal is an amount
        // past `i64::MAX`), and on a liquidation close that debit runs inside the sweep — so this
        // is what keeps that post-write debit infallible.
        checked_u64_to_i64(core.total_required, "settlement: taker total required")?;
        let rest_wallet = wallet - i128::from(core.total_required);

        let pos_log = w.pos.clone();
        let own_side_list = own_side_list_with_reduce_only(w, rest_lists, taker_side);
        reg.push_event(MatchEvent::AbsorbBadDebt {
            market_id: self.market_id,
            amount: core.bad_debt,
        });

        Ok(Some(TakerPlan {
            user: self.user,
            market_id: self.market_id,
            fee_recipient_credit,
            fee_recipient,
            total_required: core.total_required,
            pos_log,
            realized_pnl: core.realized_pnl,
            closed_quantity: core.closed_quantity,
            rest_basis: RestBasis {
                pos: rest_pos,
                wallet: rest_wallet,
                own_side_cancelled: cover_cancelled || evicted_own_side,
                own_side_list,
            },
            gate,
            // Not when the taker is its own fee recipient: the flush credits it in between.
            a_bound: a_bound.filter(|_| fee_recipient != self.user),
        }))
    }
}

/// The taker's state **as the registry flush and [`finalize_apply`] will leave it** — the basis the
/// GTC remainder's rest decision is taken against, handed forward instead of re-derived.
///
/// # Why this exists
///
/// `rest_in_book` used to run after the flush and read the settled store. That is what made the
/// val0 leak at block 1,098,719 possible: its refusal fired with the fills already committed and no
/// perp undo to roll them back. Now the flush is deferred until after the rest decision, so
/// `rest_in_book` runs BEFORE the store holds any of this — and it must still measure the same
/// numbers. They live here.
///
/// Every field is the *post* value, not a delta:
/// * `pos` — `w.pos` with `Bid`/`Ask` resynced from the working order lists, less the reduce-only
///   orders the flush's own reduce-only pass evicts ([`post_flush_snapshot`]), then with the cover
///   loop's simulated cancels applied. The flush writes those same working copies and runs that
///   same pass, and `finalize_apply` performs those same cancels, so this IS the position the store
///   will hold.
/// * `wallet` — post-fill (close proceeds already credited by `finalize_core`) and post-debit
///   (`− total_required`, which `finalize_apply` takes).
/// * `own_side_cancelled` — whether the barrier will really cancel at least one of the taker's own
///   SAME-SIDE resting orders: a cover cancel, or a reduce-only order the flush's pass evicts. The
///   rest decision needs it because such a cancel can lower the taker's own side of the BBO, and
///   `rest_in_book`'s new-best band gate reads the BBO pre-flush. See the `may_become_best` note
///   there.
/// * `own_side_list` — the taker's SAME-SIDE order list as the barrier leaves it (post-eviction,
///   post-cover), but only when it still holds a reduce-only entry: that is the one case in which
///   the remainder's rest can OVERTAKE something (`reduce_only::restore`'s third trigger), and
///   `rest_in_book` replays that pass on it before deciding. `None` = nothing to overtake.
#[derive(Clone)]
pub(super) struct RestBasis {
    pub(super) pos: crate::types::PerpPosition,
    pub(super) wallet: i128,
    pub(super) own_side_cancelled: bool,
    pub(super) own_side_list: Option<std::collections::VecDeque<crate::types::OrderEntry>>,
}

/// The registry working copy's position AS THE FLUSH WILL WRITE IT: `w.pos` with the per-side
/// aggregates resynced from the working order lists, which are the authoritative record of what
/// the match walk has consumed so far.
///
/// The aggregates ARE `Bid`/`Ask`, and `Bid`/`Ask` are inputs to `ooIM`, so any gate evaluated
/// mid-match has to see the walk's effect on them. `settle_maker_fill_core` and
/// `release_open_order_margin_core` maintain them incrementally as they mutate the lists; this recomputes
/// from the lists so a gate can never be decided on a stale aggregate, and the flush asserts the
/// two agree. The recompute values each surviving entry at its own FROZEN `assuming_price`
/// (`math::sum_side_totals`), so it reproduces the incremental result exactly — a partially filled
/// sell keeps the basis it was placed at.
fn work_position_snapshot(
    w: &UserWork,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<crate::types::PerpPosition, PerpError> {
    let mut pos = w.pos.clone();
    let (tbq, tbn) =
        crate::math::sum_side_totals(w.buy_entries.iter().copied(), base_decimals, price_decimals)?;
    let (tsq, tsn) = crate::math::sum_side_totals(
        w.sell_entries.iter().copied(),
        base_decimals,
        price_decimals,
    )?;
    pos.total_buy_qty = tbq;
    pos.total_buy_notional = tbn;
    pos.total_sell_qty = tsq;
    pos.total_sell_notional = tsn;
    Ok(pos)
}

/// A user's two order lists, as working copies.
type EntryLists = (
    std::collections::VecDeque<crate::types::OrderEntry>,
    std::collections::VecDeque<crate::types::OrderEntry>,
);

/// The taker's position AS THE FLUSH WILL LEAVE IT: [`work_position_snapshot`], then the flush's
/// own reduce-only pass (`reduce_only::restore_both_sides`) replayed on copies of the working lists
/// ([`super::replay_reduce_only_restore`]). Returns the copies too — `(buy, sell)`, post-eviction —
/// but only when the pass evicted something; `None` means `w`'s lists are already what the flush
/// leaves.
///
/// # Why the gates must be measured AFTER the pass
///
/// The flush evicts every reduce-only order a fill left unable to reduce — the position shrank
/// under it, flipped, or closed — and it does so BEFORE `finalize_apply` runs the cover loop and
/// before the GTC remainder rests. Measured on the working lists alone, every gate of this order
/// counted those orders in `Bid`/`Ask`, i.e. charged it `ooIM` for orders its own acceptance
/// destroys. On Binance a reduce-only order carries no open-order margin and is expired once it
/// can no longer reduce, so that charge was never owed. And the [`RestBasis`] diverged from what
/// the barrier writes (`rest_in_book`'s debug assertion), in BOTH directions:
/// * too STRICT: the rest gate refused a remainder whose post-flush `ooIM` fitted — short 5 with a
///   reduce-only buy 5 resting, buy 8 crossing 5: flat after the fill, the reduce-only buy
///   evicted, but the remainder priced as if it still sat beside the new buy 3;
/// * too LOOSE: a taker short of cover simulated its LIFO cancels from the PRE-eviction lists, so
///   it could pop a normal order behind the doomed reduce-only one that the real loop — running
///   after the eviction, already covered — never cancels. The rest was then admitted on a basis
///   without that order, and could leave the account at `A < 0`.
///
/// Free when the taker holds no reduce-only order in this market — one scan of each working list,
/// no clone.
fn post_flush_snapshot(
    w: &UserWork,
    market: &crate::types::Market,
) -> Result<(crate::types::PerpPosition, Option<EntryLists>), PerpError> {
    let mut pos = work_position_snapshot(w, market.base_decimals, market.price_decimals)?;
    let holds_reduce_only = |l: &std::collections::VecDeque<crate::types::OrderEntry>| {
        l.iter().any(|e| e.reduce_only)
    };
    if !holds_reduce_only(&w.buy_entries) && !holds_reduce_only(&w.sell_entries) {
        return Ok((pos, None));
    }
    let mut buy = w.buy_entries.clone();
    let mut sell = w.sell_entries.clone();
    // The flush's order (`restore_both_sides`). The two sides do not interact — an eviction moves
    // one side's list and aggregates, never `pos.amount`, which is all the other side reads.
    let mut evicted = false;
    for side in [Side::Buy, Side::Sell] {
        evicted |= super::replay_reduce_only_restore(&mut pos, &mut buy, &mut sell, side, market)?;
    }
    Ok((pos, evicted.then_some((buy, sell))))
}

/// [`RestBasis::own_side_list`]: the taker's `side` list as the barrier leaves it — `lists` when
/// the pass or the cover simulation produced copies, `w`'s own list otherwise — kept only when it
/// holds a reduce-only entry. Cloned only then, so a taker without one pays one scan.
fn own_side_list_with_reduce_only(
    w: &UserWork,
    lists: Option<EntryLists>,
    side: Side,
) -> Option<std::collections::VecDeque<crate::types::OrderEntry>> {
    let holds_reduce_only = |l: &std::collections::VecDeque<crate::types::OrderEntry>| {
        l.iter().any(|e| e.reduce_only)
    };
    match lists {
        Some((buy, sell)) => {
            let list = match side {
                Side::Buy => buy,
                Side::Sell => sell,
            };
            holds_reduce_only(&list).then_some(list)
        }
        None => {
            let list = match side {
                Side::Buy => &w.buy_entries,
                Side::Sell => &w.sell_entries,
            };
            holds_reduce_only(list).then(|| list.clone())
        }
    }
}

/// Whether [`post_flush_snapshot`]'s pass evicted one of `w`'s orders on `side` — each eviction
/// removes exactly one entry, so the list lengths say it.
fn own_side_evicted(w: &UserWork, evicted_lists: Option<&EntryLists>, side: Side) -> bool {
    evicted_lists.is_some_and(|(buy, sell)| match side {
        Side::Buy => buy.len() != w.buy_entries.len(),
        Side::Sell => sell.len() != w.sell_entries.len(),
    })
}

/// The taker settlement's APPLY half (validate-then-apply, #23 L2b): everything after the decision
/// — the wallet-cover cancel loop (guaranteed to suffice by the compute simulation; its final check
/// is now an unreachable invariant), the margin+fee debit, the fee credit, and the taker
/// PositionChanged log. The taker's pos/account fill effects are written by the registry flush; the
/// cancels/debit below re-load and update storage exactly as before.
pub(super) struct TakerPlan {
    user: Address,
    market_id: u64,
    /// What the fee recipient is credited for this order: the taker fee NET of the maker rebates
    /// it funded (`fee − rebate_total`, `≥ 0` by the per-fill cap). Also what `market_fee_total`
    /// grows by for the taker leg, so the fee total stays the fee recipient's net intake.
    fee_recipient_credit: u64,
    /// Who [`Self::fee_recipient_credit`] goes to: the EFFECTIVE fee recipient, resolved once per
    /// match in `finalize_compute` (`MatchRegistry::fee_recipient`, never zero when the credit is
    /// non-zero). `Address::ZERO` exactly when the credit is 0 — nothing is credited then.
    fee_recipient: Address,
    total_required: u64,
    pos_log: crate::types::PerpPosition,
    realized_pnl: i64,
    closed_quantity: u64,
    /// The state this plan's APPLY will leave behind, for the rest decision that runs BEFORE it.
    /// See [`RestBasis`].
    rest_basis: RestBasis,
    /// The fills gate the compute phase decided on — the apply-phase cover loop asks
    /// [`fills_are_covered`] the same question.
    gate: FillsGate,
    /// The compute phase's fold `A`, for a FLIP whose wallet paid part of its closing share (v45;
    /// not when the taker is its own fee recipient): the post-flush cover check is decided on that
    /// `A`, and `finalize_apply` asserts (debug builds) that storage reproduces it exactly.
    a_bound: Option<i128>,
}

impl TakerPlan {
    /// The post-fill / post-cover / post-debit basis for a GTC remainder's rest decision.
    pub(super) fn rest_basis(&self) -> RestBasis {
        self.rest_basis.clone()
    }
}

pub(super) fn finalize_apply<H: PerpHost>(
    context: &mut H,
    plan: TakerPlan,
    taker_side: Side,
    market: &crate::types::Market,
) -> Result<(), PerpError> {
    ensure_taker_wallet_can_cover_margin(
        context,
        plan.user,
        plan.market_id,
        taker_side,
        plan.total_required,
        plan.gate,
        market,
        plan.a_bound,
    )?;

    // Debit the taker wallet in place (no UserAccount/String load+save clone pair). pos is already
    // correct in storage (registry flush); cancels saved their own pos updates and the log fields
    // are untouched by cancellations.
    // `Order`: the taker's margin + fee debit for the order that just matched.
    storage::mutate_account_balance(context, plan.user, AccountUpdateReason::Order, |a| {
        a.debit_perp(plan.total_required)
    })??;
    // The test-only post-barrier failpoint (see [`post_flush_fault`]): a deterministic failure
    // AFTER the flush and the debit, where the zero-recipient refusal used to fire.
    #[cfg(test)]
    post_flush_fault::check(plan.user)?;
    credit_fee_recipient(context, plan.market_id, plan.fee_recipient, plan.fee_recipient_credit)?;

    // ── ONE account snapshot for the TAKER, for this whole ORDER — the group HEADER ─────────────
    //
    // Off the SETTLED store, not off a working copy: the two lines above are the last of the
    // taker's state (the cover cancels, the margin+fee debit), so unlike a maker mid-sweep the
    // taker's account really is final here. It is emitted immediately BEFORE the taker's own
    // `PositionChanged`, which is what makes the two an `ACCOUNT_UPDATE` group (`crate::events`);
    // it used to be published by `match_order` AFTER this log, which orphaned that row.
    //
    // A LIQUIDATION CLOSE is NOT excluded. It used to be — `match_order` skipped the emit for a
    // liquidated user on the grounds that the close is one leg of a liquidation that goes on to
    // charge a clearance fee and possibly settle a residual or run ADL. Under the adjacency rule
    // that skip ORPHANS the liquidated user's `PositionChanged`, which is strictly worse than
    // publishing an intermediate: an indexer would attach that position to whatever group preceded
    // it. A liquidation is legitimately SEVERAL `ACCOUNT_UPDATE` pushes (close, clearance fee, ADL),
    // not one settled end-state, and Binance behaves the same way. The later legs write the account
    // again, re-mark the user, and the end-of-call drain publishes the settled end state as a
    // 0-position group.
    //
    // Clearing the mark unconditionally is sound for the same reason as before: nothing further in
    // the call writes this user's account *for this order* (the placement path's remaining writes
    // are `rest_in_book`'s `save_position_reservation_only` and the nonce's `save_user_nonce`,
    // neither of which marks). A later batch item, or a later liquidation leg, DOES write, re-marks,
    // and is published again.
    storage::publish_account_snapshot_now(context, plan.user, AccountUpdateReason::Order)?;

    // `market` is the same threaded `Market` whose `mark_price` `finalize_compute` fed to
    // `finalize_core` (`let mark = market.mark_price`), so the log values the taker's post-fill
    // position at exactly the mark this settlement was decided against.
    crate::events::emit_position_changed(
        context,
        plan.user,
        market,
        &plan.pos_log,
        plan.realized_pnl,
        plan.closed_quantity,
    )?;

    Ok(())
}

/// Outcome of attempting to settle one maker fill. A maker's trading fee is charged from the
/// margin the fill funds (`min(fee, opening_margin)`), the remainder from the wallet — v44's rule,
/// unchanged by v45 (the taker's flip split, [`split_fee`], does not apply to a maker). There is no
/// fee escrow.
pub(super) enum MakerFillOutcome {
    /// The fill was applied; carries the maker's trading fee plus the `PositionChanged` payload for
    /// this fill.
    ///
    /// ⚠️ The log payload travels back out to the WALK rather than being pushed from inside
    /// [`settle_maker_fill_registry`], and that is the whole point of it being here. The maker's
    /// account header has to sit IMMEDIATELY before its position row (`crate::events`), and the
    /// header is pushed by the walk (`MatchRegistry::push_maker_snapshot`) after the fill's `Trade`
    /// row — so the position row has to be pushed after that, by the same caller. Pushed from in
    /// here it would land BEFORE the `Trade`, one event too early, and orphan itself.
    Filled {
        /// SIGNED, as `Trade.makerFee` reports it: positive = the commission the maker paid,
        /// negative = the rebate it was credited (post-cap). See [`MakerFee`].
        maker_fee: i64,
        /// The maker's position AFTER this fill (all-scalar clone).
        pos_snapshot: crate::types::PerpPosition,
        realized_pnl: i64,
        closed_quantity: u64,
    },
    /// The fill was NOT applied and the caller must cancel the maker order, publishing `reason` on
    /// its `OrderCancelled`. THREE triggers, all meaning "this maker cannot take this fill":
    ///
    /// 1. it would open/increase an ISOLATED position below the maintenance-margin threshold at
    ///    the current mark (K9), or a CROSSED one on a wallet with no cash at hand (`W ≤ 0` after
    ///    the fill's close leg — the one solvency floor of a cross maker, O(1); see
    ///    `settle_maker_fill_core`) — `MakerInsolvent`;
    /// 2. it would open at a leverage the resulting size's margin tier no longer permits —
    ///    `MakerInsolvent`;
    /// 3. the maker's ACCOUNT is in liquidation (`UserAccount::in_liquidation`, cross margin) and
    ///    the order can open — `Liquidation`. A cross liquidation cancels all of the account's
    ///    orders, in steps; until the last one is gone, none that can open may fill (a reduce-only
    ///    / closePosition order is exempt, R1). Checked before anything else, off the account the
    ///    registry already loaded.
    ///
    /// A wallet SHORTFALL is deliberately NOT in this list: the fill happens and the wallet goes
    /// negative (Binance never sweeps an under-covered lien — see the long note in
    /// [`settle_maker_fill_core`]). This channel is for fills that would leave an INSOLVENT
    /// POSITION or that a liquidation has frozen, which are different questions from an
    /// under-funded wallet — and NOT for an unhealthy cross ACCOUNT: a cross maker fill gets no
    /// account-level check (owner decision Q9 / D13), the liquidation sweep is the backstop. (A
    /// wallet with NO cash is the exception, trigger 1: an under-covered lien fills, an
    /// uncovered one on a receivable or a cleared account does not.)
    ///
    /// Funding accrued on the maker's position IS settled and persisted regardless (it is owed
    /// whether or not the fill happens, and may already have touched the Insurance Fund inline).
    Rejected {
        /// `MakerInsolvent` (1, 2) or `Liquidation` (3).
        reason: crate::types::CancelReason,
    },
}

// ── Match working-copy registry (validate-then-apply, #23 tranche-4 L1) ──────────
// Per-user working copies for one match: each touched user (every maker; the taker once it has
// fills, or earlier when the walk cancels one of its own resting orders — STP, or K9 on a FOK
// self-match) is loaded ONCE (with funding computed+applied at first touch, exactly where today's
// first settle_maker_fill did it) and saved ONCE at flush — same write-key set and net values as
// today's per-fill saves, with per-list dirty flags so an untouched list never enters the delta.
// Vec-backed (few users per match) for deterministic flush order.

pub(super) struct UserWork {
    pos: crate::types::PerpPosition,
    /// `pos.amount` as stored before the match: against the final one it says whether the match
    /// ends this position's life ([`MatchRegistry::flush`]).
    stored_amount: i64,
    account: crate::types::UserAccount,
    buy_entries: std::collections::VecDeque<crate::types::OrderEntry>,
    sell_entries: std::collections::VecDeque<crate::types::OrderEntry>,
    dirty_buy: bool,
    dirty_sell: bool,
    /// `Σ pos.margin` over this user's OTHER markets — the part of the stored
    /// [`crate::types::UserAccount::total_position_margin`] this match provably cannot move (one
    /// match settles exactly one market).
    ///
    /// # Why it is here, and why it is a DIFFERENCE rather than the two terms
    ///
    /// The maker's authoritative state during a sweep is this working copy, not storage — the walk
    /// performs zero storage writes and the flush writes these copies. So a per-fill account
    /// snapshot has to be derived from the copy, and `totalWalletBalance = cw + Σ_all_markets
    /// pos.margin` needs a Σ the copy does not carry: `account.total_position_margin` is a
    /// whole-account aggregate maintained exclusively by `storage::save_position`, and
    /// `storage::save_account` deliberately CLOBBERS it from the store, so the field on an owned
    /// copy is not a value anything may read.
    ///
    /// [`MatchRegistry::get_or_load`] holds both terms it needs in the same breath — the stored
    /// aggregate on the freshly loaded account, and this market's stored `pos.margin` on the
    /// freshly loaded position, BEFORE funding is folded into the latter. Their difference is
    /// invariant for the whole match, so capturing it once turns every later snapshot into
    /// `base + w.pos.margin` with no load and, crucially, with no dependence on *when* storage is
    /// read (the naive form, "read the stored aggregate at fill time", is only correct while the
    /// store is still pre-match — a property of the current walk rather than of the formula).
    ///
    /// Pre-funding is the right anchor precisely because the stored aggregate is pre-funding too:
    /// `funding::compute_funding_settlement` moves `pos.margin` in MEMORY and
    /// `apply_funding_settlement` writes nothing (it only logs), so the stored
    /// position — and therefore the stored Σ — still holds the pre-funding margin right up to the
    /// flush's `save_position`.
    ///
    /// Verified rather than argued: [`MatchRegistry::flush`] cross-checks `base + w.pos.margin`
    /// against the settled store on every flushed user in `debug_assertions` builds.
    ///
    /// `i128`, like the stored aggregate it is taken from, so it is formed and used totally.
    other_market_position_margin: i128,
    /// The payload of the last account snapshot published for this user during the match, if any.
    /// Kept so the flush can decide whether the end-of-call drain still owes this user an event —
    /// see the "duplicate mark" note in [`MatchRegistry::flush`].
    last_published: Option<crate::margin::view::AccountWalletBalances>,
    /// This MAKER's pending funding could not be settled when the walk first touched it — its
    /// arithmetic faults (`risk::funding::funding_settlement_fits` is false) — so the copies hold
    /// the STORED position and account, funding unsettled and un-anchored, and no funding event was
    /// queued. Every fill against such a maker is refused like a K9 maker (`MakerInsolvent`); its
    /// order is cancelled in the copies like any refused maker's, and the flush writes nothing else
    /// of it. See [`MatchRegistry::get_or_load`].
    funding_unsettled: bool,
}

impl UserWork {
    /// The three balances `AccountBalanceChanged` publishes, **as the flush will write them** —
    /// the working-copy analogue of [`crate::margin::view::index_account_wallet_balances`].
    ///
    /// `cw` and `usdcBalance` are read straight off the working account (the flush's `save_account`
    /// writes exactly this struct). `wb = cw + Σ_all_markets pos.margin` reconstructs the Σ from
    /// [`Self::other_market_position_margin`] plus this market's live working `pos.margin`, which is
    /// the value the flush's `save_position` is going to store. Total, like the settled producer
    /// (`i128` sums, `int128` event fields): a maker's header can never fail mid-match.
    fn wallet_balances(&self) -> crate::margin::view::AccountWalletBalances {
        crate::margin::view::wallet_balances_from_parts(
            &self.account,
            self.other_market_position_margin,
            self.pos.margin,
        )
    }
}

/// One deferred side effect of the match walk (validate-then-apply, #23 L2a). The walk pushes these
/// in the EXACT sequence the old code performed them; [`MatchRegistry::flush`] replays them in
/// order, so the log stream and the insurance-fund/trade-counter evolutions are byte-identical.
pub(super) enum MatchEvent {
    ApplyFunding(crate::risk::funding::PendingFunding),
    /// A TAKER's funding settled in the floor/cap mode because its fills reduce the position (T2,
    /// amendment H2), whose silo debt past `−(2^63 − 1)` leaves an insurance-fund excess: replayed
    /// as `apply_funding_settlement(p, excess)`. BOXED — a cold path — so `MatchEvent` does not grow
    /// on the order path (the size pin below; amendment H7 keeps the excess out of
    /// `PendingFunding`).
    ApplyFundingFloored(Box<(crate::risk::funding::PendingFunding, u128)>),
    AbsorbBadDebt {
        market_id: u64,
        amount: u64,
    },
    FeeCredit {
        market_id: u64,
        amount: u64,
    },
    PositionChanged {
        user: Address,
        pos: crate::types::PerpPosition,
        realized_pnl: i64,
        closed_quantity: u64,
    },
    SaveOrder {
        order_id: [u8; 32],
        order: crate::types::Order,
    },
    /// delete-on-terminal: drop a maker order that reached a terminal status (fully filled during
    /// the walk, or cancelled in it by the K9 insolvency reject or by self-trade prevention) from
    /// the order map.
    DeleteOrder {
        order_id: [u8; 32],
    },
    OrderCancelled {
        user: Address,
        order_id: [u8; 32],
        /// Attribution stamped on the log — see `crate::types::CancelReason`.
        reason: crate::types::CancelReason,
    },
    Trade {
        market_id: u64,
        taker_order_id: [u8; 32],
        maker_order_id: [u8; 32],
        taker: Address,
        maker: Address,
        price: u64,
        quantity: u64,
        taker_side: Side,
        taker_fee: u64,
        /// Signed: `> 0` paid, `< 0` rebated (post-cap) — see [`MakerFillOutcome::Filled`].
        maker_fee: i64,
        /// This fill's share of the TAKER's close PnL (`Trade.takerRealizedPnl`).
        ///
        /// ⚠️ Pushed as a PLACEHOLDER `0` by the walk and backfilled later by
        /// [`MatchRegistry::backfill_taker_realized_pnl`]. It cannot be known at push time: the
        /// taker settles ONCE for the whole order, in `finalize_core`, after the walk has ended.
        /// The maker's is known immediately (it settles per fill) and is filled in at push time.
        taker_realized_pnl: i64,
        /// This fill's MAKER close PnL (`Trade.makerRealizedPnl`) — verbatim from this fill's own
        /// `settle_maker_fill_registry`, not apportioned.
        maker_realized_pnl: i64,
    },
    /// Writes a level blob: its FIFO `queue` (ids) AND the post-walk LIVE `count` (Obs-1 merge —
    /// count lives in the level blob, so one event, not a separate SaveCount). `count == 0` deletes
    /// the level. The walk writes nothing, so no removal can come between its read of the level and
    /// this write.
    SaveLevel {
        is_bid: bool,
        price: u64,
        queue: Vec<[u8; 32]>,
        count: u64,
    },
    RemovePrice {
        is_bid: bool,
        price: u64,
    },
    SaveBest {
        is_bid: bool,
        price: u64,
    },
    MidPriceSample {
        best_bid: u64,
        best_ask: u64,
    },
    /// One `AccountBalanceChanged` for a MAKER, at its own fill.
    ///
    /// The payload is carried rather than looked up: the maker's state at fill time exists only in
    /// the `UserWork` copy (see [`UserWork::wallet_balances`]), and by the time this replays the
    /// store has still not been written. The event exists purely to put the log at the right
    /// STREAM POSITION — immediately after the `Trade` row for that fill, so the snapshot closes
    /// the maker's rows for that fill instead of floating to the end of the call.
    AccountSnapshot {
        user: Address,
        balances: crate::margin::view::AccountWalletBalances,
        /// Carried alongside the payload for the same reason: the reason belongs to the PUBLISH
        /// SITE, and the publish site is the walk (`push_maker_snapshot`), not this replay.
        reason: AccountUpdateReason,
    },
}

// `MatchEvent` is pushed and moved for every fill, level, order and snapshot the walk records, so
// its size is an order-path cost, and `ApplyFunding` is its largest variant (T2, amendment H7).
// Pinned at the size measured at the T4 top (240 bytes, debug and release): widening
// `PendingFunding::payment` to `i128` must not grow it — the struct's padding absorbs the eight
// bytes — and the liquidation floor's insurance-fund excess travels BESIDE `PendingFunding`, never
// in it.
const _: () = assert!(core::mem::size_of::<MatchEvent>() <= 240);

/// How a user joins the match registry ([`MatchRegistry::get_or_load`]): as the TAKER, whose
/// funding must settle (a fault reverts its own call), or as a MAKER the walk reaches, which is
/// passed over when its funding cannot be settled.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Joins {
    /// `net_fill`: the signed sum of the taker's fills (`+` bought). When it reduces the stored
    /// position without flipping it, the taker's funding settles in the floor/cap mode (H2,
    /// [`taker_silo_mode`]).
    AsTaker { net_fill: i128 },
    AsMaker,
}

/// The silo mode of a TAKER's funding settle (T2, amendment H2): a fill set that REDUCES the
/// position of `amount` without flipping it — its fills run against the position's sign and close
/// at most all of it, by ANY route: a user close, a `closePosition` tranche, a reduce-only order, a
/// fired stop — settles in the liquidation's floor/cap mode. Every other fill set (one that opens,
/// increases or flips) keeps the pre-write refusal (Q2).
///
/// Not only a fill set that reaches 0: one order closes at most `maxQuantity` (`placeOrder`'s cap,
/// and `closePosition` fires in `maxQuantity` tranches), and a match touches at most
/// `MAX_TAKER_MAKER_TOUCHES` makers, so a position larger than either can only be closed in steps —
/// and with the landing refused on every step but the last, a quarantined position (T4, A1:
/// reduce-only, never liquidated) whose funding passed the silo's range could never get out. A
/// reduce settles the floored / capped silo exactly as the liquidation's partial close does: past
/// the floor the position is bankrupt at every price, so the fund's prepayment plus the closes' bad
/// debt is the unfloored silo's shortfall (H5); a cap's excess is the owner's free collateral (H4).
///
/// Identical to `Refuse` wherever the landing fits, so it changes nothing on an ordinary close. A
/// MAKER is not a taker: one whose silo cannot land is cancelled `MakerInsolvent` whatever its fill
/// would do ([`MatchRegistry::get_or_load`]) — its owner's way out is a taker order.
fn taker_silo_mode(amount: i64, net_fill: i128) -> crate::risk::funding::SiloOverflow {
    let reduces = amount != 0
        && net_fill != 0
        && (amount > 0) != (net_fill > 0)
        && net_fill.unsigned_abs() <= u128::from(amount.unsigned_abs());
    if reduces {
        crate::risk::funding::SiloOverflow::Liquidation
    } else {
        crate::risk::funding::SiloOverflow::Refuse
    }
}

/// A maker order with TP/SL that the walk filled or removed (v47), as the walk left it. What it
/// opened, and the legs of one that ended, can only be settled once its owner's position is saved:
/// see [`MatchRegistry::flush`].
struct AttachedMaker {
    order_id: [u8; 32],
    order: crate::types::Order,
    /// What this match opened with it.
    opened_now: u64,
}

pub(super) struct MatchRegistry {
    /// Whose order this match executes.
    taker: Address,
    users: Vec<(Address, UserWork)>,
    events: Vec<MatchEvent>,
    /// In walk order. No allocation while no maker carries TP/SL.
    attached: Vec<AttachedMaker>,
    /// The EFFECTIVE fee recipient, resolved at most ONCE per match ([`Self::fee_recipient`],
    /// freeze-round spec Q35) — `None` until the first fee needs it — and the credits to it not
    /// yet materialised into a working copy (see [`Self::credit_recipient`]). `i128`, in memory
    /// only (never serialized), so the add is total: a match records at most 25_600 fee-charging
    /// fills of at most `u64::MAX` each, under `2^79` (T2, S7).
    fee_recipient: Option<Address>,
    recipient_credit_pending: i128,
    /// `Σ` maker rebates credited during this match's walk — every one already sitting in its
    /// maker's working-copy wallet. They are paid out of THIS match's taker fee: `finalize_compute`
    /// nets them off it (`fee − rebate_total`, never negative because each rebate is capped by its
    /// own fill's taker-fee share) and the fee recipient is credited only the remainder. The fee
    /// recipient is therefore never debited and never has to be pre-funded.
    ///
    /// One registry per `match_order` call, so the cap and the netting are per match: a batch item
    /// or a fired conditional has its own.
    ///
    /// `u128`, so recording a rebate cannot fail (T2, S8): the cap above is checked where it is
    /// spent, in `finalize_compute`, where a total past the fee is an `[INVARIANT]`.
    rebate_total: u128,
    /// Set when the walk stopped early because a LIQUIDATION close had already touched
    /// [`MAX_LIQUIDATION_MAKER_ACCOUNTS`](super::MAX_LIQUIDATION_MAKER_ACCOUNTS) distinct makers.
    /// That cap is per MATCH, not per sweep, so a later attempt gets a fresh allowance and can
    /// absorb more of the same position from the same book — which makes this same-block
    /// recoverable work and therefore something `deferred_work` must report.
    maker_cap_deferred: bool,
}

impl MatchRegistry {
    pub(super) fn new(taker: Address) -> Self {
        Self {
            maker_cap_deferred: false,
            taker,
            users: Vec::new(),
            events: Vec::new(),
            attached: Vec::new(),
            fee_recipient: None,
            recipient_credit_pending: 0,
            rebate_total: 0,
        }
    }

    pub(super) fn push_event(&mut self, e: MatchEvent) {
        self.events.push(e);
    }

    /// Queues what one fill did to the maker `order` (its `filled` and `status` already moved):
    /// delete-on-terminal, or a save. `closed_quantity` is the part of `fill_qty` that closed its
    /// owner's opposite position.
    ///
    /// An order with TP/SL that rests on is saved by the flush instead, once, with what the fill
    /// opened (v47). A FOK taker may fill its own order: its two legs net to nothing, so such a
    /// fill opens nothing for the maker order.
    pub(super) fn maker_order_filled(
        &mut self,
        order_id: &[u8; 32],
        order: &crate::types::Order,
        fill_qty: u64,
        closed_quantity: u64,
    ) {
        let attached = order.is_entry_with_tpsl();
        if order.status == OrderStatus::Filled {
            self.push_event(MatchEvent::DeleteOrder { order_id: *order_id });
        } else if !attached {
            self.push_event(MatchEvent::SaveOrder { order_id: *order_id, order: order.clone() });
        }
        if attached {
            let self_fill = order.owner == self.taker.0 .0;
            self.attached.push(AttachedMaker {
                order_id: *order_id,
                order: order.clone(),
                opened_now: if self_fill { 0 } else { fill_qty.saturating_sub(closed_quantity) },
            });
        }
    }

    /// Stamps the apportioned `Trade.takerRealizedPnl` onto the `Trade` events the walk already
    /// queued with a `0` placeholder.
    ///
    /// The walk cannot fill it in: the taker settles once, in [`finalize_core`], after the last
    /// fill. So the events are pushed incomplete and completed here, which is safe because NOTHING
    /// has been emitted yet — the queue is only replayed by [`Self::apply`], strictly after
    /// `finalize_compute` (and if the taker is refused, the queue is dropped unemitted).
    ///
    /// PAIRING. The k-th queued `Trade` is the k-th recorded fill, by two facts that must hold
    /// together:
    ///
    /// 1. The registry is created FRESH per `match_order` call (`trading::mod.rs`), so every
    ///    `Trade` in this queue belongs to this one taker order. There is no need — and no way —
    ///    to filter by `taker_order_id`.
    /// 2. Both walks call `taker_settlement.record_fill` IMMEDIATELY before pushing the fill's
    ///    `Trade`, with no early exit between them, so the two sequences advance in lockstep. A
    ///    K9-rejected maker `continue`s BEFORE both, and a self-trade-prevented one `continue`s or
    ///    stops the walk before both, so neither perturbs them.
    ///
    /// Both are load-bearing, so the count mismatch is a hard invariant error rather than a
    /// silent truncation: if a future walk ever pushes a `Trade` without recording a fill (or the
    /// registry is hoisted to span several orders), this fails loudly instead of shifting every
    /// subsequent fill's PnL onto the wrong trade.
    fn backfill_taker_realized_pnl(&mut self, fills: &[RecordedFill]) -> Result<(), PerpError> {
        let mut fills = fills.iter();
        for e in &mut self.events {
            if let MatchEvent::Trade {
                taker_realized_pnl, ..
            } = e
            {
                let fill = fills.next().ok_or_else(|| {
                    perp_invariant_err("more queued Trade events than recorded taker fills")
                })?;
                *taker_realized_pnl = fill.realized_pnl;
            }
        }
        if fills.next().is_some() {
            return Err(perp_invariant_err(
                "fewer queued Trade events than recorded taker fills",
            ));
        }
        Ok(())
    }

    /// Records ONE `AccountBalanceChanged` for a maker that has just been filled, derived from that
    /// maker's working copy.
    ///
    /// Called from the match walk immediately after the fill's `Trade` event is pushed, which is
    /// what makes the published stream read *"here is what happened to this maker, here is what the
    /// maker's account looks like as a result"*. Pushing it from inside
    /// [`settle_maker_fill_registry`] instead would put it BEFORE the `Trade` row it is meant to
    /// close.
    ///
    /// One event per fill. A maker order is consumed at most once per taker sweep, so that is one
    /// event per maker ORDER; a user resting two orders that both get filled by the same sweep gets
    /// two, which is the point — those are two economic events, and coalescing them to the taker's
    /// transaction boundary made a maker's notification cadence a function of an unrelated party's
    /// batching.
    pub(super) fn push_maker_snapshot(&mut self, user: Address) -> Result<(), PerpError> {
        let i = self
            .users
            .iter()
            .position(|(a, _)| *a == user)
            .ok_or_else(|| {
                perp_invariant_err("account snapshot for a maker not in the registry")
            })?;
        let balances = self.users[i].1.wallet_balances();
        self.users[i].1.last_published = Some(balances.clone());
        // `Order`: a maker fill is a matched order moving money, exactly Binance's `ORDER`.
        self.events.push(MatchEvent::AccountSnapshot {
            user,
            balances,
            reason: AccountUpdateReason::Order,
        });
        Ok(())
    }

    /// The user's working copy **if they already joined this match** — never loads, never inserts.
    /// The flush writes exactly these copies, so for a user in the registry this IS the post-flush
    /// state (funding already folded in by [`Self::get_or_load`]); that is what the zero-fill rest
    /// pre-check must measure against on a self-match.
    fn user_work(&self, user: Address) -> Option<&UserWork> {
        self.users.iter().find(|(a, _)| *a == user).map(|(_, w)| w)
    }

    /// The taker's [`RestBasis`] when the walk touched it but produced **no fill** — a self-match
    /// maker the K9 guard or self-trade prevention cancelled, which evolves the taker's own working
    /// copy (and its order lists) without ever reaching `finalize_compute`'s fill arm.
    ///
    /// `None` = the taker never joined this match, so the store is already the post-flush state for
    /// it and `rest_in_book` reads storage.
    ///
    /// No debit and no cover: with zero fills there is no `TakerPlan`, so `finalize_apply` does not
    /// run at all.
    pub(super) fn taker_rest_basis(
        &self,
        user: Address,
        side: Side,
        market: &crate::types::Market,
    ) -> Result<Option<RestBasis>, PerpError> {
        match self.user_work(user) {
            Some(w) => {
                // The flush runs its reduce-only pass on every user it touched, this taker
                // included, so the basis is measured after it here too.
                let (pos, evicted_lists) = post_flush_snapshot(w, market)?;
                Ok(Some(RestBasis {
                    own_side_cancelled: own_side_evicted(w, evicted_lists.as_ref(), side),
                    own_side_list: own_side_list_with_reduce_only(w, evicted_lists, side),
                    pos,
                    wallet: w.account.perp_wallet_balance,
                }))
            }
            None => Ok(None),
        }
    }

    pub(super) fn can_touch_user(&self, user: Address, limit: usize) -> bool {
        self.users.len() < limit || self.users.iter().any(|(address, _)| *address == user)
    }

    pub(super) fn maker_cap_deferred(&self) -> bool {
        self.maker_cap_deferred
    }

    pub(super) fn defer_maker_level(
        &mut self,
        is_bid: bool,
        price: u64,
        queue: Vec<[u8; 32]>,
        count: u64,
    ) -> Result<(), PerpError> {
        // The ONLY two call sites are the maker-cap breaks in `match_order`, so this is exactly
        // "the cap stopped the walk" and not a general deferral.
        self.maker_cap_deferred = true;
        if count == 0 {
            return Err(perp_invariant_err(
                "liquidation maker cap reached with zero live level count",
            ));
        }
        self.push_event(MatchEvent::SaveLevel {
            is_bid,
            price,
            queue,
            count,
        });
        Ok(())
    }

    /// First touch loads pos/account/both lists and settles funding: computed in memory NOW (the
    /// walk's working copies must carry the post-funding state) with its logs deferred as an event
    /// at this exact stream position.
    ///
    /// # A maker whose funding cannot be settled is passed over, not an `Err`
    ///
    /// The walk settles a MAKER's funding in passing, on someone else's call, and an `Err` from it
    /// failed the whole match: every taker reaching the order reverted, and a liquidation's book
    /// leg reaching it — after that liquidation's first writes — halted the sweep on every tick and
    /// drain (today: skipped and quarantined every candidate that reached it, T4) (second-round
    /// review, q7-funding-1; the same holder was already passed over as an ADL
    /// winner). So a maker joins through `compute_funding_settlement_unless_faulted`: when the
    /// settle's arithmetic faults (an ISOLATED silo it cannot land in — outside `[SILO_FLOOR,
    /// i64::MAX]`; the payment, the cross wallet and the header are `i128` and total, T2), it joins
    /// UNSETTLED ([`UserWork::funding_unsettled`]) and [`settle_maker_fill_registry`] refuses its
    /// fill like a K9 maker's. Nothing of its funding is written; the next path that can settle it
    /// does. The TAKER is not passed over — it is the caller, and its own fault reverts its own
    /// call — so a taker that joined earlier as an unsettled maker (its own order removed by
    /// self-trade prevention) is settled here once it has fills to settle, which raises the fault —
    /// unless those fills reduce its position: then it settles in the floor/cap mode
    /// ([`taker_silo_mode`], T2 amendment H2), which always lands. With none it
    /// never gets here and rests like any order that crossed nothing, its funding left unsettled
    /// as theirs is.
    fn get_or_load<H: PerpHost>(
        &mut self,
        context: &mut H,
        user: Address,
        market_id: u64,
        market: &crate::types::Market,
        joins: Joins,
    ) -> Result<usize, PerpError> {
        if let Some(i) = self.users.iter().position(|(a, _)| *a == user) {
            if let Joins::AsTaker { net_fill } = joins {
                if self.users[i].1.funding_unsettled {
                    let w = &mut self.users[i].1;
                    let mode = taker_silo_mode(w.pos.amount, net_fill);
                    let (pending, excess) = crate::risk::funding::compute_funding_settlement_in(
                        context,
                        user,
                        market,
                        &mut w.pos,
                        &mut w.account,
                        mode,
                    )?;
                    w.funding_unsettled = false;
                    if let Some(p) = pending {
                        w.last_published = Some(p.snapshot().clone());
                        self.push_funding(p, excess.to_insurance_fund);
                    }
                }
            }
            return Ok(i);
        }
        let mut pos = storage::load_position(context, user, market_id)?;
        let mut account = storage::load_account(context, user)?;
        // `Σ pos.margin` over the user's OTHER markets. Captured HERE, from the two pre-match reads
        // above and before funding touches `pos.margin`, because that is the only instant both terms
        // are in hand and both are pre-match. See `UserWork::other_market_position_margin`.
        // `i128`, total (`|Σ| < 2^68`).
        let other_market_position_margin = account.total_position_margin - i128::from(pos.margin);
        // Read-through: fees credited to the fee recipient before it joined the registry are
        // pending; fold them into the copy so this user's wallet matches the old per-fill storage
        // writes.
        //
        // ⚠️ BEFORE the funding compute below, not after. An ISOLATED settle never touches the
        // account (it settles against `pos.margin`), and a CROSSED one only adds to its wallet, so
        // the two are order-independent as far as the ARITHMETIC goes — but the funding compute
        // derives the `AccountBalanceChanged` header for its own group from this copy, and a
        // header taken before the fold would publish a wallet the flush is about to overwrite.
        if self.fee_recipient == Some(user) && self.recipient_credit_pending > 0 {
            // The fee sink: uncapped and total (`credit_perp_total_wide`), so the fee recipient's
            // own balance can never refuse another user's trade.
            account.credit_perp_total_wide(self.recipient_credit_pending);
            self.recipient_credit_pending = 0;
        }
        // `&mut account`: a CROSSED position's funding lands on this working copy's wallet (cross
        // margin P2), which the flush persists with everything else.
        // A TAKER that reduces settles in the floor/cap mode (H2): a CAP's credit lands on this
        // working copy's wallet, a FLOOR's excess rides its funding event to the flush.
        let (pending, if_excess, funding_unsettled) = match joins {
            Joins::AsTaker { net_fill } => {
                let mode = taker_silo_mode(pos.amount, net_fill);
                let (pending, excess) = crate::risk::funding::compute_funding_settlement_in(
                    context,
                    user,
                    market,
                    &mut pos,
                    &mut account,
                    mode,
                )?;
                (pending, excess.to_insurance_fund, false)
            }
            Joins::AsMaker => {
                match crate::risk::funding::compute_funding_settlement_unless_faulted(
                    context,
                    user,
                    market,
                    &mut pos,
                    &mut account,
                )? {
                    Some(pending) => (pending, 0, false),
                    None => (None, 0, true),
                }
            }
        };
        // A funding settle publishes its OWN account header (`apply_funding_settlement`), so it
        // counts as a published payload for this user: recording it lets the flush's mark-clear gate
        // suppress a duplicate drain row for a user whose only event in this match was the funding
        // group — an insolvency-rejected maker, whose fill never lands.
        let mut last_published = None;
        if let Some(p) = pending {
            last_published = Some(p.snapshot().clone());
            self.push_funding(p, if_excess);
        }
        let buy_entries = storage::load_buy_orders(context, user, market_id)?;
        let sell_entries = storage::load_sell_orders(context, user, market_id)?;
        self.users.push((
            user,
            UserWork {
                // No funding settle moves the amount, so this is still the stored one.
                stored_amount: pos.amount,
                pos,
                account,
                buy_entries,
                sell_entries,
                dirty_buy: false,
                dirty_sell: false,
                other_market_position_margin,
                last_published,
                funding_unsettled,
            },
        ));
        Ok(self.users.len() - 1)
    }

    /// Queues a funding settlement for the flush, at this stream position: a plain `ApplyFunding`,
    /// or — only for a taker reducing a silo past its floor (H2) — the boxed event that carries the
    /// insurance-fund excess beside it.
    fn push_funding(&mut self, p: crate::risk::funding::PendingFunding, if_excess: u128) {
        self.events.push(if if_excess == 0 {
            MatchEvent::ApplyFunding(p)
        } else {
            MatchEvent::ApplyFundingFloored(Box::new((p, if_excess)))
        });
    }

    /// `fee − rebate_total`: what the fee recipient is credited of a match's taker fee once the
    /// rebates it funds are netted off (`finalize_compute`). Each rebate is capped by its own fill's
    /// share of `fee` and the shares sum to `fee` exactly, so a total past it is an `[INVARIANT]`.
    fn fee_net_of_rebates(fee: u64, rebate_total: u128) -> Result<u64, PerpError> {
        u64::try_from(rebate_total)
            .ok()
            .filter(|&r| r <= fee)
            .map(|r| fee - r)
            .ok_or_else(|| perp_invariant_err("maker rebates exceed the taker fee that funds them"))
    }

    /// Accumulates one maker fill's rebate (already credited to that maker's working copy) into
    /// [`Self::rebate_total`], which `finalize_compute` nets off the taker fee. Total: the sum is
    /// `u128` (T2, S8).
    fn add_rebate(&mut self, amount: u64) {
        self.rebate_total += u128::from(amount);
    }

    /// **The match's EFFECTIVE fee recipient, resolved at most once** (freeze-round spec Q35): the
    /// first call reads it ([`storage::load_fee_recipient`] — the separately set recipient, else
    /// the admin: one read or two) and refuses a zero one (`placeOrder: fee recipient not
    /// initialised`, only reachable before `initAdmin`); every later call of the same match returns
    /// the cached address. Read-only, so both callers use it before any write: a maker fee during
    /// the walk, and the taker's net fee in `finalize_compute`. A `setFeeRecipient` cannot land
    /// inside a match, so the cached value is the one a fresh read would give.
    pub(super) fn fee_recipient<H: PerpHost>(
        &mut self,
        context: &mut H,
    ) -> Result<Address, PerpError> {
        if let Some(recipient) = self.fee_recipient {
            return Ok(recipient);
        }
        let recipient = storage::load_fee_recipient(context)?;
        if recipient == Address::ZERO {
            return Err(perp_err("placeOrder: fee recipient not initialised"));
        }
        self.fee_recipient = Some(recipient);
        Ok(recipient)
    }

    /// Fee-recipient wallet credit with registry read-through (zero storage writes during the
    /// walk): if the recipient is a registry user the credit lands on its working copy NOW (so a
    /// recipient who is also a maker sees earlier fees mid-walk, as the old per-fill storage writes
    /// provided); otherwise it accumulates and [`Self::flush`] materialises the total once (same
    /// key, same net value as the old per-fill credits). `get_or_load` folds the pending amount in
    /// if the recipient joins the registry later. `recipient` is [`Self::fee_recipient`]'s.
    ///
    /// The wallet credit is the fee sink's — uncapped and total (`credit_perp_total`), and so is
    /// the pending total (`i128`, T2 S7): nothing here can fail.
    fn credit_recipient(&mut self, recipient: Address, amount: u64) {
        debug_assert_eq!(
            self.fee_recipient,
            Some(recipient),
            "a fee credited to an address the match did not resolve as its recipient"
        );
        if let Some((_, w)) = self.users.iter_mut().find(|(a, _)| *a == recipient) {
            w.account.credit_perp_total(amount);
            return;
        }
        self.recipient_credit_pending += i128::from(amount);
    }

    /// Applies the match: replays the deferred events in the EXACT order the walk recorded them
    /// (byte-identical log stream + IF/trade-counter evolution), then writes every touched user's
    /// final state (dirty lists, position + account — same key set as the old per-fill saves).
    ///
    /// Takes the threaded `Market` rather than a bare `market_id`: the deferred
    /// `PositionChanged` replay needs the mark + decimals to value `unrealizedProfit`, and this is
    /// the SAME `Market` whose `mark_price` every deferred fill was settled against
    /// (`settle_maker_fill_registry` / `finalize_compute` both read `market.mark_price`), so no
    /// site can drift onto a different mark. It also saves the `load_market_ref` this function
    /// used to do for the aggregate recompute's decimals.
    pub(super) fn flush<H: PerpHost>(
        mut self,
        context: &mut H,
        market: &crate::types::Market,
    ) -> Result<(), PerpError> {
        let market_id = market.market_id;
        let events = core::mem::take(&mut self.events);
        for e in events {
            match e {
                MatchEvent::ApplyFunding(p) => {
                    crate::risk::funding::apply_funding_settlement(context, p, 0)?;
                }
                MatchEvent::ApplyFundingFloored(b) => {
                    let (p, if_excess) = *b;
                    crate::risk::funding::apply_funding_settlement(context, p, if_excess)?;
                }
                MatchEvent::AbsorbBadDebt { market_id, amount } => {
                    crate::risk::absorb_bad_debt_into_insurance_fund(context, market_id, amount)?;
                }
                MatchEvent::FeeCredit { market_id, amount } => {
                    // Wallet credit already handled via the registry read-through
                    // (`credit_recipient`); only the fee-total write replays here.
                    storage::add_market_fee_total(context, market_id, amount)?;
                }
                MatchEvent::PositionChanged {
                    user,
                    pos,
                    realized_pnl,
                    closed_quantity,
                } => {
                    crate::events::emit_position_changed(
                        context,
                        user,
                        market,
                        &pos,
                        realized_pnl,
                        closed_quantity,
                    )?;
                }
                MatchEvent::SaveOrder { order_id, order } => {
                    storage::save_order(context, &order_id, &order)?;
                }
                MatchEvent::DeleteOrder { order_id } => {
                    storage::delete_order(context, &order_id)?;
                }
                MatchEvent::OrderCancelled {
                    user,
                    order_id,
                    reason,
                } => {
                    context.log(Log {
                        address: PERP_DEX_ADDRESS,
                        data: IPerpDex::OrderCancelled {
                            user,
                            orderId: primitives::FixedBytes(order_id),
                            marketId: market_id,
                            reason: reason as u8,
                        }
                        .to_log_data(),
                    });
                }
                MatchEvent::SaveLevel {
                    is_bid,
                    price,
                    queue,
                    count,
                } => {
                    if is_bid {
                        storage::save_bid_level(context, market_id, price, count, &queue)?;
                    } else {
                        storage::save_ask_level(context, market_id, price, count, &queue)?;
                    }
                }
                MatchEvent::RemovePrice { is_bid, price } => {
                    if is_bid {
                        storage::remove_bid_price(context, market_id, price)?;
                    } else {
                        storage::remove_ask_price(context, market_id, price)?;
                    }
                }
                MatchEvent::SaveBest { is_bid, price } => {
                    if is_bid {
                        storage::save_best_bid(context, market_id, price)?;
                    } else {
                        storage::save_best_ask(context, market_id, price)?;
                    }
                }
                MatchEvent::MidPriceSample { best_bid, best_ask } => {
                    crate::risk::record_mid_price_sample_for_best_quote_change(
                        context, market_id, best_bid, best_ask,
                    )?;
                }
                MatchEvent::AccountSnapshot {
                    user,
                    balances,
                    reason,
                } => {
                    // Log only — the mark is cleared at the end of the per-user save loop below,
                    // because it is those saves that do the marking.
                    storage::log_account_snapshot(context, user, &balances, reason);
                }
                MatchEvent::Trade {
                    market_id,
                    taker_order_id,
                    maker_order_id,
                    taker,
                    maker,
                    price,
                    quantity,
                    taker_side,
                    taker_fee,
                    maker_fee,
                    taker_realized_pnl,
                    maker_realized_pnl,
                } => {
                    let trade_id = storage::next_trade_id(context, market_id)?;
                    context.log(Log {
                        address: PERP_DEX_ADDRESS,
                        data: IPerpDex::Trade {
                            marketId: market_id,
                            tradeId: trade_id,
                            takerOrderId: primitives::FixedBytes(taker_order_id),
                            makerOrderId: primitives::FixedBytes(maker_order_id),
                            taker,
                            maker,
                            price,
                            quantity,
                            takerSide: taker_side as u8,
                            takerFee: taker_fee,
                            makerFee: maker_fee,
                            takerRealizedPnl: taker_realized_pnl,
                            makerRealizedPnl: maker_realized_pnl,
                        }
                        .to_log_data(),
                    });
                }
            }
        }
        // Fee credits never materialised into a working copy (the recipient was not a trading
        // party): one storage credit of the accumulated total — same key + net value as the old
        // per-fill credits.
        if self.recipient_credit_pending > 0 {
            let recipient = self.fee_recipient.ok_or_else(|| {
                perp_invariant_err("pending fee credit without a fee recipient")
            })?;
            // `Order`: a trading-fee credit is money moved by a matched order, and it is the ONLY
            // thing that moved this account. (This is the mark that survives to the drain for a fee
            // recipient who is also a maker — both marks are `Order`, so the merge is a no-op and
            // that row keeps a truthful label.)
            // Total (`credit_perp_total_wide`): this runs after the match's writes have begun, and
            // on a liquidation book leg inside the sweep.
            storage::mutate_account_balance(context, recipient, AccountUpdateReason::Order, |a| {
                a.credit_perp_total_wide(self.recipient_credit_pending)
            })?;
        }
        // #A: base/price decimals for the reservation-aggregate recompute below — off the threaded
        // `Market` (this used to re-`load_market_ref` for them).
        let (bd, pd) = (market.base_decimals, market.price_decimals);
        let mut touched: Vec<Address> = Vec::with_capacity(self.users.len());
        // Whose position life this match ends, for `algo::cancel_dead_conditionals`: the taker
        // first, then in registry order.
        let mut ended_lives: Vec<Address> = Vec::new();
        for (user, mut w) in self.users {
            if storage::position_life_ended(w.stored_amount, w.pos.amount) {
                let at = if user == self.taker { 0 } else { ended_lives.len() };
                ended_lives.insert(at, user);
            }
            if w.dirty_buy {
                storage::save_buy_orders(context, user, market_id, &w.buy_entries)?;
            }
            if w.dirty_sell {
                storage::save_sell_orders(context, user, market_id, &w.sell_entries)?;
            }
            // The match may have filled/cancelled maker & taker orders — resync the per-side
            // aggregates from the authoritative working-copy lists (recompute, not incremental:
            // the match path is rare and already re-serialises the whole list here).
            //
            // Post-write (earlier users are already saved), so a failure is an `[INVARIANT]`, never
            // an arithmetic refusal (T2, H11a): each list is a subset of one whose sums PHASE 1 /
            // placement checked to fit `u64`, so the resync cannot overflow on consistent state.
            let resync = |e: PerpError| {
                perp_invariant_err(format!("match flush: side aggregate resync for {user}: {e}"))
            };
            let (tbq, tbn) = crate::math::sum_side_totals(w.buy_entries.iter().copied(), bd, pd)
                .map_err(resync)?;
            let (tsq, tsn) = crate::math::sum_side_totals(w.sell_entries.iter().copied(), bd, pd)
                .map_err(resync)?;
            // ...and the walk maintains them INCREMENTALLY as it goes, because the gates it
            // evaluates mid-match (and `release_open_order_margin_core`, which subtracts from them) read
            // them. Belt-and-braces: the two must agree, or a gate was decided on a stale `Bid`.
            debug_assert_eq!(
                (
                    w.pos.total_buy_qty,
                    w.pos.total_buy_notional,
                    w.pos.total_sell_qty,
                    w.pos.total_sell_notional
                ),
                (tbq, tbn, tsq, tsn),
                "match flush: incrementally-maintained (Bid, Ask) for {user} diverged from the \
                 working-copy order lists"
            );
            w.pos.total_buy_qty = tbq;
            w.pos.total_buy_notional = tbn;
            w.pos.total_sell_qty = tsq;
            w.pos.total_sell_notional = tsn;
            // ── The working-copy snapshot formula CONVERGES on the settled store ──────────────
            //
            // Every per-fill account snapshot this match published was derived from the working copy
            // (`UserWork::wallet_balances`), because the copy — not storage — is the authoritative
            // record during the walk, and writing maker state through per fill would destroy that
            // (`MatchRegistry::user_work`'s "this IS the post-flush state" contract, and with it the
            // K9 measurement and the zero-fill rest pre-check). Derived state is only as good as its
            // convergence, so the derivation is checked against the thing it stands in for: the FINAL
            // working copy, put through the same formula, must equal what
            // `margin::view::index_account_wallet_balances` reads back out of the settled store one
            // line later. Captured before the writes because `save_account` consumes `w.account`.
            let published = w.last_published.take();
            // Release builds only fold it when there is a published payload to compare against —
            // `wallet_balances` parses the decimal `usdc_balance`, and a flushed user who published
            // nothing (an untouched maker, a K9 reject) must not pay for that. Debug builds always
            // fold it, because the convergence guard below is the reason the derivation is trusted at
            // all and it has to run on every flushed user, not only the ones that emitted.
            let derived = if published.is_some() || cfg!(debug_assertions) {
                Some(w.wallet_balances())
            } else {
                None
            };
            // ── Cancel-only participants are SILENT ───────────────────────────────────────────
            //
            // Every user is in this registry because a matched order touched them — a maker fill;
            // the taker of an order that filled at all (it joins in `finalize_compute`); or a
            // resting order the walk CANCELLED in place (`cancel_maker_in_match`: a fill rejected
            // as opening-into-insolvency, or the taker's own order removed by self-trade
            // prevention — a K9 cancel may be the taker's own order too, on a FOK self-match). The
            // last kind moves no money unless funding settled at first touch (`get_or_load`).
            //
            // `save_position` + `save_account` both MARK the user for an end-of-call
            // `AccountBalanceChanged`, unconditionally — so a user whose only part in this match
            // was losing an order got an EMPTY drain row: nothing it publishes had moved. That is
            // the opposite of Binance's documented rule ("Unfilled orders or cancelled orders will
            // not make the event ACCOUNT_UPDATE pushed") and of what a direct cancel already does
            // (`release_open_order_margin` takes the reservation-only route for the same reason).
            //
            // So a user who PUBLISHED nothing in this match and whose `amount`, `margin` and
            // account blob all equal the stored ones takes the reservation-only route: its
            // `Bid`/`Ask` shrank (the cancel) and `last_funding_index` may have been re-anchored by
            // a zero-payment funding settle, so the position IS written — but nobody is marked.
            // Why those three suffice: the payload is `usdcBalance`, `perp_wallet_balance` and
            // `Σ pos.margin` — the account blob and this market's `margin` — and `amount` is what
            // a fill moves, so it separates "cancelled" from "traded" for any user that published
            // nothing. A funding payment moves `margin`; a fee-recipient credit moves the account
            // bytes; a maker fill publishes. Each of those keeps the old route, so no row that is
            // owed is dropped.
            //
            // ⚠️ `published.is_none()` is part of the predicate, not a mere assertion: a self-trade
            // can return `amount`, `margin` AND the account to their stored values (sell 1 as maker,
            // buy it back as taker, at one price, with no fees) while having published a maker-leg
            // row — that user traded and stays on the old route.
            //
            // The order lists are saved and the aggregates resynced ABOVE, on both routes: the list
            // saves are what maintain the user↔market index membership.
            let silent = published.is_none() && {
                let stored = storage::load_position_ref(context, user, market_id)?;
                stored.amount == w.pos.amount && stored.margin == w.pos.margin
            } && *storage::load_account_ref(context, user)? == w.account;
            if silent {
                // `_after_funding`: `get_or_load` may have re-anchored the funding index with a
                // zero payment, which the cross legs carry (cross P4).
                storage::save_position_reservation_only_after_funding(
                    context, user, market_id, w.pos,
                )?;
            } else {
                // `Order` for every user who traded or whose money moved in this match.
                storage::save_position(
                    context,
                    user,
                    market_id,
                    &w.pos,
                    AccountUpdateReason::Order,
                )?;
                storage::save_account(context, user, w.account, AccountUpdateReason::Order)?;
            }
            #[cfg(debug_assertions)]
            {
                let settled = crate::margin::view::index_account_wallet_balances(
                    context,
                    user,
                    "match flush convergence",
                )?;
                debug_assert_eq!(
                    derived.as_ref(),
                    Some(&settled),
                    "match flush: the working-copy account-snapshot formula for {user} \
                     (Σ over other markets + working pos.margin, on the working wallet) diverged \
                     from the settled store — every per-fill snapshot published during this match \
                     is derived from that formula"
                );
            }
            // ── The duplicate mark ───────────────────────────────────────────────────────────
            //
            // The two writes above MARK this user in the call-scoped touched set, so the
            // end-of-call drain would publish a second event for a maker who already got one per
            // fill. Clear the mark — but only when the drain would have nothing to add, i.e. when
            // the settled state is byte-identical to the last payload published for this user. That
            // is not the common case dressed up as a rule: a maker who is ALSO the fee recipient
            // keeps receiving `credit_recipient` read-through credits from LATER makers' fills,
            // after their own last snapshot, and unmarking unconditionally would drop that update
            // on the floor. Comparing payloads is exact here precisely because of the convergence
            // checked just above.
            //
            // ⚠️ That branch is LIVE and its only coverage is
            // `trading::tests::account_snapshot_events::a_fee_recipient_who_is_also_a_maker_gets_a_drain_row_for_the_later_fee`.
            // Replacing this condition with a bare `published.is_some()` passes every other test in
            // the suite — including `assert_account_update_groups`, which is structurally
            // BLIND to it: the dropped row carries a fee credit, and a fee credit to the fee
            // recipient is named by no `Trade` / `PositionChanged` / `FundingSettled`, so that user
            // is never left "pending". Do not delete that test believing the generic invariant
            // subsumes it.
            //
            // The equality also does NOT hold for a self-matching taker — the taker leg evolves this
            // same working copy past the maker-leg payload — so a self-matcher stays marked here on
            // purpose, and `finalize_apply`'s own emit is what closes them out. See
            // `storage::publish_account_snapshot_now`.
            if published.is_some() && published == derived {
                storage::clear_account_snapshot_mark(context, user);
            }
            touched.push(user);
        }

        // ── TP/SL on the makers' entries: what their fills opened (v47) ───────────────────────
        //
        // Here and not in the walk, because it is counted per position life, and which life a fill
        // opened into is known only once the position is saved: `save_position` owns `generation`
        // and moves it on the stored and the saved amount alone. The one save of an entry that
        // rests on is here too (`maker_order_filled` queued none).
        for m in &mut self.attached {
            let owner = Address::from(m.order.owner);
            let life = storage::load_position_ref(context, owner, market_id)?.generation;
            super::record_opened(&mut m.order, m.opened_now, life);
            if !m.order.status.is_terminal() {
                storage::save_order(context, &m.order_id, &m.order)?;
            }
        }

        // ── reduce-only: put the book back in shape for the NEXT transaction ─────────────────
        //
        // A fill can shrink or FLIP any of these users' positions, which is one of the three ways
        // the reduce-only prefix condition breaks. Runs here, after every working copy has been
        // saved, so it reads settled state rather than a half-written mix.
        //
        // ⚠️ Both sides, not just the current closing side: a flip MOVES the closing side, so the
        // reduce-only orders that need evicting are precisely the ones now sitting on the opening
        // side.
        //
        // Not mid-walk, on purpose — admission already guarantees a reduce-only order is fully
        // coverable at the moment the walk reaches it. See `crate::trading::reduce_only::restore`.
        //
        // Bounded: each user loses at most `reduce_only::MAX_REDUCE_ONLY_ORDERS_PER_MARKET` (10)
        // orders here, since that is all it can have resting, so a 64-touch walk evicts at most
        // 64 × 10 (a liquidation walk, 128 maker accounts × 10). Each eviction re-reads the side
        // list (≤ 200 entries), O(10 · 200) per user — not worth an incremental rewrite.
        //
        // ⚠️ The TAKER's gates were measured AFTER this pass, not before it: `finalize_compute` and
        // `taker_rest_basis` replay it on copies (`post_flush_snapshot`). Moving it, or adding a
        // trigger here, has to move that replay with it — `rest_in_book`'s basis assertion is what
        // notices when the two disagree.
        for user in touched {
            crate::trading::reduce_only::restore_both_sides(
                context,
                user,
                market,
                crate::types::CancelReason::ReduceOnlyPositionShrank,
            )?;
        }

        // ── The conditionals of the positions that ended, then the entries that ended (v47) ───
        //
        // In that order: a TP/SL leg created below belongs to the life just saved, and one entry's
        // end can also be the end of the position its owner's older conditionals are bound to.
        // Every position is final and no `AccountBalanceChanged` / `PositionChanged` pair is open,
        // so their logs split nothing. Walk order, and one trigger-index write per level for each
        // of the two.
        super::algo::cancel_dead_conditionals(context, market_id, &ended_lives)?;
        let mut slots = Vec::new();
        for m in self.attached.iter().filter(|m| m.order.status.is_terminal()) {
            super::resolve_attached_deferring_index(
                context,
                Address::from(m.order.owner),
                &m.order_id,
                &m.order,
                false,
                &mut slots,
            )?;
        }
        storage::algo_index_insert_many(context, market_id, &slots)
    }
}

/// Registry-backed maker fill (validate-then-apply, #23 L1): identical decision + effects to
/// [`settle_maker_fill`] but pos/account/lists evolve in the registry (saved once at flush).
/// IF writes (bad debt), fee credit, and the PositionChanged log stay immediate — the same
/// stream positions as today.
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_maker_fill_registry<H: PerpHost>(
    context: &mut H,
    reg: &mut MatchRegistry,
    maker: Address,
    maker_order_id: &[u8; 32],
    market_id: u64,
    fill_price: u64,
    fill_qty: u64,
    taker_side: Side,
    // This fill's share of the taker fee (`TakerSettlement::fee_share_of_next_fill`) — the most a
    // negative-rate maker can be rebated on it.
    taker_fee_share: u64,
    market: &crate::types::Market,
    // The resting order can only REDUCE its owner's position: reduce-only or closePosition (R1 —
    // exempt from the liquidation freeze below).
    maker_reduces_only: bool,
) -> Result<MakerFillOutcome, PerpError> {
    let maker_side = taker_side.opposite();
    let i = reg.get_or_load(context, maker, market_id, market, Joins::AsMaker)?;
    // mark_price is a field of the threaded Market — no per-maker storage read.
    let mark = market.mark_price;

    let w = &mut reg.users[i].1;
    // ── A maker in LIQUIDATION is cancelled, not filled (cross report §3.3 item 4) ──────────────
    //
    // `liq_flags` is the account-level freeze a cross liquidation sets (`risk::cross_liquidation`):
    // the episode cancels every one of the account's orders, in steps under a budget, and the flag
    // is what guarantees that the ones not reached yet cannot fill in between. So an order of a
    // flagged account — either margin type — is removed when the walk reaches it, exactly like a
    // K9 reject. Free: the account is the working copy `get_or_load` just took (its funding is
    // settled and persisted regardless, as for every rejected maker).
    //
    // ── …unless it can only REDUCE (R1) ──
    //
    // Q11 ACCEPTS a reduce-only / closePosition order while the flag is set — the one thing a
    // flagged account may still do — and one that rests would otherwise be cancelled here at first
    // touch: accepted, then destroyed, with nothing on `OrderPlaced` / `OrderRested` saying it could
    // never fill. It is exempt instead, because its fill can only help the episode: it shrinks the
    // position (the reduce-only eviction keeps every such order within it, so it cannot flip), which
    // lowers `Σ MM`, and a pure reduce on a cross wallet is not margin-gated anyway (`FillsGate`).
    // Everything else of a flagged account — the orders that can open — stays frozen.
    //
    // ── …and a QUARANTINED maker the same way (T4, amendment A1) ──
    //
    // Either flag of the account (`has_liq_flags`: bit 1 is the cross quarantine), or this
    // market's ISOLATED position quarantined (`w.pos` is this market's position, in the working
    // copy already: no extra load). A quarantined position can never be liquidated until it
    // closes, so an order that can open must not fill against it: it is cancelled at first touch
    // like a frozen maker's (reason `Liquidation`), and its reduce-only orders still fill.
    if (w.account.has_liq_flags() || w.pos.liq_quarantined) && !maker_reduces_only {
        return Ok(MakerFillOutcome::Rejected {
            reason: crate::types::CancelReason::Liquidation,
        });
    }
    // A maker whose pending funding the walk could not settle (`get_or_load`) is refused like a
    // K9 maker: its fill cannot be settled on a position whose funding is not, and an `Err` here
    // would fail the match (a liquidation's book leg: the candidate's skip and quarantine, T4).
    if w.funding_unsettled {
        return Ok(MakerFillOutcome::Rejected {
            reason: crate::types::CancelReason::MakerInsolvent,
        });
    }
    let core = settle_maker_fill_core(
        &mut w.pos,
        &mut w.account,
        &mut w.buy_entries,
        &mut w.sell_entries,
        mark,
        maker_side,
        maker_order_id,
        fill_price,
        fill_qty,
        taker_fee_share,
        market,
    )?;

    let (maker_fee, maker_fee_signed, bad_debt, realized_pnl, closed_quantity) = match core {
        MakerFillCore::RejectedInsolvent => {
            return Ok(MakerFillOutcome::Rejected {
                reason: crate::types::CancelReason::MakerInsolvent,
            })
        }
        MakerFillCore::Filled {
            maker_fee,
            maker_fee_signed,
            bad_debt,
            realized_pnl,
            closed_quantity,
        } => (maker_fee, maker_fee_signed, bad_debt, realized_pnl, closed_quantity),
    };
    match maker_side {
        Side::Buy => w.dirty_buy = true,
        Side::Sell => w.dirty_sell = true,
    }
    let pos_snapshot = w.pos.clone();

    reg.push_event(MatchEvent::AbsorbBadDebt {
        market_id,
        amount: bad_debt,
    });
    match maker_fee {
        // Fee credit: the recipient is resolved NOW (read-only, pre-write; once per match, the
        // zero-recipient reject included — `MatchRegistry::fee_recipient`); the fee-total write
        // defers as an event, and the wallet credit routes through the registry read-through so a
        // recipient who is also a trading party sees earlier fees mid-walk.
        MakerFee::Charge(fee) if fee > 0 => {
            let recipient = reg.fee_recipient(context)?;
            reg.push_event(MatchEvent::FeeCredit {
                market_id,
                amount: fee,
            });
            reg.credit_recipient(recipient, fee);
        }
        MakerFee::Charge(_) => {}
        // Already in the maker's working-copy wallet (`settle_maker_fill_core`); the registry only
        // records it, so `finalize_compute` can net it off the taker fee that pays for it. No
        // admin debit, no fee-total write here: the fee recipient's credit and the fee total both
        // move once, by the NET amount, in `finalize_apply`.
        MakerFee::Rebate(rebate) => reg.add_rebate(rebate),
    }

    // NOTE: the `PositionChanged` for this fill is NOT pushed here — it is handed back to the walk
    // and pushed after the fill's `Trade` + the maker's `AccountSnapshot`, so header and row are
    // adjacent. See `MakerFillOutcome::Filled`.
    Ok(MakerFillOutcome::Filled {
        maker_fee: maker_fee_signed,
        pos_snapshot,
        realized_pnl,
        closed_quantity,
    })
}

/// Registry-backed cancel of a resting maker the walk REMOVES instead of filling: drops the order
/// from the registry copies and queues its `DeleteOrder` + `OrderCancelled(reason)` as DEFERRED
/// match events. Three reasons, from two callers:
/// * `MakerInsolvent` — a rejected fill (K9: filling it would open the maker below maintenance,
///   or past its tier);
/// * `Liquidation` — a rejected fill whose maker's account is in liquidation (cross margin);
/// * `SelfTradePrevention` — the maker belongs to the taker's own address and the taker's mode
///   expires the maker. Its WHOLE remainder goes, not only what the taker would have filled.
///
/// Nothing is written here — like every other walk effect it lands only when the caller's write
/// barrier (`MatchOutcome::apply` → [`MatchRegistry::flush`]) replays the queue, at the stream
/// position it was pushed; a match that is dropped instead discards it with everything else. No
/// money moves — the order held no escrow; removing it from `Bid`/`Ask` is the whole effect.
///
/// ⚠️ Never call `execute_order_cancellation` / `remove_from_book_during_match` from the walk
/// instead: both WRITE immediately (breaking the zero-write walk), and both take the order out of
/// its level a second time on top of the walk's own rewrite (`SaveLevel`).
pub(super) fn cancel_maker_in_match<H: PerpHost>(
    context: &mut H,
    reg: &mut MatchRegistry,
    maker: Address,
    market_id: u64,
    maker_side: Side,
    order_id: &[u8; 32],
    maker_order: &mut crate::types::Order,
    market: &crate::types::Market,
    reason: crate::types::CancelReason,
) -> Result<(), PerpError> {
    debug_assert!(
        matches!(
            reason,
            crate::types::CancelReason::MakerInsolvent
                | crate::types::CancelReason::Liquidation
                | crate::types::CancelReason::SelfTradePrevention
        ),
        "the walk cancels a maker only for K9, a liquidation freeze or STP, not {reason:?}"
    );
    let i = reg.get_or_load(context, maker, market_id, market, Joins::AsMaker)?;
    let w = &mut reg.users[i].1;
    super::release_open_order_margin_core(
        &mut w.pos,
        &mut w.buy_entries,
        &mut w.sell_entries,
        maker_side,
        order_id,
        // The maker's LIMIT price = the level the walk found it on = its entry's sort key.
        maker_order.price,
        market,
    )?;
    match maker_side {
        Side::Buy => w.dirty_buy = true,
        Side::Sell => w.dirty_sell = true,
    }
    // delete-on-terminal: the cancelled maker is removed from the map. Its id also leaves the
    // level: the walk simply does not re-queue it into `new_queue` (the level is rewritten from
    // `new_queue` when the walk closes it), and it counts the departure in `level_removed`, so the
    // level's live count stays accurate.
    maker_order.status = OrderStatus::Cancelled;
    reg.push_event(MatchEvent::DeleteOrder {
        order_id: *order_id,
    });
    reg.push_event(MatchEvent::OrderCancelled {
        user: maker,
        order_id: *order_id,
        // The protocol dropped this maker, its owner did not ask.
        reason,
    });
    if maker_order.is_entry_with_tpsl() {
        // What an earlier fill opened still gets its legs, for each of the three reasons: a frozen
        // maker's too (`Liquidation`), since this removal leaves its conditional orders alone and
        // its position may stay open (a quarantine, an episode that recovers). If the episode goes
        // on, its cancel-all removes the legs.
        reg.attached.push(AttachedMaker {
            order_id: *order_id,
            order: maker_order.clone(),
            opened_now: 0,
        });
    }
    Ok(())
}

/// One fill's trading fee, split between the margin its OPENING leg funds and the wallet — see
/// [`split_fee`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FeeSplit {
    /// Taken out of the position margin the opening leg just funded. `≤ opening_margin`.
    pub(super) from_margin: u64,
    /// Debited from the wallet: `fee − from_margin`.
    pub(super) from_wallet: u64,
}

/// The opening leg's pro-rata share of a fill's fee: `⌊fee × opening_value / (closing_value +
/// opening_value)⌋`, and the whole fee when nothing closes (`closing_value == 0`, which also
/// covers a fill whose value floors to 0). Exact in `u128`; `≤ fee`, so the narrowing is lossless.
fn opening_fee_share(fee: u64, closing_value: u64, opening_value: u64) -> u64 {
    if closing_value == 0 {
        return fee;
    }
    let notional = u128::from(closing_value) + u128::from(opening_value);
    (u128::from(fee) * u128::from(opening_value) / notional) as u64
}

/// The fee split of v45 (`docs/perpdex-v45-flip-fee.md`; owner decisions 2026-12-14), called by
/// the TAKER only ([`finalize_core_fee`]): the taker's whole-order `fee` is split between the
/// margin its OPENING leg funds and the wallet, and the wallet pays only out of its HEADROOM. Only
/// an ISOLATED-only taker's flip is given headroom (see "Who passes headroom"); with none the
/// split is v44's exactly, and the MAKER ([`settle_maker_fill_core`]) keeps v44's
/// `min(fee, opening_margin)` without calling this:
///
/// ```text
/// share       = ⌊fee × opening_value / (closing_value + opening_value)⌋   (= fee on a pure open)
/// headroom    = max(0, cash_at_hand − opening_margin)
/// wallet part = min(fee − min(share, opening_margin), headroom)
/// from_margin = min(fee − wallet part, opening_margin)
/// residue     = fee − wallet part − from_margin                  → the wallet, as before v45
/// from_wallet = wallet part + residue = fee − from_margin
/// ```
///
/// # Why pro rata
///
/// The fee is charged on the FULL notional, but only the opening leg funds margin. The rule before
/// v45 was `from_margin = min(fee, opening_margin)`: on a flip with a tiny opening leg it spent the
/// new leg's margin on the CLOSING leg's fee and left it under maintenance, so K9 refused a flip
/// the wallet could pay many times over (devnet market 8: a SELL of 3_726 closing a 3_722 long at
/// 2x, taker fee 500 ppm — the 4-unit short's $0.16 margin fell to $0.01 under its $0.05
/// maintenance, with $2.7M in the wallet).
///
/// # Why within the headroom (v45 reviews)
///
/// The wallet pays the closing leg's share only out of the cash it has BEYOND the silo the opening
/// leg takes and the reserve the account's resting orders keep (`cash_at_hand`, see below).
/// Without it a taker whose wallet holds only the new silo would be REFUSED where v44 filled, and a
/// later fill of its resting orders could find the cash gone. With the cap v45 is never stricter
/// than v44:
///
/// * no headroom → v44's split exactly (`from_margin = min(fee, opening_margin)`);
/// * headroom for the whole closing share → the plain pro-rata split (the m8 case);
/// * in between → the wallet pays what it has, the margin the rest.
///
/// The `residue` is the pre-v45 route, unchanged: a commission bigger than the opening margin with
/// no headroom — chiefly a PURE CLOSE whose proceeds an insolvent close ate. So, for ONE fill, the
/// wallet the split leaves is never more negative than v44 left it; a wallet can still go below
/// zero, but only by that residue, exactly where v44 took it there.
///
/// # Who passes headroom (v45, after the fourth and fifth reviews)
///
/// Only an ISOLATED-only TAKER whose fills flip an isolated position (`taker_cash_at_hand`):
///
/// ```text
/// cash_at_hand = min(W − R, i64::MAX)
/// ```
///
/// `W` is the wallet after this order's close proceeds, before its fee and opening margin; `R` is
/// the reserve of every order the account still has resting ([`taker_reserve`]: what those orders
/// can still draw as maker fills). Everyone else passes `i128::MIN` — zero headroom, v44's split
/// exactly:
///
/// * a MAKER, always (`settle_maker_fill_core` does not even call this: it keeps v44's
///   `min(fee, opening_margin)`);
/// * a taker with ANY cross exposure (a cross close's loss and cross funding settle into the
///   wallet, so no cheap bound holds);
/// * a taker with ANY armed conditional order, in any market (fifth review: a fired stop is gated
///   on the available balance and is not in `R`);
/// * a taker order that may REST a remainder (the rest is decided later, on the wallet the fills
///   leave);
/// * every fill set that does not flip an isolated position (any headroom gives v44's split there);
/// * any fault computing the reserve.
///
/// With it: the closing share never takes the wallet below zero, never makes a gate refuse a flip
/// or rest v44 admitted, and — while the account takes no action of its own — never takes cash a
/// later maker fill of the taker's resting orders would have had under v44. A wallet goes below
/// zero only by the residue, exactly where v44's went. See `docs/perpdex-v45-flip-fee.md` §3 for
/// the proof and its scope.
///
/// Unchanged from v44 at ANY headroom: a pure open (`share = fee`; any excess over the opening
/// margin is the wallet's either way), a pure close and every CROSSED fill (`opening_margin == 0`:
/// the whole fee from the wallet), and a rebate (`fee == 0`).
///
/// Total and exact: `i128` headroom, `u64` parts that each stay `≤ fee`.
pub(super) fn split_fee(
    fee: u64,
    closing_value: u64,
    opening_value: u64,
    opening_margin: u64,
    cash_at_hand: i128,
) -> FeeSplit {
    let share = opening_fee_share(fee, closing_value, opening_value);
    let pro_rata_wallet = fee - share.min(opening_margin);
    let headroom = cash_at_hand.saturating_sub(i128::from(opening_margin)).max(0);
    // `≤ pro_rata_wallet`, a `u64`: the narrowing is exact.
    let wallet_part = i128::from(pro_rata_wallet).min(headroom) as u64;
    let from_margin = (fee - wallet_part).min(opening_margin);
    FeeSplit {
        from_margin,
        from_wallet: fee - from_margin,
    }
}

/// The TAKER's `cash_at_hand` for [`split_fee`] on a fill set that FLIPS an isolated position
/// (v45, as narrowed after the fourth review; every other taker split passes `i128::MIN`):
///
/// ```text
/// cash_at_hand = min(W − R, i64::MAX)      for an ISOLATED-only account whose order rests nothing
///              = i128::MIN                 otherwise (zero headroom, exactly v44's split)
/// ```
///
/// * `W` (`wallet`): the wallet after this order's close proceeds, before its fee and its
///   opening-margin debit.
/// * `R` ([`taker_reserve`]): what the account's resting orders can still draw as maker fills, so
///   — while the account takes no action of its own — no later fill of them is funded worse than
///   under v44.
/// * The fills gate needs no term of its own: with no cross exposure `A = W − Σ ooIM` and
///   `R ≥ Σ ooIM`, so `W − R ≤ A` (debug-asserted) and the gate's verdict on this split is v44's,
///   `A ≥ opening_margin + max(0, fee − opening_margin)`, at every `A` the cover loops reach.
/// * `i64::MAX`: the pre-write `total_required ≤ i64::MAX` check. Reachable only with a wallet past
///   `i64::MAX` and an opening margin within the closing share of `i64::MAX` — pinned by
///   `flip_fee_spec::a_taker_flip_at_the_i64_edge_keeps_the_debit_representable`.
/// * ANY CROSS EXPOSURE — a position CROSSED in force (the fold's `has_cross`) or a cross market
///   holding a resting order (`taker_reserve` returns `None`) — zero headroom. A cross close's
///   realized loss and cross funding settle into the wallet, so a later fill of a resting order can
///   draw more than `R` prices (fourth review); v44's split avoids the question.
/// * ANY ARMED CONDITIONAL ORDER, in any market (`taker_reserve` returns `None`; fifth review) —
///   zero headroom. A stop that fires later is gated on the available balance, which must still
///   cover its fee, and a fired stop-limit child that rests can fill as a maker; `R` prices
///   neither, so the closing share could void a stop v44 executed.
/// * A REMAINDER THAT MAY REST (`remainder_may_rest`: a GTC limit with quantity left after the
///   walk) — zero headroom. The rest is decided after these gates, by `rest_in_book`, on
///   `RestBasis.wallet = W − total_required`, and charges the remainder's own open-order margin and
///   open loss; a wallet part of the closing share would come out of exactly that balance.
fn taker_cash_at_hand(
    wallet: i128,
    fold: &crate::margin::view::CrossFold,
    remainder_may_rest: bool,
    reserve: Option<i128>,
) -> i128 {
    if remainder_may_rest || fold.has_cross {
        return i128::MIN;
    }
    // A resting order on a cross market, an armed conditional order, or an arithmetic fault: no
    // headroom, v44's split.
    let Some(reserve) = reserve else {
        return i128::MIN;
    };
    let cash = wallet.saturating_sub(reserve);
    // With no cross exposure `A = W − Σ ooIM` and `R ≥ Σ ooIM` (each market's
    // `⌈(Bid + Ask) / L⌉ ≥ ooIM`), so the available balance never binds below the reserve: the
    // fills gate, which reads `A`, reaches v44's verdict on this split (doc §2).
    debug_assert!(cash <= fold.a, "W − R = {cash} above A = {} on an isolated-only flip", fold.a);
    cash.min(i128::from(i64::MAX))
}

/// An upper bound on the wallet cash an ISOLATED-only account's RESTING book orders can still
/// draw as maker fills (v45), from each market's position blob alone — O(1) per market:
///
/// ```text
/// R = Σ_markets  ⌈(Bid + Ask) / L⌉ + ⌊(Bid + Ask) × MAX_FEE_PPM / 10^6⌋
/// ```
///
/// `Bid` / `Ask` are the position's side aggregates (`total_buy_notional` /
/// `total_sell_notional`): each resting entry's value at its frozen ASSUMING price, which is its
/// limit for a buy and at least its limit for a sell, so they bound the entries' values at the
/// limit prices the maker fills execute at. Every later maker fill of these entries draws from the
/// wallet at most its opening margin (`≤ ⌊opening_value / L⌋`) plus the part of its fee the wallet
/// pays (`≤` its charge, which over an entry's fills sums to `fee(value, rate) ≤ value ×
/// MAX_FEE_PPM / 10^6` — a snapshotted maker rate never exceeds the setter's ceiling); an isolated
/// close only ever ADDS to the wallet and isolated funding settles into the silo. So `R` bounds
/// their total draw, and when a fill consumes part of an entry `R` falls by at least what that fill
/// drew (`⌈a⌉ − ⌈a − d⌉ ≥ ⌊d⌋`, and the aggregate falls by at least the filled value) —
/// `docs/perpdex-v45-flip-fee.md` §3. The margin term is over the SUM `Bid + Ask`, not the larger
/// side: that is what makes it fall on EVERY fill, either side (a `max` would not move when the
/// smaller side fills) — pinned by
/// `flip_fee_spec::a_taker_flip_reserves_both_sides_of_a_two_sided_book`. Looser than an entry
/// walk (the fee at the ceiling rate, the IM at the assuming price): a looser `R` only means less
/// headroom.
///
/// `Ok(None)` — no headroom (v44's split) — when:
/// * a market CROSSED in force holds a resting order (its fill could close a cross position, whose
///   loss settles into the wallet, so the bound would not hold);
/// * ANY market holds an armed CONDITIONAL order of the account — a fixed or `closePosition`
///   stop / take-profit, a pending or activated trailing stop (fifth review): when it fires, its
///   reduce-only order is gated on the available balance, which must still cover its fee (a
///   refusal cancels it `TriggerRejected`), and a fired stop-limit child that rests and fills as
///   a maker draws from the wallet — neither is in `R`. One bound to the very position this flip
///   ends counts as well, although the flush then cancels it: the list is read before that;
/// * ANY market holds a resting entry with TP/SL (v47): any later fill of it can arm the same
///   thing. For another market its entry lists are read, and only when the position's side totals
///   say there are entries; this market's are the caller's to test, on the match's working lists;
/// * an arithmetic fault.
///
/// A cross POSITION is the caller's other fallback, the fold's `has_cross`
/// ([`taker_cash_at_hand`]); together with the first bullet it is "any cross exposure". Each
/// fallback is pinned by its own test in `flip_fee_spec`: `a_taker_flip_with_only_a_cross_order_…`,
/// `a_taker_flip_with_an_armed_stop_…` and
/// `a_taker_flip_next_to_a_cross_leg_above_its_initial_margin_…`.
///
/// `this_market` is the taker's own position as the flush will leave it (ISOLATED: it is flipping
/// one); the others' positions are read from storage, resident after the gates' fold. The new
/// reads, on a flip only, are `user_algo_orders` per market, this one and every market in the
/// user's index (the index's activity predicate includes the conditional list, so a market with an
/// armed conditional is always in it) — at most `MAX_USER_MARKETS` = 16, stopping at the first
/// non-empty one — and the other markets' entry lists, as above.
fn taker_reserve<H: PerpHost>(
    context: &mut H,
    user: Address,
    this_market: (u64, &crate::types::PerpPosition),
) -> Result<Option<i128>, PerpError> {
    fn reserve_of(pos: &crate::types::PerpPosition) -> Option<i128> {
        let gross = u128::from(pos.total_buy_notional) + u128::from(pos.total_sell_notional);
        let im = gross.div_ceil(u128::from(pos.leverage.max(1)));
        let fee = gross.checked_mul(u128::from(crate::math::MAX_FEE_PPM))?
            / u128::from(crate::math::FEE_PPM_DENOMINATOR);
        i128::try_from(im.checked_add(fee)?).ok()
    }
    let (market_id, this_pos) = this_market;
    if !storage::load_user_algo_orders(context, user, market_id)?.is_empty() {
        return Ok(None);
    }
    let Some(mut total) = reserve_of(this_pos) else {
        return Ok(None);
    };
    let markets = storage::load_user_markets_ref(context, user)?;
    for m in markets.iter().copied().filter(|&m| m != market_id) {
        let pos = storage::load_position_ref(context, user, m)?;
        let cross = crate::margin::margin_type::effective_margin_type(&pos)
            == crate::types::MarginType::Crossed;
        if cross && (pos.total_buy_qty != 0 || pos.total_sell_qty != 0) {
            return Ok(None);
        }
        if !storage::load_user_algo_orders(context, user, m)?.is_empty() {
            return Ok(None);
        }
        if pos.total_buy_qty != 0
            && holds_attached_legs(&*storage::load_buy_orders_ref(context, user, m)?)
        {
            return Ok(None);
        }
        if pos.total_sell_qty != 0
            && holds_attached_legs(&*storage::load_sell_orders_ref(context, user, m)?)
        {
            return Ok(None);
        }
        let Some(sum) = reserve_of(&pos).and_then(|r| total.checked_add(r)) else {
            return Ok(None);
        };
        total = sum;
    }
    Ok(Some(total))
}

/// Does a side list hold an entry with TP/SL?
fn holds_attached_legs(entries: &std::collections::VecDeque<crate::types::OrderEntry>) -> bool {
    entries.iter().any(|e| e.attached_legs != 0)
}

/// Effect summary of [`finalize_core`] (the pure taker-settlement decision).
pub(super) struct TakerFillCore {
    pub(super) bad_debt: u64,
    pub(super) fee: u64,
    /// The cash the opening leg moves into an ISOLATED silo (`0` for a pure close and for a CROSSED
    /// position) — what J6 holds to the wallet (see `finalize_compute`).
    pub(super) opening_margin: u64,
    pub(super) total_required: u64,
    pub(super) realized_pnl: i64,
    pub(super) closed_quantity: u64,
    /// The fills open or increase the position (`opening_qty > 0`, a flip's new leg included) —
    /// what J1 holds to account-level cross maintenance (see `finalize_compute`). `false` for a
    /// pure reduce, which is never held to J1.
    pub(super) opens: bool,
    /// The position is CROSSED in force (`OpeningMarginFunding::Cross`): its losses and fees settle
    /// into the cross wallet, which may go negative. A pure reduce of it is not margin-gated (see
    /// [`FillsGate::CrossWalletReduce`]).
    pub(super) cross: bool,
    /// `opens` on a position CROSSED in force: the fills gate takes no B1 exemption for it (see
    /// [`fills_are_covered`]).
    pub(super) cross_open: bool,
}

/// The taker's fills, aggregated and applied to its position by [`finalize_core`] — everything of
/// the settlement that does not depend on the fee split. [`finalize_core_fee`] finishes it once
/// the caller has the account fold the split's `cash_at_hand` is bounded by.
pub(super) struct TakerLegs {
    closing_qty: u64,
    closing_value: u64,
    opening_qty: u64,
    opening_value: u64,
    /// The whole order's taker fee, on `closing_value + opening_value`.
    fee: u64,
    fill_outcome: PositionFillOutcome,
    funding: OpeningMarginFunding,
}

impl TakerLegs {
    /// The fills open or increase the position (a flip's new leg included).
    pub(super) fn opens(&self) -> bool {
        self.opening_qty > 0
    }

    /// The position is CROSSED in force.
    pub(super) fn cross(&self) -> bool {
        self.funding == OpeningMarginFunding::Cross
    }

    /// The fills close an ISOLATED position and open the other side, with a fee to split: the one
    /// shape whose split reads the headroom.
    pub(super) fn flips(&self) -> bool {
        self.closing_value > 0 && self.opening_qty > 0 && self.fee > 0 && !self.cross()
    }

    /// What the wallet is drawn for when the fills fund no silo: the whole fee. For a pure reduce
    /// this is `total_required` itself (`opening_margin == 0`, so [`split_fee`] gives the margin
    /// nothing) — what the caller needs to know BEFORE the split, to decide whether to fold.
    pub(super) fn fee(&self) -> u64 {
        self.fee
    }
}

/// PURE core of [`TakerSettlement::finalize`], first half (validate-then-apply, #23 tranche-4):
/// fill aggregation (conservation-exact close/open split), the position fill, the fee, and the
/// position-size bound — over in-memory copies only, NO storage access. Any `Err` fires before the
/// caller has written anything. The fee SPLIT, K9 and the tier guard are the second half,
/// [`finalize_core_fee`], which needs the account fold (v45: the taker's split takes headroom only
/// on an account with no cross exposure, `taker_cash_at_hand`). Neither half reads `pos.margin`
/// for anything the fold depends on: the fold prices an ISOLATED leg by its `ooIM` only.
///
/// It no longer needs the taker's order lists: they were inputs to the flip-aware reservation
/// recompute, which went with the escrow. The fills do not touch the taker's own resting orders
/// (except on a self-match, which the registry handles on the maker side).
#[allow(clippy::too_many_arguments)]
fn finalize_core(
    pos: &mut crate::types::PerpPosition,
    account: &mut crate::types::UserAccount,
    fills: &mut [RecordedFill],
    taker_side: Side,
    mark_price: u64,
    taker_fee_ppm: u64,
    market: &crate::types::Market,
) -> Result<TakerLegs, PerpError> {
    let mut remaining_closing_qty = pos.amount.unsigned_abs();
    let mut closing_qty = 0u64;
    let mut closing_value = 0u64;
    let mut opening_qty = 0u64;
    let mut opening_value = 0u64;
    let is_buy = taker_side == Side::Buy;

    // ── Per-fill realized-PnL apportionment, for `Trade.takerRealizedPnl` (LOGGING ONLY) ────────
    //
    // The taker settles ONCE, below, on the summed legs: `apply_position_fill` is the only thing
    // that mutates state and it sees only the totals. But the `@order` stream's `o.rp` is a
    // PER-FILL figure (measured Binance, internal R15: apportioned per fill, never accumulated
    // onto the last one), so the aggregate has to be split N ways. These two lines are the entry
    // basis that split is taken against.
    //
    // ⚠️⚠️ THE SPLIT IS BY TELESCOPING DIFFERENCES OF THE AGGREGATE FORMULA. DO NOT "SIMPLIFY" IT
    // INTO AN INDEPENDENT PER-FILL COMPUTATION. ⚠️⚠️
    //
    // `apply_position_fill`'s closing leg is, for a position of `pos_abs` at basis `vq`:
    //
    //     remaining_qty = pos_abs − closing_qty
    //     remaining_vq  = vq × remaining_qty / pos_abs        ← ONE truncating division
    //     vq_fraction   = vq − remaining_vq
    //     realized_pnl  = vq_fraction + (is_buy ? −closing_value : +closing_value)
    //
    // We walk `remaining_closing_qty` down fill by fill and evaluate `remaining_vq` at each step
    // AGAINST THE ORIGINAL `pos_abs`, then take successive differences:
    //
    //     fill 1: rem_q₁ = pos_abs − q₁   rem_vq₁ = vq × rem_q₁ / pos_abs   vqf₁ = vq      − rem_vq₁
    //     fill 2: rem_q₂ = rem_q₁  − q₂   rem_vq₂ = vq × rem_q₂ / pos_abs   vqf₂ = rem_vq₁ − rem_vq₂
    //     …
    //     Σ vqf = vq − rem_vqₙ  ≡  the aggregate `vq_fraction`
    //
    // Every intermediate `rem_vq` term is shared VERBATIM by two adjacent steps, so the sum
    // telescopes to the aggregate with ZERO RESIDUAL no matter how any individual division
    // truncates — the cancellation is exact because it is literally the same value subtracted and
    // added back, not two roundings that happen to agree. Computing each fill's PnL independently
    // (its own `vq × q_k / pos_abs`) would re-floor N times, and the N floors would NOT sum to the
    // aggregate's single floor: that is precisely the ±1 phantom mint/burn class this repo has
    // already been bitten by, and exactly what the "floor the WHOLE matched quantity ONCE" comment
    // in the loop below is warning about for the closing/opening split. Same technique, same
    // reason, as the slice form in `math::maintenance_margin`.
    //
    // The cash leg needs nothing: the loop already accumulates `closing_value` from the same
    // `fill_closing_value` terms, so `Σ fill_closing_value == closing_value` by construction.
    //
    // `pos` is NOT mutated by this loop (only read, for `pos.amount`'s sign and size) — the sole
    // mutation is `apply_position_fill` after it. So every closing leg is priced off the ONE
    // pre-order basis they all genuinely share, which is what makes the telescoping legitimate.
    let pos_abs = pos.amount.unsigned_abs();
    let entry_vq = pos.v_quote_balance as i128;
    let mut prev_remaining_vq = entry_vq;

    for fill in fills.iter_mut() {
        if fill.taker_side != taker_side {
            return Err(perp_invariant_err("taker settlement mixed fill sides"));
        }
        let fill_closing_qty = if (is_buy && pos.amount < 0) || (!is_buy && pos.amount > 0) {
            fill.quantity.min(remaining_closing_qty)
        } else {
            0
        };
        remaining_closing_qty = remaining_closing_qty.saturating_sub(fill_closing_qty);
        let fill_opening_qty = fill.quantity - fill_closing_qty;
        // Conservation: floor the WHOLE matched quantity ONCE and derive the opening leg by
        // subtraction, so the taker and maker attribute the SAME total quote to this fill
        // (closing + opening == calc_value(price, fill.quantity)); independent flooring lets the
        // two parties' split boundaries floor to a different sum → ±1 phantom mint/burn.
        let fill_value = calc_value(
            fill.price,
            fill.quantity,
            market.base_decimals,
            market.price_decimals,
        )?;
        let fill_closing_value = calc_value(
            fill.price,
            fill_closing_qty,
            market.base_decimals,
            market.price_decimals,
        )?;
        let fill_opening_value = fill_value
            .checked_sub(fill_closing_value)
            .ok_or_else(|| perp_overflow("settlement: fill opening value"))?;
        closing_qty = closing_qty
            .checked_add(fill_closing_qty)
            .ok_or_else(|| perp_overflow("placeOrder: closing quantity"))?;
        closing_value = closing_value
            .checked_add(fill_closing_value)
            .ok_or_else(|| perp_overflow("placeOrder: closing value"))?;
        opening_qty = opening_qty
            .checked_add(fill_opening_qty)
            .ok_or_else(|| perp_overflow("placeOrder: opening quantity"))?;
        opening_value = opening_value
            .checked_add(fill_opening_value)
            .ok_or_else(|| perp_overflow("placeOrder: opening value"))?;

        // ── This fill's step of the telescoping split (see the note above the loop) ─────────────
        //
        // `remaining_closing_qty` has ALREADY been decremented by this fill's closing leg, so it
        // is `rem_qₖ`. Evaluate the aggregate's `remaining_vq` at it — against the ORIGINAL
        // `pos_abs`, never against a running position — and difference against the previous step.
        //
        // `pos_abs == 0` is a flat position: no fill can close (the `fill_closing_qty` test above
        // is false for `pos.amount == 0`), the aggregate skips its closing leg entirely, and the
        // division would be by zero. So every fill's share is 0, which is also what the formula
        // would say.
        //
        // A purely OPENING leg falls out as 0 for free and needs no special case:
        // `fill_closing_qty == 0` leaves `remaining_closing_qty` untouched, so `remaining_vq` is
        // bit-identical to `prev_remaining_vq`, `vq_fraction` is 0, and `fill_closing_value` is 0.
        // That is the flip behaviour R15 measured — `rp` covers only the closing leg.
        fill.realized_pnl = if pos_abs == 0 {
            0
        } else {
            let remaining_vq = entry_vq * remaining_closing_qty as i128 / pos_abs as i128;
            let vq_fraction = prev_remaining_vq - remaining_vq;
            prev_remaining_vq = remaining_vq;
            let fill_close_quote_delta = if is_buy {
                -(fill_closing_value as i128)
            } else {
                fill_closing_value as i128
            };
            i64::try_from(vq_fraction + fill_close_quote_delta)
                .map_err(|_| perp_overflow("settlement: per-fill realized PnL"))?
        };
    }

    // The opening MARGIN is NOT capped, unlike the maker path's (M1; only the taker's FEE split
    // reads a headroom, `split_fee`): the taker's draw is gated at fill time — the caller
    // (`finalize_compute`) refuses, or covers-then-refuses, unless `available` covers
    // `total_required`, and for an ISOLATED open the silo's cash is also refused unless the
    // wallet itself holds it (J6), so the cash IS there. A cap here would silently short-fund a
    // taker the gates already vouched for. A CROSSED position moves no cash at all (`Cross`).
    let funding = OpeningMarginFunding::for_position(pos, OpeningMarginFunding::Requirement);
    let fill_outcome = apply_position_fill(
        pos,
        &mut account.perp_wallet_balance,
        closing_qty,
        closing_value,
        opening_qty,
        opening_value,
        is_buy,
        funding,
    )?;

    // ── THE PROOF THAT THE APPORTIONMENT IS EXACT ───────────────────────────────────────────────
    //
    // The per-fill values are DERIVED FOR LOGGING ONLY; the call above is the sole mutation of
    // state and it saw only the totals. This assertion is what pins the two together: the split
    // must sum to the very number that moved the money, with no residual. It is the runtime
    // statement of the telescoping argument above — if someone rewrites the split as an
    // independent per-fill computation, the re-flooring shows up here rather than as a ±1 drift in
    // a consumer's `cr` weeks later.
    //
    // Deliberately on the PRODUCTION taker path, not in a test: it then runs under every debug
    // build — the whole test suite, and every dev/devnet node — against real traffic, instead of
    // only the fill shapes a test author thought of. `debug_assert_eq!` puts both the comparison
    // and the fold behind `cfg(debug_assertions)`, so a release node pays nothing for it.
    debug_assert_eq!(
        fills.iter().map(|f| f.realized_pnl as i128).sum::<i128>(),
        fill_outcome.realized_pnl as i128,
        "per-fill realized PnL must telescope EXACTLY to the aggregate that mutated state"
    );

    // ── Trading fee: computed here, SPLIT in `finalize_core_fee` ──────────────────────────────────
    let fee_notional = closing_value
        .checked_add(opening_value)
        .ok_or_else(|| perp_overflow("placeOrder: taker fee notional"))?;
    let fee = calc_trading_fee(fee_notional, taker_fee_ppm)?;
    // The per-fill shares `Trade.takerFee` reports (`TakerSettlement::fee_share_of_next_fill`) were
    // fixed during the walk, before this fee existed; they must TELESCOPE to it with no residual.
    // Same placement, and the same reasoning, as the realized-PnL assertion above.
    debug_assert_eq!(
        fills.iter().map(|f| f.fee_share as u128).sum::<u128>(),
        fee as u128,
        "per-fill taker fee shares must sum EXACTLY to the taker fee charged"
    );

    // The market's position-size bound (Q7, `math::position_fits_market`): an open may not leave a
    // position worth more than `i64::MAX` quote units at `max(maxPrice, mark)`. Every later
    // valuation of it — at a mark that rises to `maxPrice`, or a liquidation's close through the
    // book in one pass — then fits the arithmetic the sweep would otherwise fault on (a skipped,
    // quarantined candidate since T4; a halt before). Both margin
    // types: it is a bound on representability, not on margin. Ahead of the account fold the
    // caller takes next (whose `ooIM` of this leg it keeps representable), and of K9 and the tier
    // guard, which value the position at the mark and would only fault on it. Pre-write.
    if opening_qty > 0 && !crate::math::position_fits_market(market, mark_price, pos.amount) {
        return Err(perp_err(POSITION_LIMIT_REJECT));
    }

    Ok(TakerLegs {
        closing_qty,
        closing_value,
        opening_qty,
        opening_value,
        fee,
        fill_outcome,
        funding,
    })
}

/// PURE core of [`TakerSettlement::finalize`], second half: the fee split, K9 and the per-open
/// tier guard, and `total_required` — on the position [`finalize_core`] filled, given the taker's
/// `cash_at_hand` (`taker_cash_at_hand`: the post-close wallet, bounded by what its gates leave
/// spendable). NO storage access; any `Err` fires before the caller has written anything.
fn finalize_core_fee(
    pos: &mut crate::types::PerpPosition,
    legs: TakerLegs,
    cash_at_hand: i128,
    mark_price: u64,
    market: &crate::types::Market,
) -> Result<TakerFillCore, PerpError> {
    let TakerLegs {
        closing_qty,
        closing_value,
        opening_qty,
        opening_value,
        fee,
        fill_outcome,
        funding,
    } = legs;

    // ── Trading fee: the opening leg's share from the margin it just funded (Binance parity) ──
    // Taken HERE, before K9, because the fee must have LEFT the position margin by the time
    // maintenance is checked — otherwise a fill could be admitted that is instantly liquidatable.
    // [`split_fee`] (v45; the maker keeps v44's `min(fee, opening_margin)`): the margin pays at
    // least `min(⌊fee × opening_value / (closing_value + opening_value)⌋, opening_margin)` and
    // never more than `min(fee, opening_margin)` — bounded by what `apply_position_fill` just added
    // to `pos.margin`, so the fee never takes more than this fill funded; the wallet pays the
    // closing leg's share (and the floor's remainder) only out of its headroom beyond the new silo
    // and the reserve. On a
    // position carrying a funding debt the new leg's margin simply nets against it and the result
    // may stay negative — K9 below is what refuses an open that leaves it under maintenance. A pure
    // open pays the whole fee from the margin (capped); a pure close has `opening_margin == 0` → the
    // whole fee falls to the wallet. Before v45 the margin paid `min(fee, opening_margin)`, and a
    // flip with a tiny opening leg spent its new margin on the closing leg's fee and failed K9
    // (devnet market 8).
    //
    // The taker's `cash_at_hand` (`taker_cash_at_hand`) is `W − R` on an isolated-only account and
    // `i128::MIN` otherwise, so whatever the split puts on the wallet, every gate in
    // `finalize_compute` — the fills gate and both cover loops (`W − R ≤ A`), J1 (reached only with
    // cross exposure, i.e. v44's split), the `i64` check — reaches exactly the verdict it reached
    // under v44, and J6 is untouched (it reads `opening_margin`, not the fee). A flip that v44
    // admitted is admitted; with no headroom the split is v44's, the fee out of the silo.
    let FeeSplit {
        from_margin: fee_from_margin,
        from_wallet: fee_from_wallet,
    } = split_fee(
        fee,
        closing_value,
        opening_value,
        fill_outcome.opening_margin,
        cash_at_hand,
    );
    let from_margin_i64 = checked_u64_to_i64(fee_from_margin, "settlement: fee from margin")?;
    pos.margin = pos
        .margin
        .checked_sub(from_margin_i64)
        .ok_or_else(|| perp_overflow("settlement: margin fee"))?;

    // Open-into-insolvency guard (K9): a taker may not open/increase a position that is already
    // below maintenance margin at the current mark. Skipped when mark is unset (0). Closing/
    // reducing is never gated: its realized loss beyond margin is legitimate bad debt.
    //
    // ISOLATED only. A CROSSED position holds no silo (`pos.margin == 0`), so this per-position
    // predicate would read its equity as bare uPnL — the open's own slippage below MM — and refuse
    // virtually every cross open. Cross solvency is ACCOUNT-level (`E ≥ Σ_C MM`), and the taker's
    // account-level check is J1 in `finalize_compute` (`E_post − draw ≥ ΣMM_post`, off the same
    // fold the available-balance gate walks), keyed on `TakerFillCore::opens` below.
    if opening_qty > 0
        && mark_price > 0
        && funding != OpeningMarginFunding::Cross
        && !is_above_maintenance_margin(
            &market.tiers,
            mark_price,
            pos.amount,
            pos.v_quote_balance,
            pos.margin,
            market.base_decimals,
            market.price_decimals,
        )?
    {
        return Err(perp_err("placeOrder: open would breach maintenance margin"));
    }

    // Per-open margin-tier guard. NOT redundant with K9 above: K9 only asks "is the
    // resulting position solvent at mark", so a user sitting at leverage 5 who grows into
    // a max-leverage-3 tier passes K9 yet must still be refused. Under today's single-tier
    // table this can never fire (the bound equals the `setLeverage` cap), which is exactly
    // the point: enabling multi-tier becomes a pure config change. Pre-write, like every
    // other genuine reject on this path (validate-then-apply).
    if opening_qty > 0 {
        let abs_notional = calc_value_i64(
            mark_price,
            pos.amount,
            market.base_decimals,
            market.price_decimals,
        )?
        .checked_abs()
        .ok_or_else(|| perp_overflow("placeOrder: tier notional abs"))?;
        let tier_cap = max_leverage_for_notional(&market.tiers, abs_notional);
        // `0`: past the table's terminal `notionalCap` — no leverage admits this size.
        if tier_cap == 0 {
            return Err(perp_err(POSITION_LIMIT_REJECT));
        }
        if pos.leverage.max(1) > tier_cap as u64 {
            return Err(perp_err(TIER_LEVERAGE_REJECT));
        }
    }

    // The reservation recompute that used to sit here is GONE with the escrow. `pos.amount`
    // changing does re-price the taker's remaining resting orders — but on the DERIVED basis that
    // shows up by itself, in the next `ooIM` evaluation, with no stored field to reconcile and no
    // `mr_credit`/`mr_extra` wallet legs to keep `W + M + MR` conserved. `W + M` is conserved here
    // by construction: the wallet funds exactly what the position and the fee recipient receive.
    //
    // The wallet funds the opening margin plus the part of the fee the margin does not pay.
    // Conservation: wallet moves by −(opening_margin + fee_from_wallet), margin by
    // +(opening_margin − fee_from_margin), so the user's net change is exactly −fee — the full
    // amount `finalize_apply` hands to the fee recipient.
    let total_required = fill_outcome
        .opening_margin
        .checked_add(fee_from_wallet)
        .ok_or_else(|| perp_overflow("placeOrder: opening margin + fee"))?;

    Ok(TakerFillCore {
        bad_debt: fill_outcome.bad_debt,
        fee,
        opening_margin: fill_outcome.opening_margin,
        total_required,
        realized_pnl: fill_outcome.realized_pnl,
        closed_quantity: closing_qty,
        opens: opening_qty > 0,
        cross: funding == OpeningMarginFunding::Cross,
        cross_open: opening_qty > 0 && funding == OpeningMarginFunding::Cross,
    })
}

/// Outcome of [`settle_maker_fill_core`]: the pure maker-fill decision + its effect summary.
pub(super) enum MakerFillCore {
    Filled {
        maker_fee: MakerFee,
        /// `maker_fee` as `Trade.makerFee` reports it (`> 0` paid, `< 0` credited), signed inside
        /// the core, BEFORE the fill was adopted (T2, S2).
        maker_fee_signed: i64,
        bad_debt: u64,
        realized_pnl: i64,
        closed_quantity: u64,
    },
    RejectedInsolvent,
}

/// PURE core of [`settle_maker_fill`] (validate-then-apply, #23 tranche-4): the complete maker-fill
/// decision sequence — trial fill, K9 open-into-insolvency guard, entry reduce, flip-aware
/// reserve recompute, net release — over in-memory working copies only. NO storage access, so the
/// match compute phase can run it to full fidelity before any write. The caller has already
/// computed funding on `pos`/`account` (funding persists regardless of outcome) and supplies both
/// order-entry lists (the maker side is reduced; both feed the reserve recompute).
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_maker_fill_core(
    pos: &mut crate::types::PerpPosition,
    account: &mut crate::types::UserAccount,
    buy_entries: &mut std::collections::VecDeque<crate::types::OrderEntry>,
    sell_entries: &mut std::collections::VecDeque<crate::types::OrderEntry>,
    mark_price: u64,
    maker_side: Side,
    maker_order_id: &[u8; 32],
    fill_price: u64,
    fill_qty: u64,
    taker_fee_share: u64,
    market: &crate::types::Market,
) -> Result<MakerFillCore, PerpError> {
    // ── The trial is TOTAL: an arithmetic fault refuses the fill, it never fails the match ──────
    //
    // Everything from here to the accept block is pure arithmetic on the trial copies, and each step
    // goes through `trial!`: a fault — a value this maker's position cannot hold (its `vQuote` or
    // margin past `i64`; the wallet and the account header are `i128` and total) — refuses the fill
    // exactly like K9 does (`RejectedInsolvent` → the order is cancelled `MakerInsolvent`, reason 2,
    // and the walk goes on). It used to be a `?`, which failed the WHOLE match: every taker
    // reaching the order reverted, and a liquidation's book leg reaching it halted the sweep on
    // every tick (second-round review, bound-k9-1 / bound-vquote-2; under T4 it would skip and
    // quarantine every candidate reaching it instead). The position bound keeps the
    // NOTIONAL representable, but not the margin (added margin, a funding credit) nor the entry
    // basis (a position opened at a `maxPrice` an `updateMarket` has since lowered). An
    // `[INVARIANT]` (and any non-`Reject`) still propagates: it is a bug, not this maker's state.
    //
    // T2 (decision 3): defined FIRST, because it covers the whole decision — the entry plan, every
    // trial step, the accept block's notional and the signed fee — and ALL of it runs BEFORE the
    // working copy adopts the fill. After the adoption below only `[INVARIANT]`s can fail. That
    // order is load-bearing: a `RejectedInsolvent` returned after `*pos = trial_pos` would let the
    // cancel flush a phantom fill. The reachable maker faults are the `trial!` sites below plus
    // `split_position_fill`'s (S4); the entry's own values (S1, S3) are `[INVARIANT]`s, because the
    // `u64` side aggregate already holds them (`entry_value`).
    macro_rules! trial {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(PerpError::Reject(msg)) if !msg.starts_with("[INVARIANT] ") => {
                    return Ok(MakerFillCore::RejectedInsolvent)
                }
                Err(e) => return Err(e),
            }
        };
    }

    // READ-ONLY: locate the maker's book entry and price this fill's share of the order's maker
    // fee. Done up front because the fee must be charged BEFORE the K9 check below, while the
    // entry itself may only be reduced once the fill is accepted (a K9 reject leaves the entry in
    // place for `cancel_maker_in_match` to release).
    // #B: fill_price == the resting maker's order price (a match executes at the maker's level), so
    // it is exactly the sort key `entry_fill_plan` binary-searches on.
    let (entry_idx, entry_new_amount, maker_fee) = trial!(entry_fill_plan(
        match maker_side {
            Side::Buy => &*buy_entries,
            Side::Sell => &*sell_entries,
        },
        maker_order_id,
        fill_price,
        matches!(maker_side, Side::Buy),
        fill_qty,
        taker_fee_share,
        market,
        match maker_side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        },
    ));

    // Compute the fill on a TRIAL clone first (single computation — adopted verbatim on accept).
    let fill = trial!(split_position_fill(pos.amount, maker_side, fill_price, fill_qty, market));
    // ── reduce-only watchdog (maker side) ────────────────────────────────────────────────────
    //
    // NOT a clamp. `crate::trading::reduce_only`'s prefix condition at ADMISSION is what guarantees
    // this,
    // and the whole design rests on that guarantee: it is why the fill path needs no per-fill
    // clamp and why eviction does not have to run mid-walk. If this ever fires, the predicate or
    // one of its evaluation points is wrong, and clamping here would hide that.
    //
    // Debug-only, so a release build will NOT catch a wrong position — which is precisely why the
    // predicate is not allowed to be approximately right.
    #[cfg(debug_assertions)]
    {
        let entry_is_reduce_only = match maker_side {
            Side::Buy => &*buy_entries,
            Side::Sell => &*sell_entries,
        }
        .iter()
        .find(|e| &e.order_id == maker_order_id)
        .is_some_and(|e| e.reduce_only);
        debug_assert!(
            !entry_is_reduce_only || fill.opening_qty == 0,
            "reduce-only maker order {maker_order_id:?} produced an OPENING fill of {}              (position {}, fill {fill_qty} @ {fill_price})",
            fill.opening_qty,
            pos.amount,
        );
    }
    let mut trial_pos = pos.clone();
    let mut trial_wallet = account.perp_wallet_balance;
    // M1 (see the block below `trial_wallet -= opening_margin`): the maker's ISOLATED opening leg
    // is funded with the cash actually at hand, and `trial_pos.margin` carries any shortfall. A
    // CROSSED maker moves no cash (`Cross`): the fee and any realized loss land on the wallet.
    let funding = OpeningMarginFunding::for_position(pos, OpeningMarginFunding::CappedAtCashAtHand);
    let fill_outcome = trial!(apply_position_fill(
        &mut trial_pos,
        &mut trial_wallet,
        fill.closing_qty,
        fill.closing_value,
        fill.opening_qty,
        fill.opening_value,
        fill.is_buy,
        funding,
    ));
    // The cash at hand when the opening leg happens: the wallet after this fill's own close leg,
    // before its fee — what M1 funds an ISOLATED opening leg from (inside `apply_position_fill`),
    // and what a CROSSED one needs to be positive (the cash-at-hand floor below).
    let cash_at_hand = trial_wallet;

    // ── Maker trading fee: charged from the margin this fill just funded (Binance parity) ──
    // This is a NEW wallet-side charge, not a deletion: the maker fee used to be pre-escrowed in
    // `pos.fee_reserved` at placement and merely released here, so nothing debited the maker's
    // wallet. Now the fee comes out of `opening_margin` first, with only the uncovered part
    // (the pure-close case, `opening_margin == 0`) falling to the wallet. Applied to the TRIAL
    // copy so it is already out of `trial_pos.margin` when K9 runs below.
    //
    // v45 leaves this split EXACTLY as v44 had it (owner decision after the fourth review): the
    // taker's flip split ([`split_fee`]) does not apply to a maker. A maker's flip spends its new
    // leg's margin on the whole fee, so a flip whose new leg is small next to the closed one can
    // still fail K9 below and be cancelled `MakerInsolvent` (reason 2), as in v44. Paying part of
    // it from the wallet would need the maker's whole account (other markets' cross losses and
    // resting orders) to prove it free — a fold and a reserve walk on every flipping maker fill,
    // which the maker path does not pay for.
    //
    // A REBATE charges nothing here (`charge() == 0`, so `fee_from_margin == 0`): it is CREDITED,
    // and only once the fill is accepted — see the accept block below.
    let charge = maker_fee.charge();
    let fee_from_margin = charge.min(fill_outcome.opening_margin);
    let fee_from_wallet = charge - fee_from_margin;
    let from_margin_i64 = trial!(checked_u64_to_i64(fee_from_margin, "settlement: fee from margin"));
    trial_pos.margin = trial!(trial_pos
        .margin
        .checked_sub(from_margin_i64)
        .ok_or_else(|| perp_overflow("settlement: margin fee")));
    // The wallet is `i128`: a `u64` off it is exact (see `types::UserAccount::perp_wallet_balance`).
    trial_wallet -= i128::from(fee_from_wallet);

    // ── Opening margin comes out of the WALLET at fill time, capped at what is there (M1) ──
    // Under the escrow this was free here: `apply_position_fill` added `opening_margin` to
    // `pos.margin` and the money came from `old_reserved`, the capital placement had already
    // withheld. Nothing is withheld any more, so the wallet has to fund it NOW — and the money may
    // not be there. `perp_wallet_balance` is only guaranteed to cover `Σ ooIM` at the moment each
    // order was ADMITTED; a later mark move, a taker fill, or a fee can leave it short, and ooIM
    // (which values the position leg at MARK and nets the close a fill performs) is not an upper
    // bound on the fill's actual draw in the first place.
    //
    // # The fill HAPPENS. Why this is not a reject
    //
    // MEASURED: Binance lets an open-order lien sit UNDER-COVERED and never sweeps it. At
    // `crossWalletBalance − totalOpenOrderInitialMargin = −0.00085981` an already-resting order
    // stayed `status = 'NEW'` for the whole observation window while, IN THE SAME INSTANT, a NEW
    // order was refused `-2019`. The doc's verdict: 「预留是一笔留置权,交易所允许它被欠覆盖,也不做
    // 任何清扫。订单只在清算时死。对我们的引擎:不需要实现挂单的中途拆除逻辑。」
    // (`misc/binance-margin-verified-model.md` §1.6, "保证金只在下单那一刻校验"). Admission is
    // checked once, at placement; after that the only thing that kills an order is LIQUIDATION.
    //
    // This code used to return `RejectedInsolvent` here, which cancelled the maker order and let
    // the taker walk on. That is model **M2 ("don't fill")** in
    // `misc/binance-flip-and-admission.md` §3.3, and it is wrong: the fill goes through.
    //
    // # Where the deficit lands — MEASURED (R11): the SILO, not the wallet
    //
    // This used to implement **M1′** (silo funded in full, wallet driven NEGATIVE by the
    // shortfall), from a conjecture §3.3 marked ~50/50 pending an experiment. R11 ran it and
    // measured **M1** (`derived-ooim-plan.md` §3a): the silo receives all the cash there is and not
    // a satoshi more — `isolatedWallet = 63.10632800 = W0 63.89332800 + realized −0.78700000`,
    // digit-for-digit, against an IM-implied `64.16451380`, i.e. deliberately `1.05818580` SHORT.
    // The wallet went negative only by the fill COMMISSION (`−0.25717240`) and the insurance fund
    // cleared that three seconds later. (`1.05818580 + 0.25717240 == 1.31535820`, the whole gap,
    // exactly bisected.)
    //
    // So the cap lives in `apply_position_fill` (`OpeningMarginFunding::CappedAtCashAtHand`) and
    // the debit below can no longer take `trial_wallet` under zero for a margin shortfall. What it
    // buys is STRUCTURAL, not just parity:
    //
    // * Under M1 the deficit IS PART OF THE POSITION, so it is resolved when the position closes or
    //   is liquidated, through the EXISTING liquidation-deficit → insurance-fund path: a thinner
    //   silo absorbs less of the close's loss, so more of it arrives as `bad_debt` and
    //   `absorb_bad_debt_into_insurance_fund` routes it. Nothing is stranded.
    //   Under M1′ the deficit was DECOUPLED from the position: liquidate the position and an
    //   isolated negative wallet is left behind with no path out of it.
    //   Pinned end-to-end by `risk::tests::usdc_custody`.
    // * The liquidation price is HONEST. `is_above_maintenance_margin` and the liquidation sweep
    //   read `pos.margin`, so a silo that really is short prices its own LP against real risk.
    //   Under M1′ the silo looked full and LP was optimistic. Pinned by
    //   `a_short_silo_lowers_the_maintenance_buffer_it_is_measured_against`.
    //
    // The debit is NOT optional, and the cap does not make it so: the wallet must lose exactly what
    // the position gains. Dropping it would fund `pos.margin` from nowhere — a mint, which the
    // conservation fuzz catches immediately.
    //
    // Applied to `trial_wallet`, i.e. AFTER this fill's own close proceeds have landed: a flip
    // legitimately funds its opening leg out of the closing leg's released margin and profit, so
    // most flips are fully funded and nothing is short at all.
    //
    // # What can take the wallet negative here
    //
    // ISOLATED: the COMMISSION, and only it. `fee_from_wallet` above is
    // `maker_fee − min(maker_fee, opening_margin)`, so when the capped opening margin cannot absorb
    // the commission the wallet pays the rest and may go under — by at most the maker fee. This is
    // deliberate and is §3a's recommendation for the commission gap ("让 `pos.margin` 再短那一截",
    // i.e. let the silo carry it, and do NOT open a second insurance-fund path for it); the residue
    // that reaches the wallet is the case with no silo to carry it at all — chiefly a PURE CLOSE
    // (`opening_qty == 0` ⇒ `opening_margin == 0`) whose own proceeds were eaten by an insolvent
    // close. (Unchanged by v45: a maker's split is v44's.)
    //
    // CROSSED (cross margin P2): anything the position realizes. There is no silo, so the realized
    // PnL (`apply_position_fill` under `Cross`) and the whole fee land on this wallet, and a loss
    // larger than it leaves it negative — a normal cross state, backed by the account's other
    // cross positions and judged at the account level (`E < Σ_C MM`). No account-level check runs
    // here (owner decision Q9) — only the cash-at-hand floor below: no OPENING on a wallet with
    // no cash.
    //
    // That is why `perp_wallet_balance` is SIGNED, and why the negative-wallet machinery — the
    // money-out gates on `X` (`margin::view::derived_withdrawable_balance`), the order gates on
    // `A`, a deposit netting against the deficit — is a load-bearing part of the model, not a
    // belt-and-braces guard (`types::UserAccount::perp_wallet_balance`).
    trial_wallet -= i128::from(fill_outcome.opening_margin);

    // The market's position-size bound (Q7) — the maker-side twin of the taker's in
    // `finalize_core`. Refused like a K9 or tier refusal, not an `Err`: an `Err` here would fail the
    // whole match, and inside a liquidation's book leg it would skip and quarantine the candidate
    // (T4). Ahead of K9 and
    // the tier guard, which value the trial position at the mark (they are `trial!`-wrapped too,
    // but a position past the bound is refused here for what it is).
    if fill.opening_qty > 0
        && !crate::math::position_fits_market(market, mark_price, trial_pos.amount)
    {
        return Ok(MakerFillCore::RejectedInsolvent);
    }

    // Open-into-insolvency guard (K9): a fill may not open/increase the maker's position below
    // maintenance margin at the current mark. Skipped when mark == 0. Closing/reducing is never
    // gated — its realized loss beyond margin is legitimate bad debt (absorbed on accept).
    //
    // ISOLATED only — see the taker's K9 in `finalize_core` for why the per-position predicate
    // cannot judge a CROSSED position. And unlike the taker, a cross MAKER gets no account-level
    // replacement: Binance does not refuse an already-resting order at match time, so neither do
    // we (owner decision Q9 / deviation D13). The liquidation sweep is the backstop (cross P3).
    if fill.opening_qty > 0
        && mark_price > 0
        && funding != OpeningMarginFunding::Cross
        && !trial!(is_above_maintenance_margin(
            &market.tiers,
            mark_price,
            trial_pos.amount,
            trial_pos.v_quote_balance,
            trial_pos.margin,
            market.base_decimals,
            market.price_decimals,
        ))
    {
        return Ok(MakerFillCore::RejectedInsolvent);
    }

    // ── The cross maker's one O(1) floor: no opening on a wallet with no cash (P3 review) ──
    //
    // Q9 runs no ACCOUNT-level check on a cross maker fill, and that is right for an account the
    // cross sweep watches. It was not right for a wallet at or below zero, the one state no gate
    // re-examines a resting order against: a RECEIVABLE (`W < 0` while an isolated silo is open,
    // J3) or an account the insurance fund just CLEARED (`W = 0`, Q8). Every taker open, every
    // new rest and every outflow is shut there (`A < 0`, `X = 0`), but an order resting from
    // before still filled, opening a cross position at `E ≤ 0` on an account in no cross registry
    // — its next tick then priced the receivable into that market's ADL price for a bystander to
    // pay (the silo going home to the user in full), or, cleared, it held a free option: an
    // adverse move the ADL winners' or the fund's, a favourable one its own. An ISOLATED maker in
    // the same state is already refused (M1 funds its silo with nothing, and K9 above fails), so
    // the cross one is refused the same way, on the same cash basis: `MakerInsolvent`. For an
    // account with no other cross leg this IS the account check (`E = W`); for one with cross
    // gains elsewhere it is conservative — an account that has realized more than it holds may
    // not grow its exposure on its unrealized profit alone through a resting order. Closing is
    // never refused.
    if fill.opening_qty > 0 && funding == OpeningMarginFunding::Cross && cash_at_hand <= 0 {
        return Ok(MakerFillCore::RejectedInsolvent);
    }

    // Per-open margin-tier guard — the maker-side twin of the taker guard in
    // `finalize_core`. Not redundant with K9 (which only checks solvency at mark);
    // a no-op under the single-tier default, so enabling multi-tier is a config change.
    // Evaluated on the TRIAL copy, before anything is adopted → pre-write.
    if fill.opening_qty > 0 {
        let abs_notional = trial!(calc_value_i64(
            mark_price,
            trial_pos.amount,
            market.base_decimals,
            market.price_decimals,
        )
        .and_then(|n| {
            n.checked_abs()
                .ok_or_else(|| perp_overflow("settlement: tier notional abs"))
        }));
        // `tier_cap == 0` (past the terminal `notionalCap`) refuses through the same comparison.
        let tier_cap = max_leverage_for_notional(&market.tiers, abs_notional);
        if trial_pos.leverage.max(1) > tier_cap as u64 {
            return Ok(MakerFillCore::RejectedInsolvent);
        }
    }

    // The wallet the fill leaves — with this fill's REBATE, credited only on accept (below). Exact
    // in `i128`. The account header the walk publishes for this fill
    // (`MatchRegistry::push_maker_snapshot`: `cw + Σ pos.margin`,
    // `margin::view::wallet_balances_from_parts`) is TOTAL as well, so there is nothing left to
    // trial for it: a maker whose balance a close's profit or a rebate takes past `i64` FILLS (it
    // used to be refused `MakerInsolvent` because the `i64` header could not hold it).
    let final_wallet = trial_wallet + i128::from(maker_fee.rebate());

    // ── Every remaining fallible step, BEFORE the adoption (T2, decision 3) ──────────────────
    //
    // The entry reduce planned above shrinks `Bid`/`Ask` by exactly the term it removes. Two
    // points:
    //   * at the entry's FROZEN `assuming_price`, not its limit price — the order's margin basis
    //     does not change because it partially filled, only its `amount` does. This is the site that
    //     makes "freeze the PRICE, not the contribution" work;
    //   * as the DIFFERENCE of the two per-order-floored `calc_value`s (not one call on `fill_qty`),
    //     which is what keeps the aggregate byte-identical to a fresh fold over the reduced list —
    //     the equality the registry flush asserts.
    // Both terms are `[INVARIANT]`s (S3): the entry's `margin_notional` is one summand of the `u64`
    // side aggregate, and the new term values fewer units at the same price. They are computed
    // HERE, above the adoption, and so is the signed fee `Trade.makerFee` reports (S2, total by the
    // fee bound: a fee is at most a tenth of a `u64` notional). This used to run after
    // `*pos = trial_pos` (and the signed fee after the whole core, in
    // `settle_maker_fill_registry`), where any refusal would have left a half-adopted fill behind.
    let (bd, pd) = (market.base_decimals, market.price_decimals);
    let e = match maker_side {
        Side::Buy => buy_entries[entry_idx],
        Side::Sell => sell_entries[entry_idx],
    };
    let old_term = entry_value(e.assuming_price, e.amount, bd, pd)?;
    let new_term = entry_value(e.assuming_price, entry_new_amount, bd, pd)?;
    let notional_delta = old_term
        .checked_sub(new_term)
        .ok_or_else(|| perp_invariant_err("settlement: maker entry notional delta underflow"))?;
    let maker_fee_signed = trial!(maker_fee.signed());

    // ── ADOPT ── only `[INVARIANT]`s below.
    //
    // Accept: adopt the trial result verbatim — plus this fill's maker REBATE, if any.
    //
    // ── Where the rebate lands, and when ─────────────────────────────────────────────────────
    //
    // The maker's PERP WALLET, not `pos.margin`. A margin credit on a pure full close would leave
    // margin on a flat position — the state `storage::save_position` asserts can never exist (and
    // `trading::liquidation_close`'s close path asserts the same), and money a flat position could
    // never release.
    //
    // HERE, after `apply_position_fill` and after both opening guards passed on the trial copy, so
    // the rebate is neither cash at hand for this fill's M1 cap (`CappedAtCashAtHand` read
    // `trial_wallet` above, before it) nor an input to the K9 / tier verdict. It is paid out of this
    // match's taker fee (`MatchRegistry::rebate_total` → `finalize_compute`), which every accepted
    // match collects in full.
    *pos = trial_pos;
    account.perp_wallet_balance = final_wallet;

    // Apply the entry reduce planned above (the lists were untouched in between, so `entry_idx`
    // is still valid).
    {
        let entries = match maker_side {
            Side::Buy => &mut *buy_entries,
            Side::Sell => &mut *sell_entries,
        };
        if entry_new_amount == 0 {
            entries.remove(entry_idx);
        } else {
            entries[entry_idx].amount = entry_new_amount;
        }
        super::remove_entry_from_side_aggregates(pos, maker_side, fill_qty, notional_delta)?;
    }
    // No reservation recompute and no `net_release`: the escrow those maintained is gone, and the
    // fill's effect on the maker's remaining open-order requirement is picked up on the next
    // `ooIM` evaluation from the `Bid`/`Ask` just updated and the new `pos.amount`.

    Ok(MakerFillCore::Filled {
        maker_fee,
        maker_fee_signed,
        bad_debt: fill_outcome.bad_debt,
        realized_pnl: fill_outcome.realized_pnl,
        closed_quantity: fill.closing_qty,
    })
}

/// Deducts a trading fee from the wallet.
///

/// **Test-only post-barrier failpoint** of the taker apply ([`finalize_apply`]): while a
/// [`post_flush_fault::Armed`] guard for `taker` lives on THIS thread, that taker's apply fails
/// with [`post_flush_fault::REASON`] right after the registry flush and the margin + fee debit — a
/// real write-then-fail.
///
/// It replaces the vehicle the post-write tests used to share (the undo backstop, a batch's
/// abort-forward, T4's faulted trigger fire): a taker fee owed with the fee recipient UNSET, which
/// `credit_fee_recipient` refused AFTER the flush. The freeze round resolves the recipient in
/// `finalize_compute`, pre-write (spec Q35), so that refusal is now a clean reject of the match
/// and the match path has no genuine post-barrier failure left to point those tests at. Compiled
/// only under `cfg(test)`: a node build carries none of it.
#[cfg(test)]
pub(crate) mod post_flush_fault {
    use core::cell::Cell;
    use primitives::Address;

    use crate::{errors::perp_err, PerpError};

    /// The revert reason the failpoint injects.
    pub(crate) const REASON: &str = "placeOrder: injected post-flush failure (test)";

    std::thread_local! {
        /// The taker whose apply fails while armed, and how many of its applies still pass first.
        static ARMED: Cell<Option<(Address, u32)>> = const { Cell::new(None) };
    }

    /// RAII guard of [`arm`] / [`arm_after`]; dropping it (unwinding included) restores the
    /// previous arming.
    #[must_use = "the failpoint is armed only while the guard lives"]
    pub(crate) struct Armed(Option<(Address, u32)>);

    impl Drop for Armed {
        fn drop(&mut self) {
            ARMED.with(|a| a.set(self.0));
        }
    }

    /// Arms the failpoint for `taker` on this thread: its every apply fails.
    pub(crate) fn arm(taker: Address) -> Armed {
        arm_after(taker, 0)
    }

    /// [`arm`], but the first `passes` applies of `taker` go through and the failure lands on a
    /// LATER match — a batch item's, after earlier items of the same call filled and flushed.
    pub(crate) fn arm_after(taker: Address, passes: u32) -> Armed {
        Armed(ARMED.with(|a| a.replace(Some((taker, passes)))))
    }

    /// `Err(REASON)` when armed for `taker` with no pass left; otherwise uses up one pass.
    pub(super) fn check(taker: Address) -> Result<(), PerpError> {
        ARMED.with(|a| match a.get() {
            Some((t, 0)) if t == taker => Err(perp_err(REASON)),
            Some((t, n)) if t == taker => {
                a.set(Some((t, n - 1)));
                Ok(())
            }
            _ => Ok(()),
        })
    }
}

/// Credits the taker's net trading fee to the protocol fee pool and the fee recipient's account.
///
/// `recipient` is the one `finalize_compute` resolved for this match (freeze-round spec Q35) —
/// never zero when `amount` is not, so this reads nothing and refuses nothing: the zero-recipient
/// reject it used to raise here, AFTER the flush, is now a pre-write reject of the whole match.
fn credit_fee_recipient<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    recipient: Address,
    amount: u64,
) -> Result<(), PerpError> {
    if amount == 0 {
        return Ok(());
    }
    if recipient == Address::ZERO {
        return Err(perp_invariant_err("a taker fee credit without a resolved fee recipient"));
    }
    // ── APPLY ── (fee-total then account, same order as before). The wallet credit is the fee
    // sink's — uncapped and total (`credit_perp_total`, `i128`), so it needs no pre-check and the
    // fee recipient's balance can never make another user's trade fail. (It used to be checked
    // against the `i64` wallet, which made the fee recipient a chain-wide choke point.)
    storage::add_market_fee_total(context, market_id, amount)?;
    // `Order` — see `MatchRegistry::flush`'s pending-credit branch.
    storage::mutate_account_balance(context, recipient, AccountUpdateReason::Order, |a| {
        a.credit_perp_total(amount)
    })
}

/// Output of [`split_position_fill`]: the closing and opening legs of a maker
/// fill already converted to notional values.
struct PositionFill {
    is_buy: bool,
    closing_qty: u64,
    closing_value: u64,
    opening_qty: u64,
    opening_value: u64,
}

/// Splits a maker fill into closing and opening legs given the maker's current
/// position.
///
/// This is the one-shot equivalent of [`TakerSettlement::record_fill`]: makers
/// are settled per fill so there is no running counter — the current
/// `position_amount` is used directly.
fn split_position_fill(
    position_amount: i64,
    side: Side,
    fill_price: u64,
    fill_qty: u64,
    market: &crate::types::Market,
) -> Result<PositionFill, PerpError> {
    let is_buy = side == Side::Buy;
    // `unsigned_abs`, the taker's own form (`record_fill`): a short of exactly `i64::MIN` is a
    // reachable maker state (the position bound limits the VALUE, not `|amount|`), and `-amount`
    // panics on it under overflow-checks — a panic no `trial!` can turn into a refusal (T2, S4).
    let closing_qty = if (is_buy && position_amount < 0) || (!is_buy && position_amount > 0) {
        fill_qty.min(position_amount.unsigned_abs())
    } else {
        0
    };
    let opening_qty = fill_qty - closing_qty;
    // Conservation: single floor of the whole fill, opening derived by subtraction (see the
    // taker path in `finalize`). Both sides MUST attribute the same total quote to the fill
    // (closing + opening == calc_value(price, fill_qty)) or asymmetric fills leak ±1.
    let fill_value = calc_value(
        fill_price,
        fill_qty,
        market.base_decimals,
        market.price_decimals,
    )?;
    let closing_value = calc_value(
        fill_price,
        closing_qty,
        market.base_decimals,
        market.price_decimals,
    )?;
    let opening_value = fill_value
        .checked_sub(closing_value)
        .ok_or_else(|| perp_overflow("split_position_fill: opening value"))?;

    Ok(PositionFill {
        is_buy,
        closing_qty,
        closing_value,
        opening_qty,
        opening_value,
    })
}

/// Verifies the taker's AVAILABLE balance can cover this fill's cash requirement (opening margin
/// plus the part of the fee the opening margin does not pay), auto-cancelling same-side open
/// orders (LIFO) to free it if not.
///
/// Runs POST-FLUSH, so storage is authoritative: the registry has already written the fills'
/// positions/accounts and the consumed order entries, hence `Σ ooIM` here is already the POST-fill
/// value.
///
/// # Why the final reject is UNREACHABLE (and therefore raises `perp_invariant_err`)
///
/// Re-verified 2026-08-31 while fixing the val0 leak, because this is the other post-flush reject on
/// the place path and "it is unreachable" was asserted rather than argued. Two legs, matching
/// `finalize_compute`'s two branches:
///
/// 1. **Fast path** (`available >= total_required`, so the cover simulation is skipped): that is
///    literally the predicate the FIRST `taker_margin_is_covered` below re-asks, on the same state
///    and at the same wallet, so it returns early. (It used to be `available >= total_required +
///    rest_delta`, which needed an extra `rest_delta >= 0` step; the rest is no longer gated here at
///    all — `rest_in_book` decides it once, pre-flush.)
/// 2. **Cover path**: `finalize_compute` already ran this LIFO loop, on the same state, with the
///    same predicate ([`fills_are_covered`]) and the same per-cancel
///    arithmetic — its `sim` calls `release_open_order_margin_core`, and the real cancel below routes
///    through `release_open_order_margin`, which ends in the same
///    `remove_entry_from_side_aggregates(pos, side, entry.amount, entry.margin_notional(..))`. It
///    raises pre-flush if the loop runs out of orders, so a survivor is covered by construction.
///
/// ⚠️ The two legs above are load-bearing for the validate-then-apply discipline, not commentary:
/// if either ever stops holding, this becomes a genuine second leak of the same shape as the val0
/// one (the fills are already flushed by the time it raises). Keep them true — or move the cover
/// loop itself in front of the write barrier, which is the resolution `rest_in_book` now uses.
///
/// # What a cancel frees, now that nothing is escrowed
///
/// Under the escrow a cancel credited cash back to the wallet, which is how this loop used to
/// work. It does not any more — a cancel moves no money. It removes the order from `Bid`/`Ask`,
/// which lowers `Σ ooIM`, which RAISES `available = wallet − Σ ooIM`. Same loop, same termination,
/// different mechanism; and it is why the check has to be on the derived available rather than on
/// `perp_wallet_balance` (against which cancelling would achieve nothing, making the loop a
/// pointless order-shredder that then rejected anyway).
///
/// Only same-side orders are cancelled: the opposite side is what NETS against the position the
/// fill just built, so tearing it down could raise the requirement rather than lower it.
#[allow(clippy::too_many_arguments)]
fn ensure_taker_wallet_can_cover_margin<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    side: Side,
    required_margin: u64,
    gate: FillsGate,
    market: &crate::types::Market,
    // `TakerPlan::a_bound`: the compute phase's `A` when a flip's wallet paid part of its share.
    expected_available: Option<i128>,
) -> Result<(), PerpError> {
    // The shortcuts, both the compute phase's own: a pure reduce on a cross wallet is not gated,
    // and B1's "nothing to cover" — not for a cross open, whose requirement sits inside the
    // available balance rather than in `required_margin` (see `fills_are_covered`).
    if gate == FillsGate::CrossWalletReduce
        || (required_margin == 0 && gate != FillsGate::CrossOpen)
    {
        return Ok(());
    }

    // The first check, with its one read made here so a debug build can hold it to the compute
    // phase's fold when a flip's wallet paid part of its closing share (v45): the split put the
    // debit within that fold's `A` (`W − R ≤ A`, up to exactly `A`), so a drift between the two
    // evaluations could refuse — post-flush — a flip the compute phase admitted. Same read, same
    // place in the read sequence as before.
    let available = crate::margin::view::derived_available_balance(context, user)?;
    if let Some(expected) = expected_available {
        debug_assert_eq!(
            available, expected,
            "post-flush A differs from the compute phase's fold A that bound the fee split"
        );
    }
    if fills_are_covered(available, required_margin, gate) {
        return Ok(());
    }

    cancel_same_side_orders_until_wallet_covers(
        context,
        user,
        market_id,
        side,
        required_margin,
        gate,
        market,
    )?;

    if !taker_margin_is_covered(context, user, required_margin, gate)? {
        // INVARIANT, not a user error — and labelled as one now (it used to raise `perp_err`).
        //
        // This sits inside `finalize_apply`, i.e. AFTER `registry.flush`, so it is structurally a
        // write-then-reject site: reaching it leaks the fills exactly the way the val0 leak at block
        // 1,098,719 did. The difference is that this one is provably out of reach (see the two-leg
        // argument on the doc comment above), so the right response to reaching it is "a supposedly
        // exact simulation diverged from the real loop — that is a BUG", not "the user is short of
        // margin". `perp_err` said the latter, which both mislabelled it and hid it from every test
        // that greps for the `[INVARIANT] ` prefix.
        //
        // Genuine insufficiency is refused in the COMPUTE phase, pre-flush and write-clean: the
        // fills gate in `finalize_compute` and its cover-loop `Err` above it. (The REST's own
        // insufficiency is refused by `rest_in_book`, also pre-flush now.)
        return Err(perp_invariant_err(
            "taker margin cover diverged from the compute-phase simulation",
        ));
    }
    Ok(())
}

/// Which question the taker FILLS gate ([`fills_are_covered`]) asks of an order's fills. Decided
/// ONCE, in `finalize_compute`, and carried to the apply phase on the [`TakerPlan`], so the compute
/// phase's decision and the apply phase's cover loop cannot ask different questions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FillsGate {
    /// [`crate::margin::view::derived_can_afford`]`(A_post, total_required)` — B1: a non-positive
    /// requirement is always affordable. Every ISOLATED fill set (an open, a flip, and a reduce of
    /// an account with no cross exposure).
    Available,
    /// A cross OPEN: `A_post ≥ total_required` with no B1 exemption.
    CrossOpen,
    /// A pure reduce on a CROSS WALLET — of a position CROSSED in force, or of an isolated one by
    /// an account that still holds cross exposure after it: not margin-gated at all.
    CrossWalletReduce,
}

impl FillsGate {
    /// The gate for `core`'s fills. `fold` is the post-fill account fold when `finalize_compute`
    /// took one; the only thing read off it is whether the account holds cross exposure, and only
    /// for a pure reduce of an ISOLATED position (for which the fold is always taken when it draws
    /// anything, and is irrelevant when it draws nothing — B1 passes it either way).
    pub(super) fn of(core: &TakerFillCore, fold: Option<&crate::margin::view::CrossFold>) -> Self {
        if core.cross_open {
            Self::CrossOpen
        } else if !core.opens && (core.cross || fold.is_some_and(|f| f.has_cross)) {
            Self::CrossWalletReduce
        } else {
            Self::Available
        }
    }
}

/// The taker FILLS gate: may an order whose fills leave the derived available balance at
/// `available` (post-fill, before the order's wallet draw) draw `total_required` from the wallet?
///
/// # [`FillsGate::Available`] — every isolated fill set
///
/// [`crate::margin::view::derived_can_afford`] — `available ≥ total_required`, with B1's exemption
/// that a non-positive requirement is always affordable. That exemption is right where
/// `total_required` IS the requirement: an ISOLATED open's draw carries its silo, so it is never 0,
/// and a draw of 0 is a pure close (or a dust fill) that costs nothing.
///
/// # [`FillsGate::CrossOpen`]
///
/// A CROSS OPEN is the one fill whose requirement is NOT in `total_required`: it moves no silo
/// cash, so its draw is the fee alone, while what it requires — its `PIM` and `ooIM`, net of its
/// own fill's `uPnL` — is already INSIDE the post-fill `available`. The condition is therefore the
/// post-state one, `available ≥ total_required` with no exemption: at a zero fee (a zero-rate
/// account, or a fee that floors to 0) the exemption would admit an open of any size, with no
/// initial-margin check at all.
///
/// # [`FillsGate::CrossWalletReduce`] — always covered
///
/// A pure reduce's draw is its fee, and B1 cannot exempt a non-zero fee. On an ISOLATED account
/// that almost never binds, because the close hands the silo back to the wallet before `A_post` is
/// taken. On a cross wallet nothing comes back: `A_post = E_post − Σ_C PIM − Σ ooIM` still charges
/// the remaining legs' INITIAL margin, so every account in the common band
/// `Σ_C MM ≤ E < Σ_C PIM + Σ ooIM` — under initial margin, well above maintenance — would be refused
/// any reduce whose fee its `A_post` does not cover. That refuses a risk-reducing action (a reduce
/// RAISES `A` by about `f·PIM − fee`), which is exactly what B1 exists to prevent; it would also
/// spend every fired cross stop-loss as `TriggerRejected`, since a fired conditional is a
/// reduce-only taker. Binance margin-gates no reduce-only or closing order. So the fee is simply
/// taken: the cross wallet may go negative (P2b), and the account is judged on `E`, which the fee
/// lowers by exactly itself. An isolated reduce of an account with cross exposure is the same case
/// by another door — its fee comes out of the same cross wallet, and the silo it hands back only
/// raises `A` — so it is not gated either; an account with NO cross exposure keeps the isolated
/// rule, byte for byte.
///
/// A reduce priced through the account's bankruptcy books the overshoot into `W` (no per-fill bad
/// debt on a cross wallet) — the "active close through bankruptcy" risk of cross report §5.1,
/// which isolated closes already carry as bad debt. Cross P3 does not bound the price: the
/// overshoot is a receivable on the wallet while the account holds any position (`A < 0` and
/// `X = 0` shut every taker open, every new rest and every outflow; an order resting from before
/// cannot open on it either — a maker fill needs cash at hand, `settle_maker_fill_core`, as an
/// isolated one always did), and once the LAST position is closed the insurance fund clears what
/// is left (`risk::negative_balance`, owner decision Q8) — the same fund that takes an isolated
/// close's bad debt.
fn fills_are_covered(available: i128, total_required: u64, gate: FillsGate) -> bool {
    match gate {
        FillsGate::Available => {
            crate::margin::view::derived_can_afford(available, total_required as i128)
        }
        FillsGate::CrossOpen => available >= total_required as i128,
        FillsGate::CrossWalletReduce => true,
    }
}

/// [`fills_are_covered`] on the derived available balance read from storage. The single predicate
/// both the cover loop and its bracketing checks use, so they cannot drift apart — and the one the
/// compute phase decided on.
fn taker_margin_is_covered<H: PerpHost>(
    context: &mut H,
    user: Address,
    required_margin: u64,
    gate: FillsGate,
) -> Result<bool, PerpError> {
    if gate == FillsGate::CrossWalletReduce {
        return Ok(true);
    }
    let available = crate::margin::view::derived_available_balance(context, user)?;
    Ok(fills_are_covered(available, required_margin, gate))
}

/// Cancels same-side open orders one at a time from the BACK of the owner's price-sorted list —
/// the farthest from the touch first and, at one price, the last to arrive there first — until the
/// AVAILABLE balance covers `required_margin`, or no orders remain.
///
/// So the orders with the best queue priority (nearest the touch, then earliest) survive longest.
/// If the account is still short after all orders are exhausted the loop exits
/// silently; the caller is responsible for the final sufficiency check.
///
/// They leave the book after the loop, all of one price in one step, because a step costs a pass
/// over its level and one price can hold all 200. Nothing in the loop reads the book.
fn cancel_same_side_orders_until_wallet_covers<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    side: Side,
    required_margin: u64,
    gate: FillsGate,
    market: &crate::types::Market,
) -> Result<(), PerpError> {
    let mut cancelled: Vec<(u64, [u8; 32])> = Vec::new();
    while !taker_margin_is_covered(context, user, required_margin, gate)? {
        let order_id = match side {
            Side::Buy => storage::load_buy_orders_ref(context, user, market_id)?
                .back()
                .map(|e| e.order_id),
            Side::Sell => storage::load_sell_orders_ref(context, user, market_id)?
                .back()
                .map(|e| e.order_id),
        };
        let Some(order_id) = order_id else {
            break;
        };

        let order = storage::load_order(context, &order_id)?.ok_or_else(|| {
            perp_invariant_err(format!(
                "open order entry {:?} missing during margin release",
                order_id
            ))
        })?;
        if !matches!(
            order.status,
            OrderStatus::Open | OrderStatus::PartiallyFilled
        ) {
            return Err(perp_invariant_err(format!(
                "open order entry {:?} has terminal status {:?}",
                order_id, order.status
            )));
        }

        finish_order_cancellation(
            context,
            user,
            market_id,
            order_id,
            &order,
            market,
            crate::types::CancelReason::TakerMarginCover,
        )?;
        cancelled.push((order.price, order_id));
    }

    for level in cancelled.chunk_by(|a, b| a.0 == b.0) {
        // The loop took the last to arrive first; the level lists them the other way round.
        let ids: Vec<[u8; 32]> = level.iter().rev().map(|(_, id)| *id).collect();
        remove_from_book_during_match(context, market_id, side, level[0].0, &ids)?;
    }
    Ok(())
}

/// Applies the net closing and opening legs of a fill to a position in place.
///
/// # VQuote model
///
/// `v_quote_balance` tracks the signed entry notional of the position:
/// - Long: negative (the position "owes" the notional it was entered at)
/// - Short: positive
///
/// On close, `vq_fraction` (the proportional share being closed) is released.
/// Combined with `close_quote_delta` (the fill-price value of the closed quantity) it is the
/// realised PnL, and the released margin is added to get what the close settles:
///
/// ```text
/// realized_pnl      = vq_fraction + close_quote_delta
/// settlement_credit = margin_release + realized_pnl
/// ```
///
/// For an ISOLATED position a positive `settlement_credit` is credited to the wallet, and a
/// negative one never touches the wallet: it is drawn from the position's remaining margin (if
/// positive), and whatever that cannot cover is bad debt for the insurance fund (see `bad_debt`
/// below).
///
/// # A CROSSED position ([`OpeningMarginFunding::Cross`], cross margin P2)
///
/// It has no silo (`pos.margin == 0`, asserted at `storage::save_position`), so `margin_release`
/// is 0 and the whole `settlement_credit` is the realized PnL — and it goes to the CROSS WALLET,
/// **either sign**. A loss larger than the wallet takes `W` below zero; there is no per-fill bad
/// debt (cross report G2). That is Binance's cross model: realized PnL, fees and funding all land in
/// `crossWalletBalance`, the account's other cross positions' unrealized profit is what backs a
/// negative balance, and a deficit becomes an insurance-fund matter only at the ACCOUNT level —
/// when the account holds no position at all (owner decision Q8, cross P3). The opening leg moves
/// no cash either: its initial margin is DERIVED into the account's available balance
/// (`margin::view::cross_fold`'s `A`), never physically moved out of the wallet.
///
/// # Margin and vq fractions
///
/// Both `margin_release` and `vq_fraction` are computed from the **remaining**
/// quantity rather than the closing ratio to avoid rounding drift across
/// partial fills:
///
/// ```text
/// remaining_margin = trunc0(pos.margin * remaining_qty / pos_abs)      (SIGNED)
/// margin_release   = pos.margin - remaining_margin
/// ```
///
/// This ensures `pos.margin` is always exactly proportional to the remaining
/// position size after each fill.
///
/// **`pos.margin` is released SIGNED.** Funding can drive it negative (a debt the position owes —
/// see `crate::risk::funding`), and the closed slice carries its share of that debt into
/// `margin_release`, so the close nets it against the realized PnL; a full close releases all of
/// it. Truncation toward zero is a floor for a positive margin (unchanged) and, for a debt, puts up
/// to one unit MORE of it on the closing slice: the remainder is never more indebted than its
/// proportional share, and the debt is collected at the first close that can pay it.
///
/// # Return value
///
/// Returns the opening margin, bad debt, and gross realized PnL:
/// - `opening_margin` — margin the new position leg was ACTUALLY funded with; the caller
///   deducts exactly this from the wallet. Equal to the requirement `opening_value / L` under
///   [`OpeningMarginFunding::Requirement`], to `min(requirement, cash at hand)` under
///   [`OpeningMarginFunding::CappedAtCashAtHand`], and to `0` under
///   [`OpeningMarginFunding::Cross`].
/// - `bad_debt` — isolated-margin shortfall: when a close realizes a loss that
///   exceeds the closed slice's collateral, the deficit is drawn from the
///   position's REMAINING margin first; anything still uncovered is `bad_debt`,
///   which the caller routes DIRECTLY to the Insurance Fund. An ISOLATED realized loss is
///   never debited from the wallet or another position's margin. Always `0` for a CROSSED
///   position, whose loss is debited from the wallet instead.
/// - `realized_pnl` — gross close PnL, excluding released margin, fees, and funding.
pub(crate) struct PositionFillOutcome {
    pub(super) opening_margin: u64,
    pub(crate) bad_debt: u64,
    pub(crate) realized_pnl: i64,
}

/// How a fill funds the opening leg's initial-margin REQUIREMENT — the M1/M1′ decision of
/// `derived-ooim-plan.md` §3a for an ISOLATED position — and, through [`Self::Cross`], whether the
/// position has a silo at all.
///
/// Callers do not pick [`Self::Cross`] themselves: they name their ISOLATED rule and pass it
/// through [`Self::for_position`], which substitutes `Cross` for a position CROSSED in force. So
/// every fill path — taker, maker, the liquidation close (a taker), both ADL legs, closePosition and
/// fired conditionals (takers) — settles a cross position by the cross rule without having to
/// remember to, and `apply_position_fill` asserts the two agree.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum OpeningMarginFunding {
    /// Fund the requirement IN FULL. For callers that have already gated the draw against
    /// `available` and therefore KNOW the cash is there — the taker path, whose
    /// `finalize_compute` refuses (or covers, then refuses) unless
    /// `derived_can_afford(available, total_required)`. Inert for a pure close
    /// (`opening_qty == 0`), so the ADL legs pass it too.
    Requirement,
    /// Fund `min(requirement, cash at hand)` and let `pos.margin` be SHORT by the remainder —
    /// model **M1**, MEASURED on Binance by R11 (`derived-ooim-plan.md` §3a: silo
    /// `63.10632800 == W0 + realized`, digit-for-digit, against an IM-implied `64.16451380`, i.e.
    /// deliberately `1.05818580` short). Used by the maker fill, which is NOT gated at fill time:
    /// nothing is escrowed at placement and admission was checked once, when the order rested.
    CappedAtCashAtHand,
    /// The position is CROSSED in force (cross margin P2): NO silo. The opening leg moves no cash
    /// (`opening_margin == 0`, so `pos.margin` stays 0 and the fee falls wholly on the wallet: a
    /// maker's `min(fee, 0) = 0`, and [`split_fee`] caps a taker's margin part at the same 0), and
    /// a closing leg credits its realized PnL to the wallet, POSITIVE OR NEGATIVE, with no
    /// per-fill bad debt. See [`apply_position_fill`].
    Cross,
}

impl OpeningMarginFunding {
    /// The mode a fill on `pos` settles under: [`Self::Cross`] for a position CROSSED in force
    /// ([`crate::margin::margin_type::effective_margin_type`]), else `isolated` — the caller's
    /// ISOLATED
    /// rule. Total (the type gate has no error path), so it is safe on the liquidation and ADL
    /// paths. With cross margin gated off (a test's override) this is always `isolated`.
    #[inline]
    pub(crate) fn for_position(pos: &crate::types::PerpPosition, isolated: Self) -> Self {
        debug_assert!(isolated != Self::Cross, "for_position takes the caller's ISOLATED rule");
        if crate::margin::margin_type::effective_margin_type(pos)
            == crate::types::MarginType::Crossed
        {
            Self::Cross
        } else {
            isolated
        }
    }
}

// 8 args: the fill's two legs are four of them, and `funding` (the M1 cap) has to be a parameter
// because the requirement is computed and applied to `pos.margin` in here — a caller cannot cap it
// after the fact without re-deriving it. Same allow as `settle_maker_fill_core` / `adl_fill`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_position_fill(
    pos: &mut crate::types::PerpPosition,
    wallet: &mut i128,
    closing_qty: u64,
    closing_value: u64,
    opening_qty: u64,
    opening_value: u64,
    is_buy: bool,
    funding: OpeningMarginFunding,
) -> Result<PositionFillOutcome, PerpError> {
    // The caller's mode and the position's type in force must agree — `for_position` is the one
    // place the choice is made, and a cross position settled by an isolated rule (or the reverse)
    // would move cash into, or out of, a silo the position does not have.
    let cross = funding == OpeningMarginFunding::Cross;
    debug_assert_eq!(
        cross,
        crate::margin::margin_type::effective_margin_type(pos) == crate::types::MarginType::Crossed,
        "apply_position_fill: funding mode {funding:?} disagrees with the position's margin type \
         in force — route it through OpeningMarginFunding::for_position"
    );
    let mut bad_debt = 0u64;
    let mut realized_pnl = 0i64;
    if closing_qty > 0 {
        let pos_abs = pos.amount.unsigned_abs() as u128;
        let remaining_qty = pos_abs - closing_qty as u128;
        // SIGNED: a funding debt (negative margin) is released with the slice like any margin —
        // see the doc above. Clamping it at 0 here would pay the close its whole profit and leave
        // the debt on a smaller (or, on a full close, FLAT) position.
        let remaining_margin =
            i64::try_from(pos.margin as i128 * remaining_qty as i128 / pos_abs as i128)
                .map_err(|_| perp_overflow("settlement: remaining margin"))?;
        let margin_release = pos.margin - remaining_margin;
        let remaining_vq = pos.v_quote_balance as i128 * remaining_qty as i128 / pos_abs as i128;
        let remaining_vq = i64::try_from(remaining_vq)
            .map_err(|_| perp_overflow("settlement: remaining vQuote"))?;
        let vq_fraction = pos.v_quote_balance - remaining_vq;
        let closing_value = checked_u64_to_i64(closing_value, "settlement: closing value")?;
        let close_quote_delta: i64 = if is_buy {
            -closing_value
        } else {
            closing_value
        };
        realized_pnl = vq_fraction
            .checked_add(close_quote_delta)
            .ok_or_else(|| perp_overflow("settlement: realized PnL"))?;
        // ── `cr`: the LIFETIME accumulator, incremented HERE and nowhere else ────────────────────
        //
        // This is the choke point for close PnL on every ordinary path — the taker settlement
        // (`finalize_core`, on the summed legs), the deferred maker settlement
        // (`settle_maker_fill_core`) and BOTH ADL legs (`risk::adl::adl_fill`) all reach a
        // closing leg only through here — so accumulating at this line covers them at once
        // instead of asking four call sites to remember. EVERY close comes through here now,
        // including a liquidation's book-unfillable residual: that used to be settled at mark with
        // no counterparty and accumulate its own, and is an ADL fill today.
        //
        // A purely OPENING leg (`closing_qty == 0`) never enters this block, so a flip accrues
        // only its closing half — exactly the apportionment R15 measured (`rp` covers the close).
        //
        // EXACT, in `i128`: never saturated, never refused. Saturating would publish a number
        // that still reads as a lifetime total and silently is not. Refusing is what this used to
        // do (an `i64` `checked_add`), but this line runs AFTER the close's other writes, on the
        // liquidation sweep among other paths, so the refusal was an `Err` after writes and, in
        // the sweep, a node halt (overflow rule 2026-11-24: an overflow may only fail its own tx;
        // under T4 it would be the candidate's skip and quarantine).
        // It needed `±9.2e18` quote micro-units (≈ ±9.2e12 USDC of NET realised PnL on ONE market
        // for ONE user) to trip. In `i128` it cannot overflow: each term is one closing leg's
        // `i64` `realized_pnl`, so `2^127` needs about `2^63` closes.
        //
        // ⚠️ Accumulating on the WORKING `pos` is what makes the ADL trial/commit dance correct:
        // `adl_fill` runs this on CLONES and keeps them only if both sides come out bad-debt
        // free, so a rejected trial's increment is discarded with the clone.
        pos.cumulative_realized_pnl += i128::from(realized_pnl);
        // In `i128`: each term is an `i64`, their sum need not be (`|credit| < 2^64`). A credit
        // the WALLET takes — any CROSSED close, a solvent ISOLATED one — lands in the `i128`
        // wallet EXACTLY: no refusal and no clamp. (It used to be refused past `i64` — after the
        // funding settlement and the cancels were written, on a cross liquidation's start market
        // inside the sweep — or, for a solvent isolated close, SATURATED at `i64::MAX`, burning
        // the excess silently.) An ISOLATED insolvent close never touches the wallet: its deficit
        // `−credit` is drawn from the remaining margin, then bad debt — a `u64`, which holds it
        // unless both terms are `i64::MIN` — so it settles past `i64` too. It gets there on an
        // ISOLATED long at the Q7 edge whose funding debt took `|vQuote + margin|` past `i64`,
        // closed through the book at a price worth less than `|credit| − 2^63`: the liquidation's
        // book leg just above the maintenance verdict's own `i64` gate. Refusing it there, after
        // the funding settlement and the cancels were written, was the oracle sweep's `panic!`
        // and a `liquidate()` write-then-revert (review 2026-11-21, round 2).
        let settlement_credit = i128::from(margin_release) + i128::from(realized_pnl);
        // Release the closed slice's margin out of the position regardless of PnL;
        // `pos.margin` now holds only the remaining (un-closed) margin.
        pos.margin = pos
            .margin
            .checked_sub(margin_release)
            .ok_or_else(|| perp_overflow("settlement: margin"))?;
        if cross {
            // CROSSED (cross report G2): no silo to draw from and no per-fill bad debt. The close
            // settles against the CROSS WALLET whatever its sign — a profit raises `W`, a loss
            // lowers it, through zero if it must. `margin_release` is 0 (a cross position holds no
            // margin), so this is exactly `W += realized`.
            //
            // A negative `W` is a normal cross state, not a fault: it is backed by the account's
            // other cross positions' unrealized profit (`E = cWB + Σ_C uPnL` is what liquidation
            // reads), it refuses every opening and every money-out gate through `A` / `X`
            // (`margin::view::cross_fold`), and it nets against the next deposit or profit. Only an
            // account with NO position left has its negative balance cleared by the insurance fund
            // (owner decision Q8, cross P3).
            //
            // Exact in `i128`, never saturating: a saturated wallet would mint or burn silently.
            *wallet += settlement_credit;
        } else if settlement_credit >= 0 {
            // Solvent close: the closed slice's leftover collateral + profit
            // returns to the wallet — exactly, in `i128`.
            *wallet += settlement_credit;
        } else {
            // Insolvent close: the loss exceeds the closed slice's collateral.
            // ISOLATED MARGIN — do NOT touch the wallet. Draw the deficit from the
            // position's REMAINING margin first; any shortfall beyond the whole
            // position's margin is bad debt, routed to the Insurance Fund by the
            // caller. A realized loss never reaches the wallet or another position.
            //
            // `.max(0)` is deliberate. A slice deficit means the WHOLE position is insolvent at
            // this fill price (margin and vQuote are prorated linearly), so a remainder already in
            // debt has no collateral to draw, and the deficit is bad debt now — exactly what a full
            // close at this price would make it. Deepening the remainder's debt instead would hide
            // the shortfall from `adl_fill`'s bad-debt-free trial.
            let deficit = u64::try_from(-settlement_credit)
                .map_err(|_| perp_overflow("settlement: close credit"))?;
            let remaining_margin = pos.margin.max(0) as u64;
            let from_margin = deficit.min(remaining_margin);
            pos.margin = pos
                .margin
                .checked_sub(checked_u64_to_i64(
                    from_margin,
                    "settlement: margin drawdown",
                )?)
                .ok_or_else(|| perp_overflow("settlement: margin"))?;
            bad_debt = deficit - from_margin;
        }

        if is_buy {
            let closing_qty = checked_u64_to_i64(closing_qty, "settlement: closing quantity")?;
            pos.amount = pos
                .amount
                .checked_add(closing_qty)
                .ok_or_else(|| perp_overflow("settlement: position amount"))?;
        } else {
            let closing_qty = checked_u64_to_i64(closing_qty, "settlement: closing quantity")?;
            pos.amount = pos
                .amount
                .checked_sub(closing_qty)
                .ok_or_else(|| perp_overflow("settlement: position amount"))?;
        }
        pos.v_quote_balance = pos
            .v_quote_balance
            .checked_sub(vq_fraction)
            .ok_or_else(|| perp_overflow("settlement: vQuote"))?;
    }

    let opening_margin = if opening_qty > 0 {
        let requirement = opening_value / pos.leverage.max(1);
        // ── M1: the silo gets all the cash there is, and not a satoshi more ──
        //
        // "Cash at hand" is `*wallet` READ HERE, i.e. after the closing leg above has already
        // credited `margin_release + realized_pnl` into it and before any caller-side debit. That
        // is the right cap and not merely the convenient one:
        //
        // * the close's released margin and its realized PnL are THIS fill's own proceeds and
        //   legitimately fund its opening leg — a flip is one trade, and R11's measured silo is
        //   literally `W0 + realized` (the old silo, released, plus the loss taken on it);
        // * it is pre-fee, which is what makes the fee land where §3a wants it: with
        //   `fee_from_margin = min(fee, opening_margin)` (the maker's split, v44's and unchanged by
        //   v45) the commission comes out of this capped opening margin, so the silo is short by
        //   the commission too, and NO insurance-fund path is opened for it. (The wallet only pays
        //   a commission the opening margin could not absorb, which is the one narrow way an
        //   ISOLATED fill can still take it negative — bounded by the fee. Binance's wallet does
        //   exactly that, transiently, before `INSURANCE_CLEAR`. A CROSSED fill never reaches this
        //   cap: it funds nothing.)
        // * it is NOT `available = wallet − Σ ooIM`: ooIM is a LIEN, never a debit, and the lien
        //   being consumed here is this very order's. Netting other resting orders' liens out of
        //   the cap would starve the silo of money that has not left.
        //
        // `.max(0)`: an already-negative wallet has no cash to give, so such a fill opens a
        // position with ZERO margin rather than deepening the deficit.
        //
        // CROSSED: nothing moves. The requirement is not funded out of the wallet at all — it is
        // DERIVED into the account's available balance (`PIM_k` in `A`), which is what the taker
        // gate and every later admission read.
        let initial_margin = match funding {
            OpeningMarginFunding::Requirement => requirement,
            // A wallet past `u64::MAX` has more cash than any `u64` requirement: the min is the
            // requirement. Exact either way, no narrowing.
            OpeningMarginFunding::CappedAtCashAtHand => {
                u64::try_from((*wallet).max(0)).map_or(requirement, |w| requirement.min(w))
            }
            OpeningMarginFunding::Cross => 0,
        };
        let initial_margin_i64 = checked_u64_to_i64(initial_margin, "settlement: initial margin")?;
        let opening_qty_i64 = checked_u64_to_i64(opening_qty, "settlement: opening quantity")?;
        let opening_value_i64 = checked_u64_to_i64(opening_value, "settlement: opening value")?;
        pos.margin = pos
            .margin
            .checked_add(initial_margin_i64)
            .ok_or_else(|| perp_overflow("settlement: margin"))?;

        if is_buy {
            pos.amount = pos
                .amount
                .checked_add(opening_qty_i64)
                .ok_or_else(|| perp_overflow("settlement: position amount"))?;
            pos.v_quote_balance = pos
                .v_quote_balance
                .checked_sub(opening_value_i64)
                .ok_or_else(|| perp_overflow("settlement: vQuote"))?;
        } else {
            pos.amount = pos
                .amount
                .checked_sub(opening_qty_i64)
                .ok_or_else(|| perp_overflow("settlement: position amount"))?;
            pos.v_quote_balance = pos
                .v_quote_balance
                .checked_add(opening_value_i64)
                .ok_or_else(|| perp_overflow("settlement: vQuote"))?;
        }
        initial_margin
    } else {
        0
    };

    Ok(PositionFillOutcome {
        opening_margin,
        bad_debt,
        realized_pnl,
    })
}

// ── Order entry updates after fill ───────────────────────────────────────────

/// One maker fill's commission, decided by [`entry_fill_plan`] from the rate the order
/// snapshotted when it started resting (`OrderEntry::maker_fee_ppm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MakerFee {
    /// A non-negative rate: the maker PAYS this much to the fee recipient.
    Charge(u64),
    /// A negative rate: the maker is CREDITED this much, out of this fill's taker-fee share.
    Rebate(u64),
}

impl MakerFee {
    /// What the maker pays (`0` for a rebate).
    fn charge(self) -> u64 {
        match self {
            Self::Charge(fee) => fee,
            Self::Rebate(_) => 0,
        }
    }

    /// What the maker is credited (`0` for a charge).
    fn rebate(self) -> u64 {
        match self {
            Self::Charge(_) => 0,
            Self::Rebate(rebate) => rebate,
        }
    }

    /// Signed, as `Trade.makerFee` reports it: `> 0` paid, `< 0` credited.
    fn signed(self) -> Result<i64, PerpError> {
        match self {
            Self::Charge(fee) => checked_u64_to_i64(fee, "settlement: maker fee"),
            Self::Rebate(rebate) => Ok(-checked_u64_to_i64(rebate, "settlement: maker rebate")?),
        }
    }
}

/// `calc_value(price, qty)` of a RESTING entry, at a price no higher than its `assuming_price` and
/// a quantity no larger than its `amount` — so at most the entry's `margin_notional`, which is one
/// summand of its side's `u64` aggregate (`total_buy/sell_notional`, checked to fit when the order
/// rested). A failure is therefore a corrupt entry, not this maker's state: an `[INVARIANT]` that
/// fails the match (T2, S1/S3 — the in-match cancel of the same entry would raise it anyway,
/// `cancel::release_open_order_margin_core`).
fn entry_value(price: u64, qty: u64, bd: u32, pd: u32) -> Result<u64, PerpError> {
    calc_value(price, qty, bd, pd).map_err(|_| {
        perp_invariant_err(
            "settlement: a resting entry's value does not fit u64 (its side aggregate holds it)",
        )
    })
}

/// READ-ONLY plan for shrinking a maker's book entry by `fill_qty`. Returns
/// `(index, post-fill amount, this fill's maker fee)` and touches nothing, so the caller can price
/// and GATE the fill (K9 runs on a position the fee has already left) before committing to the
/// mutation — and so a K9 reject leaves the entry intact for the cancel path to release.
///
/// # A non-negative rate: a CHARGE, by whole-order difference
///
/// The fee is the DIFFERENCE between the whole order's fee at its pre- and post-fill amounts,
/// never `calc_trading_fee(fill notional)`: differencing two whole-order fees makes the per-fill
/// fees of a partially-filled order sum EXACTLY to the order's total fee, with no floor-composition
/// drift across partial fills. (Under the old escrow this same quantity was the amount RELEASED
/// from `pos.fee_reserved`; it is unchanged — only its funding source moved.)
///
/// # A negative rate: a REBATE, per fill, capped by the fill's taker-fee share
///
/// ```text
/// rebate_i = min( floor(n_i · |m| / 1e6),  share_i )        n_i = calc_value(price, fill_qty)
/// ```
///
/// * **Its own floor, NOT the whole-order difference.** The difference form can hand one fill
///   one unit MORE than `floor(n_i · |m| / 1e6)` (the earlier fills' truncation catches up on a
///   later one), so a maker at `|m| = t` could out-earn the taker fee its own fill paid. The
///   independent floor rounds every fill toward the protocol instead.
/// * **Capped at `share_i`** — this fill's share of the taker's ONE fee
///   (`TakerSettlement::fee_share_of_next_fill`; the shares sum to the fee exactly). This is the
///   code's ONLY solvency guarantee for rebates, and it holds whatever the rates are: no config
///   rule ties a maker rate to any taker rate, so a 0-fee taker, a liquidation close (its taker fee
///   is waived, so every share is 0), a maker whose snapshot predates a lowered `R`, or simply a
///   taker cheaper than the maker's rebate all reach it, and each such fill nets the protocol
///   `share_i − rebate_i ≥ 0`. Where `t ≥ |m|` it never binds:
///   `floor(n_i·|m|/1e6) ≤ floor(n_i·t/1e6) ≤ share_i`.
#[allow(clippy::too_many_arguments)]
fn entry_fill_plan(
    entries: &std::collections::VecDeque<crate::types::OrderEntry>,
    order_id: &[u8; 32],
    price: u64,
    buy_side: bool,
    fill_qty: u64,
    taker_fee_share: u64,
    market: &crate::types::Market,
    side_label: &str,
) -> Result<(usize, u64, MakerFee), PerpError> {
    // #B: binary-search to the maker's price (known = the matched level) then scan the tiny
    // same-price run — O(log n) instead of the O(n) id scan; full-fill removal is O(1)-ish
    // VecDeque::remove instead of the O(n) retain.
    let idx = super::find_entry_by_price_id(entries, order_id, price, buy_side).ok_or_else(|| {
        perp_invariant_err(format!(
            "{side_label} entry for order {order_id:?} not found during fill update"
        ))
    })?;
    let (e_price, e_amount, e_fee_ppm) =
        (entries[idx].price, entries[idx].amount, entries[idx].maker_fee_ppm);
    if e_amount < fill_qty {
        return Err(perp_invariant_err(format!(
            "{side_label} entry for order {order_id:?} has insufficient amount during fill update"
        )));
    }
    let new_amount = e_amount.saturating_sub(fill_qty);
    // Every value below is the entry's LIMIT price times at most its amount: `[INVARIANT]`s
    // (`entry_value`, S1), since the `u64` side aggregate holds the larger `assuming_price` term.
    let (bd, pd) = (market.base_decimals, market.price_decimals);
    let fee = if e_fee_ppm >= 0 {
        let rate = e_fee_ppm as u64;
        let old_order_fee = calc_trading_fee(entry_value(e_price, e_amount, bd, pd)?, rate)?;
        let new_order_fee = calc_trading_fee(entry_value(e_price, new_amount, bd, pd)?, rate)?;
        MakerFee::Charge(old_order_fee.saturating_sub(new_order_fee))
    } else {
        // `e_price` is the fill price (a match executes at the maker's level — the key this
        // entry was just found by), so this is the walk's own `n_i`.
        debug_assert_eq!(e_price, price, "a maker fills at its own limit price");
        let fill_notional = entry_value(e_price, fill_qty, bd, pd)?;
        let uncapped = calc_trading_fee(fill_notional, e_fee_ppm.unsigned_abs())?;
        MakerFee::Rebate(uncapped.min(taker_fee_share))
    };
    Ok((idx, new_amount, fee))
}

#[cfg(test)]
mod isolated_margin_tests {
    use super::{apply_position_fill, OpeningMarginFunding};
    use crate::types::{MarginType, PerpPosition};

    /// Long `amount` units, entry value `-v_quote_balance`, isolated `margin`, leverage 1 —
    /// explicitly ISOLATED (the default margin type is CROSSED).
    fn long(amount: i64, v_quote_balance: i64, margin: i64) -> PerpPosition {
        PerpPosition {
            amount,
            v_quote_balance,
            margin,
            leverage: 1,
            margin_type: MarginType::Isolated.code(),
            ..PerpPosition::default()
        }
    }

    #[test]
    fn solvent_full_close_credits_profit_no_bad_debt() {
        // Long 10 @ entry value 1000, margin 100; close all at exit value 1200 (profit).
        // Gross PnL is -1000 + 1200 = +200; wallet credit also returns margin 100.
        let mut p = long(10, -1000, 100);
        let mut wallet = 0i128;
        let outcome = apply_position_fill(
            &mut p,
            &mut wallet,
            10,
            1200,
            0,
            0,
            false,
            OpeningMarginFunding::Requirement,
        )
        .unwrap();
        assert_eq!(outcome.opening_margin, 0);
        assert_eq!(outcome.bad_debt, 0);
        assert_eq!(outcome.realized_pnl, 200);
        assert_eq!(wallet, 300); // returned margin 100 + realized profit 200
        assert_eq!(p.margin, 0);
        assert_eq!(p.amount, 0);
    }

    #[test]
    fn underwater_full_close_routes_bad_debt_and_leaves_wallet_untouched() {
        // Gross PnL is -1000 + 600 = -400. Margin covers 100; remaining 300 is bad debt.
        let mut p = long(10, -1000, 100);
        let mut wallet = 500i128; // free balance that MUST NOT be touched
        let outcome = apply_position_fill(
            &mut p,
            &mut wallet,
            10,
            600,
            0,
            0,
            false,
            OpeningMarginFunding::Requirement,
        )
        .unwrap();
        assert_eq!(outcome.opening_margin, 0);
        assert_eq!(outcome.bad_debt, 300);
        assert_eq!(outcome.realized_pnl, -400);
        assert_eq!(
            wallet, 500,
            "isolated margin: a position loss never debits the wallet"
        );
        assert_eq!(p.margin, 0);
        assert_eq!(p.amount, 0);
    }

    #[test]
    fn underwater_partial_close_draws_remaining_margin_then_bad_debt() {
        // Close 4 of 10 at exit value 240 (loss). remaining 6.
        // Gross PnL is -400 + 240 = -160; released margin 40 leaves a 120 deficit.
        // remaining margin after release = 60; draw all 60; bad_debt = 60.
        let mut p = long(10, -1000, 100);
        let mut wallet = 500i128;
        let outcome = apply_position_fill(
            &mut p,
            &mut wallet,
            4,
            240,
            0,
            0,
            false,
            OpeningMarginFunding::Requirement,
        )
        .unwrap();
        assert_eq!(outcome.opening_margin, 0);
        assert_eq!(outcome.bad_debt, 60);
        assert_eq!(outcome.realized_pnl, -160);
        assert_eq!(wallet, 500, "wallet untouched");
        assert_eq!(
            p.margin, 0,
            "remaining margin fully drawn down to cover the deficit"
        );
        assert_eq!(p.amount, 6);
        assert_eq!(p.v_quote_balance, -600);
    }

    #[test]
    fn underwater_partial_close_fully_covered_by_remaining_margin() {
        // Close 2 of 10 at exit value 120 (loss). remaining 8.
        // Gross PnL is -200 + 120 = -80; released margin 20 leaves a 60 deficit.
        // remaining margin after release = 80; draw 60; bad_debt 0; 20 margin left.
        let mut p = long(10, -1000, 100);
        let mut wallet = 500i128;
        let outcome = apply_position_fill(
            &mut p,
            &mut wallet,
            2,
            120,
            0,
            0,
            false,
            OpeningMarginFunding::Requirement,
        )
        .unwrap();
        assert_eq!(outcome.opening_margin, 0);
        assert_eq!(outcome.bad_debt, 0);
        assert_eq!(outcome.realized_pnl, -80);
        assert_eq!(wallet, 500, "wallet untouched");
        assert_eq!(
            p.margin, 20,
            "deficit covered by remaining margin; 20 left backing the rest"
        );
        assert_eq!(p.amount, 8);
    }

    #[test]
    fn break_even_close_reports_zero_pnl_and_returns_margin() {
        let mut p = long(10, -1000, 100);
        let mut wallet = 0i128;

        let outcome = apply_position_fill(
            &mut p,
            &mut wallet,
            10,
            1000,
            0,
            0,
            false,
            OpeningMarginFunding::Requirement,
        )
        .unwrap();

        assert_eq!(outcome.realized_pnl, 0);
        assert_eq!(outcome.bad_debt, 0);
        assert_eq!(wallet, 100);
    }

    /// **The signed release's trunc0 never pushes a SHORT's remainder into the funding-debt
    /// regime.**
    ///
    /// A short whose credit `vQuote + margin` is positive — solvent at SOME price — may carry a
    /// funding debt (`margin < 0`, as low as `1 − vQuote`). After any partial close, solvent or not,
    /// its remainder's credit must stay ≥ 0: otherwise rounding ALONE would hand
    /// `calc_bankruptcy_price` a short with no representable price, and its next ADL would take the
    /// one-price-unit `LoserOnly` branch meant for a genuine funding debt.
    ///
    /// trunc0 guarantees it: the remainder is `floor(vq·r/a) + ceil(m·r/a)` (a positive `vq`
    /// truncates down, a negative `m` truncates UP), which is `> credit·r/a − 1 > −1`. A floor on
    /// the margin gives only `≥ credit·r/a − 2`, so −1 is reachable — the pinned case below
    /// (abs 7, vq 908_691_480, m −908_691_478, close 6) lands there. Half the random cases draw the
    /// credit from `[1, abs]`, which is where that edge lives. The insolvent draw cannot break it
    /// either: it takes only from a POSITIVE remaining margin, never below 0.
    #[test]
    fn a_short_with_positive_credit_keeps_a_non_negative_remainder_credit() {
        fn next(s: &mut u64) -> u64 {
            *s ^= *s << 13;
            *s ^= *s >> 7;
            *s ^= *s << 17;
            *s
        }
        let check = |abs: u64, vq: i64, m: i64, close: u64, closing_value: u64| {
            let mut p = PerpPosition {
                amount: -(abs as i64),
                v_quote_balance: vq,
                margin: m,
                leverage: 1,
                margin_type: MarginType::Isolated.code(),
                ..PerpPosition::default()
            };
            let mut wallet = 0i128;
            apply_position_fill(
                &mut p,
                &mut wallet,
                close,
                closing_value,
                0,
                0,
                true,
                OpeningMarginFunding::Requirement,
            )
            .unwrap();
            assert_eq!(p.amount, -((abs - close) as i64));
            assert!(
                p.v_quote_balance + p.margin >= 0,
                "remainder credit {} < 0: abs {abs} vq {vq} m {m} close {close} cv {closing_value}",
                p.v_quote_balance + p.margin
            );
        };
        // The pinned edge: remainder credit is exactly 0 under trunc0 (−1 under a floor).
        check(7, 908_691_480, -908_691_478, 6, 0);

        let mut s: u64 = 0x7a3c_51d0_e9b2_4f86;
        let mut in_debt = 0u32;
        for i in 0..200_000u32 {
            let abs = next(&mut s) % 1_000 + 2; // [2, 1001]
            let vq = (next(&mut s) % 1_000_000_000 + 1) as i64; // [1, 1e9]
            let credit = if i % 2 == 0 {
                (next(&mut s) % vq as u64 + 1) as i64 // [1, vq]
            } else {
                (next(&mut s) % abs + 1) as i64 // [1, abs]: the rounding edge
            };
            let m = credit - vq;
            in_debt += u32::from(m < 0);
            let close = next(&mut s) % (abs - 1) + 1; // [1, abs − 1]: a remainder exists
            let closing_value = next(&mut s) % 3_000_000_000; // solvent and insolvent closes alike
            check(abs, vq, m, close, closing_value);
        }
        assert!(in_debt > 100_000, "the debt domain must dominate: {in_debt}");
    }

    /// **An ISOLATED insolvent close settles a credit past `i64`** (review 2026-11-21, round 2).
    /// The credit `margin_release + realized_pnl` is summed in `i128`; its deficit is drawn from
    /// the remaining margin, then bad debt — a `u64`, here past `i64::MAX`. The shape is the
    /// review's: a long bought for `i64::MAX` whose funding debt is 1% of that, sold for almost
    /// nothing. A credit the WALLET takes past `i64` (a solvent close here) lands in the `i128`
    /// wallet EXACTLY — it used to be refused (and, before that, saturated).
    #[test]
    fn an_isolated_insolvent_close_credit_past_i64_is_bad_debt() {
        let overflow = crate::errors::perp_overflow("settlement: close credit");
        // `(bad debt, realized PnL)` of closing `qty` of `p` for `value` (a SELL if `p` is long),
        // with the position and wallet it leaves.
        let close = |mut p: PerpPosition, qty: u64, value: u64| {
            let mut wallet = 500i128;
            let is_buy = p.amount < 0;
            let req = OpeningMarginFunding::Requirement;
            let outcome = apply_position_fill(&mut p, &mut wallet, qty, value, 0, 0, is_buy, req);
            (outcome.map(|o| (o.bad_debt, o.realized_pnl)), p, wallet)
        };
        let debt = -(i64::MAX / 100);
        let held = long(1_000, -i64::MAX, debt);
        // The edge: sold for `v0` the credit is exactly `i64::MIN`, as `i64` always held it.
        let v0 = (-1 - debt) as u64;
        for (value, bad_debt) in [(v0, 1u64 << 63), (v0 - 1, (1u64 << 63) + 1)] {
            let (outcome, p, wallet) = close(held.clone(), 1_000, value);
            let realized = value as i64 - i64::MAX;
            assert_eq!(outcome, Ok((bad_debt, realized)), "sold for {value}");
            assert_eq!((p.amount, p.margin, p.v_quote_balance), (0, 0, 0));
            assert_eq!(wallet, 500, "an isolated loss never reaches the wallet");
        }
        // Sold for 1: the whole credit, `−(i64::MAX + i64::MAX / 100 − 1)`.
        let (outcome, _, _) = close(held.clone(), 1_000, 1);
        assert_eq!(outcome, Ok((9_315_605_757_223_323_564, 1 - i64::MAX)));
        // A partial close: the remainder keeps its own share of the debt (nothing to draw).
        let (outcome, p, wallet) = close(held, 999, 1);
        assert_eq!(outcome.map(|o| o.0), Ok(9_306_290_151_466_100_242));
        assert_eq!((p.amount, p.margin, p.v_quote_balance), (1, debt / 1_000, -i64::MAX / 1_000));
        assert_eq!(wallet, 500);
        // The `u64` edge: both terms at `i64::MIN` is a deficit of `2^64`; one unit less fits.
        let (outcome, _, _) = close(long(1, i64::MIN, i64::MIN + 1), 1, 0);
        assert_eq!(outcome.map(|o| o.0), Ok(u64::MAX));
        let (outcome, _, _) = close(long(1, i64::MIN, i64::MIN), 1, 0);
        assert_eq!(outcome, Err(overflow.clone()));

        // A SOLVENT close whose credit is past `i64::MAX` is credited EXACTLY: the wallet is
        // `i128`, so there is nothing to refuse and nothing to clamp.
        let short = PerpPosition { amount: -1_000, v_quote_balance: i64::MAX, ..long(0, 0, 0) };
        let (outcome, p, wallet) =
            close(PerpPosition { margin: i64::MAX / 2, ..short }, 1_000, 1);
        let realized = i64::MAX - 1;
        assert_eq!(outcome, Ok((0, realized)));
        assert_eq!((p.amount, p.margin, p.v_quote_balance), (0, 0, 0));
        let credit = i128::from(i64::MAX / 2) + i128::from(realized);
        assert!(credit > i128::from(i64::MAX));
        assert_eq!(wallet, 500 + credit, "margin released + realized profit, to the unit");
    }

    /// The CROSSED close lands its realized PnL on the `i128` wallet exactly, from a wallet
    /// already past `i64::MAX` — the `checked_add` that refused it there (after the episode's
    /// earlier writes, inside the sweep) is gone.
    #[test]
    fn a_cross_close_credit_lands_exactly_on_a_wallet_past_i64() {
        let mut p = PerpPosition {
            amount: 10,
            v_quote_balance: -1_000,
            leverage: 1,
            margin_type: MarginType::Crossed.code(),
            ..PerpPosition::default()
        };
        let start = i128::from(i64::MAX) - 50;
        let mut wallet = start;
        let o = apply_position_fill(
            &mut p,
            &mut wallet,
            10,
            1_200,
            0,
            0,
            false,
            OpeningMarginFunding::Cross,
        )
        .unwrap();
        assert_eq!((o.realized_pnl, o.bad_debt), (200, 0));
        assert_eq!(wallet, start + 200, "past i64::MAX, exactly");
    }

    /// M1's cap reads the cash at hand without narrowing it: a wallet past `u64::MAX` funds the
    /// whole requirement (it used to be cast `as u64`, which truncates such a wallet).
    #[test]
    fn the_m1_cap_reads_a_wallet_past_u64_without_truncating_it() {
        let mut p = long(0, 0, 0);
        let mut wallet = i128::from(u64::MAX) + 7;
        let o = apply_position_fill(
            &mut p,
            &mut wallet,
            0,
            0,
            10,
            1_000,
            true,
            OpeningMarginFunding::CappedAtCashAtHand,
        )
        .unwrap();
        assert_eq!(o.opening_margin, 1_000, "the full requirement, not `wallet as u64 = 6`");
        assert_eq!(p.margin, 1_000);
    }

    /// The lifetime `cr` accumulates EXACTLY past `i64` in both directions. It used to be an
    /// `i64` `checked_add` refusing with "settlement: cumulative realized PnL overflow", after
    /// the close's other writes (on the liquidation sweep among other paths, a node halt before
    /// T4, a skipped and quarantined candidate after it).
    #[test]
    fn the_cumulative_realized_pnl_accumulates_exactly_past_i64() {
        // A profitable close from `cr = i64::MAX − 50`.
        let mut p = long(10, -1_000, 100);
        p.cumulative_realized_pnl = i128::from(i64::MAX) - 50;
        let mut wallet = 0i128;
        let o = apply_position_fill(
            &mut p,
            &mut wallet,
            10,
            1_200,
            0,
            0,
            false,
            OpeningMarginFunding::Requirement,
        )
        .unwrap();
        assert_eq!(o.realized_pnl, 200);
        assert_eq!(p.cumulative_realized_pnl, i128::from(i64::MAX) + 150, "past i64::MAX");
        // A losing close from `cr = i64::MIN + 50`, solvent (margin covers the loss).
        let mut p = long(10, -1_000, 500);
        p.cumulative_realized_pnl = i128::from(i64::MIN) + 50;
        let o = apply_position_fill(
            &mut p,
            &mut wallet,
            10,
            800,
            0,
            0,
            false,
            OpeningMarginFunding::Requirement,
        )
        .unwrap();
        assert_eq!((o.realized_pnl, o.bad_debt), (-200, 0));
        assert_eq!(p.cumulative_realized_pnl, i128::from(i64::MIN) - 150, "past i64::MIN");
    }
}

#[cfg(test)]
mod split_floor_conservation_tests {
    use super::split_position_fill;
    use crate::{
        math::calc_value,
        types::{MarginTiers, Market, Side},
    };

    fn mkt(base_decimals: u32, price_decimals: u32) -> Market {
        Market {
            market_id: 1,
            base_decimals,
            price_decimals,
            tick_size: 0,
            step_size: 0,
            min_quantity: 0,
            max_quantity: u64::MAX,
            max_price: u64::MAX,
            price_update_interval: 0,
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
        }
    }

    // Deterministic xorshift (no std rng in the precompile crate).
    fn next(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// Split-floor conservation: a fill's closing + opening quote is the SINGLE floor of the
    /// whole fill — `calc_value(price, fill_qty)` — regardless of where the position's
    /// close/open boundary falls. That is exactly what makes the taker and maker (who split
    /// the SAME (price, qty) at DIFFERENT boundaries) attribute the SAME total quote, so the
    /// virtual-quote ledger is conserved across the two counterparties. The pre-fix code
    /// floored the closing and opening legs independently, so this sum was off by 1 whenever
    /// the partition lost a sub-unit — a ±1 phantom mint/burn per asymmetric fill. Fuzzed over
    /// high-decimal markets where truncation is common; this test FAILS on the pre-fix
    /// (double-floor) code and passes on the single-floor-derive-by-subtraction fix.
    #[test]
    fn closing_plus_opening_equals_single_floor_so_both_sides_agree() {
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..50_000 {
            let bd = (next(&mut s) % 9) as u32; // 0..=8 base decimals
            let pd = (next(&mut s) % 9) as u32; // 0..=8 price decimals
            let m = mkt(bd, pd);
            let price = next(&mut s) % 2_000_000 + 1; // non-zero
            let qty = next(&mut s) % 1_000_000 + 1; // non-zero
            let fill_value = calc_value(price, qty, bd, pd).unwrap();

            // Two counterparties splitting the SAME (price, qty) at DIFFERENT boundaries:
            // a long hit by a Sell, and a short hit by a Buy, each of random size in [0, qty].
            let long_amt = (next(&mut s) % (qty + 1)) as i64;
            let short_amt = -((next(&mut s) % (qty + 1)) as i64);
            let sell = split_position_fill(long_amt, Side::Sell, price, qty, &m).unwrap();
            let buy = split_position_fill(short_amt, Side::Buy, price, qty, &m).unwrap();

            // Each side's total attributed quote == the single floor of the whole fill ...
            assert_eq!(sell.closing_value + sell.opening_value, fill_value);
            assert_eq!(buy.closing_value + buy.opening_value, fill_value);
            // ... hence the two counterparties agree EXACTLY — no ±1 phantom between them.
            assert_eq!(
                sell.closing_value + sell.opening_value,
                buy.closing_value + buy.opening_value
            );
            // The derived opening leg never underflows (closing value ≤ whole-fill value).
            assert!(sell.closing_value <= fill_value);
            assert!(buy.closing_value <= fill_value);
        }
    }
}

/// T2, decision 3: a maker-side arithmetic fault cancels only that maker — and whatever
/// `settle_maker_fill_core` refuses, it refuses BEFORE the working copy adopts anything.
#[cfg(test)]
mod maker_fault_tests {
    use super::{
        entry_fill_plan, split_position_fill, settle_maker_fill_core, MakerFee, MakerFillCore,
        MatchRegistry,
    };
    use crate::types::{MarginTiers, MarginType, Market, OrderEntry, PerpPosition, UserAccount};
    use crate::types::Side;
    use crate::PerpError;
    use primitives::Address;
    use std::collections::VecDeque;

    const ID: [u8; 32] = [7; 32];

    fn market(base_decimals: u32, price_decimals: u32) -> Market {
        Market {
            market_id: 1,
            base_decimals,
            price_decimals,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: u64::MAX,
            max_price: 1_000_000,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 0,
            mark_price: 1,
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

    fn entry(price: u64, amount: u64, maker_fee_ppm: i64, assuming_price: u64) -> OrderEntry {
        OrderEntry {
            order_id: ID,
            price,
            amount,
            maker_fee_ppm,
            assuming_price,
            reduce_only: false,
            stp: Default::default(),
            attached_legs: 0,
        }
    }

    fn isolated(amount: i64, v_quote_balance: i64, margin: i64) -> PerpPosition {
        PerpPosition {
            amount,
            v_quote_balance,
            margin,
            leverage: 1,
            margin_type: MarginType::Isolated.code(),
            ..PerpPosition::default()
        }
    }

    /// The maker state the core is handed, and a frozen copy of it.
    #[derive(Clone, Debug, PartialEq)]
    struct Maker {
        pos: PerpPosition,
        account: UserAccount,
        buys: VecDeque<OrderEntry>,
        sells: VecDeque<OrderEntry>,
    }

    /// One maker BUY fill of `qty` at `price` (the resting entry's own price) against `m`.
    fn fill(m: &mut Maker, mark: u64, price: u64, qty: u64, market: &Market) -> Result<MakerFillCore, PerpError> {
        settle_maker_fill_core(
            &mut m.pos,
            &mut m.account,
            &mut m.buys,
            &mut m.sells,
            mark,
            Side::Buy,
            &ID,
            price,
            qty,
            0,
            market,
        )
    }

    fn is_invariant(r: &Result<MakerFillCore, PerpError>) -> bool {
        matches!(r, Err(PerpError::Reject(msg)) if msg.starts_with("[INVARIANT] "))
    }

    /// S1: the entry's whole-order value at its LIMIT price (the charge's basis) does not fit `u64`.
    /// That is a corrupt entry — the side aggregate holds the larger `assuming_price` term — so it is
    /// an `[INVARIANT]` (H8), raised before anything is touched. It used to be the plain overflow
    /// Reject "math: value", a `?` outside the trial.
    #[test]
    fn s1_an_entry_value_past_u64_is_an_invariant_raised_before_anything_moves() {
        let market = market(0, 0);
        let mut m = Maker {
            pos: isolated(0, 0, 0),
            account: UserAccount { perp_wallet_balance: 1_000_000_000_000, ..Default::default() },
            buys: VecDeque::from([entry(1_000_000_000_000, 1_000_000_000, 1, 1_000_000_000_000)]),
            sells: VecDeque::new(),
        };
        let before = m.clone();
        let r = fill(&mut m, 1_000_000_000_000, 1_000_000_000_000, 1, &market);
        assert!(is_invariant(&r), "{:?}", r.err());
        assert_eq!(m, before, "nothing moved");
    }

    /// S3 — THE ORDERING PIN. The accept block's two notional terms used to be computed AFTER
    /// `*pos = trial_pos`: a fault there left the fill half-adopted (the position grown, the entry
    /// not reduced). They are `[INVARIANT]`s now (H8) and run above the adoption, so the copy the
    /// caller holds is exactly what it handed in.
    #[test]
    fn s3_the_accept_notional_is_decided_before_the_fill_is_adopted() {
        let market = market(0, 0);
        let mut m = Maker {
            pos: isolated(0, 0, 0),
            account: UserAccount { perp_wallet_balance: 1_000_000_000_000, ..Default::default() },
            // A planted (corrupt) frozen basis: `calc_value(u64::MAX, 1e9)` does not fit `u64`.
            buys: VecDeque::from([entry(1, 1_000_000_000, 0, u64::MAX)]),
            sells: VecDeque::new(),
        };
        let before = m.clone();
        let r = fill(&mut m, 1, 1, 1, &market);
        assert!(is_invariant(&r), "{:?}", r.err());
        assert_eq!(m, before, "the trial position was NOT adopted");
    }

    /// S2: the signed maker fee `Trade.makerFee` reports is formed inside the core, BEFORE the
    /// adoption, and a fee it cannot sign refuses the fill (`RejectedInsolvent` → cancelled
    /// `MakerInsolvent`). It used to be signed in `settle_maker_fill_registry` after the core had
    /// adopted the fill, failing the whole match. The vehicle is a planted rate of 1000% (past
    /// `MAX_FEE_PPM`) on a pure close of `1e18` of notional: a charge of `1e19 > i64::MAX`.
    #[test]
    fn s2_a_fee_the_trade_row_cannot_sign_refuses_the_fill_before_adoption() {
        let market = market(0, 0);
        let mut m = Maker {
            pos: PerpPosition {
                total_buy_qty: 1_000_000,
                total_buy_notional: 1_000_000_000_000_000_000,
                ..isolated(-1_000_000, 1_000_000_000_000_000_000, 100_000_000_000_000_000)
            },
            account: UserAccount { perp_wallet_balance: 1_000_000_000_000, ..Default::default() },
            buys: VecDeque::from([entry(1_000_000, 1_000_000, 10_000_000, 1_000_000)]),
            sells: VecDeque::new(),
        };
        let before = m.clone();
        let r = fill(&mut m, 1_000_000, 1_000_000, 1_000_000, &market);
        assert!(matches!(r, Ok(MakerFillCore::RejectedInsolvent)), "{:?}", r.err());
        assert_eq!(m, before, "a refused fill adopts nothing");

        // The same close at a 10% rate fills, and reports the signed fee it adopted.
        m.buys[0].maker_fee_ppm = 100_000;
        match fill(&mut m, 1_000_000, 1_000_000, 1_000_000, &market).unwrap() {
            MakerFillCore::Filled { maker_fee_signed, .. } => {
                assert_eq!(maker_fee_signed, 100_000_000_000_000_000)
            }
            MakerFillCore::RejectedInsolvent => panic!("a 10% fee fills"),
        }
        assert_eq!(m.pos.amount, 0);
        assert!(m.buys.is_empty());
    }

    /// S2's bound, pinned on the helper: `signed` refuses exactly past `i64`.
    #[test]
    fn s2_signed_refuses_exactly_past_i64() {
        assert!(MakerFee::Charge(u64::MAX).signed().unwrap_err().is_overflow());
        assert!(MakerFee::Rebate(1 << 63).signed().unwrap_err().is_overflow());
        assert_eq!(MakerFee::Charge(i64::MAX as u64).signed(), Ok(i64::MAX));
        assert_eq!(MakerFee::Rebate(i64::MAX as u64).signed(), Ok(-i64::MAX));
    }

    /// S4: a short of exactly `i64::MIN` splits a buy fill without negating the amount. It used to
    /// be `(-position_amount) as u64`, which panics under overflow-checks — and `trial!` cannot turn
    /// a panic into a refusal.
    #[test]
    fn s4_a_short_of_i64_min_splits_without_negating() {
        let market = market(0, 0);
        let f = split_position_fill(i64::MIN, Side::Buy, 1, 5, &market).unwrap();
        assert_eq!((f.closing_qty, f.opening_qty), (5, 0));
        let f = split_position_fill(i64::MIN, Side::Buy, 0, u64::MAX, &market).unwrap();
        assert_eq!((f.closing_qty, f.opening_qty), (1 << 63, u64::MAX - (1 << 63)));
        let f = split_position_fill(i64::MAX, Side::Sell, 0, u64::MAX, &market).unwrap();
        assert_eq!((f.closing_qty, f.opening_qty), (i64::MAX as u64, u64::MAX - i64::MAX as u64));
    }

    /// S1's twin on the REBATE branch: the fill's own value at the limit price is an `[INVARIANT]`
    /// too, and `entry_fill_plan` stays read-only.
    #[test]
    fn s1_the_rebate_value_is_an_invariant_too() {
        let market = market(0, 0);
        let entries = VecDeque::from([entry(u64::MAX, 2, -1, u64::MAX)]);
        let r = entry_fill_plan(&entries, &ID, u64::MAX, true, 2, 0, &market, "buy");
        assert!(matches!(r, Err(PerpError::Reject(ref m)) if m.starts_with("[INVARIANT] ")));
    }

    /// S7 / S8: the registry's fee-recipient credit and rebate total are wide and cannot fail; the
    /// rebate cap is checked where it is spent, as an `[INVARIANT]`.
    #[test]
    fn s7_s8_the_pending_recipient_credit_and_the_rebate_total_are_total() {
        let recipient = Address::repeat_byte(0xad);
        let mut reg = MatchRegistry::new(Address::ZERO);
        reg.fee_recipient = Some(recipient); // as `MatchRegistry::fee_recipient` resolves it
        reg.credit_recipient(recipient, u64::MAX);
        reg.credit_recipient(recipient, u64::MAX);
        assert_eq!(reg.recipient_credit_pending, 2 * i128::from(u64::MAX));
        reg.add_rebate(u64::MAX);
        reg.add_rebate(u64::MAX);
        assert_eq!(reg.rebate_total, 2 * u128::from(u64::MAX));

        assert_eq!(MatchRegistry::fee_net_of_rebates(100, 0), Ok(100));
        assert_eq!(MatchRegistry::fee_net_of_rebates(100, 100), Ok(0));
        for (fee, rebates) in [(100, 101), (u64::MAX, u128::from(u64::MAX) + 1)] {
            let err = MatchRegistry::fee_net_of_rebates(fee, rebates).unwrap_err();
            assert_eq!(
                err,
                crate::errors::perp_invariant_err("maker rebates exceed the taker fee that funds them"),
                "({fee}, {rebates})"
            );
        }
    }
}
