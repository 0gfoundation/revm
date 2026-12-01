//! The seen log (`storage::seen_log`): its red→green vehicles against the per-bucket index it
//! replaced, its codecs, write shapes, GC timing and budget, sticky rollback on both hosts, the
//! property test against a reference model, and its failure modes.

use super::*;
use crate::{host::InMemoryHost, interface::IPerpDex::cancelOrderSignedCall, storage, types::ApiKey};
use alloy_sol_types::{SolCall, SolError};
use context::{ContextTr, JournalTr};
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
    assert!(!h.committed.contains_key(&seen_log_page_key(0)), "the corrupt page is deleted");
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

// ── Codecs, write shapes, timing and budget ───────────────────────────────────────────────────

/// A bucket-aligned block clock, and its bucket.
const T0: u64 = 1_700_000_010 - 1_700_000_010 % SEEN_BUCKET_WIDTH_SECS;
const B0: u64 = T0 / SEEN_BUCKET_WIDTH_SECS;

fn sig(i: u64) -> [u8; 32] {
    keccak256(i.to_be_bytes()).0
}

/// The stored bytes of a page: `max_sig_ts ‖ suffixes`.
fn page(max_sig_ts: u64, sigs: &[[u8; 32]]) -> Vec<u8> {
    let mut p = max_sig_ts.to_be_bytes().to_vec();
    for s in sigs {
        p.extend_from_slice(&s[..SUFFIX]);
    }
    p
}

/// The stored bytes of a meta (a delete for an empty log).
fn meta(head: u64, next: u64, tail_bucket: u64, head_ready: u64, head_pos: u32) -> Vec<u8> {
    SeenLogMeta { head, next, tail_bucket, head_ready, head_pos }.encode()
}

/// A standalone host that records, in order, every sticky write and every byte-tier read.
#[derive(Default)]
struct Rec {
    h: InMemoryHost,
    writes: Vec<(B256, Vec<u8>)>,
    reads: Vec<B256>,
}

impl Rec {
    fn new(now: u64) -> Self {
        Self { h: InMemoryHost::new(now), ..Self::default() }
    }

    /// The writes and reads recorded since the last call.
    fn take(&mut self) -> (Vec<(B256, Vec<u8>)>, Vec<B256>) {
        (std::mem::take(&mut self.writes), std::mem::take(&mut self.reads))
    }

    fn mark(&mut self, s: &[u8; 32], sig_ts: u64) {
        mark_signature_seen(self, s, sig_ts).unwrap();
        self.h.commit_tx();
    }

    fn gc(&mut self) {
        gc_seen_buckets(self).unwrap();
        self.h.commit_tx();
    }
}

impl PerpHost for Rec {
    type Checkpoint = crate::host::MemCheckpoint;
    fn live(&mut self) -> &mut perp_core::typed_store::TypedPerpStore {
        self.h.live()
    }
    fn perp_load(&mut self, key: B256) -> Result<Vec<u8>, PerpError> {
        self.reads.push(key);
        self.h.perp_load(key)
    }
    fn perp_store(&mut self, key: B256, value: Vec<u8>) {
        self.h.perp_store(key, value)
    }
    fn perp_store_sticky(&mut self, key: B256, value: Vec<u8>) {
        self.writes.push((key, value.clone()));
        self.h.perp_store_sticky(key, value)
    }
    fn perp_load_arc(
        &mut self,
        key: B256,
    ) -> Result<Option<std::sync::Arc<context_interface::journaled_state::PerpBlob>>, PerpError> {
        self.h.perp_load_arc(key)
    }
    fn log(&mut self, log: primitives::Log) {
        self.h.log(log)
    }
    fn timestamp(&self) -> u64 {
        self.h.timestamp()
    }
    fn chain_id(&self) -> u64 {
        self.h.chain_id()
    }
    fn external_balance(&mut self, token: Address, owner: Address) -> Result<U256, PerpError> {
        self.h.external_balance(token, owner)
    }
    fn set_external_balance(&mut self, t: Address, o: Address, v: U256) -> Result<(), PerpError> {
        self.h.set_external_balance(t, o, v)
    }
    fn checkpoint(&mut self) -> Self::Checkpoint {
        self.h.checkpoint()
    }
    fn checkpoint_commit(&mut self) {
        self.h.checkpoint_commit()
    }
    fn checkpoint_revert(&mut self, cp: Self::Checkpoint) {
        self.h.checkpoint_revert(cp)
    }
    fn perp_write_count(&self) -> u64 {
        self.h.perp_write_count()
    }
    fn perp_sticky_write_count(&self) -> u64 {
        self.h.perp_sticky_write_count()
    }
    fn perp_undo_len(&self) -> usize {
        self.h.perp_undo_len()
    }
    fn call_depth(&self) -> usize {
        self.h.call_depth()
    }

