//! Per-block chained off-trie commitment (catalog #16d): the off-trie analogue of the
//! state root. The precompile shell folds this once at block end and anchors the result
//! in 0x1003's single on-trie storage slot.

use context_interface::journaled_state::PerpDelta;
use primitives::{B256, U256};

use crate::fork::PerpFork;

/// [`PerpFork::Launch`]'s version byte, mixed into the per-block commitment hash (catalog #16d); a
/// later fork takes its own ([`PerpFork::commitment_version`]). Bumped to 3 at the
/// switch from the per-call chained v2 (retired) to the per-block net-delta fold; bumped to 4
/// at the switch from keccak-derived storage keys to direct-packed keys (catalog #12), so the
/// two key framings never alias across the consensus transition (a devnet wipe accompanies the
/// bump); bumped to 5 at the price-index switch from sorted `Vec<u64>` to `Vec<u64>`
/// (catalog #22) — the serialized price-level bytes change (container + order); bumped to 6 at the
/// order-lifecycle redesign (commit-only #23): delete-on-terminal removes filled/cancelled orders
/// from the map, the new per-level live-order count + a FIFO that may list ended orders (until 47,
/// below) change the level-key set, and the signed-order replay guard moved to the seen-signature
/// namespace — all shift the net-delta bytes;
/// bumped to 7 grouping the five per-market hot scalars (mark price, best bid/ask, last traded,
/// open interest) into one `MarketHot` blob — the delta keys + framing regroup (values identical);
/// bumped to 8 folding the two per-user scalar keys (fee-rate bps, order nonce) into the account
/// blob — the account blob grows and their standalone keys disappear from the delta; bumped to 9
/// moving mark_price out of `MarketHot` into the `Market` blob (write-rare + co-read with config) —
/// both blobs' bytes change (Market gains a field, MarketHot loses one); bumped to 10 folding each
/// level's live-order count INTO its FIFO blob (`LevelBlob`, count(8 BE) prefix) — the per-level
/// count keys disappear and the level blob framing changes; bumped to 11 when total perp
/// collateral was appended to the account blob.
// #A: bumped 11→12 for the PerpPosition reservation-aggregate fields (tbq/tbn/tsq/tsn) — a CHAIN
// change (position blob layout changed → persisted state + commitment differ). Requires a golden
// re-pin (below) + a coordinated wipe on deploy.
// Margin tiers (Phase 1): bumped 13→14 for the `tiers` field appended to the `Market` blob — every
// stored market blob grows by its (default, single-tier) table. CHAIN change; behaviour is
// arithmetically identical (mmr = 1/(2*3) = 1/6 == the deleted MAINTENANCE_MARGIN_DENOMINATOR).
// fee_reserved removal: bumped 14→15 — `PerpPosition` lost its "fr" field.
// Isolated funding (A1): bumped 15→16 — funding now settles against `pos.margin` instead of the
// account-global perp wallet, so the same funding event writes a different position/account value
// set (and `liquidate_position` no longer writes the account at all). No layout change; this is an
// EXECUTION-RULE change, so the values folded into the delta differ. CHAIN change: golden re-pin
// (below) + a coordinated wipe on deploy.
// Per-user market index (derived-ooIM Phase 0): bumped 16→17 — a NEW off-trie namespace
// ("umkt", per-user set of the markets the user is active in) enters the block delta whenever a
// user enters or leaves a market. Purely ADDITIVE: no existing blob's layout or value changes and
// no execution rule moves (the golden BusinessSnapshot is unchanged), but the delta gains keys, so
// the commitment shifts. CHAIN change: golden re-pin (below) + a coordinated wipe on deploy.
// Derived open-order margin (Phase 2): bumped 17→18 — the open-order margin ESCROW is DELETED.
// `PerpPosition` loses six fields ("mr", "mrn", "br", "brn", "sr", "srn"), so every stored
// position blob shortens and its later fields shift; and placement/cancel/fill/setLeverage no
// longer move the wallet for a reservation, so the account values folded into the delta differ
// too. Both a LAYOUT and an EXECUTION-RULE change. The open-order requirement is now DERIVED on
// read (`ooIM = ROUND_UP(max(|N + Bid|, |N − Ask|) / L) − ROUND_UP(|N| / L)`) and merely
// subtracted at the admission gate. CHAIN change: golden re-pin (below) + a coordinated wipe on
// deploy.
// Assuming-Price sell side + M1′ maker fills: bumped 18→19 — TWO execution-rule changes, no layout
// change. (1) `Ask` is now priced at each sell's ASSUMING PRICE `max(ROUND_UP(lastTraded × 1.0015),
// mark, limit)` instead of its limit price, so admission accepts/refuses a different set of resting
// sells (`math::assuming_price_floor`). (2) A maker fill whose wallet cannot cover the opening margin
// now FILLS and drives `perp_wallet_balance` negative instead of being cancelled, so the write set of
// such a match differs (a position + a negative wallet where there used to be a cancelled order).
// Both change what nodes write, so a node on 18 and a node on 19 would diverge on state — which is
// exactly what this version guards. CHAIN change: golden re-pin (below) + a coordinated wipe on
// deploy.
// M1 maker fills (the deficit lands in the SILO, not the wallet): bumped 19→20 — ONE execution-rule
// change, no layout change. An underfunded maker fill now funds its opening leg with
// `min(opening_value / L, cash at hand)` and lets `pos.margin` be SHORT by the rest
// (`settlement::OpeningMarginFunding::CappedAtCashAtHand`), where 19 funded the silo in full and
// drove `perp_wallet_balance` NEGATIVE by the shortfall (model M1′, which 19 adopted from a
// conjecture the docs marked ~50/50). R11 measured Binance doing the former
// (`derived-ooim-plan.md` §3a: `isolatedWallet == W0 + realized` digit-for-digit against a higher
// IM-implied figure). The write set of such a match differs — a thinner position blob and a
// non-negative account blob where 19 wrote a full silo and a negative wallet — and the divergence
// PROPAGATES: the thinner silo absorbs less of a later close's loss, so a different amount reaches
// the insurance fund. A node on 19 and a node on 20 would disagree on state, which is exactly what
// this version guards. CHAIN change: golden re-pin (below) + a coordinated wipe on deploy. (The
// golden SCENARIO never underfunds a maker, so its write set is byte-identical at 19 and 20 and its
// BusinessSnapshot is unchanged; the golden value moves only because this byte is hashed into it.)
// Frozen per-order Assuming Price (R12): bumped 20→21 — BOTH a layout and an execution-rule change.
// `OrderEntry` gains a trailing "ap" field (`assuming_price`), so EVERY per-user order-list blob
// grows by one integer; and a resting order's contribution to `Bid`/`Ask` is now the value frozen
// when it was placed instead of being re-derived at every read from the CURRENT
// `T = max(ROUND_UP(lastTraded × 1.0015), mark)`. `total_sell_notional` therefore carries the
// markup (it was the limit-price baseline before), which changes the value written for any user with
// a marked-up resting sell, and changes admission arithmetic: a later print or mark move no longer
// re-prices an order that is already resting. MEASURED — `misc/binance-flip-and-admission.md` §3.13
// (R12): 90 frames, the reported `askNotional` never moved, `H_live` refused by 1939 quanta with 9
// consecutive frames below the kink. `N = |position| × mark` stays LIVE, so `ooIM` still moves with
// the mark (R10) — only the per-order terms froze. A node on 20 and a node on 21 would disagree on
// both the blob bytes and the admission verdict, which is exactly what this version guards. CHAIN
// change: golden re-pin (below) + a coordinated wipe on deploy.
// Out-of-band resting-order expiry: bumped 21→22 — ONE execution-rule change, no layout change.
// `updateIndexPrice` now, after persisting the new mark and before the liquidation sweep, EXPIRES the
// contiguous NEAR-SIDE prefix of levels the moved band has stranded (asks below the lower edge, bids
// above the upper edge), capped at `MAX_BAND_EXPIRIES_PER_UPDATE` orders per update. Such a level was
// unmatchable indefinitely yet WAS `best_bid`/`best_ask`, so it made the PostOnly cross check reject
// legitimate orders, polluted the price-basis window and therefore the mark median, and was re-skipped
// by every match walk. The write set of an oracle update over a stranded book differs — order records
// deleted, level counts decremented, price-index and per-user order-list blobs shrunk, position
// aggregates lowered — and it PROPAGATES: a different BBO feeds a different `price2`, so subsequent
// marks (and every liquidation decision taken against them) diverge. A node on 21 and a node on 22
// would disagree on state, which is exactly what this version guards. `OrderCancelled` also gains a
// `uint8 reason` (its topic0 moves), so a consumer keyed to the 21 event must not silently decode 22
// logs. CHAIN change: golden re-pin (below) + a coordinated wipe on deploy. (The golden SCENARIO
// disables the band — `priceBandBps: 1_000_000` — so no level is ever out of band in it, the sweep is
// a no-op there, its write set is byte-identical at 21 and 22 and its BusinessSnapshot is unchanged;
// the golden value moves only because this byte is hashed into it. VERIFIED, not assumed: the whole
// suite including that pin passed at the OLD value with the new rule in place and this byte still 21.)
// Stored `Σ pos.margin` on the account blob: bumped 22→23 — a LAYOUT change plus a change to WHICH
// KEYS a position write touches; no execution rule moves. `UserAccount` gains a trailing "PM" field
// (`total_position_margin` = `Σ pos.margin` over the user's positions, i.e. Binance's
// `totalWalletBalance − totalCrossWalletBalance`), so EVERY stored account blob grows by one integer;
// and `storage::save_position` now maintains it from the delta of the position write, which means a
// write that MOVES `pos.margin` (an open, a fill, a close, funding, liquidation, ADL,
// `add/removePositionMargin`) also writes the ACCOUNT key — a key that write did not previously enter
// into the block delta. A rest/cancel is untouched: it goes through
// `save_position_reservation_only`, which writes only the per-side aggregates (it cannot change
// `margin`), so a pure placement and a pure cancel still write no account key.
//
// What this buys: `AccountBalanceChanged.totalWalletBalance` used to be WALKED — one index load plus
// one position load per member market, up to 17 `_ref` loads at `MAX_USER_MARKETS` — on every
// published snapshot, i.e. on the fill path. It is now one account load and one addition. The
// increment itself is free: `save_position` already reads the old position for its zero-crossing
// hooks, so `old.margin` costs nothing.
//
// No BUSINESS behaviour changes — every published number is the same quantity, and the account blob's
// existing fields are untouched — but the block's net key→value delta differs (longer account blobs,
// plus account keys on the margin-moving position writes), so a node on 22 and a node on 23 would
// disagree on the commitment. CHAIN change: golden re-pin (see `trading::tests::golden`) + a
// coordinated wipe on deploy. The golden scenario's BusinessSnapshot is UNCHANGED, field for field.
// Cumulative realised PnL per position (`ACCOUNT_UPDATE.a.P[].cr`): bumped 23→24 — a LAYOUT change
// only; NO execution rule moves and no money is routed differently. `PerpPosition` gains a trailing
// "cr" field (`cumulative_realized_pnl`), so EVERY stored position blob grows by one integer, and
// every close now writes a position key with a different trailing value than it used to. Positional
// msgpack means a trailing field is the only safe place to add one (`codec::encode`), and it is
// where this one is.
//
// Why it has to be STORED rather than derived: it is the running sum of the per-closing-leg
// `realized_pnl` that `PositionChanged` already publishes as a per-event DELTA, and it must SURVIVE
// the position going flat and being reopened. Nothing in `(amount, v_quote_balance, margin)` retains
// a closed round's PnL, so there is no state to reconstruct it from — which is precisely the reason
// the field was carried as a hardcoded `0` placeholder on the event until now.
//
// ONE accumulation site, the single place a closing leg's PnL is computed:
// `settlement::apply_position_fill` (taker, maker, both ADL legs). `checked_add`, never saturating.
// There used to be a second — a liquidation residual closed at mark against no counterparty — but
// every residual is now an ADL fill and goes through the one site.
//
// No BUSINESS behaviour changes — nothing reads the field back to make a decision, no balance
// identity contains it, and no gate conditions on it — but every position blob's bytes differ, so a
// node on 23 and a node on 24 would disagree on the commitment. CHAIN change: golden re-pin (see
// `trading::tests::golden`) + a coordinated wipe on deploy. The golden scenario's BusinessSnapshot is
// UNCHANGED, field for field (it pins `getPosition`'s `(amount, vQuoteBalance, margin)` triples and
// `getAccount`'s `availableBalance`, none of which carries this field).
// ── 27 ───────────────────────────────────────────────────────────────────────────────────
// New per-market off-trie key `idxm` ([`crate::types::IndexModeState`]): the book-derived index
// EWMA accumulator plus the external-feed handover ramp, added for `updateIndexPriceFromBook`.
//
// It lands in the delta of EXISTING scenarios, not only new ones: `updateIndexPrice` writes the
// accumulator too (`index_scaled = index_price * INDEX_SCALE`) so that the book path never needs
// a seeding special case, so every block containing an oracle push now carries one more key.
//
// No BUSINESS behaviour changes on the external path — the exposed `index_price` is still exactly
// the oracle's argument (the accumulator is derived FROM it, never the reverse) unless a handover
// ramp is in flight, which requires a prior `updateIndexPriceFromBook`. CHAIN change: golden
// re-pin + a coordinated wipe on deploy. The golden scenario's BusinessSnapshot is UNCHANGED,
// field for field.
// ── 28 ───────────────────────────────────────────────────────────────────────────────────
// `Market` gains `basis_mode` (positional msgpack, appended), selecting which mechanism feeds
// price2 of the mark. Every existing market defaults to `BASIS_MODE_WINDOW` — the 30-second
// time-weighted window it already used — so the USD-M markets, which are aligned to Binance on
// this, are byte-identical in behaviour. Only the Market blob's SERIALISATION changed, by one
// trailing field, which is why the commitment moves at all.
//
// No BUSINESS behaviour changes: the golden scenario's BusinessSnapshot is UNCHANGED, field for
// field. CHAIN change: golden re-pin + wipe on deploy.
// ── 32 ───────────────────────────────────────────────────────────────────────────────────
// `removePositionMargin` takes Binance's isolated withdrawal cap (roadmap 2b):
// `max(0, min(iw − MM, iw + uPnL − PIM))`, refused whole above it. ONE execution-rule change, no
// layout change. The rule it replaces asked only `amount ≤ iw` and `iw − amount + uPnL ≥ MM` (both
// kept, the latter as the liquidation guard), so 32 is a pure tightening: a node on 31 accepts what
// a node on 32 refuses (never the reverse), and every balance and liquidation decision downstream
// of that withdrawal diverges. The golden scenario's one withdrawal (Phase 8: 250_000 back out of
// the 500_000 added in Phase 7, after a funding settle) sits inside the new cap, so its write set
// and its BusinessSnapshot are byte-identical at 31 and 32, and the golden value moves only because
// this byte is hashed into it. VERIFIED, not assumed: the whole golden pin passed at the OLD value
// with the new rule in place and this byte still 31. CHAIN change: golden re-pin + a coordinated
// wipe on deploy.
// ── 33 ───────────────────────────────────────────────────────────────────────────────────
// A funding charge comes out of the position's EQUITY: the whole payment lands on `pos.margin`,
// which may now go NEGATIVE (a debt), instead of stopping at 0 and drawing the remainder from the
// insurance fund on the spot. Three execution-rule changes land together, because the first alone
// would strand or mint the debt:
//   * funding: `margin += payment`, either sign, no clamp, no insurance-fund leg;
//   * a close releases margin SIGNED (`apply_position_fill`), so the closed slice nets its share of
//     a debt against its PnL, and a full close leaves 0 — never a debt on a flat position;
//   * ADL settles each WINNER's pending funding before its fill (and ranks candidates on margin
//     including it); a short whose debt outgrew its entry proceeds gets bankruptcy price 0 instead
//     of an `Err` (`calc_bankruptcy_price` no longer errors on any representable position), and
//     fills at one price unit like the sub-unit regime.
// No layout change. The golden scenario's one funding charge (400) is far inside its margin and its
// ADL winners carry no pending funding, so its write set and BusinessSnapshot are byte-identical
// at 32 and 33 — VERIFIED by running it with all three changes in place against the old pin
// before bumping this byte. CHAIN change: golden re-pin + a coordinated wipe on deploy.
// ── 34 ───────────────────────────────────────────────────────────────────────────────────
// Sub-accounts + inter-account transfer (P1). A LAYOUT change: `UserAccount` gains two trailing
// fields — "MA" (`master: Option<Address>`, set only on a sub) and "SC" (`sub_count: u8`, set only
// on a master) — so EVERY stored account blob grows by at least two bytes (`nil` + fixint 0) and a
// sub's by 22 + 1. Positional msgpack, appended at the tail like every earlier account field.
//
// New EXECUTION rules land with it, all on new selectors (`createSubAccount`, `asSubAccount`,
// `internalTransfer`) except one: `setUserFeeRates` now refuses a sub and pushes a master's rates
// down to each of its subs. No new key prefix — a sub is an ordinary account keyed by its derived
// address (`types::derive_sub_account`), and the family is the two fields above.
//
// No BUSINESS behaviour changes for any pre-existing flow: the golden scenario creates no sub and
// makes no internal transfer, so its write set differs only in the account blobs' two extra bytes,
// and its BusinessSnapshot is UNCHANGED, field for field. VERIFIED, not assumed: with the two
// fields `#[serde(skip)]` and this byte at 33, the golden reproduced the old pin 0x913b6760…40ce
// exactly. CHAIN change: golden re-pin + a coordinated wipe on deploy.
// ── 35 ───────────────────────────────────────────────────────────────────────────────────
// `cancelAlgoOrderSigned` burns its signature on submission, like the other eight signed
// selectors: one more seen-signature write per call (and per rejected call, as a sanctioned
// retained write). ONE execution-rule change, no layout change. A replay is now refused as a
// duplicate instead of reaching the cancel. The golden scenario sends no signed algo cancel, so
// its write set and BusinessSnapshot are byte-identical at 34 and 35; only this byte moves the
// golden. CHAIN change: golden re-pin + a coordinated wipe on deploy.
// ── 36 ───────────────────────────────────────────────────────────────────────────────────
// The self-trade-prevention series. ONE bump covers the whole series; each commit that moves the
// golden re-pins it and adds its line here.
//   * Per-market open-order cap (`algo::MAX_OPEN_ORDERS_PER_MARKET` = 200, Binance's
//     `MAX_NUM_ORDERS`): book buys + book sells + untriggered conditionals per (user, market). A
//     GTC / PostOnly placement or a `placeAlgoOrder` at the cap is refused pre-write; IOC / FOK /
//     market orders, liquidation closes and fired triggers are never refused by it. A pure
//     tightening (a node on 35 accepts what a node on 36 refuses, never the reverse), no layout
//     change. The golden scenario never comes near 200 orders, so its write set and
//     BusinessSnapshot are byte-identical; only this byte moves the golden.
//   * STP encoding: `Order` and `OrderEntry` gain a trailing `stp` (`StpMode`, positional msgpack,
//     appended), so every order blob and every per-user entry list grows by one byte per order.
//     `flags` bits 3:2 are decoded (`0b11` refused), stored and echoed; matching does not read the
//     field yet. A LAYOUT change; BusinessSnapshot unchanged.
//   * A triggered conditional whose ordinary placement the matcher REFUSES (unfillable FOK,
//     crossing PostOnly, refused rest) is deleted with `AlgoOrderCancelled(TriggerRejected = 10)`
//     instead of reverting the oracle transaction over the trigger's retained writes. An
//     execution-rule change (a node on 35 reverts that tick, a node on 36 commits it); the golden
//     scenario fires no trigger, so its pin does not move.
//   * A match participant whose only part was LOSING an order (published nothing; `amount`,
//     `margin` and the account blob as stored) is flushed through the reservation-only position
//     write: no `AccountBalanceChanged`, and no same-value account write in the block delta. The
//     golden scenario has no such participant, so its pin does not move.
//   * STP matching: a GTC / IOC / market taker that meets a resting order of its OWN address no
//     longer trades with it. The taker's mode decides: EXPIRE_MAKER cancels that order (reason 9)
//     and walks on; EXPIRE_TAKER stops and expires the remainder (`OrderExpired.reason` 9, a GTC
//     included — it never rests); EXPIRE_BOTH does both. FOK, PostOnly and liquidation closes are
//     unchanged. An execution-rule change: a node on 35 self-trades where a node on 36 cancels or
//     expires. The golden scenario has no same-address cross, so its write set, pin and
//     BusinessSnapshot are unchanged.
// ── 37 ───────────────────────────────────────────────────────────────────────────────────
// Trading fees in ppm, and the maker rebate. ONE bump covers the series; each commit adds its line.
//   * Trading-fee rates move from basis points to PARTS PER MILLION (`math::FEE_PPM_DENOMINATOR`),
//     and the maker rate becomes SIGNED: `UserAccount` "MF" and `OrderEntry`'s snapshot (renamed
//     "MFB" → "MFP" — positional msgpack, so the name is not on the wire) are `i64`, "TF" stays
//     `u64`. A LAYOUT change by VALUE, not by shape: a non-negative `i64` encodes exactly like the
//     `u64` it was, but every stored non-zero rate is now 100× larger, so its msgpack integer can
//     widen (2 bps = fixint `0x02` → 200 ppm = `0xcc 0xc8`). Positive-rate arithmetic is
//     byte-identical — `floor(n·100r / 1e6) == floor(n·r / 1e4)` — so no fee, balance or fee total
//     moves. At this step negative maker rates were still refused; the rebate bullet below lifts
//     that (`maker ≥ −R`). The golden scenario's rates are rescaled ×100 (2/5 bps → 200/500
//     ppm); its account and order-entry blobs widen, and its BusinessSnapshot is UNCHANGED, field
//     for field. CHAIN change: golden re-pin + a coordinated wipe on deploy.
//   * The maker REBATE. A new global key `mrbt` (the bound `R`, u64 ppm, absent = 0) and its
//     setter; `setUserFeeRates` accepts `maker ≥ −R`. A fill against a negative-rate resting order
//     credits that maker `min(floor(n_i·|m|/1e6), share_i)` — `share_i` the fill's cumulative-floor
//     share of the taker fee — to its perp wallet; the fee recipient is credited the taker fee NET
//     of the match's rebates, and `market_fee_total` grows by the same net amount. An
//     execution-rule change (a node on 36 refuses a negative rate a node on 37 accepts, and pays
//     no rebate), but only reachable once the admin raises `R`: with no negative rate anywhere every
//     write is byte-identical. The golden scenario sets none, so its pin and BusinessSnapshot do
//     not move.
// ── 38 ───────────────────────────────────────────────────────────────────────────────────
// Conditional orders: the fire() capacity fix, closePosition parity and the trailing stop. ONE
// bump covers the series; each commit adds its line.
//   * A fired conditional order is sized by the SAME capacity rule as `placeOrder`'s reduce-only
//     admission (`reduce_only::closing_capacity`). One that fills immediately — the `_MARKET` pair,
//     or a limit IOC / FOK — is bounded by `|position|` alone; it used to have the owner's resting
//     reduce-only orders (and the normal orders "ahead of the mark") subtracted too, so a stop
//     beside a full-size reduce-only take-profit closed nothing and expired (reason 6), and beside
//     a half-size one closed only half. The resting reduce-only orders it leaves over-committed are
//     evicted after the fill by the ordinary pass (Binance `er=4`). A fired order that RESTS (GTC /
//     PostOnly) keeps the prefix condition at its own limit price. An execution-rule change (a node
//     on 37 expires a stop that a node on 38 fills), no layout change. The golden scenario fires
//     no trigger, so its write set and BusinessSnapshot are byte-identical — VERIFIED: with the fix
//     in place and this byte still 37 the scenario reproduced the old pin 0x525fea15…33ee. Only
//     this byte moves the golden. CHAIN change: golden re-pin + a coordinated wipe on deploy.
//   * closePosition parity. A LAYOUT change: `PerpPosition` gains a trailing "g" (`generation`,
//     u64 — bumped by `save_position` each time a non-zero `amount` goes to 0 or changes sign) and
//     `Order` a trailing "pg" (`position_generation`, u64), positional msgpack, appended — so every
//     position blob and every order blob grows by at least one byte. Three placement rules land
//     with it, each a pure tightening (a node on 38 refuses what a node on 37 accepted, never the
//     reverse): `placeAlgoOrder` refuses reduceOnly together with closePosition; refuses any
//     conditional whose trigger the STORED mark already satisfies ("would immediately trigger",
//     the sweep's own inclusive predicate; skipped at mark 0, unreachable through the ABI); and
//     refuses a closePosition order unless a position is open with the order on its closing side,
//     recording its generation. And one execution rule: a fired closePosition order whose recorded
//     generation differs from the position's is spent with `AlgoOrderCancelled(PositionClosed =
//     11)` and places nothing (it used to close whatever was open, or expire as 6 after a flip).
//     The golden scenario sends nothing these refuse and fires no trigger, so its write set differs
//     only by the two fields' bytes — VERIFIED: with both `#[serde(skip)]` it reproduced the
//     previous 38 pin 0x720411d8…e3e0. BusinessSnapshot UNCHANGED. CHAIN change: golden re-pin +
//     a coordinated wipe on deploy.
//   * TRAILING_STOP_MARKET (`orderType = 4`). A LAYOUT change: `Order` gains a trailing "tb"
//     (`trail_bps`, u16, 0 = not trailing), so every order blob grows by one byte. Seven NEW key
//     families (`trlm` meta, `trls` stack pages, `trld` directory, `trlb` buckets, `trlo` links,
//     `tpnp`/`tpnl` pending index; all raw packed bytes) enter the delta of any block that places,
//     activates, fires or cancels a trailing stop, and every oracle tick of a market that has one.
//     New execution rules, all reachable only through the new order type: the unbudgeted stack
//     step, the trailing fire walk on the shared sweep budget after the fixed triggers, the
//     activation walk on its own 64 cap, and `AlgoOrderActivated`. A node on the previous 38
//     refuses `orderType = 4` that this node accepts. The golden scenario places no trailing stop,
//     so its write set differs only by the "tb" byte (each oracle tick reads the absent `trlm` and
//     writes nothing) — VERIFIED: with the field `#[serde(skip)]` it reproduced the previous 38 pin
//     0xa72ce19d…d940. BusinessSnapshot UNCHANGED. CHAIN change: golden re-pin + a coordinated
//     wipe on deploy.
// ── 39 ───────────────────────────────────────────────────────────────────────────────────
// CROSS margin mode (Binance USDⓈ-M parity), phases P0–P4. ONE bump covers the series; each
// commit that moves the golden re-pins it and adds its line here.
//   * P0 — explicit maintenance-margin-rate column. A LAYOUT change: `MarginTier` gains a
//     trailing `maint_margin_rate_ppm` (u32, positional msgpack, appended, serde default; `0` =
//     DERIVED `1/(2·maxLeverage)`, the only rule before), so every tier row in every `Market` blob
//     grows by one byte (a fixint 0). Execution rules, all reachable only by sending a non-zero
//     column through `setMarginTiers` (whose ABI gains the column, so its selector moves): a set
//     rate replaces the derived one inside the unchanged slice form, `⌊slice · ppm / 1e6⌋` per
//     band; the table is refused unless every effective rate is strictly below `1/maxLeverage` and
//     the effective rates are non-decreasing (a pure tightening of what a zero column could
//     express — a node on 38 has no column to refuse). `MAX_MARGIN_TIERS` 8 → 16 (the codec emits
//     only live rows, so no blob changes for it). With a zero column `maintenance_margin` is the
//     same expression byte for byte. The golden scenario installs no table, so its write set
//     differs only by the market blobs' extra byte — VERIFIED: with the field `#[serde(skip)]` it
//     reproduced the previous 38 pin 0x37a18141…79de. BusinessSnapshot UNCHANGED. CHAIN change:
//     golden re-pin + a coordinated wipe on deploy.
//   * P1 — margin type, gated off. A LAYOUT change: `PerpPosition` gains a trailing "mt"
//     (`margin_type`, u8, positional msgpack, appended, serde default; 0 = CROSSED, Binance's
//     default, 1 = ISOLATED), so every position blob grows by one byte (a fixint). No execution
//     rule moves: `CROSS_MARGIN_ENABLED = false`, so every position is ISOLATED in force whatever
//     the byte says, and no margin rule reads it. Only reporting carries it (the effective type
//     on `AccountPosition`, `PositionChanged`, `getSymbolConfig`; logs are not committed). The
//     golden scenario's write set differs only by the position blobs' extra byte — VERIFIED: with
//     the field `#[serde(skip)]` it reproduced the 39-P0 pin 0xafd82645…7b48. BusinessSnapshot
//     UNCHANGED. CHAIN change: golden re-pin + a coordinated wipe on deploy.
//   * P1 — `setMarginType` / `setMarginTypeSigned` (and `setMarginType` on the `asSubAccount`
//     whitelist). New selectors, no layout change. While the gate is off neither can write the
//     type byte — ISOLATED is already in force (`-4046`) and CROSSED is refused — so the only
//     state they can move is the signed path's spent-signature marker (burned on submission,
//     like every signed selector). The golden scenario calls neither: its pin does not move.
//   * P0 review — `MAX_LEVERAGE_HARD_CAP` 100 → 150, so Binance's current BTCUSDT table (150x
//     first bracket) loads as published. A WIDENING of `setMarginTiers` validation (a node on the
//     previous build refuses a table with a tier above 100x that this one accepts), and through
//     the table, of `setLeverage`'s cap on such a market. No layout change; the golden scenario
//     installs no table: its pin does not move.
//   * P0 review — the terminal `notionalCap` (Binance's last-bracket cap, its maximum position).
//     `MarginTiers` gains `notional_cap` (0 = unbounded), carried as a FOURTH positional element of
//     the table's LAST row and only when non-zero, so an uncapped table's blob is byte-identical.
//     `setMarginTiers` takes it (selector moves again), `MarginTiersUpdated` carries it (topic0
//     moves again). New execution rules, reachable only through a non-zero cap: an opening fill
//     leaving `|notional| >= cap` is refused (taker revert `-2027`, maker order cancelled like a
//     tier refusal), and `setLeverage` on a position that large is `-2027`. The golden scenario
//     installs no table: its pin does not move.
//   * P2 — cross accounting, layout. `Market` gains a trailing "fx" (`cumulative_funding_index`,
//     i128, positional msgpack, appended, serde default 0): a MIRROR of `FundingState`'s index,
//     written by `save_funding_state` (the one door of the index) whenever it differs, so an
//     account fold prices pending funding off the `Market` it already loads. The `Market` blob is
//     rewritten on every oracle tick anyway (`save_mark_price`), so the mirror adds no key to any
//     block's delta. `UserAccount` gains trailing "LF" (`liq_flags`, u8, bit 0 = IN_LIQUIDATION —
//     defined, set by nothing before P3) and "OP" (`open_position_count`, u8: positions with
//     `amount != 0`, cross and isolated, maintained by `save_position` on the zero-crossing it
//     already detects, inside the account write an open or close already makes; `save_account`
//     carries both over from the store, like `total_position_margin`). No execution rule moves
//     while the gate is off. The golden scenario's write set differs only by the blobs' extra
//     bytes — VERIFIED: with all three fields `#[serde(skip)]` it reproduced the 39-P1 pin
//     0x7deaa026…6637. BusinessSnapshot UNCHANGED.
//   * P2 review fixes — execution rules for positions CROSSED in force only: a pure reduce on a
//     cross wallet is not margin-gated, a zero-draw taker close walks no account fold (J4), the
//     withdrawable balance `X` gains the maintenance floor `E − Σ_I ooIM − Σ_C MM`, a resting cross
//     order pays its Open Loss, and a cross order's margin refusal carries `-2019`. Gated off no
//     write, event or refusal of an isolated account moves: the golden pin 0x8c500d81…a62c is
//     unchanged, BusinessSnapshot UNCHANGED.
//   * P3 — the liquidation clearance fee (owner decision Q3, J5, R7). An EXECUTION-RULE change for
//     isolated liquidations, no layout change: the fee is `notional(mark, closed quantity) ×
//     liquidation_fee_rate_bps / 10_000` — a rate on the NOTIONAL the call closed, Binance's
//     `liquidationFee` — where it was the same rate on the silo margin the close consumed, and it is
//     capped at the close credit the close returned to the wallet (and at the positive wallet), so
//     it can never draw on the cross pool and a bankrupt liquidation pays at most the rounding dust
//     of its bankruptcy-price close (not 0 by rule — `math::calc_bankruptcy_price`'s bound; noted
//     2026-10-27, no rule change). The fee moves a different amount from the wallet to the
//     insurance fund, so the account and fund values folded into the delta differ. The INTENDED
//     isolated business change: the golden scenario's BusinessSnapshot moves in exactly two
//     fields, by the same 6_046 — ALICE's available balance (999_059_631 → 999_053_585) and the
//     insurance fund (49_007_954 → 49_014_000): her fee is 14_000 (50 bps of 0.04 @ $70) instead
//     of 7_954 (50 bps of her silo). Golden re-pinned 0x8c500d81…a62c → 0xaea562b9…1e61.
//   * P3 — cross liquidation (the account-level episode, `perp_engine::risk::cross_liquidation`):
//     the sweep and `liquidate()` judge a position CROSSED in force on its ACCOUNT (`E < Σ_C MM`)
//     and run the episode — `liq_flags` set and cleared, every order of the account cancelled,
//     each cross market closed by a limit IOC at the MM-share bankruptcy price and ADL, a
//     continuation recorded in `Market::deferred_work`. New execution rules reachable only on a
//     position CROSSED in force: gated off no write of an isolated account moves; the golden pin
//     0xaea562b9…1e61 is unchanged, BusinessSnapshot UNCHANGED. (The `Liquidation` event's
//     appended `marginType` is a log, not state.)
//   * P3 — negative-balance clearance (owner decisions Q8, R4). An EXECUTION-RULE change for both
//     margin types, no layout change: an account whose LAST position closes (any route) with the
//     wallet below zero has it cleared at the end of that call — the insurance fund pays `−W` (what
//     it has; the rest is socialised, `InsuranceFundDepleted`) and the wallet becomes 0. Isolated
//     accounts reach it too (a maker commission on a last close was the one route). The golden
//     scenario leaves no account flat below zero: the pin 0xaea562b9…1e61 is unchanged,
//     BusinessSnapshot UNCHANGED.
//   * P3 — the liquidation flag ends with the account's last cross position, whatever closed it
//     (a reduce-only close, a maker fill, a fired stop, ADL against the account): the end of that
//     call clears `liq_flags`. Reachable only on an account in cross liquidation: the golden pin
//     0xaea562b9…1e61 is unchanged, BusinessSnapshot UNCHANGED.
//   * P3 — cross ADL, final rules (R5): a CROSSED winner ranks `uPnL / E` (gain) or
//     `uPnL · E / N²` (loss) and is clean per fill while `E − take · |fill − mark| ≥ 0`; the rank
//     comparison is exact (512-bit cross-multiplication) for every winner. An ISOLATED winner's
//     ROE order is the one the saturating comparator gave wherever it did not saturate, so no
//     isolated ADL moves: the golden pin 0xaea562b9…1e61 is unchanged, BusinessSnapshot UNCHANGED.
//   * P3 — THE FLIP (R8): `CROSS_MARGIN_ENABLED = true`. An EXECUTION-RULE change, no layout
//     change: the stored margin type is now in force, so a position whose owner never chose —
//     stored 0, Binance's default — is CROSSED (the shared cross wallet, no silo, account-level
//     liquidation), and `setMarginType(CROSSED)` succeeds after the §3.6 checks. The golden
//     scenario pins ISOLATED margin, so its three traders now choose ISOLATED explicitly
//     (`setMarginType` on the flat market before any order): their position records store 1
//     where they stored 0, the only difference in the write set — VERIFIED: with the gate forced
//     off and the three switches skipped the scenario reproduced the previous pin
//     0xaea562b9…1e61. BusinessSnapshot UNCHANGED (the flip moves none of it; R7's earlier
//     two-field delta stands). Golden re-pinned 0xaea562b9…1e61 → 0xfdf928b5…47d4. CHAIN change:
//     a coordinated wipe on deploy.
//   * P3 — the CROSS golden scenario (`perp_engine::tests::cross_golden`), a second pin beside the
//     isolated one, of cross margin as it ships: mixed cross / isolated accounts, a funding epoch,
//     a partial cross liquidation, a bankrupt episode ADL-ed at the MM-share bankruptcy price
//     past a stale leg, the flag ended by a reduce-only close and the negative wallet that close
//     left cleared by the insurance fund. Pinned 0x84977f13…e969 with its own business snapshot.
//     A test only: no rule moves, and the isolated pin 0xfdf928b5…47d4 is unchanged.
//   * P3 review — ADL is TOTAL on fill-price arithmetic (J4): an opposite holder that cannot be
//     valued (at the fill price above all) is fallback tier instead of an `Err` that halted the
//     sweep, and a fill that cannot be valued is skipped. Reachable only past the integer widths:
//     both pins unchanged (0xfdf928b5…47d4, 0x84977f13…e969), BusinessSnapshot UNCHANGED.
//   * P3 review — a CROSSED loser's ADL price (`E < 0`) is clamped into the market's band, like
//     the episode IOC's limit; what the band's edge does not transfer stays in its wallet (its
//     silos net it, Q8 clears the rest). Reachable only in a cross episode: both pins unchanged,
//     BusinessSnapshot UNCHANGED.
//   * P3 review — a CROSSED ADL winner in the FALLBACK tier is backed by the insurance fund: its
//     `E` falls to `min(E, 0)` and no further, the rest is its bad debt for the fund (the bound an
//     isolated fallback winner's silo always gave). Reachable only with a cross winner: both pins
//     unchanged, BusinessSnapshot UNCHANGED.
//   * P3 review — a stale leg sets no ADL price: while any cross leg of the account is one the
//     episode skips (stale, Q10; mark 0 or unpriceable, J4), a `E < 0` market's rest goes to ADL
//     at the MARK, the deficit waiting on the account. Reachable only in a cross episode: the
//     isolated pin 0xfdf928b5…47d4 is unchanged, BusinessSnapshot UNCHANGED. The CROSS golden
//     ADLs DAVE past exactly such a leg (M2, never published), so its M3 fill moves from $173.57
//     to the $180 mark: BOB +$64.30, the fund −$64.30 (DAVE's cleared deficit $35.70 → $100) —
//     the intended change, written down in `tests::cross_golden`. Cross pin re-pinned
//     0x84977f13…e969 → 0x9c7be213…4132.
//   * P3 review — a CROSSED maker fill that OPENS needs cash at hand (`W > 0` after the fill's
//     close leg), else it is refused like an isolated K9 (`MakerInsolvent`, the order cancelled):
//     a receivable or a cleared wallet can no longer open through an order resting from before.
//     Reachable only with a cross maker at `W ≤ 0`: both pins unchanged (0xfdf928b5…47d4,
//     0x9c7be213…4132), BusinessSnapshot UNCHANGED.
//   * P3 review — an untriggered conditional order makes its market a member of the per-user
//     market index ("umkt"; the list is a fourth leg of the activity predicate, synced on every
//     `save_user_algo_orders`), so a cross liquidation's cancel-all reaches a conditional in a
//     market where the account holds nothing else; `placeAlgoOrder` is admitted under the
//     16-market cap. A WRITE-SET change: a conditional in a market not yet in the index adds the
//     id (and its retirement removes it). The goldens place none outside an indexed market: both
//     pins unchanged, BusinessSnapshot UNCHANGED.
//   * P3 review — an ISOLATED ADL winner at a LOSS ranks by Binance's sign split too
//     (`uPnL · equity / N²`, its position equity in `E`'s place), not `uPnL / equity`; a gain's
//     rank is the same expression as before. An EXECUTION-RULE change (which holder an ADL takes
//     first). The golden scenarios' ADLs rank no losing isolated holder against another: both
//     pins unchanged, BusinessSnapshot UNCHANGED.
//   * P3 review — `liquidate(user, m)` on a FLAGGED account whose ISOLATED position in `m` is not
//     liquidatable runs the account's episode (resume, or end on recovery) instead of refusing.
//     Reachable only on a flagged account: both pins unchanged, BusinessSnapshot UNCHANGED.
//   * P4 — the cross-leg summary (D1/D2). A WRITE-SET change: a new per-user key family "xleg"
//     (`types::CrossLegs`: `{market_id, amount, v_quote_balance, last_funding_index}` of every
//     position CROSSED in force and non-zero, sorted by market; positional msgpack; an empty list
//     is a delete), written by `save_position` (and, for a zero-payment funding re-anchor, by the
//     match's silent flush route) in every block that moves a cross position. No other key's bytes
//     move: the legs are NOT a `UserAccount` field (embedded, they cost the order path 4.8–10.2%,
//     D2). The isolated pin 0xfdf928b5…47d4 is unchanged (its accounts hold no cross position).
//     The CROSS pin is re-pinned 0x9c7be213…4132 → 0x3c401b00…73b9 — VERIFIED: with the "xleg"
//     keys kept out of the block delta it reproduced 0x9c7be213…4132. BusinessSnapshot and
//     CrossSnapshot UNCHANGED.
//   * P4 — the cross health check (D3/D4): the sweep, the episode and ADL read `E`, `Σ_C MM` and
//     the per-leg terms off the cross legs (`margin::view::cross_health`) instead of the position
//     walk. No rule moves — the same numbers, re-derived by the walk in every debug build: both
//     pins unchanged (0xfdf928b5…47d4, 0x3c401b00…73b9), both snapshots UNCHANGED.
//   * P4 review — `save_position` sets the cross leg BEFORE the position write (a reject after it
//     inside a batch can no longer keep a position without its leg); the aggregates-only position
//     route takes the four side aggregates instead of a whole position; ADL ranks in 256 bits when
//     it can and re-ranks a call's cross holders from a call-scoped health memo. No write moves:
//     both pins unchanged (0xfdf928b5…47d4, 0x3c401b00…73b9), both snapshots UNCHANGED.
//   * P4 review — the "xleg" codec (finding 5). A LAYOUT change of the one key family: a
//     `CrossLegs` blob is ONE msgpack `bin` whose payload is the entries back to back, each
//     `uvarint(market) · zvarint(amount) · zvarint(vQuote) · zvarint(funding index)` (LEB128,
//     zigzag, minimal), where it was a positional msgpack array of 4-element arrays with the i128
//     index as a 16-byte `bin` — 419 → ~130 bytes at 16 legs, and no serde per field on every
//     cross fill's block-end encode. Every "xleg" value's bytes change, nothing else's. The
//     isolated pin 0xfdf928b5…47d4 is unchanged (no cross position); the CROSS pin is re-pinned
//     0x3c401b00…73b9 → 0x60470df0…4b3f — VERIFIED: with the "xleg" keys kept out of the block
//     delta it reproduces 0x9c7be213…4132, as before. Both snapshots UNCHANGED.
//   * Q2 — an `updateIndexPrice` timestamp may lead the block by at most 60 s
//     (`MAX_ORACLE_FUTURE_SKEW_SECS`). No layout change and no rule a golden exercises moves, but
//     the isolated golden pushed oracle stamps up to 3_645 at block time 1, so it now runs on a
//     3_600 block clock (its `SIGNED_TS` with it). RE-PIN: the write set differs only in
//     block-clock-dependent bytes — the signed order ids and seen-signature buckets (through the
//     signed message's timestamp) and the mid-price samples' stamps. Isolated pin re-pinned
//     0xfdf928b5…47d4 → 0x1cfcca6b…463f; the CROSS pin 0x60470df0…4b3f is unchanged.
//     BusinessSnapshot UNCHANGED.
// ── 40 ───────────────────────────────────────────────────────────────────────────────────
// T1 — overflow never halts (owner rule 2026-11-24: an arithmetic overflow may only fail its own
// tx, never halt the chain, wrap silently or leave a partial perp write). The aggregates that sat
// on paths which cannot refuse are WIDENED so their arithmetic has no failure path:
//   * LAYOUT: `UserAccount` "PB" (`perp_wallet_balance`) and "PM" (`total_position_margin`) and
//     `PerpPosition` "cr" (`cumulative_realized_pnl`) are `i128`; the per-market fee total and the
//     insurance fund blobs are `u128`. All five encode COMPACTLY (`as_bin::compact_i128` /
//     `compact_u128`, `codec::encode_compact_u128`): a plain msgpack int while the value fits 64
//     bits — byte-identical to the old `i64` / `u64` encoding — and rmp's 16-byte `bin` past it.
//   * EXECUTION, at the extremes only (> 9.2e12 USD): the `W + Σ` headers (the end-of-call drain,
//     funding, the maker trial, ADL) are total, so a holder, maker or ADL winner whose header
//     passes `i64` is settled / filled instead of passed over or cancelled; a close credit lands
//     exactly (an isolated solvent one saturated at `i64::MAX`, a cross one refused); the fee
//     sink's credit is uncapped (`credit_perp_total`) while user money-in keeps its `i64::MAX`
//     ceiling; the clearance fee is no longer waived near a `u64::MAX` fund or an `i64::MIN`
//     wallet; the realized-PnL, fee-total and fund adds are exact. Five event topic0s move
//     (`AccountBalanceChanged`, `PositionChanged`, `InsuranceFundChanged`,
//     `CrossLiquidationStarted` / `Ended`); logs are not committed.
// No value either golden writes leaves 64 bits, so the in-range write set did not move —
// VERIFIED: at 39 both goldens reproduced their pins (0x1cfcca6b…463f, 0x60470df0…4b3f)
// through the whole series (umi 4728248d..ae934895). Only this byte moves them: isolated pin
// re-pinned 0x1cfcca6b…463f → 0x82701ef4…54e9, CROSS pin 0x60470df0…4b3f → 0xa2f30bae…88eb.
// BusinessSnapshot and CrossSnapshot UNCHANGED. CHAIN change: a coordinated wipe on deploy.
// T4 — one faulted item never fails a system transaction (owner decisions 2026-11-25). Same
// VERSION: T1, T3 and T4 ship as one release, and none of them was ever deployed.
//   * LAYOUT: `PerpPosition` gains "lq" (`liq_quarantined`), serialized LAST and skipped while
//     false, so every blob without the flag encodes byte-identically (a 12-element array; 13 with
//     "lq" = true); `UserAccount` `liq_flags` gains bit 1 (`LIQ_FLAG_QUARANTINED`) in the byte it
//     already encodes.
//   * EXECUTION: a storage-layer error is `Fatal` — never a revert, a skip or a per-item
//     `Rejected`; a batch item that fails after it started writing reverts the WHOLE transaction
//     (`batch item {k}: …`, batch tags 3/4 retired); a liquidation candidate, a trigger fire or an
//     out-of-band expiry that faults is rolled back by its own checkpoint and SKIPPED
//     (`SweepItemSkipped`; a faulted fire also spends its trigger, `AlgoOrderCancelled` reason 12
//     `TriggerFaulted`); a candidate that faulted after its checkpoint opened is QUARANTINED —
//     no sweep, `liquidate()` or ADL ranking touches it and it trades reduce-only until what it
//     protects closes (at most 4 per sweep); ADL passes over quarantined and undecodable holders.
// None of it moves a value either golden or the 8 harness fixtures write — VERIFIED: both pins
// (0x82701ef4…54e9, 0xa2f30bae…88eb), BusinessSnapshot, CrossSnapshot and the fixture export are
// unchanged. No re-pin.
// T2 — an arithmetic overflow fails only its own transaction, decided before its first write
// (owner decisions 2026-11-24/25). Same VERSION: T1 + T3 + T4 + T2 ship as one release (T4 A7).
//   * LAYOUT: `PremiumIndexAccumulator` "lp" (`last_pi`) is `i128`, encoded COMPACTLY
//     (`as_bin::compact_i128`): byte-identical to the old `i64` field for every in-range value
//     (pinned by `types::oracle::premium_fill_tests::last_pi_encodes_byte_identically_to_the_
//     former_i64_field`), and a value past `i64` was refused before (the tick reverted), so no
//     stored byte can differ. Nothing else T2 changes is serialized: the pending funding, the
//     match registry's accumulators and `MarginInfo` are in-memory; `Market` and `PerpPosition`
//     are untouched.
//   * EXECUTION: overflow is a named `Reject` sub-kind, `arithmetic overflow (<site>)`
//     (`perp_overflow`; batch reason 253); funding is `i128` end to end (rate exact, payment total,
//     the premium index capped at 2^70 so the tick cannot refuse on it); a funding-bankrupt
//     isolated position is liquidated — its silo floored at −(2^63 − 1), the excess to the
//     insurance fund, or capped at `i64::MAX`, the excess to the wallet — never faulted, and a
//     taker reduce settles the same way; a maker-side arithmetic fault cancels only that maker
//     (`MakerInsolvent`); a rest's transient pre-eviction aggregate is checked in PHASE 1 (RS11);
//     `|interestRate| <= 500`, `liquidationFeeRateBps <= 10_000` and the `transferFromPerp` spot
//     cap are enforced; extreme rows (`IM` / `ooIM` past `u64`, an isolated equity past `i64`) are
//     priced instead of refused; the cross MM-share bankruptcy price is exact. Four event topic0s
//     move (`FundingSettled`, `FundingRateComputed`, `CrossLiquidationStarted` / `Ended`); logs are
//     not committed. The reason-text changes (about a hundred `… overflow` / `… exceeds …` texts
//     now read `arithmetic overflow (<site>)`, Q7) are listed in the T2 commit messages (E1, E2,
//     E9, H11a, E11, E13) and summarized at the top of `perp-engine`'s `interface.rs`.
// No value either golden writes is out of range, no golden market leaves the new bounds, no
// golden call reverts with an overflow, and no golden liquidation floors or caps a silo — VERIFIED:
// both pins (0x82701ef4…54e9, 0xa2f30bae…88eb), BusinessSnapshot and CrossSnapshot are unchanged,
// and the 9-fixture export differs only by the four moved topic0s. No re-pin.
// TS-1 — the signed-call replay guard's index is a paged global FIFO, the SEEN LOG (owner decision
// 2026-11-29). Same VERSION: T1 + T3 + T4 + T2 + TS-1 + SIDE-1 + TS-3b ship as one release.
//   * LAYOUT: the markers keep their key and value ("seen" ++ keccak256(signature)[..28] → the
//     byte 0x01). Their GC index, one blob per 15 s SIGNATURE bucket ("snbk" ++ bucket: the packed
//     32-byte keys), is RETIRED (the prefix must never be reused) for the seen log: one meta "snlm"
//     (36 B: head, next, tail_bucket, head_ready, head_pos; an empty log is a delete) and pages
//     "snlp" ++ page# (`max_sig_ts(8) ‖ suffix(28) × n`, n ≤ 32, in mark order). All three
//     families are written sticky only (`keys::is_replay_guard_key`).
//   * EXECUTION: a page holds the signatures marked within one 15 s bucket of BLOCK clock; the GC
//     pops at most 8 markers and 2 pages a call from the head, never the open tail, and drops a
//     page once `⌊T/15⌋ ≥ ⌊max_sig_ts/15⌋ + 6` (every signature in it ≥ 76 s old, past any recv
//     window). Nothing waits for "the bucket exactly 6 behind" any more, so sparse blocks and clock
//     jumps no longer leak markers. A corrupt meta or open tail page is an `[INVARIANT]` reject
//     BEFORE the burn; a corrupt head page is skipped by the GC (its markers left, counted
//     node-locally).
// The isolated golden's three signed calls write the new keys, so its pin is re-pinned
// 0x82701ef4…54e9 → 0xc2120e52…b4c9 — VERIFIED by the legacy reconstruction: its block delta
// with "snlm" / "snlp" dropped and "snbk" ++ 240 rebuilt from the three markers reproduces
// 0x82701ef4…54e9 exactly (the proof is in the umi 56dcb3c9 commit message). The CROSS pin
// 0xa2f30bae…88eb is unchanged (no signed call); BusinessSnapshot and CrossSnapshot UNCHANGED; of
// the 9 harness fixtures only isolated_golden's two commitment fields move (block 0's
// `perpCommitment` and `finalPerpCommitment`).
// SIDE-1 — `priceUpdateInterval` / `fundingInterval` changes through `updateMarket` (owner
// decisions 2026-11-29: F-B, D2 accepted). Same VERSION; no LAYOUT change.
//   * EXECUTION, on interval-change paths only: premium slots on the ABSOLUTE P grid (the
//     multiples of P after the last slot); the boundary push fills every grid slot before
//     `nextFundingTime`; the rollover rounds the next boundary UP onto the P grid; a changed F
//     resizes the running epoch to `start + F_new` (D3; an overdue one settles once, at the next
//     accepted push), F → 0 forfeits the running epoch (D4: next 0, the accumulator deleted), 0 → F
//     zeroes the settled rate and starts the clock fresh (D5); the window basis keeps every index
//     checkpoint its window reads (`push_retaining`). `updateMarket` writes "fund" and deletes
//     "pacc" only when F changes. New reason `arithmetic overflow (updateMarket: next funding
//     timestamp)`.
// None of it moves a value either golden or the 9 fixtures write (none changes an interval) —
// VERIFIED: both pins (0xc2120e52…b4c9, 0xa2f30bae…88eb), BusinessSnapshot, CrossSnapshot and the
// 9-fixture export (byte-identical to the TS-1 top's) are unchanged. No re-pin.
// TS-3b — every signed selector spends its signature right after its duplicate check (owner
// decision 2026-11-29). Same VERSION; no LAYOUT change. EXECUTION: `placeAlgoOrderSigned` refused
// an unknown or paused market and every `validate` failure, and `setMarginTypeSigned` an unknown
// market, BEFORE the burn — a refusal that wrote nothing and left the signature replayable once
// the market was listed or re-activated. The burn (the marker, its seen-log append and the call's
// best-effort GC, all sticky) now comes first: a WRITE-SET change for exactly those refused calls,
// which now write the replay guard's keys. No reason text, gas or ABI change. No golden and no
// fixture sends such a refusal — VERIFIED: both pins (0xc2120e52…b4c9, 0xa2f30bae…88eb),
// BusinessSnapshot, CrossSnapshot and the 9-fixture export are unchanged. No re-pin.
// ── 41 ───────────────────────────────────────────────────────────────────────────────────
// Emergency stop (`docs/perpdex-emergency-stop-spec.md`, owner decisions 2026-12-02).
//   * LAYOUT: `Market` "active" (`bool`) is replaced, at the same position, by "status" (`u8`: 0
//     normal, 1 reduce-only, 2 halted; `types::TradingStatus`), so EVERY stored market blob changes
//     (msgpack `true` 0xc3 → fixint 0x00). Two NEW global keys: "gsts" (`types::GlobalTradingState`
//     — the global status and the withdrawal pause; absent = normal / open, and a return to that
//     default is written as a delete) and "gard" (the guardian address, like "orcl").
//   * EXECUTION, the switches: `updateMarket` no longer takes `active` and no longer writes the
//     status; `setMarketStatus` writes it, `setGlobalStatus` / `setWithdrawalsPaused` write "gsts"
//     (each of the three writes nothing when it sets the value already stored), and
//     `setGuardianAddress` writes "gard" (always, like `setOracleAddress`). Every rule reads the
//     EFFECTIVE status, the stricter of the market's own and the global one.
//   * EXECUTION, the gates (refusals before any write; the signed forms after their burn):
//     reduce-only refuses a new order without the reduce-only flag (batch reason 36); halted
//     refuses every new order (reason 17, was "not active"), new conditionals,
//     `removePositionMargin`, `setLeverage(+Signed)`, `setMarginType(+Signed)` and `liquidate`;
//     the withdrawal pause refuses `withdraw`.
//   * EXECUTION, the halted market is FROZEN: an accepted `updateIndexPrice` writes the index side
//     only ("idxp", "idxm", and the window basis's "idxh") — no mark, no premium sample, no sweep —
//     and its first push forfeits the running funding epoch (SIDE-1 rule D4: "fund" next 0, "pacc"
//     deleted); an accepted `updateIndexPriceFromBook` is the same push with the STORED index
//     (review fix A: it wrote nothing, so a halt seen only through it never forfeited the epoch) —
//     "idxp" (and "idxh"), the forfeit, NOT "idxm"; with no index yet it writes nothing;
//     `drainDeferredWork` writes nothing; a cross liquidation episode skips its legs there.
//   * LAYOUT (review fix B): "idxp" (`types::IndexPriceState`) gains a LAST field, `mark_lag` — how
//     far the stored mark's window trails the index's `timestamp` — serialized only when non-zero
//     (the `PerpPosition::liq_quarantined` rule). Only a halted push writes one; every other push
//     writes 0, byte-identical to the 2-element layout, and an "idxh" checkpoint never carries it.
//     EXECUTION: the mark's age is `mark_ts() = timestamp − mark_lag`, read by the cross episode's
//     stale-mark test (Q10 — a resumed market's frozen mark is no longer judged fresh by the index
//     its halted pushes advanced), the drain's trailing seq and a trailing stop's immediate
//     activation; `getIndexPrice` keeps the index's `timestamp`.
//   Neither fix moves a value either golden or the fixtures write (none halts a market) —
//   VERIFIED: both 41 pins (0x8092bd80…f9fa, 0x5c46e841…8693), BusinessSnapshot, CrossSnapshot
//   and the fixture exports are unchanged. No re-pin.
// A market that is not halted, under no switch, behaves exactly as an active one did: the write
// set of every call on it is unchanged. VERIFIED: with `status` serialized as the old bool and
// this byte at 40, both goldens reproduced their 40 pins (0xc2120e52…b4c9, 0xa2f30bae…88eb)
// exactly. Only the market blobs' status byte and this byte move them: isolated pin re-pinned
// 0xc2120e52…b4c9 → 0x8092bd80…f9fa, CROSS pin 0xa2f30bae…88eb → 0x5c46e841…8693.
// BusinessSnapshot and CrossSnapshot UNCHANGED. CHAIN change: a coordinated wipe on deploy.
// ── 42 ───────────────────────────────────────────────────────────────────────────────────
// The custody-vault round (`docs/perpdex-vault-custody-spec.md` v0.4, owner decisions 2026-12-04
// O1–O18), ONE bump for all of it.
//   * CUSTODY: the engine moves no token any more. `deposit` / `withdraw` (which wrote the token's
//     slot-0 balance) and `USDC_ADDRESS` are gone; the custody vault (PerpDexVault) calls
//     `vaultDeposit` / `vaultWithdraw`, which only move the SPOT balance and are accepted from the
//     CURRENT vault alone. The ERC-20 slots were never in this commitment (on-trie).
//   * LAYOUT, four NEW global keys, ordinary (non-sticky) writes only — a reverting vault
//     transaction must undo them: "valt" (the current vault, bin8(20); `initVault` once,
//     `executeVaultChange`), "pvlt" (`types::PendingVaultChange`, fixarray(2) [bin8(20) new_vault,
//     uint executable_at]), "padm" (the nominated admin, bin8(20); `types::PendingAdmin` from 44
//     on) and "pifw" (`types::PendingIfWithdrawal`, fixarray(2) [uint amount, uint
//     executable_at]); "none" is written as a delete for the last three. "admn" is unchanged (key and encoding).
//   * LAYOUT: "infd" is a SIGNED `i128` (`encode_compact_i128`: a plain msgpack int within `i64`,
//     a 16-byte bin beyond), byte-identical to the former compact `u128` on [0, i64::MAX].
//   * EXECUTION: the vault change waits 72 hours (`proposeVaultChange` → `executeVaultChange`, the
//     latter from the current vault's `migrate()` only, within 7 days of the ETA); pausing
//     withdrawals cancels a pending change and refuses proposing / executing one;
//     `transferAdmin` only nominates and `acceptAdmin` takes over; the insurance fund is signed —
//     an uncovered deficit drives it negative instead of being socialised (`InsuranceFundDepleted`
//     reports the part the positive balance did not cover); `withdrawInsuranceFund` became a
//     72-hour propose / cancel / execute; `liquidationFeeRateBps` is the share of what a
//     liquidation's close LEAVES (isolated: of J5's base; cross: per phase, capped at that share
//     of the health headroom, Q33 / Q34), the testnet rate 5000.
// Both goldens re-pinned. VERIFIED: at 41 the round's final scenarios measured
// 0x94ae5a49…f147 (isolated) and 0xf95a394a…3cc5 (cross); only this byte moves them on to the 42
// pins (isolated 0x8092bd80…f9fa → the new pin, cross 0x5c46e841…8693 → the new pin; the values
// are in `GOLDEN_COMMITMENT` / `CROSS_GOLDEN_COMMITMENT`). Intended snapshot changes: `bob_erc20`
// gone (no token is the engine's); isolated `admin_perp_wallet` 51_003_461 → 50_003_461 (the 1M
// fund withdrawal is only proposed, Q37), `insurance_fund` 49_014_000 → 50_330_459 and
// `alice_account.1` 999_053_585 → 998_737_126 (her fee: half her 660_918 close credit); cross
// ALICE wallet → 264_700_000 / margin balance 84_700_000 and `insurance_fund` 903_500_000 →
// 914_700_000 (her fee 3_500_000 → 14_700_000, spec §13.4). CHAIN change: a coordinated wipe.
// ── 43 ───────────────────────────────────────────────────────────────────────────────────
// The freeze round (`docs/perpdex-freeze-round-spec.md` v0.2, owner decisions 2026-12-08 D1, D2,
// D3, D5), ONE bump for all of it.
//   * LAYOUT: `Market` gains two LAST fields, "mf" / "tf" (`u32`: the market's default maker and
//     taker rates, ppm, `serde(default)`), so EVERY stored market blob grows — 2 bytes at 0 / 0,
//     5 at 200 / 500.
//   * LAYOUT: "mhot"'s `open_interest` is a `u128` held as two `u64` halves and encoded as a
//     compact u128: byte-identical to the former `u64` up to `u64::MAX`.
//   * LAYOUT, two NEW global keys, ordinary (non-sticky) writes only — a reverting vault
//     transaction must undo them: "wdlm" (`types::WithdrawalWindow`, fixarray(2) [compact u128
//     limit, [[uint hour, compact u128 withdrawn, compact u128 deposited, compact u128 peak], …]]
//     — at most 26 hourly buckets in hour order; the default, no limit and no bucket, written as a
//     delete) and "frcp"
//     (the separate fee recipient, bin8(20); zero written as a delete).
//   * EXECUTION (D1): a fill's rate is taken PER FIELD — the account's own `setUserFeeRates` rate
//     when non-zero, else the market's (`setMarketFeeRates`: admin or market manager,
//     `0..=5_000` ppm; a new market starts at 0 / 0) — at the two existing read sites
//     (`TakerSettlement::load`, `rest_in_book`'s maker snapshot). A liquidation close still pays no
//     taker fee.
//   * EXECUTION (D5): trading fees are credited to the EFFECTIVE recipient ("frcp" when set, else
//     the admin), resolved once per match before any write. `setFeeRecipient` refuses this
//     precompile and the current or pending vault; `initVault` / `proposeVaultChange` refuse the
//     recipient.
//   * EXECUTION (D2, net outflow — §10 H1 as decided 2026-12-09): `vaultWithdraw` records every
//     withdrawal it admits and `vaultDeposit` every deposit in "wdlm"'s hourly buckets (a
//     WRITE-SET change: a deposit now writes "wdlm" too), the 25 newest hours in full and the
//     oldest from its low (its bucket's peak); `vaultWithdraw` refuses, last and write-free, an
//     `x` with `max(0, withdrawn − deposited − peak) + x > limit` (`setWithdrawalLimit`, admin;
//     unset = no limit). While a vault change is pending and unexpired the limit refuses nothing
//     and the window only tightens: a deposit is not recorded (no "wdlm" write), a withdrawal
//     only as far as the window's surplus covers it.
//   * EXECUTION (D3): `save_position` moves "mhot"'s open interest by the change of that
//     position's LONG side. A WRITE-SET change: an ADL fill and a liquidation's legs now write
//     "mhot" too; a save that moves no long (a margin-only write, a short's change) does not.
// Both goldens re-pinned, measured at 42 along the way (not pins): the round's engine with the
// scenarios unchanged — isolated 0xd7118b52…ea41, cross 0x4ca52e22…058d (the market blobs' rate
// bytes, the open interest, Phase 10's "wdlm" record); then the scenarios' new configuration — the
// isolated golden's Phase 11 (rates, limit and recipient, after its last trade) 0xdaebad5c…753e,
// the cross golden's Phase 0 (market rates 100 / 400, a separate recipient, a $150 limit with one
// admitted and one refused withdrawal) 0x0a0ce3bb…5fd7. VERIFIED: the final tree at 42 reproduced
// both exactly; only this byte moves them to the 43 pins (the values are in `GOLDEN_COMMITMENT` /
// `CROSS_GOLDEN_COMMITMENT`). BusinessSnapshot UNCHANGED (four new read-only fields); CrossSnapshot
// changes on purpose, listed in `tests/cross_golden.rs`'s header. CHAIN change: a coordinated wipe.
// Re-pinned WITHIN 43 for the net-outflow limit (§10 H1, owner decision 2026-12-09; no version
// bump — nothing at 43 was ever deployed): deposits are recorded in "wdlm" and its buckets carry
// both kinds, which moves only the "wdlm" value of each golden — VERIFIED by swapping that value
// back to the gross encoding, which reproduced both previous 43 pins (the cross golden's Phase 0
// refusal made a single $151 first); then the cross golden's second $100 withdrawal, now admitted.
// Re-pinned WITHIN 43 again for the net-outflow review (2026-12-09): the window's oldest hour
// counts from its low (a bucket gains `peak`, 26 buckets) and a pending vault change leaves
// deposits unrecorded — which moves only the "wdlm" value of each golden (VERIFIED: the
// three-field, 25-bucket form reproduced both previous 43 pins). Business snapshots unchanged.
// ── 44 ───────────────────────────────────────────────────────────────────────────────────
// The v44 round (`docs/perpdex-v44-spec.md` v0.3, owner decisions 2026-12-13 V1–V5, Q6, Q41), ONE
// bump for all of it. The bump lands FIRST, on the v43 engine, so this byte alone moves both
// goldens to their first 44 pins (VERIFIED: nothing else changed in that commit); each item that
// changes a write set re-pins within 44 in its own commit, which says what moved.
//   * LAYOUT: `Market` gains a LAST field, "mn" (`u64`, the minimum order notional in quote units,
//     `serde(default)`; `addMarket` writes 10_000_000), so every stored market blob grows; "padm"
//     becomes `types::PendingAdmin`, fixarray(2) [bin8(20) pending, uint nominated_at], like
//     "pvlt" (none is still written as a delete).
//   * EXECUTION: the 30 s WINDOW basis that feeds price2 is clamped to ±`MAX_BASIS_BPS` of the
//     index the push publishes, as the EWMA basis already was (V1); `updateIndexPrice` /
//     `updateIndexPriceFromBook` are oracle-only (V2b); `priceBandBps` must be 0 or within
//     [100, 5_000] (V2a); a nomination expires 604_800 s after `transferAdmin` (V2c); per tick or
//     drain, trigger fires that place an order spend at most 30 of the 50 sweep actions and fires
//     that place nothing have their own cap of 64 (V3); a non-reduce-only order below the
//     market's minimum notional is refused (V4); the user and market-wide cancel-alls, and the
//     shared cancel-all writes only what changed — no empty list, unchanged best or
//     reservation-only position for a side that had nothing (Q38; liquidation and ADL included),
//     and a drained halted market's basis state is reset (V5, Q47).
// CHAIN change: a coordinated wipe on deploy.
// ── 45 ───────────────────────────────────────────────────────────────────────────────────
// The v45 round (`docs/perpdex-v45-flip-fee.md`, owner decision 2026-12-14): the isolated-flip fee
// split. The bump lands FIRST, on the v44 engine, so this byte alone moves both goldens to their
// first 45 pins; the fix re-pins within 45 in its own commit if a golden holds a flip with a fee.
//   * EXECUTION: on a fill that closes a position and opens the opposite side, the margin the
//     OPENING leg funds pays only that leg's pro-rata share of the fee,
//     `min(⌊fee × opening_value / (closing_value + opening_value)⌋, opening_margin)`, and the
//     wallet pays the rest (the closing leg's share and the floor's remainder) — taker and maker
//     (the maker's charge; a rebate charges 0 and is unchanged). It used to take
//     `min(fee, opening_margin)`, so a flip with a tiny opening leg spent the new leg's margin on
//     the closing leg's fee and K9 refused it (devnet market 8, "open would breach maintenance
//     margin"). A pure open, a pure close and every CROSSED fill (no silo, `opening_margin == 0`)
//     settle exactly as at 44. Layout unchanged.
//   * EXECUTION (review, option (b)): a MAKER's wallet pays that remainder only out of its
//     HEADROOM, `max(0, cash at hand − opening_margin)`, the cash the M1-capped silo leaves it;
//     the margin pays the rest up to `opening_margin`, and anything still uncovered falls to the
//     wallet as at 44 — so with no headroom the maker's split is 44's exactly and the flip opens
//     no new negative-wallet route.
//   * EXECUTION (review, owner decision): the SAME cap on the TAKER path, one rule for both, so
//     v45 is never stricter than 44 on any flip. The taker's cash at hand is its wallet after the
//     close proceeds, bounded by what its gates leave spendable — `min(W, A, E − Σ_C MM (with
//     cross exposure), i64::MAX)` off the post-fill account fold — which makes the fills gate, its
//     cover loops and J1 reach exactly 44's verdicts. The fold is now taken before the split, K9
//     and the tier guard (the position-size bound still precedes it).
//   * EXECUTION (second review): ZERO headroom — the split is exactly 44's — wherever the wallet
//     part is not provably free cash: a taker order that may rest a remainder (a GTC limit with
//     quantity left after the walk; the rest is charged its lien and open loss on the wallet the
//     fills leave), a maker whose account holds a CROSSED position (a maker fill runs no account
//     check and the wallet is part of `E`), and a maker with another order in the market after the
//     fill (a later fill funds its silo from the same cash). Reordering, verdicts only: on an
//     opening fill set the post-fill snapshot (`post_flush_snapshot`: a side-total overflow, the
//     reduce-only replay) and the account fold now run before K9 and the tier guard, and the
//     fee-from-margin `i64` conversion and margin subtraction after the position-size bound.
//   * EXECUTION (third review): the maker's two fallbacks (a cross position, another order in the
//     market) are REPLACED by the taker's bound, and both paths now also keep a RESERVE: the
//     closing share is paid only out of `min(W − R, A, E − Σ_C MM (cross exposure), i64::MAX)`
//     less the new silo, `R` = what every order the account still has resting, in every market,
//     can draw as a maker fill (`⌈value / L⌉ + its fee`, at its limit price). For the maker, `A`
//     and `E − Σ_C MM` are the account after the fill (the other markets off a fold at `W = 0`,
//     this market from the post-fill working copy), read only when the fill can flip an isolated
//     position. A taker order that may rest a remainder still takes zero headroom. So no later
//     maker fill of a resting order — in the same walk, call or later, while the account takes no
//     action of its own — is funded worse than at 44, and the closing share never takes a wallet
//     below zero.
//   * EXECUTION (fourth review, owner decision: v45's scope narrowed): the MAKER split is 44's
//     again, exactly (`min(fee, opening_margin)`, no account read): a maker flip whose new leg is
//     too small to carry the whole fee can still be cancelled `MakerInsolvent`, as at 44. The
//     TAKER takes zero headroom (44's split) whenever its account has ANY cross exposure — a
//     position CROSSED in force, or a resting order on a market CROSSED in force — since a cross
//     close's loss and cross funding settle into the wallet; otherwise its bound is
//     `min(W − R, i64::MAX)` less the new silo (`A` and `E − Σ_C MM` are implied: with no cross
//     exposure `W − R ≤ A` and `E = W`). `R` is now O(1) per market, from the position's side
//     aggregates: `Σ ⌈(Bid + Ask) / L⌉ + ⌊(Bid + Ask) × MAX_FEE_PPM / 10^6⌋` — no order-list walk.
//     A taker order that may rest a remainder still takes zero headroom.
//   * EXECUTION (fifth review): the TAKER also takes zero headroom (44's split) whenever the
//     account has ANY armed conditional order — a fixed or `closePosition` stop / take-profit, a
//     pending or activated trailing stop — in any market at the flip (a fired stop is gated on
//     the available balance, which must still cover its fee, and is not in `R`). Read on a flip
//     only: the per-(user, market) conditional list of this market and of every market in the
//     user's index, stopping at the first non-empty one.
//   Neither golden holds a flip with a fee: both stay at their first 45 pins.
// CHAIN change: a coordinated wipe on deploy.
// ── 46 ───────────────────────────────────────────────────────────────────────────────────
// The v46 round (`docs/perpdex-v46-spec.md` v0.7, owner decisions 2026-12-15 / -20 / -21), ONE
// bump for all of it. Unlike 44 / 45 the bump lands LAST: the round's three phases changed the
// engine at 45 (re-pinning within 45 where a golden moved), so this byte alone moves both goldens
// to their 46 pins.
//   * LAYOUT: `Market` gains a LAST field, "mw" (`u64`, the window of its mark — a mirror of
//     `IndexPriceState::mark_ts`; `serde(default)` 0 = never pushed, which `addMarket` writes), so
//     every stored market blob grows. An accepted push on a market that is not halted writes it
//     with the mark, in the one `mkt` write it already made (`storage::save_mark`); a halted push
//     writes neither. No key joins any block delta.
//   * LAYOUT: `ApiKey` gains "P" (`u8`, the GRANT mask, bit 0 = TRANSFER; decode default 0x01, the
//     legacy set) and "M" (the market whitelist, ascending; empty = every market; at most 30).
//     The two are written TOGETHER and only for a scoped key, fixarray(2) → fixarray(4); a key
//     with the legacy scope `(0x01, [])` keeps its pre-v46 fixarray(2) bytes exactly (a custom
//     `Serialize`, the `lq` precedent: one value, one encoding), so every key `registerApiKey`
//     writes keeps its encoding. No new key.
//   * EXECUTION, new selectors: `addPositionMarginSigned` / `removePositionMarginSigned` /
//     `revokeApiKeySigned` (the direct calls' cores behind the shared signed preamble and sticky
//     burn; the revoke is self-only); `modifyOrders(+Signed)` (cancels, then places, in ONE batch
//     working set; a write-free STOP_ON_FAILURE pre-check; the mid samples deferred to one per
//     market, from the call's final book); `getPriceStaleness`; `registerApiKeyWithPermissions` /
//     `getApiKeyPermissions`; `rearmLiquidation(user, marketId, kind)` (admin; clears one
//     quarantine flag, judges nothing) / `getLiquidationQuarantine`.
//   * EXECUTION, the stale-price guard (a market is stale when never pushed, or the block is more
//     than 5 × `priceUpdateInterval` past its mark's window): a non-reduce-only order on a stale
//     market is refused (batch reason 38), and on ANY market for an account holding a CROSSED
//     position or book orders on a stale market that is not halted (reason 40, after `-2023`);
//     for those two an unflagged IOC / FOK / market order on the closing side, no larger than the
//     position, counts as reducing. `removePositionMargin` and a leverage raise on a stale market
//     are refused, and perp-wallet money out (`transferFromPerp(+Signed)`, `internalTransfer`
//     from PERP) under the account-wide condition. Outside a push, an ISOLATED position whose
//     mark is older than 3 intervals is passed over by the drain's sweep (no flag, no budget, no
//     deferral) and refused by `liquidate()` (`liquidate: mark price is stale`; a flagged account
//     takes the episode); a push's own sweep is exempt.
//   * EXECUTION, API keys: `registerApiKey` refuses a past expiry and stores the legacy scope (so
//     it widens a restricted slot); every signed selector that touches a market checks the key's
//     whitelist right after the burn (batch reasons 5 / 39), the two signed transfers its
//     TRANSFER bit; `revokeApiKeySigned` is never restricted.
//   * EXECUTION, `SweepBacklog` (a log, no write): a push or a drain whose sweeps leave work,
//     clear the `deferredWork` they found, stop at the 4-fault cap or pass something over at a
//     stale mark (`deferredLegs` bit 5) reports what is left, as its handler's last log (the
//     end-of-call `AccountBalanceChanged` snapshots, if any, follow it).
//   WRITE SET of existing calls: unchanged, but for "mw" on every push's `mkt` write; the new
//   refusals write nothing (the signed ones only their burn).
// Both goldens were re-timed for the guard and re-pinned within 45 (phase III, with "mw"): the
// main golden's BusinessSnapshot moved through the ONE mid-sample mechanism the spec names, the
// CrossSnapshot did not (see the notes on `GOLDEN_COMMITMENT` / `CROSS_GOLDEN_COMMITMENT`). Neither
// scenario holds a scoped key or calls a v46 selector, so this byte alone moves them to the 46
// pins; BusinessSnapshot and CrossSnapshot UNCHANGED by it.
// CHAIN change: a coordinated wipe on deploy.
// ── 47 ───────────────────────────────────────────────────────────────────────────────────
// The v47 round (`docs/perpdex-v47-attached-tpsl-spec.md`, owner decision 2026-12-27):
// take-profit / stop-loss attached to an entry order, the OKX way. ONE bump, landed LAST like 46.
//   * LAYOUT: the trigger levels `aupl` / `adnl` are raw concatenated 32-byte ids (they were
//     msgpack lists), and a level left without ids is deleted (the ordinary removal used to leave
//     one byte for ever). The trigger price lists `aupp` / `adnp` are raw 8-byte big-endian prices
//     (they were msgpack lists too), and one left without prices is deleted.
//   * LAYOUT: `Order` gains a LAST element "at", `AttachedTpsl { tp, sl, opened }`, and
//     `OrderEntry` a LAST `u8` "al" (which legs), each written only when it is not the default. An
//     order without TP/SL keeps its v46 bytes. No new key.
//   * EXECUTION, new selectors: `placeOrderWithTpsl(+Signed)` and `getOrderTpsl`. An entry with
//     TP/SL that ends — filled, cancelled or expired, in anybody's call — becomes one reduce-only
//     market conditional per trigger, for what it opened and that is still open; cancel-all (user,
//     liquidation, ADL) and `cancelMarketOrders` drop the triggers instead.
//   * EXECUTION, those conditionals: what one closes, the other is cut by, or cancelled (reason
//     14).
//   * EXECUTION, existing calls: the match that ends a position cancels the account's conditional
//     orders bound to it (reason 11) — closePosition orders, trailing stops and the conditionals
//     above — examining at most 128 conditional orders. The first two used to stay stored until
//     their trigger.
//   * EXECUTION, the walk over the trigger levels: a spent fire budget sets `Market::deferred_work`
//     only for a due order that is still there, not for one a fire of the same call has cancelled.
//   * EXECUTION, existing calls of an account with such an entry only: both open-order caps count
//     its triggers, and an isolated taker flip takes no wallet headroom (v44's fee split).
//   * EXECUTION, on its own in the same round (`docs/perpdex-v47-batch-price-spec.md`): the new
//     selector `updateIndexPrices` pushes the prices of up to 16 markets, then runs the stops of
//     all of them, then the liquidations of all of them, each step of a market under its own
//     checkpoint. No new key, no new layout, and the existing selectors keep their writes.
//   * EXECUTION, on its own in the same round (`docs/perpdex-v47-modify-order-spec.md`): the new
//     selectors `modifyOrder(+Signed)` change a resting order under its own id. No new key, no new
//     layout, and the existing selectors keep their writes.
//   * EXECUTION, on its own in the same round (`docs/perpdex-v47-level-prune-spec.md`): an order
//     that leaves the book takes its id out of its price level's FIFO (`bidl` / `askl`) in the same
//     step, so a level lists exactly its live orders. (Since version 6 a cancel lowered only the
//     count, and a match dropped the id when it got there.) The layout keeps `count`. And a match
//     that ends with the last order of a level writes no other level (it used to write the next one
//     it crosses back as it was).
//   WRITE SET of a chain that uses none of the new selectors, and where no position ends with a
//   closePosition order or a trailing stop bound to it: the v46 keys and bytes, but for the
//   trigger levels and price lists, and for the price levels: the id of a cancelled order is gone
//   from their bytes, and a match writes only the levels it takes orders from or stops in.
// The goldens hold no entry with TP/SL, and no match of theirs ends a position with a conditional
// order bound to it. The isolated one has one armed conditional, so it was re-pinned for its level
// within 46 and for its price list within 47; besides, this byte alone moves both. BusinessSnapshot
// and CrossSnapshot UNCHANGED.
// CHAIN change: a coordinated wipe on deploy.
pub(crate) const LAUNCH_COMMITMENT_VERSION: u8 = 47;

