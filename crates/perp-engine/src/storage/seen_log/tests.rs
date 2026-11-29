//! The seen log (`storage::seen_log`): its red→green vehicles against the per-bucket index it
//! replaced, its codecs, write shapes, GC timing and budget, sticky rollback on both hosts, the
//! property test against a reference model, and its failure modes.

use super::*;
use crate::{host::InMemoryHost, interface::IPerpDex::cancelOrderSignedCall, storage, types::ApiKey};
use alloy_sol_types::{SolCall, SolError};
use ed25519_dalek::{Signer, SigningKey};
use primitives::{keccak256, Address, B256, U256};
use std::collections::BTreeSet;

const W: u64 = SEEN_BUCKET_WIDTH_SECS;
const R: u64 = SEEN_RETENTION_BUCKETS;
const P: u64 = SEEN_LOG_PAGE_CAP as u64;
const KE: u64 = SEEN_GC_ENTRIES_PER_CALL as u64;
const G: u64 = SEEN_GC_PAGES_PER_CALL as u64;

const ALICE: Address = Address::repeat_byte(0xA1);
const RELAYER: Address = Address::repeat_byte(0xB0);

/// The seen markers in a host's committed store (call after `end_block`).
fn markers(h: &InMemoryHost) -> BTreeSet<B256> {
    h.committed.keys().filter(|k| &k.0[..4] == b"seen").copied().collect()
}

/// A standalone host with ALICE's ed25519 key registered, the block ended.
fn signed_host(now: u64) -> (InMemoryHost, SigningKey) {
    let sk = SigningKey::from_bytes(&[0x42u8; 32]);
    let mut h = InMemoryHost::new(now);
    storage::save_api_key(&mut h, ALICE, 0, ApiKey { pubkey: sk.verifying_key().to_bytes(), expiry: 0 })
        .unwrap();
    h.end_block();
    (h, sk)
}

/// One `cancelOrderSigned` of an order that does not exist, signed for the host's clock and sent by
/// a relayer as its own transaction: `(output, revert reason, keccak256(signature))`.
fn signed_cancel_out(
    h: &mut InMemoryHost,
    sk: &SigningKey,
    salt: u64,
) -> (crate::PerpOutput, String, [u8; 32]) {
    use crate::account::signing::{put, write_signed_header};
    let mut oid = [0x77u8; 32];
    oid[..8].copy_from_slice(&salt.to_be_bytes());
    let ts = h.now;
    let mut msg = [0u8; 102];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_cancel", h.chain_id);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, &oid);
    c = put(&mut msg, c, &1u64.to_be_bytes());
    c = put(&mut msg, c, &ts.to_be_bytes());
    c = put(&mut msg, c, &60u64.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, msg.len());
    let sig = sk.sign(&msg).to_bytes();
    let input = cancelOrderSignedCall {
        account: ALICE,
        orderId: oid.into(),
        marketId: 1,
        timestamp: ts,
        recvWindow: 60,
        keyId: 0,
        signature: sig.to_vec().into(),
    }
    .abi_encode();
    let out = crate::run_perp_dex_call(&input, 30_000_000, RELAYER, U256::ZERO, false, h).unwrap();
    let reason =
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap_or_default();
    h.commit_tx();
    (out, reason, keccak256(sig).0)
}

/// [`signed_cancel_out`] that must be refused AFTER its burn (the order does not exist), as its own
/// block. Returns its marker key.
fn signed_cancel(h: &mut InMemoryHost, sk: &SigningKey, salt: u64) -> B256 {
    let (out, reason, hash) = signed_cancel_out(h, sk, salt);
    assert!(out.reverted && !reason.contains("duplicate") && !reason.contains("INVARIANT"), "{reason}");
    h.end_block();
    seen_sig_key(&hash)
}

/// The replay guard's share of a block delta: Σ (36 + len) over its keys.
fn guard_bytes(delta: &context_interface::journaled_state::PerpDelta) -> u64 {
    delta
        .iter()
        .filter(|(k, _)| keys::is_replay_guard_key(k))
        .map(|(_, e)| 36 + e.bytes.len() as u64)
        .sum()
}

// ── Red → green vehicles (both FAIL on the per-bucket index the seen log replaced) ──────────────

/// T6: signed calls whose block clocks are more than R buckets apart (odd offsets, so no call lands
/// exactly R buckets after another), then calls at a far-future clock: only the markers still
/// inside a recv window may remain. The per-bucket index dropped only the ONE bucket exactly R
/// behind the clock, so every skipped bucket's markers leaked until a wipe.
#[test]
fn sparse_signed_calls_leak_nothing() {
    let t0 = 1_700_000_000u64;
    let (mut h, sk) = signed_host(t0);
    for i in 0..6u64 {
        h.now = t0 + i * (7 * W + 3);
        let m = signed_cancel(&mut h, &sk, i);
        assert_eq!(markers(&h), BTreeSet::from([m]), "after sparse call {i} at {}", h.now);
    }
    h.now += 1_000_000;
    let live: BTreeSet<B256> = (0..3).map(|i| signed_cancel(&mut h, &sk, 100 + i)).collect();
    assert_eq!(markers(&h), live, "only the far-future calls' markers may remain");
    // …and nothing else of the guard: their one page and the meta.
    let guard = h.committed.keys().filter(|k| keys::is_replay_guard_key(k)).count();
    assert_eq!(guard, live.len() + 2, "orphan replay-guard keys remain");
}

