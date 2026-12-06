//! Every arithmetic-overflow reject names its site through `perp_overflow` (T2 E2).
//!
//! The owner rule (2026-11-24) makes an overflow fail only its own transaction, with a clean revert
//! that says so: `arithmetic overflow (<site>)` ([`crate::errors::perp_overflow`]). A reject that
//! still SPELLS an overflow as a plain text (`perp_err("… overflow")`, `"… exceeds i64"`) is one the
//! batch layer, T4's sweep arms and every client would read as some other refusal. This scan walks
//! the non-test sources of `perp-engine` and `perp-core` and fails on any string literal passed to a
//! plain reject constructor (`perp_err(` / `PerpError::Reject(`) that ends in `overflow` or
//! `underflow`, or contains `exceeds i64` / `exceeds u64` / `exceeds i128` / `exceeds u128`, unless
//! it is in [`ALLOWLIST`] — the caps and validation refusals that only LOOK like one.
//!
//! What it reads (challenge H1):
//! - every `.rs` file under both crates' `src`, except test sources (`…/tests/…`, `tests.rs`,
//!   `*_tests.rs`);
//! - inside a file, everything except the brace-delimited BODY of an inline
//!   `#[cfg(test)] mod x { … }` (scanning resumes after its closing brace) and a
//!   `#[cfg(test)] mod x;` declaration. Comments, string and char literals are masked first, so a
//!   brace in a literal or a `#[cfg(test)]` named in a doc comment cannot move the skip;
//! - every string literal inside the constructor's parentheses, wherever the call is wrapped.
//!
//! `perp_invariant_err` / `perp_fatal_invariant_err` texts are not scanned: an invariant is a bug
//! report, whatever it says. The allowlist grows only with a one-line reason per entry.

use std::path::{Path, PathBuf};

/// `(exact literal, why it is not an arithmetic overflow)`. Every entry must still occur in the
/// scanned sources (a stale entry fails the scan).
const ALLOWLIST: &[(&str, &str)] = &[
    ("corrupt cross-legs blob (varint overflow)", "a decode error of a corrupt blob"),
    ("perp wallet: balance overflow", "the MAX_PERP_WALLET_BALANCE ceiling of a user credit"),
    ("perp wallet: amount exceeds i64::MAX", "the per-operation amount cap of credit/debit_perp"),
    (
        "vaultDeposit: total balance would exceed i64::MAX",
        "the spot balance cap of a vault deposit",
    ),
    (
        "internalTransfer: destination balance would exceed i64::MAX",
        "the spot balance cap of an internal transfer",
    ),
    ("{prefix}: maxQuantity must be <= i64::MAX", "market config validation"),
    ("{prefix}: maxPrice must be <= i64::MAX", "market config validation"),
    ("{prefix}: maxPrice * maxQuantity exceeds numeric limits", "market config validation"),
    ("{prefix}: max order value must be <= i64::MAX quote units", "market config validation"),
    (
        "setLeverage: -2027 position exceeds the market's maximum notional",
        "Binance's -2027 tier refusal",
    ),
];

/// The plain reject constructors whose literal arguments are scanned.
const CONSTRUCTORS: [&str; 2] = ["perp_err(", "PerpError::Reject("];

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

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A raw string opening at `i` (`r"`, `r#"`, `br#"`, …, not preceded by an identifier char):
/// `(index of its first content char, number of hashes)`.
fn raw_string_at(src: &[char], i: usize) -> Option<(usize, usize)> {
    if i > 0 && is_ident(src[i - 1]) {
        return None;
    }
    let mut k = match (src.get(i), src.get(i + 1)) {
        (Some('r'), _) => i + 1,
        (Some('b'), Some('r')) => i + 2,
        _ => return None,
    };
    let hashes_from = k;
    while src.get(k) == Some(&'#') {
        k += 1;
    }
    (src.get(k) == Some(&'"')).then_some((k + 1, k - hashes_from))
}