    fn call_target(&self) -> Option<Address> {
        self.h.call_target()
    }
}

fn del(key: B256) -> (B256, Vec<u8>) {
    (key, Vec::new())
}

fn marker_del(s: &[u8; 32]) -> (B256, Vec<u8>) {
    del(seen_sig_key(s))
}

/// T1: the meta round-trips as 36 big-endian bytes (an empty log as a delete), the page as
/// `max_sig_ts ‖ 28 × n` for `1 ≤ n ≤ P`, and every malformed shape is `[INVARIANT]`.
#[test]
fn the_meta_and_page_codecs_round_trip_and_refuse_malformed_bytes() {
    let m = SeenLogMeta { head: 3, next: 9, tail_bucket: 77, head_ready: 81, head_pos: 5 };
    let mut want = Vec::new();
    for x in [3u64, 9, 77, 81] {
        want.extend_from_slice(&x.to_be_bytes());
    }
    want.extend_from_slice(&5u32.to_be_bytes());
    assert_eq!(m.encode(), want, "head ‖ next ‖ tail_bucket ‖ head_ready ‖ head_pos");
    assert_eq!(SeenLogMeta::decode(&want).unwrap(), m);
    assert!(SeenLogMeta { head: 4, next: 4, tail_bucket: 9, ..m }.encode().is_empty(), "empty: delete");
    assert_eq!(SeenLogMeta::decode(&[]).unwrap(), SeenLogMeta::default(), "absent: empty log");
    let raw = |head: u64, next: u64, ready: u64, pos: u32| {
        let mut b = Vec::new();
        for x in [head, next, 0, ready] {
            b.extend_from_slice(&x.to_be_bytes());
        }
        b.extend_from_slice(&pos.to_be_bytes());
        b
    };
    assert_eq!(SeenLogMeta::decode(&raw(1, 2, 0, P as u32)).unwrap().head_pos, P as u32);
    for bad in [
        vec![0u8; META_LEN - 1],
        vec![0u8; META_LEN + 1],
        raw(5, 4, 0, 0),           // head past next
        raw(1, 2, 0, P as u32 + 1), // head_pos past a page
        raw(4, 4, 7, 0),           // an empty log caching readiness
        raw(4, 4, 0, 1),           // an empty log mid-page
    ] {
        assert_eq!(SeenLogMeta::decode(&bad), Err(corrupt("meta")), "{bad:?}");
    }
    assert_eq!(corrupt("meta"), PerpError::Reject("[INVARIANT] seen log: corrupt meta".into()));

    assert_eq!(page_len(&[]).unwrap(), 0, "absent: no entry");
    for n in 1..=SEEN_LOG_PAGE_CAP {
        let p = vec![0xEEu8; PAGE_HDR + SUFFIX * n];
        assert_eq!(page_len(&p).unwrap(), n);
        assert_eq!(page_entry(&p, n - 1), [0xEEu8; SUFFIX]);
    }
    for bad_len in [1, PAGE_HDR - 1, PAGE_HDR, PAGE_HDR + SUFFIX - 1, PAGE_HDR + SUFFIX + 1]
        .into_iter()
        .chain([PAGE_HDR + SUFFIX * (SEEN_LOG_PAGE_CAP + 1)])
    {
        assert_eq!(page_len(&vec![0u8; bad_len]), Err(corrupt("page")), "len {bad_len}");
    }
    let p = page(0x0102_0304_0506_0708, &[sig(1), sig(2)]);
    assert_eq!(&p[..8], &0x0102_0304_0506_0708u64.to_be_bytes());
    assert_eq!(page_entry(&p, 1), sig(2)[..SUFFIX]);
}

