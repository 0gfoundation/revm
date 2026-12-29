//! Canonical blob codec: positional msgpack for struct blobs, plus the raw (non-msgpack)
//! price-level codec. Every byte produced here feeds the chained block commitment —
//! field order in [`crate::types`] is layout-significant.
//!
//! # Changing a stored format across a fork (hardfork spec §7)
//!
//! A fork changes no stored byte by itself: old blobs stay until something rewrites them, so the
//! reader must take both formats for ever, and before the fork the writer must produce the old
//! bytes. The typed structs are encoded at block end, where no fork is known, so the old bytes must
//! follow from the VALUE, not from a version check. In order of preference:
//!
//! 1. A NEW KEY for the new data; absent means default.
//! 2. An APPENDED trailing field with a serde default, omitted while it holds that default. With
//!    several, omit only the trailing run of defaults, and keep `decode(encode(x)) == x`: a running
//!    node keeps the decoded struct while a restarted one reads the bytes.
//! 3. A tag byte that no msgpack value starts with (`0xc1`), when neither fits.
//!
//! Never reorder, remove or retype a field, or change what it means (a new unit in the old bytes is
//! a new format that no test can see). The raw codecs — levels, order-id queues, trailing-stop
//! pages, the seen log, `CrossLegs`, the position registry — have no room for 2 or 3: use a new key.
//! A "delete when default" rule must compare the whole struct. A stored sum of a formula is released
//! under the version it was added under, or rebuilt, when the formula changes. The admin blob
//! (`admn`) never changes: the node's genesis writes it.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::error::{perp_err, PerpError};
use rmp_serde::{Deserializer as RMPDeserializer, Serializer as RMPSerializer};

// ── Generic msgpack helpers ───────────────────────────────────────────────────

pub fn encode<T: Serialize>(val: &T) -> Result<Vec<u8>, PerpError> {
    let mut buf = Vec::new();
    // Positional (array) msgpack: struct field NAMES are NOT serialized (P4/#20) — smaller blobs
    // and faster decode; the decoder reads fields by position via serde's `visit_seq`, so field
    // ORDER in `types/` is layout-significant. While the chain may be wiped an encoding may change
    // freely; across a fork it follows the rules in this module's docs.
    val.serialize(&mut RMPSerializer::new(&mut buf))
        .map_err(|_| perp_err("msgpack encode error"))?;
    Ok(buf)
}

pub fn decode<T: for<'de> Deserialize<'de>>(buf: &[u8]) -> Result<T, PerpError> {
    let mut de = RMPDeserializer::new(buf);
    Deserialize::deserialize(&mut de).map_err(|_| perp_err("msgpack decode error"))
}

/// Encodes a BARE `u128` total, i.e. a blob that is the number itself rather than a struct field
/// (the per-market fee total, the insurance fund), with [`crate::as_bin::compact_u128`]. The
/// result is byte-identical to `encode(&u64)` for every value that fits a `u64`, and rmp's 16-byte
/// `bin` past it. Read it back with `decode::<u128>`, which accepts both forms. One value has
/// exactly one encoding, as the commitment requires.
pub fn encode_compact_u128(v: u128) -> Result<Vec<u8>, PerpError> {
    struct Compact(u128);
    impl Serialize for Compact {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            crate::as_bin::compact_u128(&self.0, s)
        }
    }
    encode(&Compact(v))
}

/// The signed twin of [`encode_compact_u128`], for a BARE `i128` blob: the insurance fund, which
/// may go negative (O15, `docs/perpdex-vault-custody-spec.md` §11). Written with
/// [`crate::as_bin::compact_i128`]: a plain msgpack int whenever the value fits an `i64` (exactly
/// the bytes `encode(&i64)` writes, and so — for every value in `[0, i64::MAX]` — exactly the bytes
/// [`encode_compact_u128`] writes too), and rmp's 16-byte `bin` beyond it. Read it back with
/// `decode::<i128>`, which accepts both forms. Canonical: one value, one encoding.
pub fn encode_compact_i128(v: i128) -> Result<Vec<u8>, PerpError> {
    struct Compact(i128);
    impl Serialize for Compact {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            crate::as_bin::compact_i128(&self.0, s)
        }
    }
    encode(&Compact(v))
}

#[cfg(test)]
mod compact_i128_tests {
    use super::{decode, encode, encode_compact_i128, encode_compact_u128};

