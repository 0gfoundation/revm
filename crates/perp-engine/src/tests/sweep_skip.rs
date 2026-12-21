//! T4 on the standalone host: what a liquidation candidate's PRE-CHECKPOINT failure becomes
//! (amendment A3), and which candidates open a checkpoint at all.
//!
//! * a node-local storage error reading the candidate (`host::db_err`, `Fatal`) is NEVER a skip:
//!   the tick fails and the handler discards it (T4 P0) — a skip there would fork the state;
//! * a `Reject` there (a blob that does not decode) is a pre-checkpoint skip: no flag, no budget,
//!   no deferral, `SweepItemSkipped(quarantined = false)`, re-reported every pass;
//! * only a candidate that will write opens a checkpoint;
//! * an ADL holder whose own record does not decode — an ISOLATED one's position, a CROSSED one's
//!   account or cross legs, read by the ranking, or an ISOLATED winner's account, first read by
//!   the fill — is ineligible, never a fault of the candidates whose rest reaches ADL (amendment
//!   A4);
//! * a stranded resting order whose own record does not decode is that order's out-of-band expiry
//!   skip (amendment A5), not the tick's.
//!
//! The failpoint host is `undo_backstop`'s [`Faulty`], restricted to one key.

use alloy_sol_types::{SolCall, SolEvent};
use primitives::{address, Address, Log, U256};

use super::undo_backstop::{Faulty, Kind};
use crate::{
    fault::FAULT_REASON,
    host::{InMemoryHost, PerpHost},
    interface::IPerpDex::{updateIndexPriceCall, Liquidation, SweepItemSkipped},
    run_perp_dex_call, storage,
    types::{AccountUpdateReason, MarginTiers, MarginType, Market, PerpPosition, UserAccount},
    PerpError, PerpOutput,
};

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const MAKER: Address = address!("3333333333333333333333333333333333333333");
/// The victim: first in the registry.
const VICTIM: Address = address!("0101010101010101010101010101010101010101");
const OTHERS: [Address; 2] = [
    address!("0202020202020202020202020202020202020202"),
    address!("0303030303030303030303030303030303030303"),
];
const M: u64 = 1;
const GAS: u64 = 30_000_000;
const T0: u64 = 1_700_000_010;

