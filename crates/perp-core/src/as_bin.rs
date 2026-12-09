//! type used for serialization

use primitives::{hex::FromHex, Address, U256};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Str used in msgpack
#[derive(Debug, Clone, PartialEq)]
pub struct AsBinStr(pub String);

impl Serialize for AsBinStr {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_bytes(self.0.as_bytes())
    }
}

impl<'de> Deserialize<'de> for AsBinStr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let bytes: Vec<u8> = Deserialize::deserialize(deserializer)?;
        let s = String::from_utf8(bytes).map_err(serde::de::Error::custom)?;
        Ok(AsBinStr(s))
    }
}

impl From<String> for AsBinStr {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for AsBinStr {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<Address> for AsBinStr {
    fn from(value: Address) -> Self {
        value.to_string().to_lowercase().into()
    }
}

impl From<AsBinStr> for Address {
    fn from(value: AsBinStr) -> Self {
        Address::from_hex(value.0).unwrap()
    }
}

impl From<U256> for AsBinStr {
    fn from(value: U256) -> Self {
        value.to_string().into()
    }
}

impl From<AsBinStr> for U256 {
    fn from(value: AsBinStr) -> Self {
        U256::from_str_radix(&value.0, 10).unwrap()
    }
}

/// `#[serde(with = "opt_address_bin")]` for an `Option<Address>` field: `None` → msgpack `nil`
/// (1 byte), `Some(a)` → a 20-byte msgpack `bin` (22 bytes) — the same `serde_bytes` encoding
/// [`crate::types::Order::owner`] uses for its raw `[u8; 20]`, while letting the field keep the
/// `Address` type. (perp-core builds `primitives` without its `serde` feature, so `Address` has no
/// `Serialize` of its own here.)
pub mod opt_address_bin {
    use primitives::Address;
    use serde::{Deserializer, Serializer};

    /// `None` → `nil`, `Some(a)` → `bin(20)`.
    pub fn serialize<S: Serializer>(v: &Option<Address>, s: S) -> Result<S::Ok, S::Error> {
        serde_bytes::serialize(&v.map(|a| a.0 .0), s)
    }

    /// Inverse of [`serialize`].
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Address>, D::Error> {
        let raw: Option<[u8; 20]> = serde_bytes::deserialize(d)?;
        Ok(raw.map(Address::from))
    }
}

/// `#[serde(with = "address_bin")]` for an `Address` field: always a 20-byte msgpack `bin`
/// (22 bytes) — [`opt_address_bin`] without the `None`, and the same bytes `encode(&Address)` gives
/// a bare address blob (`admn`, `gard`, `valt`).
pub mod address_bin {
    use primitives::Address;
    use serde::{Deserializer, Serializer};

    /// `a` → `bin(20)`.
    pub fn serialize<S: Serializer>(v: &Address, s: S) -> Result<S::Ok, S::Error> {
        serde_bytes::serialize(&v.0 .0, s)
    }

    /// Inverse of [`serialize`].
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Address, D::Error> {
        let raw: [u8; 20] = serde_bytes::deserialize(d)?;
        Ok(Address::from(raw))
    }
}

/// `#[serde(serialize_with = "crate::as_bin::compact_i128")]` for an `i128` field that holds an
/// `i64`-sized value almost always: the value is written as a plain msgpack int (exactly the bytes an
/// `i64` field writes) whenever it fits in an `i64`, and as rmp's 16-byte big-endian `bin` (its
/// native `i128` form) only beyond that.
///
/// No `deserialize_with` is needed: rmp-serde's `deserialize_i128` reads BOTH forms (every int
/// marker, and a `bin` of length 16), so the field keeps the derived `Deserialize`.
///
/// Canonical — one value has exactly one encoding, which the commitment requires — and
/// byte-identical to the former `i64` field for every in-range value, so widening a field with it
/// moves no stored byte until a value actually leaves the `i64` range.
pub fn compact_i128<S: Serializer>(v: &i128, s: S) -> Result<S::Ok, S::Error> {
    match i64::try_from(*v) {
        Ok(narrow) => s.serialize_i64(narrow),
        Err(_) => s.serialize_i128(*v),
    }
}

/// The `u128` twin of [`compact_i128`], for a `u128` that holds a `u64`-sized value almost always.
/// The value is written as a plain msgpack uint whenever it fits in a `u64` (exactly the bytes a
/// `u64` writes). Beyond that it is written as rmp's 16-byte big-endian `bin`.
///
/// rmp-serde's `deserialize_u128` reads BOTH forms: every int marker, and a `bin` of length 16.
/// It reads the `bin` through its `i128` reader and reinterprets the bits, which is exact for
/// every `u128`. So the field (or the bare blob, via [`crate::codec::encode_compact_u128`]) keeps
/// the derived `Deserialize`. It is canonical, and byte-identical to the former `u64` for every
/// in-range value.
pub fn compact_u128<S: Serializer>(v: &u128, s: S) -> Result<S::Ok, S::Error> {
    match u64::try_from(*v) {
        Ok(narrow) => s.serialize_u64(narrow),
        Err(_) => s.serialize_u128(*v),
    }
}

/// `#[serde(with = "crate::as_bin::u128_halves")]` for a `u128` held IN MEMORY as two `u64` halves
/// `[low, high]` — so a struct carrying it stays 8-byte aligned (a `u128` field raises the struct,
/// and every undo record holding it by value, to 16-byte alignment; `typed_store`'s `Wide` is the
/// same trick for an `i128`). ON THE WIRE it is exactly [`compact_u128`]: a plain msgpack uint while
/// the value fits a `u64` — byte-identical to a former `u64` field — and rmp's 16-byte `bin` past
/// it. Deserialised through rmp's `deserialize_u128`, which reads both forms. Canonical.
pub mod u128_halves {
    use serde::{Deserialize, Deserializer, Serializer};

    /// `[low, high]` of `v` — a lossless split: the two truncating casts each keep exactly one
    /// 64-bit half (the low one directly, the high one after the shift).
    #[inline]
    pub fn split(v: u128) -> [u64; 2] {
        [v as u64, (v >> 64) as u64]
    }

    /// The `u128` whose halves are `h` — the inverse of [`split`].
    #[inline]
    pub fn join(h: [u64; 2]) -> u128 {
        (u128::from(h[1]) << 64) | u128::from(h[0])
    }

    /// The joined value, written compactly ([`super::compact_u128`]).
    pub fn serialize<S: Serializer>(v: &[u64; 2], s: S) -> Result<S::Ok, S::Error> {
        super::compact_u128(&join(*v), s)
    }

    /// Inverse of [`serialize`]: either compact form, split back into halves.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u64; 2], D::Error> {
        Ok(split(u128::deserialize(d)?))
    }
}
