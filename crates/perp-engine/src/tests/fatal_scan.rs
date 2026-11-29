//! Every producer of [`crate::PerpError::Fatal`] in the engine is ALLOWLISTED (T4 P0).
//!
//! `Fatal` is the one engine error nothing catches: the call shell rolls the call back and the
//! handler discards the transaction, so on chain it fails the block. After T4 it means exactly two
//! things — a storage-layer read error (`host::db_err`, a node fault another node need not share)
//! and the shell's own dispatch-table mismatch — plus the places that re-raise one. A new producer
//! is a new way to halt a node, so it must be a reviewed decision, not a drive-by: this scan walks
//! the non-test sources of `perp-engine` and `perp-core` and fails on any file whose count of
//! `PerpError::Fatal(` / `perp_fatal_invariant_err(` exceeds its entry below (a file not listed
//! may have none).
//!
//! The counts are AT MOST, so removing a producer never fails the scan. Comment lines are skipped,
//! so documentation may name the variant freely. Unit-test modules inside a listed file are
//! counted (the scan reads text, not `cfg`s); their lines are in the allowance and say so.

use std::path::{Path, PathBuf};

/// `(path under crates/, at most this many producer occurrences, why)`.
const ALLOWLIST: &[(&str, usize, &str)] = &[
    // The definitions: the Display arm, the `perp_fatal_invariant_err` constructor and its body.
    ("perp-core/src/error.rs", 3, "definitions"),
    // `db_err` (every storage-layer error) and its unit test.
    ("perp-engine/src/host.rs", 2, "db_err + its unit test"),
    // The shell's Err arm (a pattern: Fatal propagates) and the dispatch-table mismatch.
    ("perp-engine/src/call.rs", 2, "shell Err arm + dispatch mismatch"),
    // The best-effort GC re-raises a Fatal (pattern + re-construction).
    ("perp-engine/src/account/signing.rs", 2, "match patterns"),
    // The test-only failpoint (`fault-inject`): the injected Fatal, and the unit tests of the
    // write and read failpoints (the read failpoint itself goes through `host::db_err`).
    ("perp-engine/src/fault.rs", 3, "the injected Fatal + its unit tests"),
    // The debug-build cross-check re-raises a Fatal instead of swallowing it.
    ("perp-engine/src/margin/view.rs", 1, "the Fatal re-raise"),
];

const NEEDLES: [&str; 2] = ["PerpError::Fatal(", "perp_fatal_invariant_err("];

fn is_test_source(rel: &str) -> bool {
    let file = rel.rsplit('/').next().unwrap_or(rel);
    rel.contains("/tests/") || file == "tests.rs" || file.ends_with("_tests.rs")
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Producer occurrences in `src`, comment lines skipped.
fn count(src: &str) -> usize {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .map(|l| NEEDLES.iter().map(|n| l.matches(n).count()).sum::<usize>())
        .sum()
}

#[test]
fn fatal_producers_are_allowlisted() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("crates/").to_path_buf();
    let mut files = Vec::new();
    for root in ["perp-engine/src", "perp-core/src"] {
        walk(&crates.join(root), &mut files);
    }
    assert!(files.len() > 50, "the scan found only {} sources — wrong root?", files.len());
    // Submodule sources are scanned like any other: the seen log (the replay guard's module, moved
    // out of `storage.rs` by TS-1) is one.
    for must in ["perp-engine/src/storage.rs", "perp-engine/src/storage/seen_log.rs"] {
        assert!(
            files.iter().any(|p| p.ends_with(must)) && !is_test_source(must),
            "{must} is not scanned"
        );
    }
    let mut over = Vec::new();
    let mut seen = 0usize;
    for path in &files {
        let rel = path
            .strip_prefix(&crates)
            .expect("under crates/")
            .to_string_lossy()
            .replace('\\', "/");
        if is_test_source(&rel) {
            continue;
        }
        let src = std::fs::read_to_string(path).expect("read source");
        let n = count(&src);
        seen += n;
        let allowed = ALLOWLIST.iter().find(|(f, ..)| *f == rel).map_or(0, |(_, max, _)| *max);
        if n > allowed {
            over.push(format!("{rel}: {n} producer(s), allowlisted {allowed}"));
        }
    }
    assert!(
        over.is_empty(),
        "new PerpError::Fatal producer(s) — a new way to fail the block. Fatal is reserved for \
         storage-layer errors (host::db_err) and the shell's dispatch mismatch; an engine fault \
         that is a property of the state is a Reject. If this one is intended, allowlist it with \
         its reason:\n{}",
        over.join("\n")
    );
    // The scan sees the producers it allowlists (a scan that matched nothing would pass vacuously).
    assert!(seen >= 3, "the scan matched only {seen} producers");
}

/// The scan's own matcher: a comment line is not a producer, a code line is.
#[test]
fn the_fatal_scan_skips_comments_and_counts_code() {
    assert_eq!(count("// PerpError::Fatal(x)\n    /// PerpError::Fatal(y)"), 0);
    assert_eq!(count("Err(PerpError::Fatal(e)) => Err(PerpError::Fatal(e)),"), 2);
    assert_eq!(count("    perp_fatal_invariant_err(\"x\")"), 1);
    assert!(is_test_source("perp-engine/src/trading/tests/golden.rs"));
    assert!(is_test_source("perp-engine/src/storage/commitment_tests.rs"));
    assert!(!is_test_source("perp-engine/src/host.rs"));
}
