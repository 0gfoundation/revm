//! v46 C — **the stale-price guard's rule table** (`docs/perpdex-v46-spec.md` §5.6, §7.2 C test 1),
//! over EVERY row of the trading-status table ([`spec_table`]), so a selector cannot ship without a
//! verdict on a stale price either.
//!
//! Each row runs on a fresh [`fixture`] in fifteen cells: the market's price FRESH (its mark
//! stamped at the block clock), STALE (its mark's window `T − 85`, more than `5 × 15 s` old — and
//! more than 3 intervals, so liquidation's own rule calls it stale too) or NEVER PRICED (`mark_ts`
//! 0, Q44), times the five effective statuses of [`CELLS`] (no pause). The row's arrangement runs
//! while everything is fresh and normal; then the mark is aged, the switches are thrown and the
//! call is made through the shell, checked as [`run_cell`] checks it — an allowed call by the
//! row's own effect check, a refused one by its EXACT text, no log, a bit-identical world and no
//! write but a signed call's burn (C test 8, the write witness).
//!
//! ```text
//! rule                         fresh   stale / never priced: normal   reduce-only   halted
//! Unaffected (incl. views)     row     row                            row           row
//! StaleRefusesUnlessClosing    row     38's text                      36            17
//! StaleItem (batch, modify 1)  row     [38, accepted]                 [36, acc.]    [17, 17]
//! StaleRevertsModify (mode 0)  row     `<sel>: order item 0: …38`     36            17
//! StaleRefuses(remove margin)  row     its text                       its text      halted text
//! StaleRefusesRaise(leverage)  row     its text                       its text      halted text
//! LiquidationStale (Q48)       row     `liquidate: mark price is …`   same          halted text
//! StaleCrossLegRefuses         row     row (the fixture's stale leg is ALICE's ISOLATED long: an
//!                                      isolated leg never blocks money-out, Q40)
//! ```
//!
//! The account-wide rules (Q47's reason 40, money-out with a stale CROSS leg) need a second market
//! and a cross account; they are `risk::tests::cross_liquidation::stale_price_spec`'s.

use super::*;

/// The three prices a cell can meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Price {
    Fresh,
    Stale,
    NeverPriced,
}

const PRICES: [Price; 3] = [Price::Fresh, Price::Stale, Price::NeverPriced];

/// The STALE cell's mark window: 85 s before [`T`], on the 15 s grid — past `5 × 15` (the
/// placement guard) and past `3 × 15` (liquidation's rule).
const STALE_WINDOW: u64 = T - 85;

const E_STALE: &str = crate::trading::MARKET_PRICE_STALE_REJECT;
const E_MODIFY_STALE: &str = "modifyOrders: order item 0: placeOrder: market price is stale; only \
     reduce-only orders are accepted";
const E_MODIFY_SIGNED_STALE: &str = "modifyOrdersSigned: order item 0: placeOrder: market price is \
     stale; only reduce-only orders are accepted";
const E_REMOVE_STALE: &str = "removePositionMargin: market price is stale";
const E_LEVERAGE_STALE: &str = "setLeverage: market price is stale; leverage cannot be raised";
const E_LIQUIDATE_STALE: &str = "liquidate: mark price is stale";
const R_STALE: (u8, u8) = (0, PerpBatchReason::MarketPriceStale as u8);