/// Computes the per-BLOCK off-trie commitment over the block's NET delta (catalog #16d).
///
/// `C_block = blake3(C_prev ‖ fork.commitment_version() ‖ Σ_sorted(key(32) ‖ len(u32 BE) ‖ value))`,
/// keys ascending. `delta` is the net block writes from [`JournalTr::take_perp_delta`] (already one
/// value per key, post-revert), so no coalescing is needed — only deterministic key-sorting (keys
/// are a total order; the HashMap is never iterated for the hash). An empty value is a deleted key,
/// framed with len 0 (same convention as the per-call path). Pure: the caller reads `C_prev` and
/// sstores the result. This commits the block's net STATE CHANGE; chained onto the previous block's
/// `C` it forms a block-granular running commitment, the off-trie analogue of the state root.
pub fn compute_block_commitment(prev: U256, fork: PerpFork, delta: &PerpDelta) -> U256 {
    let mut keys: Vec<&B256> = delta.keys().collect();
    keys.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&prev.to_be_bytes::<32>());
    hasher.update(&[fork.commitment_version()]);
    for key in keys {
        // Fold the canonical BYTES only — `decoded` never feeds the commitment (选项A), so the
        // byte-stream (and the on-trie anchor) is identical to the pre-Arc pipeline.
        let value = &delta[key].bytes;
        hasher.update(key.as_slice());
        hasher.update(&(value.len() as u32).to_be_bytes());
        hasher.update(value);
    }
    U256::from_be_bytes(*hasher.finalize().as_bytes())
}
