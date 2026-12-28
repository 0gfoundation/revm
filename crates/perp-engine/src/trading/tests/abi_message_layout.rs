const IFACE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/interface.rs"));

/// Sum of the declared field widths for the `Message:` block naming `prefix`.
///
/// The prefix contributes its own byte length; every later `name(N)` contributes `N`. Where the
/// doc also annotates the prefix as `"..."(N)` the two must agree — a free consistency check on
/// the one width a reader is most likely to hand-count wrong.
fn declared_width(prefix: &str) -> usize {
    let needle = format!("\"{prefix}\"");
    let start = IFACE
        .find(&format!("Message: {needle}"))
        .unwrap_or_else(|| panic!("no `Message:` block for {prefix}"));
    // The layout runs to the first line that is not a continuation of the doc comment.
    let block: String = IFACE[start..]
        .lines()
        .take_while(|l| l.contains("||") || l.contains("Message:"))
        .collect::<Vec<_>>()
        .join(" ");

    let mut total = prefix.len();
    let after_prefix = &block[block.find(&needle).unwrap() + needle.len()..];
    if let Some(rest) = after_prefix.strip_prefix('(') {
        let n: usize = rest[..rest.find(')').unwrap()].parse().unwrap();
        assert_eq!(n, prefix.len(), "{prefix}: annotated width disagrees with the literal");
    }
    for seg in after_prefix.split("||") {
        let Some(open) = seg.find('(') else { continue };
        let Some(close) = seg[open..].find(')') else { continue };
        // Skip the prefix's own annotation, already counted.
        if seg[..open].trim().is_empty() {
            continue;
        }
        if let Ok(n) = seg[open + 1..open + close].parse::<usize>() {
            total += n;
        }
    }
    total
}

/// Each documented layout must sum to the message the engine actually signs.
#[test]
fn the_documented_widths_sum_to_the_real_message_lengths() {
    for (prefix, len) in [
        ("perpdex_v1_order", 105usize),
        ("perpdex_v1_cancel", 102),
        ("perpdex_v1_leverage", 80),
        ("perpdex_v1_xfer_to", 71),
        ("perpdex_v1_xfer_from", 73),
        ("perpdex_v1_margintype", 75),
        // v44 V5a.
        ("perpdex_v1_mass_cancel", 75),
        // v46 A1.
        ("perpdex_v1_margin_add", 82),
        ("perpdex_v1_margin_remove", 85),
        // v46 A2.
        ("perpdex_v1_key_revoke", 66),
        // v47.
        ("perpdex_v1_tpsl_order", 126),
        ("perpdex_v1_single_modify", 134),
    ] {
        assert_eq!(
            declared_width(prefix),
            len,
            "interface.rs's layout for {prefix} does not sum to the message the engine signs"
        );
    }
}

/// `modifyOrdersSigned`'s variable-length message (v46 B, spec Q32): the doc's header widths sum to
/// the code's 71 bytes, the doc quotes `71 + 32·Nc + 44·Np`, and the digest the engine builds has
/// exactly that length for a few list sizes.
#[test]
fn the_modify_message_width_matches_the_code() {
    let start = IFACE.find("Message: \"perpdex_v1_modify\"").expect("no modify Message: block");
    let block: String = IFACE[start..]
        .lines()
        .take_while(|l| l.contains("||") || l.contains("Message:"))
        .collect::<Vec<_>>()
        .join(" ");
    // The fixed fields: everything before the item group but the id group.
    let mut header = "perpdex_v1_modify".len();
    for seg in block.split("||") {
        let seg = seg.trim();
        if seg.starts_with("Np x") {
            break;
        }
        if seg.starts_with("Nc x") || seg.contains("perpdex_v1_modify") {
            continue;
        }
        if let (Some(open), Some(close)) = (seg.find('('), seg.find(')')) {
            if let Ok(n) = seg[open + 1..close].split(',').next().unwrap().parse::<usize>() {
                header += n;
            }
        }
    }
    assert_eq!(header, 71, "interface.rs's modify header widths do not sum to 71");
    assert!(
        IFACE.contains("= 71 + 32·Nc + 44·Np bytes"),
        "the doc's modify length formula drifted"
    );
    let item = crate::interface::IPerpDex::PlaceItem {
        marketId: 1,
        side: 0,
        price: 1,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: Default::default(),
        flags: 0,
    };
    for (nc, np) in [(0usize, 1usize), (1, 0), (3, 2), (256, 64)] {
        let ids = vec![primitives::FixedBytes([7u8; 32]); nc];
        let orders = vec![item.clone(); np];
        let zero = primitives::Address::ZERO;
        let msg = crate::trading::modify_message(1, zero, 0, 0, 0, 0, &ids, &orders);
        assert_eq!(msg.len(), 71 + 32 * nc + 44 * np, "({nc}, {np})");
    }
}

/// The batch item width the doc quotes must match the digest's `ITEM`, and the ABI-encoded
/// width it contrasts against must match `PLACE_ITEM_ENCODED_LEN`. Both were stale at once
/// after `flags` landed — the doc said 43 and 224 against 44 and 256.
#[test]
fn the_batch_item_widths_match_the_code() {
    assert!(
        IFACE.contains("// 44 bytes per item"),
        "interface.rs's batch item width drifted from the digest's ITEM (44)"
    );
    assert_eq!(
        crate::batch::PLACE_ITEM_ENCODED_LEN,
        256,
        "if this changes, the ABI-encoding contrast in interface.rs moves with it"
    );
}