/// What a stale price does to a row, on top of its trading-status rule.
#[derive(Clone, Copy, Debug)]
enum StaleRule {
    /// Nothing: the row's trading-status verdict in every cell.
    Unaffected,
    /// A new order without the reduce-only flag, not a non-resting close (Q76): 38, after the
    /// status refusals (17 / 36).
    StaleRefusesUnlessClosing,
    /// A batch (or an `ALLOW_FAILURE` modify) of `[plain, reduce-only]`: the plain item 38.
    StaleItem,
    /// A `STOP_ON_FAILURE` modify: the pre-check reverts the whole call with this text (Q49).
    StaleRevertsModify(&'static str),
    /// Refused with this text unless the market is halted (whose own text comes first, Q43).
    StaleRefuses(&'static str),
    /// A leverage RAISE (the row raises 3 → 5): refused with this text unless halted.
    StaleRefusesRaise(&'static str),
    /// `liquidate()` of an ISOLATED position at a stale mark (Q48): this text unless halted.
    LiquidationStale(&'static str),
    /// Money out of the perp wallet: refused only by a stale CROSS leg (Q40). The fixture's stale
    /// leg is ALICE's ISOLATED long, so the row's own verdict stands.
    StaleCrossLegRefuses,
}

/// **The classification**, by row name. Every name listed must be a row of [`spec_table`]
/// ([`every_selector_follows_the_stale_rule_table`] checks it), and every placement, remove,
/// leverage and liquidation row must be listed — so a new such row cannot pass as `Unaffected`.
fn stale_rule(name: &str) -> StaleRule {
    use StaleRule::*;
    match name {
        "placeOrder (plain)"
        | "placeOrderSigned (plain)"
        | "placeOrderWithTpsl"
        | "placeOrderWithTpslSigned"
        | "modifyOrder (move, plain)"
        | "modifyOrderSigned (move)"
        | "asSubAccount (placeOrder)" => StaleRefusesUnlessClosing,
        "batchPlaceOrders"
        | "batchPlaceOrdersSigned"
        | "modifyOrders (ALLOW_FAILURE)"
        | "modifyOrdersSigned (ALLOW_FAILURE)" => StaleItem,
        "modifyOrders (STOP_ON_FAILURE)" => StaleRevertsModify(E_MODIFY_STALE),
        "modifyOrdersSigned (STOP_ON_FAILURE)" => StaleRevertsModify(E_MODIFY_SIGNED_STALE),
        "removePositionMargin" | "removePositionMarginSigned" => StaleRefuses(E_REMOVE_STALE),
        "setLeverage" | "setLeverageSigned" => StaleRefusesRaise(E_LEVERAGE_STALE),
        "liquidate" => LiquidationStale(E_LIQUIDATE_STALE),
        "transferFromPerp" | "transferFromPerpSigned" | "internalTransfer" => StaleCrossLegRefuses,
        _ => Unaffected,
    }
}

/// The names [`stale_rule`] lists (kept in step with it by hand; the test below checks both
/// directions).
const LISTED: [&str; 22] = [
    "placeOrder (plain)",
    "placeOrderSigned (plain)",
    "placeOrderWithTpsl",
    "placeOrderWithTpslSigned",
    "modifyOrder (move, plain)",
    "modifyOrderSigned (move)",
    "asSubAccount (placeOrder)",
    "batchPlaceOrders",
    "batchPlaceOrdersSigned",
    "modifyOrders (ALLOW_FAILURE)",
    "modifyOrdersSigned (ALLOW_FAILURE)",
    "modifyOrders (STOP_ON_FAILURE)",
    "modifyOrdersSigned (STOP_ON_FAILURE)",
    "removePositionMargin",
    "removePositionMarginSigned",
    "setLeverage",
    "setLeverageSigned",
    "liquidate",
    "transferFromPerp",
    "transferFromPerpSigned",
    "internalTransfer",
    // A reduce-only order: listed to pin that it stays UNAFFECTED (the flag passes, Q41).
    "placeOrder (reduce-only)",
];

/// **The spec's verdict** for a row under `price` and the effective status `effective`.
fn want_stale(row: &Row, price: Price, effective: u8) -> Want {
    use StaleRule::*;
    let base = want(row.rule, effective, false);
    if price == Price::Fresh {
        return base;
    }
    let halted = effective == TRADING_STATUS_HALTED_CODE;
    let reduce_only = effective == TRADING_STATUS_REDUCE_ONLY_CODE;
    match stale_rule(row.name) {
        Unaffected | StaleCrossLegRefuses => base,
        StaleRefusesUnlessClosing if halted || reduce_only => base,
        StaleRefusesUnlessClosing => Want::Refused(E_STALE),
        StaleItem if halted || reduce_only => base,
        StaleItem => Want::Items([R_STALE, ACCEPTED]),
        StaleRevertsModify(_) if halted || reduce_only => base,
        StaleRevertsModify(text) => Want::Refused(text),
        StaleRefuses(_) | StaleRefusesRaise(_) | LiquidationStale(_) if halted => base,
        StaleRefuses(text) | StaleRefusesRaise(text) | LiquidationStale(text) => {
            Want::Refused(text)
        }
    }
}

/// Ages the test market's mark to `price` — only the window, the mark itself kept: the Q38
/// mirror is what every check reads. (A push the arrangement made keeps its `IndexPriceState`:
/// the push rows' halted checks read the frozen window there.)
fn age(ctx: &mut TestCtx, price: Price) {
    let mark = storage::load_mark_price(ctx, MARKET_ID).unwrap();
    let window = match price {
        Price::Fresh => return,
        Price::Stale => STALE_WINDOW,
        Price::NeverPriced => 0,
    };
    storage::save_mark(ctx, MARKET_ID, mark, window).unwrap();
    let staleness = getPriceStalenessCall { marketId: MARKET_ID }.abi_encode();
    let out = run_perp_dex_call(&staleness, GAS, STRANGER, U256::ZERO, true, ctx).unwrap();
    let r = getPriceStalenessCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!((r.stale, r.markTimestamp, r.maxAge), (true, window, 75), "{price:?}");
}

/// One cell: [`run_cell`]'s, with the mark aged between the arrangement and the switches.
fn run_stale_cell(row: &Row, price: Price, (market, global, how): (u8, u8, &str)) {
    let label = format!("{} | {price:?} price, {how}", row.name);
    let (mut ctx, sk) = fixture();
    let act = (row.arrange)(&mut ctx, &sk);
    assert_eq!(act.input[..4], row.selector, "[{label}] the call is not the row's selector");
    age(&mut ctx, price);
    throw(&mut ctx, market, global, false);
    let effective = market.max(global);
    let is_view = matches!(row.rule, Rule::View);

    let _ = JournalTr::take_logs(ctx.journal_mut());
    let before = world(&mut ctx);
    let w0 = writes(&mut ctx);
    let out = run_perp_dex_call(&act.input, GAS, act.caller, U256::ZERO, is_view, &mut ctx)
        .unwrap_or_else(|e| panic!("[{label}] hard failure: {e:?}"));
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let wrote = writes(&mut ctx) - w0;

    match want_stale(row, price, effective) {
        Want::Refused(text) => {
            assert!(out.reverted, "[{label}] expected the refusal `{text}`, the call succeeded");
            assert_eq!(reason(&out), text, "[{label}]");
            assert!(logs.is_empty(), "[{label}] a refusal logged");
            assert!(world(&mut ctx) == before, "[{label}] a refusal moved stored state");
            match act.burns {
                // A move is refused with the order taken out, and rolled back (`world` above).
                None if row.name.starts_with("modifyOrder (move") => {}
                None => assert_eq!(wrote, 0, "[{label}] a refusal wrote"),
                Some(hash) => assert!(
                    storage::is_signature_seen(&mut ctx, &hash).unwrap(),
                    "[{label}] the refused signature was not spent"
                ),
            }
        }
        Want::Ok => {
            assert!(!out.reverted, "[{label}] expected success, got `{}`", reason(&out));
            let done = Done { ret: &out.bytes, logs: &logs, writes: wrote, effective };
            match &act.then {
                Some(check) => check(&mut ctx, &done),
                None => assert!(is_view, "[{label}] an allowed row must check its effect"),
            }
        }
        Want::Items(items) => {
            assert!(!out.reverted, "[{label}] the batch reverted: {}", reason(&out));
            let got = if matches!(row.rule, Rule::Modify(_)) {
                modify_verdicts(&out.bytes)
            } else {
                verdicts(&out.bytes)
            };
            assert_eq!(got, items.to_vec(), "[{label}] the per-item verdicts");
            let done = Done { ret: &out.bytes, logs: &logs, writes: wrote, effective };
            let check = act.then.as_ref().unwrap_or_else(|| panic!("[{label}] no effect check"));
            check(&mut ctx, &done);
        }
    }
    // A normal push makes the price fresh again, in the same block (Q39); a halted one does not
    // touch the mark's window (Q43).
    if matches!(row.rule, Rule::OraclePush | Rule::BookPush) && price != Price::Fresh {
        let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        let fresh = !crate::risk::price_is_stale(&market, T);
        assert_eq!(fresh, effective != TRADING_STATUS_HALTED_CODE, "[{label}] after the push");
    }
}

/// **§7.2 C test 1 / 8: every selector × {fresh, stale, never priced} × every effective status**,
/// allowed or refused with the exact text, a refusal write-free (a signed one: only its burn).
#[test]
fn every_selector_follows_the_stale_rule_table() {
    let table = spec_table();
    let names: BTreeSet<&str> = table.iter().map(|r| r.name).collect();
    for name in LISTED {
        assert!(names.contains(name), "the stale table names `{name}`, which is not a row");
    }
    for row in &table {
        let listed = LISTED.contains(&row.name);
        assert_eq!(
            listed,
            !matches!(stale_rule(row.name), StaleRule::Unaffected)
                || row.name == "placeOrder (reduce-only)",
            "{}: LISTED and `stale_rule` disagree",
            row.name
        );
        // A placement row, or a row the halt refuses with a remove / leverage / liquidation text,
        // must be classified — never `Unaffected` by default.
        let must = matches!(row.rule, Rule::PlainOrder | Rule::BatchPlace | Rule::Modify(_))
            || matches!(
                row.rule,
                Rule::HaltRefuses(t) if t == E_REMOVE_HALTED
                    || t == E_LEVERAGE_HALTED
                    || t == E_LIQUIDATE_HALTED
            );
        assert!(!must || listed, "{}: unclassified for the stale price", row.name);
    }
    for row in &table {
        for price in PRICES {
            for cell in CELLS {
                run_stale_cell(row, price, cell);
            }
        }
    }
}
