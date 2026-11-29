//! The signed-call replay guard: the seen-signature markers and their GC index, the **seen log**.
//!
//! # What it guards
//!
//! Every signed selector BURNS `keccak256(signature)` here ([`mark_signature_seen`]) once its key,
//! recvWindow, expiry, signature and duplicate checks pass, and refuses a signature whose marker
//! exists ([`is_signature_seen`]: one O(1) probe of `"seen" ++ hash[..28]`). Under
//! delete-on-terminal a filled or cancelled signed order is DELETED, so the order map is no longer a
//! durable replay witness — the marker is, in its own key namespace, reusing the hash the order id
//! already computed.
//!
//! Every signed site runs `check_recv_window` BEFORE the duplicate probe, and it refuses a
//! signature older than its window (at most [`MAX_RECV_WINDOW`] = 60 s). So a marker is needed only
//! while its signature could still pass that check: losing one late is harmless, losing one early
//! would re-admit a replay. The GC exists to bound storage, a retention margin past the window.
//!
//! # The log
//!
//! Each marker is INDEXED by appending its 28-byte suffix to the tail page of one global FIFO:
//!
//! * a page (`"snlp" ++ page#`) is `max_sig_ts(8) ‖ suffix(28) × n`, `1 ≤ n ≤ P` (32) entries in
//!   mark order, big-endian; an absent page reads as empty;
//! * the meta (`"snlm"`) is `head(8) ‖ next(8) ‖ tail_bucket(8) ‖ head_ready(8) ‖ head_pos(4)`:
//!   pages `[head, next)` may exist; `tail_bucket` is the block-clock bucket (`⌊T / W⌋`) page
//!   `next − 1` was opened in; `head_pos` counts the head page's entries already collected;
//!   `head_ready` caches the bucket the head page becomes collectible in (0 = not known).
//!
//! The tail ROLLS to a fresh page when it is full or when the block clock's bucket has changed, so
//! a page only ever holds signatures marked within one bucket of block clock. Only the OPEN tail —
//! page `next − 1` while `tail_bucket` is the current bucket — is ever appended to; every other
//! page is immutable (the clock is monotone), which is what makes the `head_ready` cache sound.
//!
//! The GC pops from the head: at most K_e (8) markers and G (2) pages per call, never the open
//! tail. It drops a page's markers only once `⌊T / W⌋ ≥ ⌊max_sig_ts / W⌋ + R` (W = 15 s, R = 6):
//! every signature in it then has `T − sig_ts ≥ W·(R − 1) + 1 = 76 > 60`, so `check_recv_window`
//! refuses it on this block and on every later one, and its marker can never be probed again. The
//! bound is pinned at compile time below. A +5 s skewed signature only raises its page's
//! `max_sig_ts`, which keeps the page longer.
//!
//! Every page is visited in turn, so nothing is keyed on "the bucket exactly R behind": sparse
//! blocks, clock jumps and genesis skip nothing and leak nothing — a clock jump makes the whole
//! backlog collectible at once, and the GC drains it faster than calls refill it (a call adds at
//! most one entry and one page). A call's work is O(1) whatever the log holds — ≤ 3 writes to
//! mark, ≤ 11 to collect (8 markers, 2 pages, the meta), ≤ 6 reads with the duplicate probe — and
//! a block's replay-guard delta is O(k) for k signed calls: their markers, the deletes, the pages
//! they touched and the meta.
//!
//! # Sticky
//!
//! Every write here goes through `storage::store_blob_sticky(_owned)`, and nothing else writes
//! these families (debug-asserted both ways in `storage.rs`), so a sticky and a non-sticky write
//! never share a key. A signed call rejected after its burn keeps the burn, its index append and
//! its GC deletes through the rollback; only a discarded transaction drops them, and its retry
//! redoes them.
//!
//! # Failure modes
//!
//! Both codecs are fixed-size, so a malformed meta or page is an engine bug:
//!
//! * A corrupt meta or open tail page fails [`mark_signature_seen`] with an `[INVARIANT]` reject
//!   BEFORE its burn — every read, decode and the page-index `checked_add` run before the first
//!   write, which is the burn (validate-then-apply). A corrupt meta blocks every signed call until
//!   a fix; a corrupt tail page only until the clock's bucket changes and the tail rolls.
//! * A corrupt page reaching the head is SKIPPED by the GC: its key is deleted, its markers are
//!   left (a leak of at most P markers, never a replay), the head advances, and the event is
//!   counted node-locally ([`PERP_SEEN_LOG_CORRUPT_PAGE_COUNT`]). One corrupt page never stalls the
//!   GC for everything behind it. Under `cfg(test)` the skip PANICS unless the thread holds
//!   [`allow_corrupt_seen_log_page`] — the `sweep_skip` rule: no ordinary test may hit it.
//! * The GC runs best-effort after the burn (`signing::gc_seen_buckets_best_effort`): an ordinary
//!   error is dropped, a `Fatal` propagates. A GC cut short (only an injected fault can) resumes at
//!   the persisted `(head, head_pos)` on the next call: its deletes are idempotent, and an absent
//!   page counts as collected. A mark cut short after a roll's meta write leaves the new page
//!   absent, and the next mark appends to it as an empty page.
//! * A storage read error is `Fatal` (`host::db_err`), like everywhere else.
//!
//! # The empty log
//!
//! A meta with `head == next` is stored as a delete, so an empty log holds no replay-guard key at
//! all and page numbering restarts at 0 (every page below `head` is gone). Only the direct API
//! reaches it: on chain a signed call's mark always leaves an open tail in the current bucket,
//! which its own GC never collects, so after the first signed call the log is never empty.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::{keys, load_blob, store_blob_sticky, store_blob_sticky_owned};
use crate::{
    account::signing::{CLOCK_SKEW_ALLOWANCE, MAX_RECV_WINDOW},
    errors::{perp_invariant_err, perp_overflow},
    host::PerpHost,
    PerpError,
};
use keys::{seen_log_meta_key, seen_log_page_key, seen_sig_key, seen_sig_key_from_suffix};