/// T2: the write shape. The first burn opens the log — the marker, the meta, page 0, in that order
/// (the burn first: the fault sweeps' kept-burn arm re-runs a burn-only trace as a duplicate; the
/// meta before the page: a page never lands outside `[head, next)`). An append is the marker and
/// the page; `max_sig_ts` is the max, a +5 s signature included. The 33rd burn in a bucket rolls,
/// and so does a new bucket's first burn on a page that is not full. Mark reads the meta and, only
/// when it may append, the tail page.
#[test]
fn the_write_shape_is_the_burn_then_the_meta_on_a_roll_then_the_page() {
    let mut r = Rec::new(T0);
    let (marker, meta_k) = (|i: u64| (seen_sig_key(&sig(i)), vec![1u8]), seen_log_meta_key());
    r.mark(&sig(1), T0);
    assert_eq!(
        r.take(),
        (
            vec![marker(1), (meta_k, meta(0, 1, B0, 0, 0)), (seen_log_page_key(0), page(T0, &[sig(1)]))],
            vec![meta_k]
        )
    );
    r.mark(&sig(2), T0 + 5);
    assert_eq!(
        r.take(),
        (
            vec![marker(2), (seen_log_page_key(0), page(T0 + 5, &[sig(1), sig(2)]))],
            vec![meta_k, seen_log_page_key(0)]
        ),
        "an append; the +5 s signature raises max_sig_ts"
    );
    r.mark(&sig(3), T0 - 60);
    assert_eq!(
        r.take().0,
        vec![marker(3), (seen_log_page_key(0), page(T0 + 5, &[sig(1), sig(2), sig(3)]))],
        "an older signature does not lower it"
    );
    for i in 4..=P {
        r.mark(&sig(i), T0);
    }
    r.take();
    r.mark(&sig(P + 1), T0);
    assert_eq!(
        r.take(),
        (
            vec![marker(P + 1), (meta_k, meta(0, 2, B0, 0, 0)), (seen_log_page_key(1), page(T0, &[sig(P + 1)]))],
            vec![meta_k, seen_log_page_key(0)]
        ),
        "the 33rd burn in a bucket rolls past the full page"
    );
    r.h.now = T0 + W;
    r.mark(&sig(P + 2), T0 + W);
    assert_eq!(
        r.take(),
        (
            vec![
                marker(P + 2),
                (meta_k, meta(0, 3, B0 + 1, 0, 0)),
                (seen_log_page_key(2), page(T0 + W, &[sig(P + 2)])),
            ],
            vec![meta_k]
        ),
        "a new bucket rolls past a page that is not full, without reading it"
    );
}

/// T3: the GC never touches the OPEN tail — the page its own bucket still appends to — whatever
/// it holds. The page here is written raw to look ancient (the API refuses such a `sig_ts`): in its
/// bucket the GC reads only the meta; one bucket later the page is closed and collected.
#[test]
fn the_gc_never_touches_the_open_tail() {
    let mut r = Rec::new(T0);
    r.h.perp_store_sticky(seen_log_meta_key(), meta(0, 1, B0, 0, 0));
    r.h.perp_store_sticky(seen_log_page_key(0), page(0, &[sig(1)]));
    r.h.perp_store_sticky(seen_sig_key(&sig(1)), vec![1]);
    r.h.end_block();
    r.take();
    r.gc();
    assert_eq!(r.take(), (vec![], vec![seen_log_meta_key()]), "the open tail was read or collected");
    r.h.now = T0 + W;
    r.gc();
    assert_eq!(
        r.take().0,
        vec![marker_del(&sig(1)), del(seen_log_page_key(0)), del(seen_log_meta_key())]
    );
}

/// T4: a page is collected in the bucket `⌊max_sig_ts / W⌋ + R` and not one bucket earlier — with
/// `max_sig_ts` the page's newest signature, a +5 s skewed one included — then deleted, and the meta
/// with it once the log is empty. The not-yet bucket caches the readiness: the next call there
/// reads no page.
#[test]
fn a_page_is_collected_r_buckets_after_its_newest_signature_and_not_before() {
    let mut r = Rec::new(T0 + W - 1);
    r.mark(&sig(1), T0 + W - 1 + 5); // bucket B0's last second, signed 5 s ahead: bucket B0 + 1
    r.h.now = T0 + W;
    r.mark(&sig(2), T0 + W); // a new bucket: page 1
    r.take();

    r.h.now = (B0 + R) * W; // one short of page 0's B0 + 1 + R
    r.gc();
    assert_eq!(r.take(), (vec![(seen_log_meta_key(), meta(0, 2, B0 + 1, B0 + 1 + R, 0))], vec![seen_log_meta_key(), seen_log_page_key(0)]));
    r.gc();
    assert_eq!(r.take(), (vec![], vec![seen_log_meta_key()]), "cached: no page read, no write");

    r.h.now = (B0 + 1 + R) * W;
    r.gc();
    assert_eq!(
        r.take().0,
        vec![
            marker_del(&sig(1)),
            del(seen_log_page_key(0)),
            marker_del(&sig(2)),
            del(seen_log_page_key(1)),
            del(seen_log_meta_key()),
        ],
        "both pages collected, the empty log's meta deleted"
    );
}