fn market() -> Market {
    Market {
        market_id: M,
        base_decimals: 0,
        price_decimals: 2,
        tick_size: 1,
        step_size: 1,
        min_quantity: 1,
        max_quantity: 1_000_000,
        max_price: 100_000_000,
        price_update_interval: 15,
        status: 0,
        funding_interval: 0,
        interest_rate: 0,
        liquidation_fee_rate_bps: 0,
        // ≥ 100%: no band, no out-of-band expiry.
        price_band_bps: 10_000,
        mark_price: 10_000,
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

fn seed(h: &mut InMemoryHost, user: Address, amount: i64, wallet: i128, margin_type: MarginType) {
    let a = UserAccount { perp_wallet_balance: wallet, ..UserAccount::default() };
    storage::save_account(h, user, a, AccountUpdateReason::Adjustment).unwrap();
    // The margin type first, on the flat record (its own route), then the position.
    let mut flat = storage::load_position(h, user, M).unwrap();
    flat.margin_type = margin_type.code();
    storage::save_position_margin_type_only(h, user, M, flat).unwrap();
    let isolated = margin_type == MarginType::Isolated;
    storage::save_position(
        h,
        user,
        M,
        &PerpPosition {
            amount,
            // $100 entry.
            v_quote_balance: -amount * 100_000_000,
            // 5x silo (an ISOLATED position only).
            margin: if isolated { amount.abs() * 20_000_000 } else { 0 },
            leverage: 5,
            margin_type: margin_type.code(),
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
}

/// VICTIM and OTHERS: ISOLATED 5x longs of 10 at $100, in that registry order; MAKER bids 40 @
/// $84 (the book absorbs every close, so no ADL ranking reads the victim). Mark $100, every blob
/// COMMITTED (the next block's reads are cold).
fn world() -> InMemoryHost {
    let mut h = InMemoryHost::new(T0);
    storage::save_admin(&mut h, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut h, ADMIN).unwrap();
    crate::tests::save_live_market(&mut h, &market()).unwrap();
    for u in std::iter::once(VICTIM).chain(OTHERS) {
        seed(&mut h, u, 10, 0, MarginType::Isolated);
    }
    let a = UserAccount { perp_wallet_balance: 1_000_000_000_000, ..UserAccount::default() };
    storage::save_account(&mut h, MAKER, a, AccountUpdateReason::Adjustment).unwrap();
    h.commit_tx();
    let bid = crate::interface::IPerpDex::placeOrderCall {
        marketId: M,
        side: 0,
        price: 8_400,
        quantity: 40,
        orderType: 0,
        tif: 0,
        clientOrderId: Default::default(),
        flags: 0,
    }
    .abi_encode();
    let out = run_perp_dex_call(&bid, GAS, MAKER, U256::ZERO, false, &mut h).unwrap();
    assert!(!out.reverted);
    h.end_block();
    h
}

/// The oracle tick to `price` (the mark follows the index exactly here), stamped `ts`.
fn tick_input(price: u64, ts: u64) -> Vec<u8> {
    updateIndexPriceCall { marketId: M, indexPrice: price, timestamp: ts }.abi_encode()
}

fn tick<H: PerpHost>(h: &mut H, price: u64, ts: u64) -> Result<PerpOutput, PerpError> {
    run_perp_dex_call(&tick_input(price, ts), GAS, ADMIN, U256::ZERO, false, h)
}

fn evs<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter().filter_map(|l| E::decode_log_data(&l.data).ok()).collect()
}

fn print(h: &InMemoryHost) -> (Vec<(primitives::B256, Vec<u8>)>, usize) {
    let mut d: Vec<_> = h.clone().end_block().into_iter().map(|(k, e)| (k, e.bytes)).collect();
    d.sort();
    (d, h.logs.len())
}

/// A storage error reading the candidate's position in the PROBE is a node fault: `Fatal`, never
/// a skip — the tick fails whole, nothing is counted, and the discarded transaction leaves nothing.
#[test]
fn a_storage_error_in_a_liquidation_probe_is_fatal_not_a_skip() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let mut h = world();
    h.now = T0 + 15;
    let pre = print(&h);
    let (n0, _, _) = crate::sweep_skip::last_perp_sweep_skip();
    let key = perp_core::keys::position_key(VICTIM, M);
    let mut f = Faulty::new(h, 1, Kind::Fatal).only(key);
    let r = tick(&mut f, 8_500, T0 + 15);
    assert!(f.tripped(), "the probe read the victim's position");
    assert!(matches!(r, Err(PerpError::Fatal(_))), "{r:?}");
    assert_eq!(crate::sweep_skip::last_perp_sweep_skip().0, n0, "a Fatal is never a skip");
    let mut h = f.inner;
    h.discard_tx();
    assert_eq!(print(&h), pre, "the discarded tick left a trace");
}

/// A `Reject` reading the candidate's position in the PROBE (a blob that does not decode) is a
/// pre-checkpoint skip (A3): one `SweepItemSkipped(quarantined = false)`, no flag, nothing of the
/// victim moved, the other candidates liquidated as if it were absent, no deferral.
#[test]
fn a_decode_error_in_a_liquidation_probe_is_a_probe_skip() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut h = world();
    h.now = T0 + 15;
    let key = perp_core::keys::position_key(VICTIM, M);
    let n = h.logs.len();
    let mut f = Faulty::new(h, 1, Kind::Reject).only(key);
    let out = tick(&mut f, 8_500, T0 + 15).unwrap();
    assert!(f.tripped() && !out.reverted);
    let mut h = f.inner;
    h.commit_tx();
    let logs = h.logs[n..].to_vec();
    let s = evs::<SweepItemSkipped>(&logs);
    assert_eq!(s.len(), 1);
    assert_eq!(
        (s[0].user, s[0].marketId, s[0].itemId.0, s[0].kind, s[0].quarantined, s[0].reason.as_str()),
        (VICTIM, M, [0u8; 32], 0, false, FAULT_REASON)
    );
    let v = storage::load_position(&mut h, VICTIM, M).unwrap();
    assert_eq!((v.amount, v.liq_quarantined), (10, false), "untouched, unflagged");
    for u in OTHERS {
        assert_eq!(storage::load_position(&mut h, u, M).unwrap().amount, 0, "{u} liquidated");
    }
    assert_eq!(evs::<Liquidation>(&logs).len(), 2);
    assert_eq!(storage::load_market(&mut h, M).unwrap().unwrap().deferred_work, 0);
}

/// A corrupt position blob is skipped — without a flag (it cannot carry one), a budget charge or a
/// deferral — and reported again on every pass.
#[test]
fn a_corrupt_position_blob_is_skipped_every_pass_without_budget() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut h = world();
    h.committed.insert(perp_core::keys::position_key(VICTIM, M), (vec![0xc1], None));
    for (pass, price) in [(1u64, 8_500u64), (2, 8_400)] {
        let ts = T0 + 15 * pass;
        h.now = ts;
        let n = h.logs.len();
        let out = tick(&mut h, price, ts).unwrap();
        assert!(!out.reverted, "pass {pass}");
        h.end_block();
        let s = evs::<SweepItemSkipped>(&h.logs[n..]);
        assert_eq!(s.len(), 1, "pass {pass}");
        assert_eq!((s[0].user, s[0].kind, s[0].quarantined), (VICTIM, 0, false), "pass {pass}");
        assert!(s[0].reason.contains("decode"), "pass {pass}: {}", s[0].reason);
        assert_eq!(
            h.committed.get(&perp_core::keys::position_key(VICTIM, M)).map(|(b, _)| b.clone()),
            Some(vec![0xc1]),
            "pass {pass}: nothing written to it"
        );
        assert_eq!(storage::load_market(&mut h, M).unwrap().unwrap().deferred_work, 0);
    }
    for u in OTHERS {
        assert_eq!(storage::load_position(&mut h, u, M).unwrap().amount, 0);
    }
}

