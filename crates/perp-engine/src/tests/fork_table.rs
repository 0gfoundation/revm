//! The selector table of [`PerpFork::Launch`], frozen as text (hardfork spec §6): which selectors
//! exist, what each costs, which are static, signed or usable as a sub-account, and the batch
//! prices computed outside the table.
//!
//! A new selector belongs in `call::FORK_SELECTORS` under its fork and does not appear here. Until
//! mainnet the launch rules may still change in place: regenerate with
//! `PERP_BLESS=1 cargo test -p perp-engine --lib launch_table`.

use std::{fmt::Write as _, path::PathBuf};

use crate::{
    account::sub_account::{sub_account_selector_allowed, AS_SUB_ACCOUNT_OVERHEAD_GAS},
    batch::{batch_gas, modify_gas, MAX_BATCH_CANCEL, MAX_BATCH_PLACE, MAX_BATCH_PRICE_MARKETS},
    call::{is_signed_selector, selector_active, selector_entry, selectors_map},
    fork::PerpFork,
    CANCEL_ORDER_GAS, PLACE_ORDER_GAS, UPDATE_INDEX_PRICE_GAS,
};

/// The selectors in force at [`PerpFork::LATEST`], for the tests that classify every one of them
/// (the table itself also holds the test fork's under `test-fork`).
pub(crate) fn latest_selectors() -> impl Iterator<Item = [u8; 4]> {
    selectors_map().keys().copied().filter(|s| selector_active(*s, PerpFork::LATEST))
}

/// The selectors of [`PerpFork::Launch`], for the tests pinned to those rules.
pub(crate) fn launch_selectors() -> impl Iterator<Item = [u8; 4]> {
    selectors_map().keys().copied().filter(|s| selector_active(*s, PerpFork::Launch))
}

fn render() -> String {
    let fork = PerpFork::Launch;
    let mut sels: Vec<_> = selectors_map().keys().copied().collect();
    sels.sort_unstable();
    let mut out = String::from("selector gas static signed sub_account\n");
    for s in sels {
        let Some((gas, is_static)) = selector_entry(s, fork) else { continue };
        let (signed, sub) = (is_signed_selector(s), sub_account_selector_allowed(s, fork));
        let hex = primitives::hex::encode(s);
        let flags = [is_static, signed, sub].map(|b| if b { "yes" } else { "-" }).join(" ");
        writeln!(out, "{hex} {gas} {flags}").unwrap();
    }
    for n in [0, 1, MAX_BATCH_CANCEL] {
        writeln!(out, "batch cancel {n}: {}", batch_gas(n, CANCEL_ORDER_GAS)).unwrap();
    }
    for n in [0, 1, MAX_BATCH_PLACE] {
        writeln!(out, "batch place {n}: {}", batch_gas(n, PLACE_ORDER_GAS)).unwrap();
    }
    for (c, p) in [(0, 0), (1, 1), (MAX_BATCH_CANCEL, MAX_BATCH_PLACE)] {
        writeln!(out, "modify {c}+{p}: {}", modify_gas(c, p)).unwrap();
    }
    for n in [1, MAX_BATCH_PRICE_MARKETS] {
        writeln!(out, "batch price {n}: {}", batch_gas(n, UPDATE_INDEX_PRICE_GAS)).unwrap();
    }
    writeln!(out, "asSubAccount overhead: {AS_SUB_ACCOUNT_OVERHEAD_GAS}").unwrap();
    out
}

#[test]
fn the_launch_table_is_frozen() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/tests/fixtures/fork_launch_table.txt");
    let got = render();
    if std::env::var("PERP_BLESS").is_ok() {
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).expect("the launch table fixture");
    for (g, w) in got.lines().zip(want.lines()) {
        assert_eq!(g, w, "the launch selector table moved");
    }
    assert_eq!(got.lines().count(), want.lines().count(), "the launch selector set moved");
}

/// `selector_entry` is the only production reader of the table: anything that reads
/// `selectors_map()` directly would see a selector before its fork.
#[test]
fn production_code_reads_the_table_through_the_gate() {
    fn scan(dir: &std::path::Path, hits: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let (path, name) = (e.path(), e.file_name().into_string().unwrap());
            if path.is_dir() {
                if name != "tests" {
                    scan(&path, hits);
                }
            } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                for l in text.lines().filter(|l| !l.trim_start().starts_with("//")) {
                    if l.contains("selectors_map()") {
                        hits.push(l.trim().to_string());
                    }
                }
            }
        }
    }
    let mut hits = Vec::new();
    scan(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"), &mut hits);
    hits.sort_unstable();
    assert_eq!(
        hits,
        [
            "let &entry = selectors_map().get(&selector)?;",
            "pub(crate) fn selectors_map() -> &'static HashMap<[u8; 4], (u64, bool)> {",
        ]
    );
}