/// T5: the budget. A backlog of three full pages: one GC deletes exactly K_e markers, in page
/// order, and keeps the page (`head_pos` persisted); successive calls continue where it stopped,
/// deleting a page with the call that finishes it. A head page that is not collectible yet is read
/// once — its readiness is cached in the meta — and the following calls read no page at all.
#[test]
fn the_gc_budget_is_k_e_markers_and_g_pages_per_call() {
    let mut r = Rec::new(T0);
    let old: Vec<_> = (0..3 * P).map(|i| sig(1_000 + i)).collect();
    for s in &old {
        r.mark(s, T0);
    }
    r.h.now = T0 + W;
    r.mark(&sig(1), T0 + W); // page 3, in the next bucket
    r.h.now = (B0 + R) * W;
    r.take();
    let per_page = (P / KE) as usize;
    for call in 0..(3 * per_page) {
        r.gc();
        let (writes, reads) = r.take();
        let (pg, at) = (call / per_page, (call % per_page) as u64 * KE);
        let first = pg * P as usize + at as usize;
        let mut want: Vec<_> = old[first..first + KE as usize].iter().map(marker_del).collect();
        let finishes = at + KE == P;
        if finishes {
            want.push(del(seen_log_page_key(pg as u64)));
        }
        let (head, pos) = if finishes { (pg as u64 + 1, 0) } else { (pg as u64, (at + KE) as u32) };
        want.push((seen_log_meta_key(), meta(head, 4, B0 + 1, 0, pos)));
        assert_eq!(writes, want, "call {call}");
        assert_eq!(reads, vec![seen_log_meta_key(), seen_log_page_key(pg as u64)], "call {call}");
    }
    // Page 3 (bucket B0 + 1) is the head now, closed but not collectible until B0 + 1 + R.
    r.gc();
    assert_eq!(
        r.take(),
        (
            vec![(seen_log_meta_key(), meta(3, 4, B0 + 1, B0 + 1 + R, 0))],
            vec![seen_log_meta_key(), seen_log_page_key(3)]
        )
    );
    for _ in 0..3 {
        r.gc();
        assert_eq!(r.take(), (vec![], vec![seen_log_meta_key()]), "the cached readiness was re-read");
    }
}

/// The cached readiness belongs to ONE head page: when the head advances it is reset, so the next
/// page is judged on its own `max_sig_ts` and the meta never carries a stale cache.
#[test]
fn the_cached_readiness_is_reset_when_the_head_advances() {
    let mut r = Rec::new(T0);
    r.mark(&sig(1), T0); // page 0, bucket B0: collectible in B0 + R
    r.h.now = T0 + W;
    for i in 2..=11 {
        r.mark(&sig(i), T0 + W); // page 1, bucket B0 + 1: 10 entries
    }
    r.h.now = T0 + 2 * W;
    r.mark(&sig(12), T0 + 2 * W); // page 2
    r.h.now = (B0 + R - 1) * W;
    r.gc();
    assert_eq!(load_meta(&mut r).unwrap(), SeenLogMeta { head: 0, next: 3, tail_bucket: B0 + 2, head_ready: B0 + R, head_pos: 0 });
    r.h.now = (B0 + 1 + R) * W;
    r.take();
    r.gc();
    let (writes, _) = r.take();
    assert_eq!(writes.len(), 1 + 1 + 7 + 1, "page 0's marker and page, 7 of page 1, the meta");
    assert_eq!(
        writes.last(),
        Some(&(seen_log_meta_key(), meta(1, 3, B0 + 2, 0, 7))),
        "the head advanced: its readiness cache must be reset"
    );
}