/// W: the width of a block-clock bucket. A page holds the signatures marked within one, and
/// retention is counted in them.
pub(crate) const SEEN_BUCKET_WIDTH_SECS: u64 = 15;
/// R: buckets of block clock between a page's newest signature and the bucket its markers are
/// dropped in.
pub(crate) const SEEN_RETENTION_BUCKETS: u64 = 6;
/// P: entries per page.
pub(crate) const SEEN_LOG_PAGE_CAP: usize = 32;
/// K_e: markers one call's GC may delete.
pub(crate) const SEEN_GC_ENTRIES_PER_CALL: usize = 8;
/// G: pages one call's GC may visit.
pub(crate) const SEEN_GC_PAGES_PER_CALL: usize = 2;

// The deletion bound: a page is dropped once `T − sig_ts ≥ W·(R − 1) + 1` for every entry, which
// must exceed the longest recv window, or a dropped marker could still be probed.
const _: () =
    assert!(SEEN_BUCKET_WIDTH_SECS * (SEEN_RETENTION_BUCKETS - 1) + 1 > MAX_RECV_WINDOW);
// A call adds at most one entry and one page, so the GC must remove more of both per call to
// drain a backlog.
const _: () = assert!(SEEN_GC_ENTRIES_PER_CALL >= 2 && SEEN_GC_PAGES_PER_CALL >= 2);
// `head_pos` is a `u32`, below P.
const _: () = assert!(SEEN_LOG_PAGE_CAP >= 1 && SEEN_LOG_PAGE_CAP <= u32::MAX as usize);

/// Bytes of a page entry: the marker key's suffix after the 4-byte prefix.
const SUFFIX: usize = 28;
/// Bytes of a page header: `max_sig_ts`.
const PAGE_HDR: usize = 8;
/// Bytes of a stored meta.
const META_LEN: usize = 36;

/// The seen log's meta (module docs). All-zero = an empty log, the absent key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SeenLogMeta {
    /// The oldest page that may still exist.
    pub(crate) head: u64,
    /// One past the newest page; `head == next` is an empty log.
    pub(crate) next: u64,
    /// The block-clock bucket page `next − 1` was opened in.
    pub(crate) tail_bucket: u64,
    /// `⌊max_sig_ts / W⌋ + R` of the head page once the GC found it not yet collectible; 0 = not
    /// known. Reset whenever the head advances.
    pub(crate) head_ready: u64,
    /// Entries of the head page already collected (`< P`).
    pub(crate) head_pos: u32,
}