/// T7: 50 blocks per second of block clock, k = 10 signed burns per block, for 8 buckets (the GC
/// collects from bucket 6 on): every block's replay-guard delta stays O(k) — its markers, at most
/// K_e deletes and G page deletes per call, the pages its burns touched and the meta. The
/// per-bucket index re-wrote its whole bucket on every burn, so the delta grew with the bucket
/// (~0.3 KB more per block at this k).
#[test]
fn per_block_replay_guard_bytes_do_not_grow_with_the_bucket() {
    const K: u64 = 10;
    let bound = 37 * K + 36 * KE * K + 36 * G * K + (K.div_ceil(P) + 1) * (44 + 28 * P) + 72;
    let t0 = 1_700_000_010u64 - 1_700_000_010 % W;
    let mut h = InMemoryHost::new(t0);
    let (mut i, mut deleted) = (0u64, 0u64);
    for b in 0..8 * W * 50 {
        h.now = t0 + b / 50;
        for _ in 0..K {
            i += 1;
            let sig = keccak256(i.to_be_bytes()).0;
            let now = h.now;
            mark_signature_seen(&mut h, &sig, now).unwrap();
            gc_seen_buckets(&mut h).unwrap();
            h.commit_tx();
        }
        let delta = h.end_block();
        deleted += delta.iter().filter(|(k, e)| &k.0[..4] == b"seen" && e.bytes.is_empty()).count() as u64;
        let bytes = guard_bytes(&delta);
        assert!(bytes <= bound, "block {b} (clock {}): {bytes} replay-guard bytes > {bound}", h.now);
    }
    assert!(deleted > 0, "the GC never ran: the bound was never tested with deletes");
}

// ── Failure modes ─────────────────────────────────────────────────────────────────────────────

/// Burns `n` signatures (`salt`-derived hashes) at the host's clock, each its own transaction.
fn burn_n(h: &mut InMemoryHost, salt: u64, n: u64) -> Vec<[u8; 32]> {
    (0..n)
        .map(|i| {
            let sig = keccak256((salt << 32 | i).to_be_bytes()).0;
            let now = h.now;
            mark_signature_seen(h, &sig, now).unwrap();
            h.commit_tx();
            sig
        })
        .collect()
}


/// A corrupt meta (an engine bug: the codec is fixed-size) is an `[INVARIANT]` reject of the mark
/// BEFORE its burn: no write, nothing burned. Through the shell the signed call is refused
/// write-clean, and the very same signature goes through once the meta is sound again.
#[test]
fn a_corrupt_meta_is_refused_before_the_burn() {
    let t0 = 1_700_000_000u64;
    let (mut h, sk) = signed_host(t0);
    let head_after_next = SeenLogMeta { head: 2, next: 1, ..Default::default() }.encode();
    for bad in [vec![0u8; META_LEN - 1], vec![0u8; META_LEN + 1], head_after_next] {
        h.perp_store_sticky(seen_log_meta_key(), bad.clone());
        h.commit_tx();
        let (w0, sig) = (h.perp_write_count(), [0x5au8; 32]);
        let e = mark_signature_seen(&mut h, &sig, t0).unwrap_err();
        assert_eq!(e, PerpError::Reject("[INVARIANT] seen log: corrupt meta".into()), "{bad:?}");
        assert_eq!(h.perp_write_count(), w0, "the refused mark wrote");
        assert!(!is_signature_seen(&mut h, &sig).unwrap(), "the refused mark burned");
        assert!(gc_seen_buckets(&mut h).is_err(), "the GC reads the same meta");

        let (out, reason, hash) = signed_cancel_out(&mut h, &sk, 7);
        assert!(out.reverted, "a signed call over a corrupt meta succeeded");
        assert_eq!(reason, "[INVARIANT] seen log: corrupt meta");
        assert_eq!(h.perp_write_count(), w0, "the refused signed call wrote");
        assert!(!is_signature_seen(&mut h, &hash).unwrap(), "the refused signed call burned");
    }
    h.perp_store_sticky(seen_log_meta_key(), Vec::new());
    h.commit_tx();
    let marker = signed_cancel(&mut h, &sk, 7);
    assert!(markers(&h).contains(&marker), "burned once the meta was sound");
}