/// T8: a clock jump makes the whole backlog collectible at once, and the GC drains it at exactly
/// `min(K_e, remaining)` entries per call — across page boundaries — while each call adds its own
/// signature to a fresh open page, so after `⌈backlog / K_e⌉` calls only the post-jump markers,
/// their page and the meta remain.
#[test]
fn a_clock_jump_drains_the_backlog_at_k_e_entries_per_call() {
    let tail = 20;
    let mut h = InMemoryHost::new(T0);
    let old = burn_n(&mut h, 9, 3 * P + tail);
    h.end_block();
    h.now = T0 + 86_400;
    let (mut remaining, mut fresh) = (old.len() as u64, BTreeSet::new());
    let calls = remaining.div_ceil(KE);
    for c in 0..calls {
        let s = sig(5_000 + c);
        let now = h.now;
        mark_signature_seen(&mut h, &s, now).unwrap();
        gc_seen_buckets(&mut h).unwrap();
        h.end_block();
        fresh.insert(seen_sig_key(&s));
        let left = old.iter().filter(|s| h.committed.contains_key(&seen_sig_key(s))).count() as u64;
        assert_eq!(left, remaining - remaining.min(KE), "call {c}");
        remaining = left;
    }
    assert_eq!(remaining, 0);
    assert_eq!(markers(&h), fresh);
    let guard = h.committed.keys().filter(|k| keys::is_replay_guard_key(k)).count();
    assert_eq!(guard, fresh.len() + 2, "the post-jump page and the meta, nothing else");
}

/// T9: genesis. Nothing is collectible before the clock's bucket reaches R (no underflow); at
/// `R·W` a page whose newest signature is in bucket 0 goes, and one with a signature at 15 s
/// (bucket 1) stays.
#[test]
fn at_genesis_nothing_is_collected_before_bucket_r() {
    let mut h = InMemoryHost::new(0);
    let (a, b, c) = (sig(1), sig(2), sig(3));
    mark_signature_seen(&mut h, &a, 0).unwrap();
    h.now = 14;
    mark_signature_seen(&mut h, &b, 14).unwrap();
    h.now = 15;
    mark_signature_seen(&mut h, &c, 15).unwrap();
    h.end_block();
    for now in 15..R * W {
        h.now = now;
        gc_seen_buckets(&mut h).unwrap();
        h.end_block();
        assert_eq!(markers(&h).len(), 3, "collected at {now}");
    }
    h.now = R * W;
    gc_seen_buckets(&mut h).unwrap();
    h.end_block();
    assert_eq!(markers(&h), BTreeSet::from([seen_sig_key(&c)]));
    assert_eq!(load_meta(&mut h).unwrap(), SeenLogMeta { head: 1, next: 2, tail_bucket: 1, head_ready: R + 1, head_pos: 0 });
}

// ── Sticky rollback on both hosts ─────────────────────────────────────────────────────────────

type TestCtx = context::Context<
    context::BlockEnv,
    context::TxEnv,
    context::CfgEnv,
    database::InMemoryDB,
    context::Journal<database::InMemoryDB>,
    (),
>;

/// A host the rollback test drives on its own clock and transaction boundaries.
trait TxHost: PerpHost {
    fn set_clock(&mut self, ts: u64);
    fn tx_commit(&mut self);
    fn tx_discard(&mut self);
    /// The block's net perp delta so far, sorted.
    fn delta(&self) -> Vec<(B256, Vec<u8>)>;
}

impl TxHost for TestCtx {
    fn set_clock(&mut self, ts: u64) {
        self.block.timestamp = U256::from(ts);
    }
    fn tx_commit(&mut self) {
        self.journal_mut().commit_tx();
    }
    fn tx_discard(&mut self) {
        self.journal_mut().discard_tx();
    }
    fn delta(&self) -> Vec<(B256, Vec<u8>)> {
        let mut d: Vec<_> = self
            .journal_ref()
            .inner
            .clone()
            .take_perp_delta()
            .into_iter()
            .map(|(k, e)| (k, e.bytes))
            .collect();
        d.sort();
        d
    }
}

impl TxHost for InMemoryHost {
    fn set_clock(&mut self, ts: u64) {
        self.now = ts;
    }
    fn tx_commit(&mut self) {
        self.commit_tx();
    }
    fn tx_discard(&mut self) {
        self.discard_tx();
    }
    fn delta(&self) -> Vec<(B256, Vec<u8>)> {
        let mut c = InMemoryHost::default();
        c.overlay = self.overlay.clone();
        let mut d: Vec<_> = c.end_block().into_iter().map(|(k, e)| (k, e.bytes)).collect();
        d.sort();
        d
    }
}