impl SeenLogMeta {
    /// Decodes a stored meta; an absent one is the empty log.
    pub(crate) fn decode(buf: &[u8]) -> Result<Self, PerpError> {
        if buf.is_empty() {
            return Ok(Self::default());
        }
        if buf.len() != META_LEN {
            return Err(corrupt("meta"));
        }
        let mut pos = [0u8; 4];
        pos.copy_from_slice(&buf[32..36]);
        let m = Self {
            head: be_u64(buf, 0),
            next: be_u64(buf, 8),
            tail_bucket: be_u64(buf, 16),
            head_ready: be_u64(buf, 24),
            head_pos: u32::from_be_bytes(pos),
        };
        if m.head > m.next
            || m.head_pos as usize > SEEN_LOG_PAGE_CAP
            || (m.head == m.next && (m.head_pos != 0 || m.head_ready != 0))
        {
            return Err(corrupt("meta"));
        }
        Ok(m)
    }

    /// Encodes the meta; an empty log encodes as a delete.
    pub(crate) fn encode(&self) -> Vec<u8> {
        if self.head == self.next {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity(META_LEN);
        buf.extend_from_slice(&self.head.to_be_bytes());
        buf.extend_from_slice(&self.next.to_be_bytes());
        buf.extend_from_slice(&self.tail_bucket.to_be_bytes());
        buf.extend_from_slice(&self.head_ready.to_be_bytes());
        buf.extend_from_slice(&self.head_pos.to_be_bytes());
        buf
    }
}

/// `[INVARIANT] seen log: corrupt <what>` — a malformed meta or page is an engine bug.
fn corrupt(what: &str) -> PerpError {
    perp_invariant_err(format!("seen log: corrupt {what}"))
}

/// The big-endian `u64` at `buf[at..at + 8]`. Callers check the length first.
fn be_u64(buf: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[at..at + 8]);
    u64::from_be_bytes(b)
}

/// The entry count of a stored page (`0` = absent), validating its shape.
pub(crate) fn page_len(buf: &[u8]) -> Result<usize, PerpError> {
    if buf.is_empty() {
        return Ok(0);
    }
    let body = buf.len().checked_sub(PAGE_HDR).ok_or_else(|| corrupt("page"))?;
    if body == 0 || body % SUFFIX != 0 || body / SUFFIX > SEEN_LOG_PAGE_CAP {
        return Err(corrupt("page"));
    }
    Ok(body / SUFFIX)
}

/// Entry `i` of a page `page_len` accepted with more than `i` entries.
fn page_entry(buf: &[u8], i: usize) -> [u8; SUFFIX] {
    let mut e = [0u8; SUFFIX];
    let at = PAGE_HDR + i * SUFFIX;
    e.copy_from_slice(&buf[at..at + SUFFIX]);
    e
}

pub(crate) fn load_meta<H: PerpHost>(context: &mut H) -> Result<SeenLogMeta, PerpError> {
    SeenLogMeta::decode(&load_blob(context, seen_log_meta_key())?)
}

fn store_meta<H: PerpHost>(context: &mut H, meta: &SeenLogMeta) -> Result<(), PerpError> {
    store_blob_sticky_owned(context, seen_log_meta_key(), meta.encode())
}

/// Replay check: has this signature (by `keccak256(signature)`) already been submitted?
pub fn is_signature_seen<H: PerpHost>(
    context: &mut H,
    sig_hash: &[u8; 32],
) -> Result<bool, PerpError> {
    Ok(!load_blob(context, seen_sig_key(sig_hash))?.is_empty())
}