/// Only a candidate that will WRITE opens a checkpoint: one underwater ISOLATED candidate among 9
/// healthy ISOLATED and 3 healthy CROSSED ones — the tick opens exactly two (the call shell's and
/// that candidate's).
#[test]
fn only_candidates_that_will_write_open_a_checkpoint() {
    let _gate = crate::margin::margin_type::test_gate::enable();
    let mut h = InMemoryHost::new(T0);
    storage::save_admin(&mut h, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut h, ADMIN).unwrap();
    crate::tests::save_live_market(&mut h, &market()).unwrap();
    seed(&mut h, VICTIM, 10, 0, MarginType::Isolated);
    for i in 0..9u8 {
        // Shorts: in profit at the lower mark.
        seed(&mut h, Address::from([0x40 + i; 20]), -1, 0, MarginType::Isolated);
    }
    for i in 0..3u8 {
        seed(&mut h, Address::from([0x70 + i; 20]), 1, 1_000_000_000_000, MarginType::Crossed);
    }
    let a = UserAccount { perp_wallet_balance: 1_000_000_000_000, ..UserAccount::default() };
    storage::save_account(&mut h, MAKER, a, AccountUpdateReason::Adjustment).unwrap();
    h.end_block();
    h.now = T0 + 15;

    let mut f = Faulty::passive(h);
    let out = tick(&mut f, 8_500, T0 + 15).unwrap();
    assert!(!out.reverted);
    let logs = f.inner.logs.clone();
    assert_eq!(evs::<Liquidation>(&logs).len(), 1, "the victim, and only it");
    assert_eq!(f.checkpoints, 2, "the shell's and the one liquidatable candidate's");
}