/// `src` with every comment and every string/char literal's CONTENT replaced by spaces (newlines
/// kept, so offsets and line numbers hold), plus the `(start, end)` char span of each string
/// literal's content. In the masked text braces, brackets and attributes are code-level only.
fn mask(src: &[char]) -> (Vec<char>, Vec<(usize, usize)>) {
    let mut out = src.to_vec();
    let mut lits = Vec::new();
    let blank = |out: &mut Vec<char>, from: usize, to: usize| {
        for c in &mut out[from..to] {
            if *c != '\n' {
                *c = ' ';
            }
        }
    };
    let n = src.len();
    let mut i = 0;
    while i < n {
        let c = src[i];
        if c == '/' && i + 1 < n && src[i + 1] == '/' {
            let end = (i..n).find(|&k| src[k] == '\n').unwrap_or(n);
            blank(&mut out, i, end);
            i = end;
        } else if c == '/' && i + 1 < n && src[i + 1] == '*' {
            let (mut depth, mut k) = (1, i + 2);
            while k < n && depth > 0 {
                if src[k] == '/' && k + 1 < n && src[k + 1] == '*' {
                    depth += 1;
                    k += 2;
                } else if src[k] == '*' && k + 1 < n && src[k + 1] == '/' {
                    depth -= 1;
                    k += 2;
                } else {
                    k += 1;
                }
            }
            blank(&mut out, i, k);
            i = k;
        } else if let Some((start, hashes)) = raw_string_at(src, i) {
            // A raw string: content up to a `"` followed by the same number of hashes.
            let mut j = start;
            let end = loop {
                if j >= n {
                    break n;
                }
                if src[j] == '"' && (0..hashes).all(|h| j + 1 + h < n && src[j + 1 + h] == '#') {
                    break j;
                }
                j += 1;
            };
            lits.push((start, end));
            blank(&mut out, start, end);
            i = (end + 1 + hashes).min(n);
        } else if c == '"' {
            let start = i + 1;
            let mut j = start;
            while j < n && src[j] != '"' {
                j += if src[j] == '\\' { 2 } else { 1 };
            }
            let end = j.min(n);
            lits.push((start, end));
            blank(&mut out, start, end);
            i = end + 1;
        } else if c == '\'' {
            // A char literal (`'x'`, `'"'`, `'\n'`, `'\''`, `'\u{..}'`) is blanked; a lifetime
            // (`'a`) is code. An escape's closing quote is searched past the escaped char.
            if i + 1 < n && src[i + 1] == '\\' {
                let end = (i + 3..n).find(|&k| src[k] == '\'').unwrap_or(n);
                blank(&mut out, i + 1, end);
                i = end + 1;
            } else if i + 2 < n && src[i + 2] == '\'' {
                blank(&mut out, i + 1, i + 2);
                i += 3;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    (out, lits)
}

/// The index of the bracket closing the one at `open` (`(`/`)`, `[`/`]` or `{`/`}`) in `masked`.
fn matching(masked: &[char], open: usize) -> usize {
    let (o, c) = (masked[open], match masked[open] {
        '(' => ')',
        '[' => ']',
        _ => '}',
    });
    let mut depth = 0usize;
    for (k, &ch) in masked.iter().enumerate().skip(open) {
        if ch == o {
            depth += 1;
        } else if ch == c {
            depth -= 1;
            if depth == 0 {
                return k;
            }
        }
    }
    masked.len()
}

fn skip_ws(masked: &[char], mut k: usize) -> usize {
    while k < masked.len() && masked[k].is_whitespace() {
        k += 1;
    }
    k
}

fn starts_with_at(masked: &[char], k: usize, s: &str) -> bool {
    s.chars().enumerate().all(|(d, ch)| masked.get(k + d) == Some(&ch))
}

/// The char ranges of `masked` that are test-only: an inline `#[cfg(test)] mod x { … }` (attribute
/// through closing brace) and a `#[cfg(test)] mod x;` declaration. `#[cfg(all(test, …))]` counts as
/// `#[cfg(test)]`. Any other `#[cfg(test)]` item is scanned (conservative).
fn test_module_spans(masked: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut k = 0;
    while k < masked.len() {
        if !["#[cfg(test)]", "#[cfg(all(test,"].iter().any(|a| starts_with_at(masked, k, a)) {
            k += 1;
            continue;
        }
        let start = k;
        // Past this attribute and any further ones.
        let mut j = matching(masked, k + 1) + 1;
        loop {
            j = skip_ws(masked, j);
            if masked.get(j) == Some(&'#') && masked.get(j + 1) == Some(&'[') {
                j = matching(masked, j + 1) + 1;
            } else {
                break;
            }
        }
        // Optional visibility, then `mod <ident>`.
        if starts_with_at(masked, j, "pub") && !masked.get(j + 3).copied().is_some_and(is_ident) {
            j = skip_ws(masked, j + 3);
            if masked.get(j) == Some(&'(') {
                j = skip_ws(masked, matching(masked, j) + 1);
            }
        }
        if starts_with_at(masked, j, "mod") && masked.get(j + 3).is_some_and(|c| c.is_whitespace())
        {
            j = skip_ws(masked, j + 3);
            while j < masked.len() && is_ident(masked[j]) {
                j += 1;
            }
            j = skip_ws(masked, j);
            match masked.get(j) {
                Some(';') => {
                    spans.push((start, j + 1));
                    k = j + 1;
                    continue;
                }
                Some('{') => {
                    let end = matching(masked, j) + 1;
                    spans.push((start, end));
                    k = end;
                    continue;
                }
                _ => {}
            }
        }
        k = start + 1;
    }
    spans
}

/// One scanned file: its production text (test-module spans blanked, as in [`mask`]), the line
/// the first test module ENDS on, and every `(1-based line, literal)` passed to a plain reject
/// constructor in the production text.
struct Scanned {
    production: String,
    first_test_module_end_line: Option<usize>,
    reject_literals: Vec<(usize, String)>,
}

fn scan(src: &str) -> Scanned {
    let chars: Vec<char> = src.chars().collect();
    let newlines: Vec<usize> =
        chars.iter().enumerate().filter(|(_, &c)| c == '\n').map(|(k, _)| k).collect();
    let line_of = |at: usize| 1 + newlines.partition_point(|&nl| nl < at);
    let (mut masked, lits) = mask(&chars);
    let mut production = chars.clone();
    let spans = test_module_spans(&masked);
    for &(from, to) in &spans {
        for k in from..to.min(chars.len()) {
            if chars[k] != '\n' {
                masked[k] = ' ';
                production[k] = ' ';
            }
        }
    }
    let mut reject_literals = Vec::new();
    for needle in CONSTRUCTORS {
        let mut k = 0;
        while k < masked.len() {
            let hit = starts_with_at(&masked, k, needle) && !(k > 0 && is_ident(masked[k - 1]));
            if !hit {
                k += 1;
                continue;
            }
            let open = k + needle.len() - 1;
            let close = matching(&masked, open);
            for &(from, to) in lits.iter().filter(|(from, _)| *from > open && *from < close) {
                reject_literals.push((line_of(from), chars[from..to].iter().collect()));
            }
            k = open + 1;
        }
    }
    reject_literals.sort();
    Scanned {
        production: production.into_iter().collect(),
        first_test_module_end_line: spans.first().map(|&(_, to)| line_of(to.saturating_sub(1))),
        reject_literals,
    }
}

/// The rule: a literal that spells an arithmetic overflow as plain text.
fn spells_an_overflow(lit: &str) -> bool {
    lit.ends_with("overflow")
        || lit.ends_with("underflow")
        || ["exceeds i64", "exceeds u64", "exceeds i128", "exceeds u128"]
            .iter()
            .any(|p| lit.contains(p))
}

#[test]
fn every_overflow_reject_names_its_site() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("crates/").to_path_buf();
    let mut files = Vec::new();
    for root in ["perp-engine/src", "perp-core/src"] {
        walk(&crates.join(root), &mut files);
    }
    assert!(files.len() > 50, "the scan found only {} sources — wrong root?", files.len());
    let mut offenders = Vec::new();
    let mut checked = 0usize;
    let mut allowlist_seen = vec![false; ALLOWLIST.len()];
    let mut scanned_files = std::collections::BTreeMap::new();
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
        let scanned = scan(&src);
        for (line, lit) in &scanned.reject_literals {
            checked += 1;
            if let Some(i) = ALLOWLIST.iter().position(|(a, _)| a == lit) {
                allowlist_seen[i] = true;
            } else if spells_an_overflow(lit) {
                offenders.push(format!("{rel}:{line}: \"{lit}\""));
            }
        }
        scanned_files.insert(rel, scanned);
    }
    assert!(
        offenders.is_empty(),
        "an arithmetic-overflow reject spelled as plain text — use `perp_overflow(\"<site>\")` \
         (the text becomes `arithmetic overflow (<site>)`), or allowlist a cap / validation \
         refusal with its reason:\n{}",
        offenders.join("\n")
    );
    let stale: Vec<_> =
        ALLOWLIST.iter().zip(&allowlist_seen).filter(|(_, seen)| !**seen).map(|(e, _)| e.0).collect();
    assert!(stale.is_empty(), "allowlist entries no longer in the sources: {stale:?}");
    // Non-vacuous: the scan really read the reject texts.
    assert!(checked > 300, "the scan checked only {checked} reject literals");

    // Coverage: the replay guard's own module (TS-1 moved it out of `storage.rs`) is scanned as
    // production code — its overflow is `perp_overflow("seen log: page index")`.
    let seen_log = scanned_files
        .get("perp-engine/src/storage/seen_log.rs")
        .expect("perp-engine/src/storage/seen_log.rs not scanned");
    assert!(seen_log.production.contains("pub fn mark_signature_seen<H: PerpHost>("));
    assert!(seen_log.production.contains("perp_overflow(\"seen log: page index\")"));

    // Coverage (challenge H1): each of these files has an inline test module ABOVE production
    // code; the scan must read past it. The markers are production lines below that module.
    for (file, marker) in [
        ("perp-engine/src/storage.rs", "pub fn save_position<H: PerpHost>("),
        ("perp-engine/src/margin/view.rs", "let narrow_u64 = |v: u128, what: &str|"),
        ("perp-engine/src/margin/view.rs", "let narrow_i64 = |v: i128, what: &str|"),
        ("perp-engine/src/margin/margin_type.rs", "pub fn run_set_margin_type<H: PerpHost>("),
        ("perp-core/src/codec.rs", "pub fn unpack_order_ids("),
    ] {
        let scanned = scanned_files.get(file).unwrap_or_else(|| panic!("{file} not scanned"));
        let prod = &scanned.production;
        let at = prod.find(marker).unwrap_or_else(|| panic!("{file}: `{marker}` not scanned"));
        let marker_line = 1 + prod[..at].matches('\n').count();
        let module_end = scanned.first_test_module_end_line.expect("an inline test module");
        assert!(marker_line > module_end, "{file}: `{marker}` must sit below a test module");
    }
}

/// The scanner's own behaviour, on a planted source: a literal after an inline test module is
/// flagged; one inside it, or in a `#[cfg(test)] mod x;` file, is not; a `#[cfg(test)]` in a doc
/// comment and braces inside literals do not move the skip; a literal on the line after the call is
/// found; an invariant is not scanned.
#[test]
fn the_overflow_scan_reads_past_an_inline_test_module() {
    let src = r##"
/// Names `#[cfg(test)]` in a doc comment { — not an attribute.
fn a() -> E { perp_err("a: before the module overflow") }
#[cfg(test)]
pub(crate) mod bench_counter {
    fn t() { perp_err("inside the test module overflow"); let _ = ('{', "}}{", r#"{"#, '\'', '"'); }
    #[cfg(test)]
    mod nested { fn u() { perp_err("nested overflow"); } }
}
fn b() -> E { perp_err("b: planted after the test module overflow") }
#[cfg(test)]
mod tests;
fn c() -> E {
    perp_err(
        "c: on the next line underflow",
    )
}
#[cfg(test)]
#[allow(dead_code)]
mod more { fn v() { perp_err(format!("{x}: in a test module exceeds i64")); } }
fn d() -> E { perp_invariant_err("d: an invariant overflow") }
fn e() -> E { perp_err(format!("{who}: e exceeds u64", who = 'x')) }
fn f() -> E { PerpError::Reject("f: direct overflow".into()) }
fn g() -> E { perp_err("g: a fine refusal") }
"##;
    let scanned = scan(src);
    let flagged: Vec<_> = scanned
        .reject_literals
        .iter()
        .filter(|(_, lit)| spells_an_overflow(lit))
        .map(|(_, lit)| lit.as_str())
        .collect();
    assert_eq!(
        flagged,
        [
            "a: before the module overflow",
            "b: planted after the test module overflow",
            "c: on the next line underflow",
            "{who}: e exceeds u64",
            "f: direct overflow",
        ]
    );
    assert!(scanned.reject_literals.iter().any(|(_, l)| l == "g: a fine refusal"));
    assert!(!scanned.production.contains("inside the test module"));
    assert!(!scanned.production.contains("mod tests;"));
    assert!(scanned.production.contains("fn c() -> E"));
    assert_eq!(scanned.first_test_module_end_line, Some(9));
    // The legacy rule, and its exemptions.
    assert!(spells_an_overflow("x: y overflow") && spells_an_overflow("x: y exceeds i64::MAX"));
    assert!(!spells_an_overflow("corrupt cross-legs blob (varint overflow)"));
    assert!(!spells_an_overflow("arithmetic overflow (x: y)"));
}