/// Burns a signature: writes its marker and appends it to the seen log's open tail page (a fresh
/// page when the tail is full, its bucket is over, or the log is empty).
///
/// `sig_ts` is the signed message's own timestamp, which `check_recv_window` admitted at this
/// block (debug-asserted): the page's `max_sig_ts` keeps the page until every signature in it is
/// out of its window for good.
///
/// Validate-then-apply: the meta and the tail page are read and decoded, and the page index
/// advanced, BEFORE the first write; a corrupt one is an `[INVARIANT]` reject that burns nothing.
/// The write order is fixed — the marker (THE BURN, the first write: the fault sweeps' kept-burn
/// arm re-runs a burn-only trace as a duplicate), then the meta on a roll (so a page never lands
/// outside `[head, next)`), then the page. Every write is sticky.
pub fn mark_signature_seen<H: PerpHost>(
    context: &mut H,
    sig_hash: &[u8; 32],
    sig_ts: u64,
) -> Result<(), PerpError> {
    let now = context.timestamp();
    debug_assert!(
        sig_ts <= now.saturating_add(CLOCK_SKEW_ALLOWANCE)
            && now.saturating_sub(sig_ts) <= MAX_RECV_WINDOW,
        "mark_signature_seen: sig_ts {sig_ts} is outside [T - {MAX_RECV_WINDOW}, T + \
         {CLOCK_SKEW_ALLOWANCE}] of the block clock T = {now}: the deletion bound needs the \
         timestamp check_recv_window admitted"
    );
    let cur = now / SEEN_BUCKET_WIDTH_SECS;

    // ── Every read, decode and check before the first write ──
    let mut meta = load_meta(context)?;
    let mut tail = None;
    if meta.head < meta.next && meta.tail_bucket == cur {
        let no = meta.next - 1;
        let buf = load_blob(context, seen_log_page_key(no))?;
        // Absent (a roll whose page write was cut short) reads as empty and is reused.
        if page_len(&buf)? < SEEN_LOG_PAGE_CAP {
            tail = Some((no, buf));
        }
    }
    let roll = tail.is_none();
    if roll {
        meta.next = meta.next.checked_add(1).ok_or_else(|| perp_overflow("seen log: page index"))?;
        meta.tail_bucket = cur;
    }

    // ── The burn: the FIRST write ──
    store_blob_sticky(context, seen_sig_key(sig_hash), &[1u8])?;
    let (no, mut page) = match tail {
        Some(open) => open,
        None => {
            store_meta(context, &meta)?;
            (meta.next - 1, Vec::new())
        }
    };
    if page.is_empty() {
        page.reserve_exact(PAGE_HDR + SUFFIX);
        page.extend_from_slice(&sig_ts.to_be_bytes());
    } else {
        page.reserve_exact(SUFFIX);
        let max = be_u64(&page, 0).max(sig_ts);
        page[..PAGE_HDR].copy_from_slice(&max.to_be_bytes());
    }
    page.extend_from_slice(&sig_hash[..SUFFIX]);
    store_blob_sticky_owned(context, seen_log_page_key(no), page)
}

/// The seen log's incremental GC, on the block clock (`context.timestamp()`, the clock
/// [`mark_signature_seen`] opens pages on — one clock source, so the open tail is never
/// collected). Pops from the head: at most [`SEEN_GC_ENTRIES_PER_CALL`] marker deletes and
/// [`SEEN_GC_PAGES_PER_CALL`] page visits, stopping at the open tail or at the first head page
/// still holding a signature inside its retention (FIFO). A fully collected page is deleted, and
/// the meta is written once, last, when anything moved. A corrupt page is skipped (module docs).
///
/// Every write is sticky, like the burn it runs next to: a rejected signed call keeps its GC
/// deletes too. Signed sites run it through the best-effort `signing::gc_seen_buckets_best_effort`.
pub fn gc_seen_buckets<H: PerpHost>(context: &mut H) -> Result<(), PerpError> {
    let cur = context.timestamp() / SEEN_BUCKET_WIDTH_SECS;
    let start = load_meta(context)?;
    let mut meta = start;
    let mut budget = SEEN_GC_ENTRIES_PER_CALL;
    let mut pages = 0;
    while budget > 0 && pages < SEEN_GC_PAGES_PER_CALL && meta.head < meta.next {
        if meta.head + 1 == meta.next && meta.tail_bucket == cur {
            break; // the open tail: this bucket still appends to it
        }
        if meta.head_ready > cur {
            break; // cached: the head page is not collectible yet
        }
        pages += 1;
        let key = seen_log_page_key(meta.head);
        let buf = load_blob(context, key)?;
        match page_len(&buf) {
            Ok(n) => {
                let pos = meta.head_pos as usize;
                if pos < n {
                    // Cannot overflow: at most u64::MAX / W + R.
                    let ready = be_u64(&buf, 0) / SEEN_BUCKET_WIDTH_SECS + SEEN_RETENTION_BUCKETS;
                    if cur < ready {
                        meta.head_ready = ready;
                        break; // FIFO: the head page still holds a live signature
                    }
                    let take = budget.min(n - pos);
                    for i in pos..pos + take {
                        let marker = seen_sig_key_from_suffix(&page_entry(&buf, i));
                        store_blob_sticky(context, marker, &[])?;
                    }
                    budget -= take;
                    if pos + take < n {
                        meta.head_pos = (pos + take) as u32; // < n ≤ P ≤ u32::MAX
                        break;
                    }
                }
                if n > 0 {
                    store_blob_sticky(context, key, &[])?;
                }
            }
            Err(e) => {
                record_corrupt_page(meta.head, &e);
                store_blob_sticky(context, key, &[])?;
            }
        }
        meta.head += 1; // < next
        meta.head_pos = 0;
        meta.head_ready = 0;
    }
    if meta != start {
        store_meta(context, &meta)?;
    }
    Ok(())
}