    /// A bare `i128` encodes byte-identically to `encode(&i64)` inside the `i64` range — and so to
    /// [`encode_compact_u128`] on `[0, i64::MAX]`, which is why moving the insurance fund from the
    /// unsigned codec to this one moves no stored byte while the fund is in that range. Outside the
    /// `i64` range (±2^64, `i128::MIN` / `MAX`, and `(i64::MAX, u64::MAX]`, where the unsigned
    /// codec wrote a `uint64`) it is the 18-byte `bin`. `decode::<i128>` reads both forms back.
    #[test]
    fn a_bare_i128_encodes_compactly_and_round_trips() {
        for v in [0i64, 1, 127, 128, 255, 65_536, 1 << 40, i64::MAX, -1, -32, -33, -129, i64::MIN] {
            let old = encode(&v).unwrap();
            assert_eq!(encode_compact_i128(i128::from(v)).unwrap(), old, "{v}");
            assert_eq!(decode::<i128>(&old).unwrap(), i128::from(v), "{v}");
            if v >= 0 {
                let unsigned = encode_compact_u128(v.unsigned_abs().into()).unwrap();
                assert_eq!(encode_compact_i128(i128::from(v)).unwrap(), unsigned, "{v}");
            }
        }
        for v in [
            i128::from(i64::MAX) + 1,
            i128::from(u64::MAX),
            1 << 64,
            -(1 << 64),
            i128::from(i64::MIN) - 1,
            i128::MAX,
            i128::MIN,
        ] {
            let bytes = encode_compact_i128(v).unwrap();
            // msgpack `bin8` header (2 bytes) + 16 big-endian bytes; an `i64` is at most 9.
            assert_eq!(bytes.len(), 18, "{v}");
            assert_eq!(decode::<i128>(&bytes).unwrap(), v, "{v}");
        }
        // `(i64::MAX, u64::MAX]` is where the two codecs differ on a non-negative value: the
        // unsigned one wrote a `uint64` there, which `decode::<i128>` still reads.
        let old = encode_compact_u128(u128::from(u64::MAX)).unwrap();
        assert_eq!(old.len(), 9);
        assert_eq!(decode::<i128>(&old).unwrap(), i128::from(u64::MAX));
    }
}

#[cfg(test)]
mod compact_u128_tests {
    use super::{decode, encode, encode_compact_u128};

    /// A bare `u128` total encodes byte-identically to the former `u64` blob in range, is the
    /// 18-byte `bin` past it, and decodes back exactly. That includes the switch point
    /// `u64::MAX` / `u64::MAX + 1` and `u128::MAX`. A blob written by the old `u64` codec also
    /// reads as the same `u128`.
    #[test]
    fn a_bare_u128_total_encodes_compactly_and_round_trips() {
        for v in [0u64, 1, 127, 128, 255, 65_536, 1 << 40, u64::MAX >> 1, u64::MAX] {
            let old = encode(&v).unwrap();
            assert_eq!(encode_compact_u128(u128::from(v)).unwrap(), old, "{v}");
            assert_eq!(decode::<u128>(&old).unwrap(), u128::from(v), "{v}");
        }
        for v in [u128::from(u64::MAX) + 1, 1 << 100, u128::MAX] {
            let bytes = encode_compact_u128(v).unwrap();
            // msgpack `bin8` header (2 bytes) + 16 big-endian bytes; a `u64` is at most 9.
            assert_eq!(bytes.len(), 18, "{v}");
            assert_eq!(decode::<u128>(&bytes).unwrap(), v, "{v}");
        }
    }
}


#[inline]
pub fn unpack_order_ids(buf: &[u8]) -> Result<Vec<[u8; 32]>, PerpError> {
    if buf.len() % 32 != 0 {
        return Err(perp_err("corrupt order-id queue blob"));
    }
    Ok(buf
        .chunks_exact(32)
        .map(|chunk| {
            let mut id = [0u8; 32];
            id.copy_from_slice(chunk);
            id
        })
        .collect())
}

/// A price level's FIFO + its live-order count, in ONE blob (count folded in — they are written
/// together on rest/match, so this halves the per-level keys in the delta/commitment and lets the
/// match walk read ids + count in one probe). `ids` = the FIFO: exactly the LIVE
/// (Open/PartiallyFilled) orders of the level, each once, in time priority; `count` = their number.
/// Packed raw as `count(8 BE) ++ id0(32) ++ id1(32) ...` (no msgpack, P4/#20 compactness).
/// `count == 0` means the level is EMPTY → packs to an empty buf (the delete convention).
///
/// A deque, because a level can list thousands of orders and what leaves it one by one leaves mostly
/// at the front (the out-of-band expiry, `cancelMarketOrders`): only the shorter side moves.
#[derive(Clone, Debug, Default)]
pub struct LevelBlob {
    pub count: u64,
    pub ids: VecDeque<[u8; 32]>,
}

/// Packs a [`LevelBlob`]: empty when the level is empty (count 0) → delete; else count prefix + ids.
/// Public so the typed store's `take_delta` (and the engine) reproduce the RAW (non-msgpack) level codec.
#[inline]
pub fn pack_level(b: &LevelBlob) -> Vec<u8> {
    if b.count == 0 {
        return Vec::new();
    }
    let mut buf = Vec::with_capacity(8 + b.ids.len() * 32);
    buf.extend_from_slice(&b.count.to_be_bytes());
    for id in &b.ids {
        buf.extend_from_slice(id);
    }
    buf
}

/// Inverse of [`pack_level`]. Empty buf → empty level (count 0, no ids).
#[inline]
pub fn unpack_level(buf: &[u8]) -> Result<LevelBlob, PerpError> {
    if buf.is_empty() {
        return Ok(LevelBlob::default());
    }
    if buf.len() < 8 {
        return Err(perp_err("corrupt level blob (short)"));
    }
    let count = u64::from_be_bytes(buf[..8].try_into().unwrap());
    let ids = unpack_order_ids(&buf[8..])?.into();
    Ok(LevelBlob { count, ids })
}