/// T10: a signed call's guard writes are sticky on both hosts. A call that burns, rolls a page and
/// collects one — then is rolled back by its checkpoint (a rejected signed call) — leaves exactly
/// the state of the same call un-reverted: the marker, the new page, the meta and the GC's deletes
/// all survive. A DISCARDED transaction drops every one of them.
#[test]
fn the_guard_writes_survive_a_rollback_and_only_a_discard_drops_them() {
    fn run<H: TxHost>(mk: impl Fn() -> H) {
        let base = || {
            let mut h = mk();
            h.set_clock(T0);
            mark_signature_seen(&mut h, &sig(1), T0).unwrap();
            mark_signature_seen(&mut h, &sig(2), T0).unwrap();
            h.tx_commit();
            h.set_clock((B0 + R) * W);
            h
        };
        let call = |h: &mut H| {
            let now = h.timestamp();
            mark_signature_seen(h, &sig(3), now).unwrap();
            gc_seen_buckets(h).unwrap();
        };
        let mut reference = base();
        call(&mut reference);
        reference.tx_commit();
        let want = reference.delta();
        assert!(want.iter().any(|(k, v)| *k == seen_sig_key(&sig(1)) && v.is_empty()), "the GC collected");

        let mut reverted = base();
        let cp = reverted.checkpoint();
        call(&mut reverted);
        reverted.checkpoint_revert(cp);
        reverted.tx_commit();
        assert_eq!(reverted.delta(), want, "a rollback lost a sticky guard write");

        let mut discarded = base();
        let before = discarded.delta();
        let cp = discarded.checkpoint();
        call(&mut discarded);
        discarded.checkpoint_revert(cp);
        discarded.tx_discard();
        assert_eq!(discarded.delta(), before, "a discarded transaction kept a guard write");
    }
    run(|| {
        let mut ctx: TestCtx = context::Context::new(
            database::InMemoryDB::default(),
            primitives::hardfork::SpecId::CANCUN,
        );
        ctx.journal_mut().load_account(crate::PERP_DEX_ADDRESS).unwrap();
        ctx
    });
    run(|| InMemoryHost::new(T0));
}

// ── The property test against a reference model ───────────────────────────────────────────────

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

#[derive(Default, Debug)]
struct PropStats {
    calls: u64,
    max_writes: u64,
    max_reads: u64,
    max_block_bytes: u64,
    checked: u64,
    deleted_checked: u64,
    max_drain: u64,
}

/// The replay guard's dirty bytes a block of `k` signed calls may carry: their markers, at most
/// K_e marker and G page deletes per call, the `⌈k/P⌉ + 1` pages their burns touched, the meta.
fn block_bound(k: u64) -> u64 {
    37 * k + 36 * KE * k + 36 * G * k + (k.div_ceil(P) + 1) * (44 + 28 * P) + 72
}