/// The A4 world: OTHERS — ISOLATED 5x longs of 10 at $100 with no book, so at $85 their whole
/// rest reaches ADL — and two profitable shorts of 20, each able to absorb both: `corrupt`, held
/// `margin_type`, and the ISOLATED whale. Every blob committed; then the blob `corrupt_key` names is
/// replaced by one that does not decode, and the tick to $85 runs. Returns the host (block ended)
/// and the tick's logs.
fn adl_holder_tick(
    corrupt: Address,
    margin_type: MarginType,
    corrupt_key: primitives::B256,
) -> (InMemoryHost, Vec<Log>) {
    let whale = address!("0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e");
    let mut h = InMemoryHost::new(T0);
    storage::save_admin(&mut h, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut h, ADMIN).unwrap();
    crate::tests::save_live_market(&mut h, &market()).unwrap();
    for u in OTHERS {
        seed(&mut h, u, 10, 0, MarginType::Isolated);
    }
    // A CROSSED holder's account carries its equity ($1,000 wallet); an ISOLATED one's, its silo.
    let wallet = if margin_type == MarginType::Crossed { 1_000_000_000 } else { 0 };
    seed(&mut h, corrupt, -20, wallet, margin_type);
    seed(&mut h, whale, -20, 0, MarginType::Isolated);
    h.end_block();
    assert!(h.committed.contains_key(&corrupt_key), "the corrupted blob exists");
    h.committed.insert(corrupt_key, (vec![0xc1], None));
    h.now = T0 + 15;

    let n = h.logs.len();
    let out = tick(&mut h, 8_500, T0 + 15).unwrap();
    assert!(!out.reverted);
    h.end_block();
    let logs = h.logs[n..].to_vec();
    for u in OTHERS {
        let p = storage::load_position(&mut h, u, M).unwrap();
        assert_eq!((p.amount, p.liq_quarantined), (0, false), "{u} liquidated, not quarantined");
    }
    let adl = evs::<crate::interface::IPerpDex::Adl>(&logs);
    assert_eq!(adl.len(), 2, "one fill per candidate");
    let winners: Vec<Address> = adl.iter().map(|a| a.adlUser).collect();
    assert_eq!(winners, [whale, whale], "against the whale only");
    (h, logs)
}

/// **A4.** One holder whose position does not decode does not poison ADL: the candidates whose rest
/// reaches ADL pass it over (it is ineligible, not an `Err` after their writes) and are liquidated
/// against the other holder — none is quarantined. Its own candidacy is a probe skip.
#[test]
fn a_corrupt_adl_holder_does_not_quarantine_the_candidates_that_rank_it() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let corrupt = address!("0909090909090909090909090909090909090909");
    let key = perp_core::keys::position_key(corrupt, M);
    let (_, logs) = adl_holder_tick(corrupt, MarginType::Isolated, key);
    let s = evs::<SweepItemSkipped>(&logs);
    assert_eq!(s.len(), 1, "only the corrupt holder's own candidacy");
    assert_eq!((s[0].user, s[0].kind, s[0].quarantined), (corrupt, 0, false));
}

/// **A4, the fill loop.** An ISOLATED holder's ACCOUNT is not read by the ranking (its position is
/// its equity) but by the fill — after the candidate's writes. One that does not decode makes the
/// holder ineligible there too: the candidates are filled against the next holder, none is
/// quarantined, and nothing is skipped (the holder's own isolated candidacy never reads its
/// account).
#[test]
fn an_isolated_adl_winner_whose_account_does_not_decode_is_passed_over_in_the_fill() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let corrupt = address!("0909090909090909090909090909090909090909");
    let key = perp_core::keys::account_key(corrupt);
    let (mut h, logs) = adl_holder_tick(corrupt, MarginType::Isolated, key);
    assert!(evs::<SweepItemSkipped>(&logs).is_empty(), "nothing skipped");
    let p = storage::load_position(&mut h, corrupt, M).unwrap();
    assert_eq!((p.amount, p.liq_quarantined), (-20, false), "the corrupt holder is untouched");
}