/// A corrupt OPEN tail page is refused the same way, pre-burn — but only while the clock's bucket
/// still appends to it: the next bucket's mark rolls to a fresh page and never reads it, and the
/// GC later skips it (deleted without its markers, counted node-locally).
#[test]
fn a_corrupt_open_tail_page_is_refused_until_the_tail_rolls() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let t0 = 1_700_000_010u64 - 1_700_000_010 % W;
    let mut h = InMemoryHost::new(t0);
    let leaked = burn_n(&mut h, 1, 3);
    h.perp_store_sticky(seen_log_page_key(0), vec![0u8; PAGE_HDR + SUFFIX + 1]);
    h.end_block();

    let (w0, sig) = (h.perp_write_count(), [0x6bu8; 32]);
    let e = mark_signature_seen(&mut h, &sig, t0).unwrap_err();
    assert_eq!(e, PerpError::Reject("[INVARIANT] seen log: corrupt page".into()));
    assert_eq!(h.perp_write_count(), w0, "the refused mark wrote");
    assert!(!is_signature_seen(&mut h, &sig).unwrap());

    h.now = t0 + W; // the next bucket: the tail rolls past the corrupt page
    let now = h.now;
    mark_signature_seen(&mut h, &sig, now).unwrap();
    h.end_block();
    assert_eq!(load_meta(&mut h).unwrap(), SeenLogMeta { head: 0, next: 2, tail_bucket: now / W, ..Default::default() });

    let (n0, _) = last_perp_seen_log_corrupt_page();
    h.now = t0 + (1 + R) * W; // page 1 collectible too
    {
        let _allow = allow_corrupt_seen_log_page();
        gc_seen_buckets(&mut h).unwrap();
    }
    h.end_block();
    assert_eq!(last_perp_seen_log_corrupt_page(), (n0 + 1, 0), "the skip is counted, page 0");
    assert_eq!(load_meta(&mut h).unwrap(), SeenLogMeta::default(), "both pages consumed: empty");
    assert!(h.committed.get(&seen_log_page_key(0)).is_none(), "the corrupt page is deleted");
    // Page 0's markers leaked (bounded, never a replay); page 1's was collected.
    let left: BTreeSet<B256> = leaked.iter().map(seen_sig_key).collect();
    assert_eq!(markers(&h), left);
}

/// P2: one corrupt page at the head never stalls the GC for everything behind it. Forty burns fill
/// pages 0 (32) and 1 (8); page 0 is corrupted. Far past retention, signed calls drain everything
/// but page 0's 32 markers (the bounded leak) and the newest calls' own.
#[test]
fn the_gc_skips_a_corrupt_head_page_without_stalling() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = allow_corrupt_seen_log_page();
    let t0 = 1_700_000_010u64 - 1_700_000_010 % W;
    let mut h = InMemoryHost::new(t0);
    let first = burn_n(&mut h, 2, 40);
    h.perp_store_sticky(seen_log_page_key(0), vec![0u8; 37]);
    h.end_block();
    let (n0, _) = last_perp_seen_log_corrupt_page();

    h.now = t0 + 200;
    let mut live = Vec::new();
    for i in 0..12u64 {
        let sig = keccak256((3u64 << 32 | i).to_be_bytes()).0;
        let now = h.now;
        mark_signature_seen(&mut h, &sig, now).unwrap();
        gc_seen_buckets(&mut h).unwrap();
        h.end_block();
        live.push(sig);
    }
    assert_eq!(last_perp_seen_log_corrupt_page(), (n0 + 1, 0), "skipped once, page 0");
    let want: BTreeSet<B256> =
        first[..32].iter().chain(&live).map(seen_sig_key).collect();
    assert_eq!(markers(&h), want, "page 1 was collected behind the corrupt page 0");
}

/// Under `cfg(test)` a corrupt-page skip is STRICT unless the thread opts in (the `sweep_skip`
/// rule): it panics, after counting.
#[test]
fn without_the_opt_out_a_corrupt_page_skip_panics_in_tests() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let t0 = 1_700_000_010u64 - 1_700_000_010 % W;
    let mut h = InMemoryHost::new(t0);
    burn_n(&mut h, 4, 33); // pages 0 (full) and 1
    h.perp_store_sticky(seen_log_page_key(0), vec![1u8; 9]);
    h.end_block();
    h.now = t0 + R * W;
    let (n0, _) = last_perp_seen_log_corrupt_page();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| gc_seen_buckets(&mut h)));
    let msg = r.expect_err("a strict corrupt-page skip panics");
    let msg = msg.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(msg.contains("the GC SKIPPED corrupt page 0"), "{msg}");
    assert_eq!(last_perp_seen_log_corrupt_page(), (n0 + 1, 0));
}

/// The sticky discipline, mechanically (debug builds): the replay guard's families are written
/// only sticky, and a sticky write only ever lands in them.
#[test]
#[cfg(debug_assertions)]
fn the_replay_guard_families_are_written_only_sticky_in_debug() {
    for key in [seen_sig_key(&[1u8; 32]), seen_log_meta_key(), seen_log_page_key(9)] {
        let r = std::panic::catch_unwind(|| {
            let mut h = InMemoryHost::new(1);
            storage::store_blob(&mut h, key, &[1])
        });
        assert!(r.is_err(), "a plain store_blob to {key} did not panic");
    }
    let r = std::panic::catch_unwind(|| {
        let mut h = InMemoryHost::new(1);
        storage::store_blob_sticky(&mut h, keys::account_key(ALICE), &[1])
    });
    assert!(r.is_err(), "a sticky write outside the replay guard did not panic");
}