/// One seed of [`the_seen_log_never_drops_a_live_marker_and_never_leaks`].
fn property_run(seed: u64, blocks: u64) -> PropStats {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut h = InMemoryHost::new(rng.below(3)); // genesis
    // The reference model: every burned, non-discarded signature as (marker key, sig_ts), in mark
    // order — kept until it is too old for either check to say anything (91 s).
    let mut model: std::collections::VecDeque<(B256, u64)> = Default::default();
    let mut i = seed << 32;
    let mut st = PropStats::default();
    storage::bench_counter::enable();
    for _ in 0..blocks {
        // Same-second runs, small steps, sparse gaps, rare jumps of up to ~11 days.
        h.now += match rng.below(1000) {
            0..=699 => 0,
            700..=899 => 1 + rng.below(3),
            900..=969 => 4 + rng.below(27),
            970..=989 => 31 + rng.below(170),
            _ => 1_000 + rng.below(1_000_000),
        };
        // Idle blocks, trickles, busy blocks and rare bursts spanning several pages.
        let k = match rng.below(100) {
            0..=39 => 0,
            40..=77 => 1 + rng.below(3),
            78..=97 => rng.below(40),
            _ => 40 + rng.below(81),
        };
        for _ in 0..k {
            i += 1;
            let s = sig(i);
            let lo = h.now.saturating_sub(MAX_RECV_WINDOW);
            let hi = h.now + CLOCK_SKEW_ALLOWANCE;
            let sig_ts = match rng.below(8) {
                0 => lo,
                1 => hi,
                _ => lo + rng.below(hi - lo + 1),
            };
            assert!(!is_signature_seen(&mut h, &s).unwrap());
            storage::bench_counter::reset();
            let cp = h.checkpoint();
            mark_signature_seen(&mut h, &s, sig_ts).unwrap();
            gc_seen_buckets(&mut h).unwrap();
            let c = storage::bench_counter::snapshot();
            st.calls += 1;
            st.max_writes = st.max_writes.max(c.write_calls);
            st.max_reads = st.max_reads.max(c.read_calls + 1); // + the duplicate probe
            match rng.below(10) {
                // A signed call rejected after its burn: the shell's rollback keeps the guard's
                // sticky writes, and so does the model.
                0 => {
                    h.checkpoint_revert(cp);
                    h.commit_tx();
                    model.push_back((seen_sig_key(&s), sig_ts));
                }
                // A discarded transaction (a Fatal, a handler error): nothing of it stays.
                1 => {
                    h.checkpoint_revert(cp);
                    h.discard_tx();
                    assert!(!is_signature_seen(&mut h, &s).unwrap(), "seed {seed}: a discard kept the burn");
                }
                _ => {
                    h.commit_tx();
                    model.push_back((seen_sig_key(&s), sig_ts));
                }
            }
        }
        let delta = h.end_block();
        let bytes = guard_bytes(&delta);
        assert!(bytes <= block_bound(k), "seed {seed}: {bytes} guard bytes in a block of {k} calls");
        st.max_block_bytes = st.max_block_bytes.max(bytes);
        while model.front().is_some_and(|&(_, t)| h.now.saturating_sub(t) > 76 + W) {
            model.pop_front();
        }
        // EVERY entry still in reach, after every block (a marker deleted mid-block stays deleted,
        // and the block has one clock).
        for &(key, t) in &model {
            let present = h.committed.contains_key(&key);
            if h.now.saturating_sub(t) <= MAX_RECV_WINDOW {
                assert!(
                    present,
                    "seed {seed}: (S) a signature inside its recv window lost its marker: ts {t}, \
                     clock {}",
                    h.now
                );
            }
            if !present {
                assert!(
                    h.now >= t + 76,
                    "seed {seed}: (S') a marker went less than 76 s after its ts {t}: clock {}",
                    h.now
                );
                st.deleted_checked += 1;
            }
            st.checked += 1;
        }
    }
    storage::bench_counter::disable();

    // (L) Far in the future, signed calls drain everything but their own entries.
    let count = |h: &InMemoryHost, p: &[u8; 4]| h.committed.keys().filter(|k| &k.0[..4] == p).count() as u64;
    let (backlog, pages) = (count(&h, b"seen"), count(&h, b"snlp"));
    h.now += 1_000_000;
    let bound = backlog.div_ceil(KE) + pages.div_ceil(G) + 2;
    let mut n = 0u64;
    loop {
        n += 1;
        let s = sig(i + n);
        let now = h.now;
        mark_signature_seen(&mut h, &s, now).unwrap();
        gc_seen_buckets(&mut h).unwrap();
        h.end_block();
        if count(&h, b"seen") == n {
            break;
        }
        assert!(n <= bound, "seed {seed}: no drain after {n} calls ({backlog} markers, {pages} pages)");
    }
    assert!(
        count(&h, b"snlp") <= n.div_ceil(P) + 1 && count(&h, b"snlm") == 1,
        "seed {seed}: residue after the drain: {} pages, {} metas",
        count(&h, b"snlp"),
        count(&h, b"snlm")
    );
    st.max_drain = n;
    st
}