/// **A4, a CROSSED holder.** The ranking reads a CROSSED holder's account (its quarantine) and its
/// total health (the cross-leg blob, the legs' markets). Either not decoding makes the holder
/// ineligible: the candidates are filled against the other holder and none is quarantined; the
/// holder's own candidacy is a kind-1 probe skip (its account, or its health check).
#[test]
fn a_corrupt_cross_adl_holder_does_not_quarantine_the_candidates_that_rank_it() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let corrupt = address!("0909090909090909090909090909090909090909");
    for (what, key) in [
        ("account", perp_core::keys::account_key(corrupt)),
        ("cross legs", perp_core::keys::cross_legs_key(corrupt)),
    ] {
        let (mut h, logs) = adl_holder_tick(corrupt, MarginType::Crossed, key);
        let s = evs::<SweepItemSkipped>(&logs);
        assert_eq!(s.len(), 1, "{what}: only the corrupt holder's own candidacy");
        assert_eq!(
            (s[0].user, s[0].kind, s[0].quarantined),
            (corrupt, crate::sweep_skip::SkipKind::CrossLiquidation as u8, false),
            "{what}"
        );
        let p = storage::load_position(&mut h, corrupt, M).unwrap();
        assert_eq!(p.amount, -20, "{what}: the corrupt holder is untouched");
    }
}

/// A5: a stranded order whose own record does not decode is THAT order's expiry skip — with `user`
/// ZERO, the record being what names the owner — re-reported every pass; the tick stands, the
/// order's level and the price index do not move, and no deferral is reported.
#[test]
fn an_undecodable_stranded_order_is_its_own_expiry_skip() {
    use crate::interface::IPerpDex::{placeOrderCall, OrderCancelled};
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut h = InMemoryHost::new(T0);
    storage::save_admin(&mut h, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut h, ADMIN).unwrap();
    // ±10%: the out-of-band expiry runs.
    crate::tests::save_live_market(&mut h, &Market { price_band_bps: 1_000, ..market() }).unwrap();
    let a = UserAccount { perp_wallet_balance: 1_000_000_000_000, ..UserAccount::default() };
    storage::save_account(&mut h, MAKER, a, AccountUpdateReason::Adjustment).unwrap();
    h.commit_tx();
    // An ask at $95, in band at the $100 mark.
    let ask = placeOrderCall {
        marketId: M,
        side: 1,
        price: 9_500,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: Default::default(),
        flags: 0,
    }
    .abi_encode();
    let out = run_perp_dex_call(&ask, GAS, MAKER, U256::ZERO, false, &mut h).unwrap();
    assert!(!out.reverted);
    let id: [u8; 32] = out.bytes[..32].try_into().unwrap();
    h.end_block();
    h.committed.insert(perp_core::keys::order_key(&id), (vec![0xc1], None));
    let (n0, _, _) = crate::sweep_skip::last_perp_sweep_skip();

    for pass in 1u64..=2 {
        // $150: the $95 ask is far below the band.
        let ts = T0 + 15 * pass;
        h.now = ts;
        let n = h.logs.len();
        let out = tick(&mut h, 15_000, ts).unwrap();
        assert!(!out.reverted, "pass {pass}: the tick stands");
        h.commit_tx();
        let logs = h.logs[n..].to_vec();
        let s = evs::<SweepItemSkipped>(&logs);
        assert_eq!(s.len(), 1, "pass {pass}");
        assert_eq!(
            (s[0].user, s[0].marketId, s[0].itemId.0, s[0].kind, s[0].quarantined),
            (Address::ZERO, M, id, crate::sweep_skip::SkipKind::BandExpiry as u8, false),
            "pass {pass}: the owner is unknown"
        );
        assert_eq!(s[0].reason, "msgpack decode error");
        assert!(evs::<OrderCancelled>(&logs).is_empty(), "pass {pass}");
        assert_eq!(storage::load_ask_prices(&mut h, M).unwrap(), vec![9_500], "pass {pass}");
        assert_eq!(storage::load_ask_count(&mut h, M, 9_500).unwrap(), 1, "pass {pass}");
        assert_eq!(storage::load_market(&mut h, M).unwrap().unwrap().deferred_work, 0);
        assert_eq!(crate::sweep_skip::last_perp_sweep_skip().0, n0 + pass);
        h.end_block();
    }
}