// ── Node-local diagnostics ────────────────────────────────────────────────────────────────────

/// Process-wide count of corrupt seen-log pages the GC skipped — deleted without their markers.
/// Node-local; never moves in correct operation, so any movement should page an operator.
pub static PERP_SEEN_LOG_CORRUPT_PAGE_COUNT: AtomicU64 = AtomicU64::new(0);
/// The page number of the last corrupt page the GC skipped.
pub static LAST_SEEN_LOG_CORRUPT_PAGE: AtomicU64 = AtomicU64::new(0);

/// `(count, last page)` of the corrupt seen-log pages the GC skipped in this process.
pub fn last_perp_seen_log_corrupt_page() -> (u64, u64) {
    (PERP_SEEN_LOG_CORRUPT_PAGE_COUNT.load(Relaxed), LAST_SEEN_LOG_CORRUPT_PAGE.load(Relaxed))
}

/// Records one skipped corrupt page — and, under `cfg(test)`, the STRICT check (module docs).
#[cold]
#[inline(never)]
fn record_corrupt_page(page: u64, err: &PerpError) {
    LAST_SEEN_LOG_CORRUPT_PAGE.store(page, Relaxed);
    PERP_SEEN_LOG_CORRUPT_PAGE_COUNT.fetch_add(1, Relaxed);
    #[cfg(test)]
    if !corrupt_page_allowed::allowed() {
        panic!(
            "seen log: the GC SKIPPED corrupt page {page} ({err}) — deleted without its markers. \
             In the engine's own tests no page may be corrupt: fix the path. A test that corrupts \
             one on purpose holds `seen_log::allow_corrupt_seen_log_page()`."
        );
    }
    #[cfg(not(test))]
    let _ = err;
}

/// Test-only opt-out of the strict corrupt-page check: while the returned guard lives, a corrupt
/// page the GC skips on THIS thread only ticks the counters instead of panicking.
#[cfg(test)]
pub(crate) fn allow_corrupt_seen_log_page() -> corrupt_page_allowed::Allowed {
    corrupt_page_allowed::allow()
}

#[cfg(test)]
pub(crate) mod corrupt_page_allowed {
    use core::cell::Cell;

    std::thread_local! {
        /// Live [`Allowed`] guards on this thread (nesting allowed).
        static ALLOWED: Cell<u32> = const { Cell::new(0) };
    }

    /// RAII guard of [`super::allow_corrupt_seen_log_page`]; dropping it re-arms the check.
    #[must_use = "the opt-out lasts only while the guard lives"]
    pub(crate) struct Allowed(());

    impl Drop for Allowed {
        fn drop(&mut self) {
            ALLOWED.with(|a| a.set(a.get() - 1));
        }
    }

    pub(super) fn allow() -> Allowed {
        ALLOWED.with(|a| a.set(a.get() + 1));
        Allowed(())
    }

    pub(super) fn allowed() -> bool {
        ALLOWED.with(|a| a.get() > 0)
    }
}

#[cfg(test)]
mod tests;