/// T11: the seen log against a reference model, over random sequences — same-second runs, sparse
/// blocks, clock jumps, bursts, genesis, signed calls rejected after their burn (sticky) and
/// discarded transactions. After every block, for EVERY burned signature still in reach: (S) one
/// inside its recv window still has its marker (no replay); (S') a missing marker went at least
/// 76 s after its timestamp. Per call at most 14 guard writes and 6 reads (B); per block the
/// guard's bytes stay within `block_bound(k)`; and (L) far in the future signed calls drain the
/// whole backlog, leaving only their own markers, their pages and the meta.
///
/// Size: 16 seeds × 1,500 blocks in a debug build, 64 × 3,000 in release;
/// `SEEN_LOG_PROPERTY_SEEDS` / `SEEN_LOG_PROPERTY_BLOCKS` override.
#[test]
fn the_seen_log_never_drops_a_live_marker_and_never_leaks() {
    let env = |v: &str, d: u64| std::env::var(v).ok().and_then(|x| x.parse().ok()).unwrap_or(d);
    let (seeds, blocks) = if cfg!(debug_assertions) { (16, 1_500) } else { (64, 3_000) };
    let (seeds, blocks) =
        (env("SEEN_LOG_PROPERTY_SEEDS", seeds), env("SEEN_LOG_PROPERTY_BLOCKS", blocks));
    let mut worst = PropStats::default();
    for seed in 1..=seeds {
        let s = property_run(seed, blocks);
        worst.calls += s.calls;
        worst.max_writes = worst.max_writes.max(s.max_writes);
        worst.max_reads = worst.max_reads.max(s.max_reads);
        worst.max_block_bytes = worst.max_block_bytes.max(s.max_block_bytes);
        worst.checked += s.checked;
        worst.deleted_checked += s.deleted_checked;
        worst.max_drain = worst.max_drain.max(s.max_drain);
    }
    println!("seen log property: {seeds} seeds x {blocks} blocks: {worst:?}");
    assert!(worst.max_writes <= 14 && worst.max_reads <= 6, "(B) {worst:?}");
    assert!(worst.deleted_checked > 0, "the GC never collected an entry in reach: {worst:?}");
}

// ── Fault injection ──────────────────────────────────────────────────────────────────────────

/// T12: a GC cut short by a fault at ANY of its hooked writes loses nothing. Pages 0 (4 markers)
/// and 1 (8) are collectible; one GC collects page 0 and half of page 1 — 10 hooked writes: 4
/// marker deletes, the page delete, 4 more, the meta. A `Reject` at write j (absorbed by the
/// best-effort wrapper in production: the partial deletes are sticky and stay) leaves a meta that
/// decodes, and later calls resume at the persisted cursor until no marker of either page is left.
/// A `Fatal` at write j discards the transaction (the handler), and the re-run equals the
/// un-faulted reference.
#[cfg(feature = "fault-inject")]
#[test]
fn a_gc_cut_short_by_a_fault_resumes_without_a_leak() {
    use crate::fault::{self, FaultKind};
    let setup = || {
        let mut h = InMemoryHost::new(T0);
        let p0 = burn_n(&mut h, 20, 4);
        h.now = T0 + W;
        let p1 = burn_n(&mut h, 21, 8);
        h.now = T0 + 2 * W;
        burn_n(&mut h, 22, 1); // page 2, not collectible below
        h.end_block();
        h.now = (B0 + 1 + R) * W;
        (h, p0.into_iter().chain(p1).collect::<Vec<_>>())
    };
    let (mut reference, _) = setup();
    {
        let _armed = fault::arm(1_000, FaultKind::Reject);
        gc_seen_buckets(&mut reference).unwrap();
        assert_eq!(fault::hits(), 10, "the reference GC's hooked writes");
    }
    reference.commit_tx();
    let want = TxHost::delta(&reference);
    assert_eq!(load_meta(&mut reference).unwrap().head_pos, 4);

    for j in 1..=10 {
        let (mut h, collected) = setup();
        {
            let _armed = fault::arm(j, FaultKind::Reject);
            assert!(gc_seen_buckets(&mut h).is_err(), "j {j}: no fault");
            assert!(fault::take_tripped());
        }
        h.commit_tx();
        load_meta(&mut h).unwrap_or_else(|e| panic!("j {j}: the meta no longer decodes: {e:?}"));
        for _ in 0..4 {
            gc_seen_buckets(&mut h).unwrap();
            h.commit_tx();
        }
        h.end_block();
        for s in &collected {
            assert!(!h.committed.contains_key(&seen_sig_key(s)), "j {j}: a collected page's marker leaked");
        }
        for p in [0, 1] {
            assert!(!h.committed.contains_key(&seen_log_page_key(p)), "j {j}: page {p} remains");
        }
        assert_eq!(load_meta(&mut h).unwrap().head, 2, "j {j}: the head did not reach page 2");

        let (mut h, _) = setup();
        let before = TxHost::delta(&h);
        {
            let _armed = fault::arm(j, FaultKind::Fatal);
            let e = gc_seen_buckets(&mut h).unwrap_err();
            assert!(matches!(e, PerpError::Fatal(_)), "j {j}: {e:?}");
        }
        h.discard_tx();
        assert_eq!(TxHost::delta(&h), before, "j {j}: the discard left a trace");
        gc_seen_buckets(&mut h).unwrap();
        h.commit_tx();
        assert_eq!(TxHost::delta(&h), want, "j {j}: the re-run is not the reference");
    }
}
