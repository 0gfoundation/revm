//! Storage key derivation for the PerpDEX precompile.
//!
//! Off-trie PerpState keys are **HashMap keys, not state-trie keys**, so they need no
//! cryptographic derivation — only a deterministic, collision-free encoding. Each key is
//! packed directly as `prefix(4) ++ fixed-layout big-endian fields ++ zero-pad` into 32 bytes
//! (catalog #12). This is **injective by construction**: distinct 4-byte prefixes separate
//! namespaces, and fixed-size fields separate entries within a namespace — strictly stronger
//! than keccak's probabilistic collision-resistance, and far cheaper (a `memcpy`, no hash, no
//! heap alloc).
//!
//! Two deliberate exceptions:
//! * [`order_key`] is the **raw 32-byte order id** (no room for a prefix). The order id is
//!   itself a preimage-resistant keccak output, so it cannot be steered onto any structured
//!   (prefixed) key — the same separation the EVM relies on between mapping and scalar slots.
//!
//! (The engine no longer addresses any ERC-20 storage: custody moved to the PerpDexVault contract,
//! which moves its own tokens. The former `erc20_balance_slot` keccak exception is gone.)
//!
//! Changing this layout moves every off-trie key and the block commitment → it is a CHAIN
//! change (requires a chain wipe + golden re-pin + `BLOCK_COMMITMENT_VERSION` bump).

use primitives::{Address, B256};

// ── Key-family prefixes (4-byte, ASCII, must be pairwise distinct) ─────────────
const PFX_ADMIN: [u8; 4] = *b"admn";
const PFX_ACCOUNT: [u8; 4] = *b"acct"; // per-user account (balance + folded fee rates + order nonce)
const PFX_MARKET_FEE_TOTAL: [u8; 4] = *b"mfee"; // per-market collected trading fee total
const PFX_TRADE_COUNT: [u8; 4] = *b"tcnt"; // per-market sequential trade ID counter
const PFX_POSITION: [u8; 4] = *b"pos\x00";
const PFX_BUY_ORDERS: [u8; 4] = *b"bord"; // per-user buy order entries
const PFX_SELL_ORDERS: [u8; 4] = *b"sord"; // per-user sell order entries
const PFX_MARKET: [u8; 4] = *b"mkt\x00";
const PFX_MARKET_HOT: [u8; 4] = *b"mhot"; // per-market grouped hot scalars (MarketHot): mark/BBO/last/OI
const PFX_POSITION_REGISTRY: [u8; 4] = *b"preg"; // per-market set of addresses with an open position
const PFX_USER_MARKETS: [u8; 4] = *b"umkt"; // per-user set of market ids the user is active in
const PFX_CROSS_LEGS: [u8; 4] = *b"xleg"; // per-user state of every position CROSSED in force
const PFX_BID_PRICES: [u8; 4] = *b"bidp"; // sorted Vec<u64> of active bid prices
const PFX_ASK_PRICES: [u8; 4] = *b"askp"; // sorted Vec<u64> of active ask prices
const PFX_BID_LEVEL: [u8; 4] = *b"bidl"; // FIFO queue of order IDs at a bid price
const PFX_ASK_LEVEL: [u8; 4] = *b"askl"; // FIFO queue of order IDs at an ask price
// ── Conditional (algo) order trigger index ────────────────────────────────────────────────────
// Mirrors the book's `bidp`/`bidl` pair exactly: a sorted Vec of trigger prices per direction,
// plus a FIFO of algo order ids at each trigger price. The DIRECTION, not the side, is what
// partitions them — `AlgoOrderType::trigger_up` collapses four (type, side) combinations into two.
//
// Sort orders are chosen so the trigger sweep always walks from the FRONT and stops at the first
// price that does not fire, making the scan cost proportional to how far the mark moved rather
// than to how many algo orders exist:
//   * `aupp` ASCENDING  — fires when `mark >= trigger`, so the lowest triggers fire first.
//   * `adnp` DESCENDING — fires when `mark <= trigger`, so the highest triggers fire first.
const PFX_ALGO_UP_PRICES: [u8; 4] = *b"aupp"; // sorted prices, 8 raw bytes each, ASC  (fires on mark >= trigger)
const PFX_ALGO_DOWN_PRICES: [u8; 4] = *b"adnp"; // sorted prices, 8 raw bytes each, DESC (fires on mark <= trigger)
const PFX_ALGO_UP_LEVEL: [u8; 4] = *b"aupl"; // FIFO of algo order ids at an up-trigger price
const PFX_ALGO_DOWN_LEVEL: [u8; 4] = *b"adnl"; // FIFO of algo order ids at a down-trigger price
const PFX_USER_ALGO_ORDERS: [u8; 4] = *b"ualg"; // per-user per-market Vec of live algo order ids
// ── Trailing stops (TRAILING_STOP_MARKET), perp-engine `trailing` ─────────────────────────────
// Per (market, side): the activated orders live in a paged suffix-extreme STACK of (seq, peak)
// pairs, one FIFO per callback bucket and a DIRECTORY of bucket fronts; orders still waiting for
// their activation price live in a price-sorted pending index. Every list is raw packed bytes,
// never msgpack `Vec<[u8;32]>`. The `side` byte is `Side as u8` (Buy 0, Sell 1).
const PFX_TRAIL_META: [u8; 4] = *b"trlm"; // per-market meta of both sides (stack bounds, caches)
const PFX_TRAIL_STACK: [u8; 4] = *b"trls"; // per (market, side, page) 64 packed (seq, peak) pairs
const PFX_TRAIL_DIR: [u8; 4] = *b"trld"; // per (market, side) bucket-front directory, sorted
const PFX_TRAIL_BUCKET: [u8; 4] = *b"trlb"; // per (market, side, callback bps) FIFO {head, tail}
const PFX_TRAIL_LINK: [u8; 4] = *b"trlo"; // per order: queue links + activation tag
const PFX_TRAIL_PEND_PRICES: [u8; 4] = *b"tpnp"; // per (market, side) sorted pending activation prices
const PFX_TRAIL_PEND_LEVEL: [u8; 4] = *b"tpnl"; // per (market, side, price) pending FIFO {head, tail}
const PFX_API_KEY: [u8; 4] = *b"apik"; // per-user per-slot ed25519 key
const PFX_API_KEY_IDS: [u8; 4] = *b"akid"; // per-user list of registered key_ids
const PFX_ORACLE: [u8; 4] = *b"orcl"; // authorized oracle address (updateIndexPrice role)
const PFX_MARKET_MANAGER: [u8; 4] = *b"mkgr"; // authorized market manager address (addMarket/updateMarket role)
const PFX_GUARDIAN: [u8; 4] = *b"gard"; // authorized guardian address (the emergency-stop switches)
const PFX_GLOBAL_STATUS: [u8; 4] = *b"gsts"; // global trading status + withdrawal pause (GlobalTradingState)
const PFX_VAULT: [u8; 4] = *b"valt"; // current custody vault (vaultDeposit / vaultWithdraw caller)
const PFX_PENDING_VAULT: [u8; 4] = *b"pvlt"; // pending vault change (72-hour timelock)
const PFX_PENDING_ADMIN: [u8; 4] = *b"padm"; // admin nomination (PendingAdmin: nominee + time)
const PFX_FEE_RECIPIENT: [u8; 4] = *b"frcp"; // separately set fee recipient (absent = the admin)
const PFX_WITHDRAWAL_LIMIT: [u8; 4] = *b"wdlm"; // global 24h withdrawal limit + its hourly buckets
const PFX_INDEX_PRICE: [u8; 4] = *b"idxp"; // per-market IndexPriceState
const PFX_INDEX_HISTORY: [u8; 4] = *b"idxh"; // per-market IndexPriceHistory
const PFX_INDEX_MODE: [u8; 4] = *b"idxm"; // per-market IndexModeState (book-EWMA accumulator + handover ramp)
const PFX_BASIS_WINDOW: [u8; 4] = *b"bswn"; // per-market PriceBasisWindow (30s mid samples)
const PFX_BASIS_EWMA: [u8; 4] = *b"bsew"; // per-market PriceBasisEwma (oracle-cadence basis)
const PFX_FUNDING_STATE: [u8; 4] = *b"fund"; // per-market FundingState
const PFX_PREMIUM_ACCUMULATOR: [u8; 4] = *b"pacc"; // per-market PremiumIndexAccumulator
const PFX_INSURANCE_FUND: [u8; 4] = *b"infd"; // global insurance fund balance (signed i128)
const PFX_PENDING_IF_WITHDRAWAL: [u8; 4] = *b"pifw"; // pending insurance-fund withdrawal (72 h)
const PFX_MAX_MAKER_REBATE: [u8; 4] = *b"mrbt"; // global maker-rebate ceiling R (u64 ppm)
const PFX_COMMITMENT: [u8; 4] = *b"cmit"; // global on-trie commitment anchor slot
const PFX_SEEN_SIG: [u8; 4] = *b"seen"; // signed-order replay guard: seen signature markers
const PFX_SEEN_LOG_META: [u8; 4] = *b"snlm"; // seen log: global meta {head, next, tail_bucket, ..}
const PFX_SEEN_LOG_PAGE: [u8; 4] = *b"snlp"; // seen log: one page of marker suffixes, by number
// Retired — never reuse: b"snbk", the per-15 s seen-signature bucket the seen log replaced (TS-1).

/// The prefix of every off-trie blob kind (not the on-trie commitment slot, and not `Order`, whose
/// key is the bare order id). A new kind is added here; the fork baseline then demands that its
/// scenario stores one.
pub const STORED_PREFIXES: &[[u8; 4]] = &[
    PFX_ADMIN,
    PFX_ACCOUNT,
    PFX_MARKET_FEE_TOTAL,
    PFX_TRADE_COUNT,
    PFX_POSITION,
    PFX_BUY_ORDERS,
    PFX_SELL_ORDERS,
    PFX_MARKET,
    PFX_MARKET_HOT,
    PFX_POSITION_REGISTRY,
    PFX_USER_MARKETS,
    PFX_CROSS_LEGS,
    PFX_BID_PRICES,
    PFX_ASK_PRICES,
    PFX_BID_LEVEL,
    PFX_ASK_LEVEL,
    PFX_ALGO_UP_PRICES,
    PFX_ALGO_DOWN_PRICES,
    PFX_ALGO_UP_LEVEL,
    PFX_ALGO_DOWN_LEVEL,
    PFX_USER_ALGO_ORDERS,
    PFX_TRAIL_META,
    PFX_TRAIL_STACK,
    PFX_TRAIL_DIR,
    PFX_TRAIL_BUCKET,
    PFX_TRAIL_LINK,
    PFX_TRAIL_PEND_PRICES,
    PFX_TRAIL_PEND_LEVEL,
    PFX_API_KEY,
    PFX_API_KEY_IDS,
    PFX_ORACLE,
    PFX_MARKET_MANAGER,
    PFX_GUARDIAN,
    PFX_GLOBAL_STATUS,
    PFX_VAULT,
    PFX_PENDING_VAULT,
    PFX_PENDING_ADMIN,
    PFX_FEE_RECIPIENT,
    PFX_WITHDRAWAL_LIMIT,
    PFX_INDEX_PRICE,
    PFX_INDEX_HISTORY,
    PFX_INDEX_MODE,
    PFX_BASIS_WINDOW,
    PFX_BASIS_EWMA,
    PFX_FUNDING_STATE,
    PFX_PREMIUM_ACCUMULATOR,
    PFX_INSURANCE_FUND,
    PFX_PENDING_IF_WITHDRAWAL,
    PFX_MAX_MAKER_REBATE,
    PFX_SEEN_SIG,
    PFX_SEEN_LOG_META,
    PFX_SEEN_LOG_PAGE,
];

// ── Packing helpers (catalog #12: pack, don't hash) ───────────────────────────
// All produce `prefix ++ fields ++ zero-pad` in a stack `[u8; 32]` — no hash, no heap alloc.
// The field layouts are fixed-size + big-endian, so the packed bytes are deterministic across
// validators and enter the block commitment unchanged in structure.

/// `prefix(4) ++ 28 zero` — a parameterless global slot.
const fn packed_const(prefix: [u8; 4]) -> B256 {
    let mut buf = [0u8; 32];
    buf[0] = prefix[0];
    buf[1] = prefix[1];
    buf[2] = prefix[2];
    buf[3] = prefix[3];
    B256::new(buf)
}

/// `prefix(4) ++ market_id(8 BE) ++ 20 zero`.
#[inline]
fn pack_market(prefix: [u8; 4], market_id: u64) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&prefix);
    buf[4..12].copy_from_slice(&market_id.to_be_bytes());
    B256::new(buf)
}

/// `prefix(4) ++ address(20) ++ 8 zero`.
#[inline]
fn pack_addr(prefix: [u8; 4], user: Address) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&prefix);
    buf[4..24].copy_from_slice(user.as_slice());
    B256::new(buf)
}

/// `prefix(4) ++ address(20) ++ market_id(8 BE)` — fills all 32 bytes (the tightest key).
#[inline]
fn pack_addr_market(prefix: [u8; 4], user: Address, market_id: u64) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&prefix);
    buf[4..24].copy_from_slice(user.as_slice());
    buf[24..32].copy_from_slice(&market_id.to_be_bytes());
    B256::new(buf)
}

/// `prefix(4) ++ market_id(8 BE) ++ price(8 BE) ++ 12 zero`.
#[inline]
fn pack_market_price(prefix: [u8; 4], market_id: u64, price: u64) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&prefix);
    buf[4..12].copy_from_slice(&market_id.to_be_bytes());
    buf[12..20].copy_from_slice(&price.to_be_bytes());
    B256::new(buf)
}

/// `prefix(4) ++ market_id(8 BE) ++ side(1) ++ 19 zero`.
#[inline]
fn pack_market_side(prefix: [u8; 4], market_id: u64, side: u8) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&prefix);
    buf[4..12].copy_from_slice(&market_id.to_be_bytes());
    buf[12] = side;
    B256::new(buf)
}

/// `prefix(4) ++ market_id(8 BE) ++ side(1) ++ x(8 BE) ++ 11 zero`.
#[inline]
fn pack_market_side_u64(prefix: [u8; 4], market_id: u64, side: u8, x: u64) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&prefix);
    buf[4..12].copy_from_slice(&market_id.to_be_bytes());
    buf[12] = side;
    buf[13..21].copy_from_slice(&x.to_be_bytes());
    B256::new(buf)
}

/// `prefix(4) ++ address(20) ++ key_id(1) ++ 7 zero`.
#[inline]
fn pack_addr_u8(prefix: [u8; 4], user: Address, key_id: u8) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&prefix);
    buf[4..24].copy_from_slice(user.as_slice());
    buf[24] = key_id;
    B256::new(buf)
}

// ── Commitment anchor (on-trie slot under 0x1003) ──────────────────────────────

/// Global on-trie storage slot under 0x1003 holding the chained commitment over the off-trie
/// PerpState write-stream. Anchored ON the state trie so any perp-write divergence surfaces in
/// the state root and is caught by consensus. 0x1003's on-trie storage holds ONLY this slot, so
/// packing it (`"cmit" ++ zero`) cannot collide with anything.
///
/// Invariant: written ONLY by `storage::flush_commitment` (the per-call fold flush); the
/// accumulator seeds from a single `sload` of this slot.
pub const COMMITMENT_SLOT: B256 = packed_const(PFX_COMMITMENT);

/// See [`COMMITMENT_SLOT`].
#[inline]
pub fn commitment_slot() -> B256 {
    COMMITMENT_SLOT
}

// ── Admin / roles (parameterless global slots) ─────────────────────────────────

/// Single slot storing the admin address (20 bytes, zero = uninitialized).
pub const ADMIN_KEY: B256 = packed_const(PFX_ADMIN);

/// See [`ADMIN_KEY`].
#[inline]
pub fn admin_key() -> B256 {
    ADMIN_KEY
}

// ── Global counters ───────────────────────────────────────────────────────────

/// Per-market sequential trade ID counter.
#[inline]
pub fn trade_count_key(market_id: u64) -> B256 {
    pack_market(PFX_TRADE_COUNT, market_id)
}

// ── Account ─────────────────────────────────────────────────────────────────

#[inline]
pub fn account_key(user: Address) -> B256 {
    pack_addr(PFX_ACCOUNT, user)
}

// Fee rates + order nonce are folded into the account blob (see [`account_key`]) — no own keys.

#[inline]
pub fn market_fee_total_key(market_id: u64) -> B256 {
    pack_market(PFX_MARKET_FEE_TOTAL, market_id)
}

// ── Perp position ─────────────────────────────────────────────────────────────

#[inline]
pub fn position_key(user: Address, market_id: u64) -> B256 {
    pack_addr_market(PFX_POSITION, user, market_id)
}

/// Buy-order entries for a user in a market (Vec<OrderEntry>, sorted price DESC).
#[inline]
pub fn user_buy_orders_key(user: Address, market_id: u64) -> B256 {
    pack_addr_market(PFX_BUY_ORDERS, user, market_id)
}

/// Sell-order entries for a user in a market (Vec<OrderEntry>, sorted price ASC).
#[inline]
pub fn user_sell_orders_key(user: Address, market_id: u64) -> B256 {
    pack_addr_market(PFX_SELL_ORDERS, user, market_id)
}

// ── Orders ──────────────────────────────────────────────────────────────────

/// Full `Order` struct keyed by 32-byte order ID.
///
/// UNLIKE every other off-trie key this is the **raw `order_id`** — no prefix, no hash. The
/// order id is itself a preimage-resistant keccak output (`keccak256(account ‖ nonce)` for
/// `placeOrder`, `keccak256(signature)` for `placeOrderSigned`), so it is a uniformly
/// distributed 32-byte value that cannot be steered onto any structured (prefixed) key —
/// exactly how the EVM separates mapping slots from scalar slots.
///
/// INVARIANT: order-id generation MUST remain a preimage-resistant hash. If it ever becomes
/// low-entropy (e.g. a raw counter), this key needs a namespace tag or its own hash again,
/// otherwise a crafted order id could collide with a structured key.
#[inline]
pub fn order_key(order_id: &[u8; 32]) -> B256 {
    B256::new(*order_id)
}

// ── Market ────────────────────────────────────────────────────────────────────

#[inline]
pub fn market_key(market_id: u64) -> B256 {
    pack_market(PFX_MARKET, market_id)
}

/// Per-market grouped hot scalars (`MarketHot`): mark price, best bid/ask, last traded, open
/// interest. Replaces the five former single-scalar keys with one, so a co-access is one probe.
#[inline]
pub fn market_hot_key(market_id: u64) -> B256 {
    pack_market(PFX_MARKET_HOT, market_id)
}

/// Per-market set of addresses holding an open position (packed 20-byte
/// addresses). Maintained by the `save_position` zero-crossing hook; enumerated
/// by the liquidation sweep.
#[inline]
pub fn position_registry_key(market_id: u64) -> B256 {
    pack_market(PFX_POSITION_REGISTRY, market_id)
}

// ── Per-user market index ──────────────────────────────────────────────────────

/// Per-user set of market ids the user is **active** in — active meaning a non-zero position
/// OR at least one resting order in that market (`Vec<u64>`, ascending).
///
/// The inverse direction of [`position_registry_key`] (which is market → users and, by
/// construction, blind to markets where a user holds only resting orders). Maintained by the
/// `save_position` / order-list write hooks in `perp-engine`'s storage layer; bounded by
/// `MAX_USER_MARKETS`.
#[inline]
pub fn user_markets_key(user: Address) -> B256 {
    pack_addr(PFX_USER_MARKETS, user)
}

/// Per-user CROSS LEGS (cross margin P4): the state of every non-zero position CROSSED in force,
/// sorted by market (`types::CrossLegs`) — what the cross health check prices an account from.
/// Maintained by `perp-engine`'s `save_position` hook; bounded by `MAX_USER_MARKETS`; an empty
/// list is a delete, so only an account holding a cross position has the key.
#[inline]
pub fn cross_legs_key(user: Address) -> B256 {
    pack_addr(PFX_CROSS_LEGS, user)
}

// ── Order book ────────────────────────────────────────────────────────────────

/// Sorted list of all active **bid** prices for a market (Vec<u64>, price DESC).
#[inline]
pub fn bid_prices_key(market_id: u64) -> B256 {
    pack_market(PFX_BID_PRICES, market_id)
}

/// Sorted list of all active **ask** prices for a market (Vec<u64>, price ASC).
#[inline]
pub fn ask_prices_key(market_id: u64) -> B256 {
    pack_market(PFX_ASK_PRICES, market_id)
}

/// FIFO queue of order IDs at a specific bid price level.
#[inline]
pub fn bid_level_key(market_id: u64, price: u64) -> B256 {
    pack_market_price(PFX_BID_LEVEL, market_id, price)
}

/// Sorted trigger prices (ASC) of algo orders that fire when `mark >= trigger` in a market.
#[inline]
pub fn algo_up_prices_key(market_id: u64) -> B256 {
    pack_market(PFX_ALGO_UP_PRICES, market_id)
}

/// Sorted trigger prices (DESC) of algo orders that fire when `mark <= trigger` in a market.
#[inline]
pub fn algo_down_prices_key(market_id: u64) -> B256 {
    pack_market(PFX_ALGO_DOWN_PRICES, market_id)
}

/// FIFO of algo order ids at one up-trigger price.
#[inline]
pub fn algo_up_level_key(market_id: u64, trigger_price: u64) -> B256 {
    pack_market_price(PFX_ALGO_UP_LEVEL, market_id, trigger_price)
}

/// FIFO of algo order ids at one down-trigger price.
#[inline]
pub fn algo_down_level_key(market_id: u64, trigger_price: u64) -> B256 {
    pack_market_price(PFX_ALGO_DOWN_LEVEL, market_id, trigger_price)
}

/// Live algo order ids held by a user in a market. Needed so liquidation's and ADL's
/// `cancel_all_orders_for_market` can clear conditional orders too — they are not in the book, so
/// walking the book would miss them entirely.
#[inline]
pub fn user_algo_orders_key(user: Address, market_id: u64) -> B256 {
    pack_addr_market(PFX_USER_ALGO_ORDERS, user, market_id)
}

/// FIFO queue of order IDs at a specific ask price level.
#[inline]
pub fn ask_level_key(market_id: u64, price: u64) -> B256 {
    pack_market_price(PFX_ASK_LEVEL, market_id, price)
}

// ── Trailing stops ────────────────────────────────────────────────────────────────────────────

/// Per-market trailing meta: both sides' stack bounds, garbage-page range and the cached values
/// (`best_thr`, `max_front`, pending front) that let a tick with nothing to do read ONE key.
#[inline]
pub fn trail_meta_key(market_id: u64) -> B256 {
    pack_market(PFX_TRAIL_META, market_id)
}

/// One page (64 entries) of a side's suffix-extreme stack.
#[inline]
pub fn trail_stack_page_key(market_id: u64, side: u8, page: u64) -> B256 {
    pack_market_side_u64(PFX_TRAIL_STACK, market_id, side, page)
}

/// A side's directory of callback-bucket fronts (≤ 100 entries, sorted by firing priority).
#[inline]
pub fn trail_dir_key(market_id: u64, side: u8) -> B256 {
    pack_market_side(PFX_TRAIL_DIR, market_id, side)
}

/// `{head, tail}` of one callback bucket's FIFO of activated orders.
#[inline]
pub fn trail_bucket_key(market_id: u64, side: u8, callback_bps: u16) -> B256 {
    pack_market_side_u64(PFX_TRAIL_BUCKET, market_id, side, callback_bps as u64)
}

/// A trailing order's queue links (`prev`/`next`) and activation tag.
///
/// `prefix(4) ++ algo_id[..28]`: the id is a preimage-resistant keccak output (the same argument
/// as [`order_key`]), so 28 bytes of it keep ~2^112 collision resistance — the layout
/// [`seen_sig_key`] already uses — and the prefix keeps it off the raw order-id namespace.
#[inline]
pub fn trail_link_key(algo_id: &[u8; 32]) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&PFX_TRAIL_LINK);
    buf[4..32].copy_from_slice(&algo_id[..28]);
    B256::new(buf)
}

/// A side's sorted list of distinct pending activation prices (SELL ascending, BUY descending —
/// the activating end first, like `aupp` / `adnp`).
#[inline]
pub fn trail_pending_prices_key(market_id: u64, side: u8) -> B256 {
    pack_market_side(PFX_TRAIL_PEND_PRICES, market_id, side)
}

/// `{head, tail}` of the FIFO of orders waiting for one activation price.
#[inline]
pub fn trail_pending_level_key(market_id: u64, side: u8, price: u64) -> B256 {
    pack_market_side_u64(PFX_TRAIL_PEND_LEVEL, market_id, side, price)
}

// The per-level live-order count now lives INSIDE the level blob (see storage `LevelBlob`) — no
// separate count key.

// Best bid/ask, last-traded, open-interest, and mark price now live in the grouped
// [`market_hot_key`] blob (`MarketHot`) — no per-scalar keys.

// ── API key (ed25519 signed orders) ────────────────────────────────────────────

/// ed25519 key for a specific (user, key_id) slot.
#[inline]
pub fn api_key_key(user: Address, key_id: u8) -> B256 {
    pack_addr_u8(PFX_API_KEY, user, key_id)
}

/// List of registered key_ids for a user (Vec<u8>).
#[inline]
pub fn api_key_ids_key(user: Address) -> B256 {
    pack_addr(PFX_API_KEY_IDS, user)
}

// ── Oracle / market-manager roles ──────────────────────────────────────────────

/// Authorized oracle address (Address; zero = not set).
pub const ORACLE_KEY: B256 = packed_const(PFX_ORACLE);

/// See [`ORACLE_KEY`].
#[inline]
pub fn oracle_key() -> B256 {
    ORACLE_KEY
}

/// Authorized market manager address (Address; zero = not set).
pub const MARKET_MANAGER_KEY: B256 = packed_const(PFX_MARKET_MANAGER);

/// See [`MARKET_MANAGER_KEY`].
#[inline]
pub fn market_manager_key() -> B256 {
    MARKET_MANAGER_KEY
}

// ── Emergency stop (guardian role + global trading state) ──────────────────────

/// Authorized guardian address (Address; zero = not set). The guardian may flip the emergency
/// switches (`setMarketStatus`, `setGlobalStatus`, `setWithdrawalsPaused`) and cancel a pending
/// vault change (`cancelVaultChange`) or insurance-fund withdrawal
/// (`cancelInsuranceFundWithdrawal`), and nothing else.
pub const GUARDIAN_KEY: B256 = packed_const(PFX_GUARDIAN);

/// See [`GUARDIAN_KEY`].
#[inline]
pub fn guardian_key() -> B256 {
    GUARDIAN_KEY
}

/// The global trading state (`types::GlobalTradingState`: global status + withdrawal pause). An
/// absent key is the default — normal, withdrawals open.
pub const GLOBAL_STATUS_KEY: B256 = packed_const(PFX_GLOBAL_STATUS);

/// See [`GLOBAL_STATUS_KEY`].
#[inline]
pub fn global_status_key() -> B256 {
    GLOBAL_STATUS_KEY
}

// ── Custody vault ─────────────────────────────────────────────────────────────

/// The CURRENT custody vault (`Address`, bare msgpack bin8(20) like [`GUARDIAN_KEY`]; absent = no
/// vault yet). The ONE address `vaultDeposit` / `vaultWithdraw` / `executeVaultChange` accept as
/// their caller. Written by `initVault` (once, while absent) and by `executeVaultChange` (the
/// matured [`PENDING_VAULT_KEY`] change). Ordinary (non-sticky) writes only: a reverting vault
/// transaction must undo it.
pub const VAULT_KEY: B256 = packed_const(PFX_VAULT);

/// See [`VAULT_KEY`].
#[inline]
pub fn vault_key() -> B256 {
    VAULT_KEY
}

/// The PENDING vault change (`types::PendingVaultChange`: the proposed vault and when it becomes
/// executable; positional msgpack fixarray(2)). Absent = no change pending. Written by
/// `proposeVaultChange`; `cancelVaultChange`, `executeVaultChange` and the withdrawal pause's
/// auto-cancel write the empty value (a delete). Ordinary (non-sticky) writes only.
pub const PENDING_VAULT_KEY: B256 = packed_const(PFX_PENDING_VAULT);

/// See [`PENDING_VAULT_KEY`].
#[inline]
pub fn pending_vault_key() -> B256 {
    PENDING_VAULT_KEY
}

// ── Two-step admin transfer ───────────────────────────────────────────────────

/// The admin NOMINATION (`types::PendingAdmin`, positional fixarray(2) `[bin8(20) pending, uint
/// nominated_at]` like `pvlt` — a bare bin8(20) address before v44 V2c; absent = no nomination).
/// Written by `transferAdmin` with the block time (the empty value for a nomination of zero,
/// which cancels) and cleared by `acceptAdmin`; a nomination expires 7 days after it is made.
/// Kept apart from `admn` so that key and its encoding — the one a genesis writes — never change.
/// Ordinary (non-sticky) writes only.
pub const PENDING_ADMIN_KEY: B256 = packed_const(PFX_PENDING_ADMIN);

/// See [`PENDING_ADMIN_KEY`].
#[inline]
pub fn pending_admin_key() -> B256 {
    PENDING_ADMIN_KEY
}

// ── Trading-fee recipient ─────────────────────────────────────────────────────

/// The SEPARATELY SET trading-fee recipient (`Address`, bare msgpack bin8(20) like
/// [`GUARDIAN_KEY`]; absent = none set, the fees follow the ADMIN — freeze-round spec D5 / Q28).
/// Written by `setFeeRecipient` (the empty value for zero, a delete, like [`PENDING_ADMIN_KEY`]).
/// Read by every fee credit through the engine's `storage::load_fee_recipient` (stored value, else
/// the admin). Ordinary (non-sticky) writes only.
pub const FEE_RECIPIENT_KEY: B256 = packed_const(PFX_FEE_RECIPIENT);

/// See [`FEE_RECIPIENT_KEY`].
#[inline]
pub fn fee_recipient_key() -> B256 {
    FEE_RECIPIENT_KEY
}

// ── Global withdrawal limit ───────────────────────────────────────────────────

/// The GLOBAL rolling-24-hour withdrawal limit on the net outflow and its window
/// (`types::WithdrawalWindow`: `[compact u128 limit, [[hour, compact u128 withdrawn, compact u128
/// deposited], …]]`, positional msgpack — freeze-round spec D2 / Q11 / Q19 / §10 H1). Absent = the
/// default: no limit, nothing recorded. Written by `vaultWithdraw` (each withdrawal the limit
/// admitted), `vaultDeposit` (every deposit) and `setWithdrawalLimit`; the default state is written
/// as the empty value (a delete), like [`GLOBAL_STATUS_KEY`]. Ordinary (non-sticky) writes only: a
/// reverting vault transaction must undo its record with it.
pub const WITHDRAWAL_LIMIT_KEY: B256 = packed_const(PFX_WITHDRAWAL_LIMIT);

/// See [`WITHDRAWAL_LIMIT_KEY`].
#[inline]
pub fn withdrawal_limit_key() -> B256 {
    WITHDRAWAL_LIMIT_KEY
}

/// Per-market IndexPriceState (index_price + timestamp, plus `mark_lag` — how far the frozen
/// mark's window trails `timestamp` — serialized only when non-zero, i.e. after a halted push).
#[inline]
pub fn index_price_state_key(market_id: u64) -> B256 {
    pack_market(PFX_INDEX_PRICE, market_id)
}

/// Per-market recent index price checkpoints.
#[inline]
pub fn index_price_history_key(market_id: u64) -> B256 {
    pack_market(PFX_INDEX_HISTORY, market_id)
}

/// Per-market [`crate::types::IndexModeState`] — the book-derived EWMA accumulator and the
/// external-feed handover ramp. Separate from [`index_price_state_key`] on purpose:
/// `IndexPriceState` is copied into every `IndexPriceHistory` checkpoint, so widening it
/// would multiply the history blob.
#[inline]
pub fn index_mode_state_key(market_id: u64) -> B256 {
    pack_market(PFX_INDEX_MODE, market_id)
}

/// Per-market PriceBasisWindow (30-second mid-price ring buffer).
#[inline]
pub fn price_basis_window_key(market_id: u64) -> B256 {
    pack_market(PFX_BASIS_WINDOW, market_id)
}

/// Per-market [`crate::types::PriceBasisEwma`].
#[inline]
pub fn price_basis_ewma_key(market_id: u64) -> B256 {
    pack_market(PFX_BASIS_EWMA, market_id)
}

/// Per-market FundingState (last rate, interval, next timestamp).
#[inline]
pub fn funding_state_key(market_id: u64) -> B256 {
    pack_market(PFX_FUNDING_STATE, market_id)
}

/// Per-market PremiumIndexAccumulator (linearly-weighted premium index for funding).
#[inline]
pub fn premium_accumulator_key(market_id: u64) -> B256 {
    pack_market(PFX_PREMIUM_ACCUMULATOR, market_id)
}

// ── Insurance Fund ──────────────────────────────────────────────────────────────

/// Global insurance fund balance (`i128`, USDC micro-units; compact msgpack int / `bin16`). It MAY
/// BE NEGATIVE: a deficit the fund cannot cover takes it below zero (owner decision O15), and that
/// negative balance is the on-chain record of the uncovered shortfall — later inflows (clearance
/// fees, admin deposits) fill it first. Absent = 0.
pub const INSURANCE_FUND_KEY: B256 = packed_const(PFX_INSURANCE_FUND);

/// See [`INSURANCE_FUND_KEY`].
#[inline]
pub fn insurance_fund_key() -> B256 {
    INSURANCE_FUND_KEY
}

/// The PENDING insurance-fund withdrawal (`types::PendingIfWithdrawal`: the amount and when it
/// becomes executable; positional msgpack fixarray(2)). Absent = none pending. Written by
/// `proposeInsuranceFundWithdrawal`; `cancelInsuranceFundWithdrawal` and
/// `executeInsuranceFundWithdrawal` write the empty value (a delete). Ordinary (non-sticky) writes
/// only: a reverting transaction must undo them.
pub const PENDING_IF_WITHDRAWAL_KEY: B256 = packed_const(PFX_PENDING_IF_WITHDRAWAL);

/// See [`PENDING_IF_WITHDRAWAL_KEY`].
#[inline]
pub fn pending_if_withdrawal_key() -> B256 {
    PENDING_IF_WITHDRAWAL_KEY
}

// ── Maker-rebate ceiling ──────────────────────────────────────────────────────

/// Global maker-rebate ceiling `R` (u64, ppm of notional), set by `setMaxMakerRebate`. An absent
/// key reads as 0 — rebates disabled. It bounds the maker rate `setUserFeeRates` will accept
/// (`maker ≥ −R`) at the moment of the call and nothing else: the per-fill rebate cap, not `R`, is
/// what keeps every fill solvent.
pub const MAX_MAKER_REBATE_KEY: B256 = packed_const(PFX_MAX_MAKER_REBATE);

/// See [`MAX_MAKER_REBATE_KEY`].
#[inline]
pub fn max_maker_rebate_key() -> B256 {
    MAX_MAKER_REBATE_KEY
}

// ── Signed-order replay guard (seen-signature set) ─────────────────────────────
// Decoupled from the order map: with delete-on-terminal the order-id is no longer a durable
// replay witness (a filled/cancelled signed order is deleted), so a signature's replay guard lives
// in its own namespace. `keccak256(signature)` is already computed for the order id, so the seen
// key REUSES it (no extra hash) — a `prefix(4) ++ hash[..28]` direct-pack. 28-byte truncation of a
// preimage-resistant hash keeps ~2^112 collision resistance, ample for a replay marker; the prefix
// separates it from the raw-keccak order-id namespace so the two can never alias.
//
// The markers are indexed for GC by the SEEN LOG (`perp-engine`'s `storage::seen_log`): one global
// FIFO of pages of marker suffixes, `snlp ++ page#`, with its cursor in the `snlm` meta. The log
// stores each marker's 28-byte suffix and rebuilds the key with `seen_sig_key_from_suffix`.

/// Replay-guard key for a signed order, derived from `keccak256(signature)` (`sig_hash`).
#[inline]
pub fn seen_sig_key(sig_hash: &[u8; 32]) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&PFX_SEEN_SIG);
    buf[4..32].copy_from_slice(&sig_hash[..28]);
    B256::new(buf)
}

/// The marker key whose 28-byte suffix a seen-log page stores: `"seen" ++ suffix`, i.e.
/// [`seen_sig_key`] of any hash whose first 28 bytes are `suffix`. The GC rebuilds the marker key
/// it deletes from the page entry with this, so the two derivations must agree (pinned below).
#[inline]
pub fn seen_sig_key_from_suffix(suffix: &[u8; 28]) -> B256 {
    let mut buf = [0u8; 32];
    buf[..4].copy_from_slice(&PFX_SEEN_SIG);
    buf[4..32].copy_from_slice(suffix);
    B256::new(buf)
}

/// The seen log's one global meta (`"snlm" ++ 28 zero`): the GC cursor and the open tail page.
pub const SEEN_LOG_META_KEY: B256 = packed_const(PFX_SEEN_LOG_META);

/// See [`SEEN_LOG_META_KEY`].
#[inline]
pub fn seen_log_meta_key() -> B256 {
    SEEN_LOG_META_KEY
}

/// One seen-log page by its global sequence number: `"snlp" ++ page(8 BE) ++ 20 zero` — the
/// [`pack_market`] layout, with the page number in the id field.
#[inline]
pub fn seen_log_page_key(page: u64) -> B256 {
    pack_market(PFX_SEEN_LOG_PAGE, page)
}

/// Whether `key` belongs to the signed-call replay guard — the ONE place that enumerates its key
/// families. They are written ONLY sticky (`perp-engine`'s `store_blob_sticky`), so a rejected
/// signed call keeps them through its rollback; tests that tell the burn from a leaked write ask
/// this predicate rather than spelling the prefixes out.
#[inline]
pub fn is_replay_guard_key(key: &B256) -> bool {
    let p = &key.0[..4];
    p == PFX_SEEN_SIG || p == PFX_SEEN_LOG_META || p == PFX_SEEN_LOG_PAGE
}

#[cfg(test)]
mod const_key_tests {
    use super::*;

    /// Cross-namespace injectivity depends on prefixes being pairwise distinct.
    #[test]
    fn prefixes_distinct() {
        let all: &[[u8; 4]] = &[
            PFX_ADMIN,
            PFX_ACCOUNT,
            PFX_MARKET_FEE_TOTAL,
            PFX_TRADE_COUNT,
            PFX_POSITION,
            PFX_BUY_ORDERS,
            PFX_SELL_ORDERS,
            PFX_MARKET,
            PFX_MARKET_HOT,
            PFX_POSITION_REGISTRY,
            PFX_USER_MARKETS,
            PFX_CROSS_LEGS,
            PFX_BID_PRICES,
            PFX_ASK_PRICES,
            PFX_BID_LEVEL,
            PFX_ASK_LEVEL,
            PFX_API_KEY,
            PFX_API_KEY_IDS,
            PFX_ORACLE,
            PFX_MARKET_MANAGER,
            PFX_GUARDIAN,
            PFX_GLOBAL_STATUS,
            PFX_VAULT,
            PFX_PENDING_VAULT,
            PFX_PENDING_ADMIN,
            PFX_FEE_RECIPIENT,
            PFX_WITHDRAWAL_LIMIT,
            PFX_INDEX_PRICE,
            PFX_INDEX_HISTORY,
            PFX_INDEX_MODE,
            PFX_BASIS_WINDOW,
            PFX_BASIS_EWMA,
            PFX_FUNDING_STATE,
            PFX_PREMIUM_ACCUMULATOR,
            PFX_INSURANCE_FUND,
            PFX_PENDING_IF_WITHDRAWAL,
            PFX_MAX_MAKER_REBATE,
            PFX_COMMITMENT,
            PFX_SEEN_SIG,
            PFX_SEEN_LOG_META,
            PFX_SEEN_LOG_PAGE,
            PFX_ALGO_UP_PRICES,
            PFX_ALGO_DOWN_PRICES,
            PFX_ALGO_UP_LEVEL,
            PFX_ALGO_DOWN_LEVEL,
            PFX_USER_ALGO_ORDERS,
            PFX_TRAIL_META,
            PFX_TRAIL_STACK,
            PFX_TRAIL_DIR,
            PFX_TRAIL_BUCKET,
            PFX_TRAIL_LINK,
            PFX_TRAIL_PEND_PRICES,
            PFX_TRAIL_PEND_LEVEL,
        ];
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert_ne!(all[i], all[j], "duplicate prefix at {i},{j}");
            }
        }
        // Retired prefixes stay retired: "snbk", the per-bucket seen index (TS-1).
        assert!(!all.contains(b"snbk"), "the retired prefix snbk is reused");
    }

    /// Known-answer pins. A layout/prefix change moves every key + the golden commitment (a
    /// CHAIN change); this catches an ACCIDENTAL one. Regenerate deliberately on a real change.
    #[test]
    fn known_answer_pins() {
        let a = Address::from([0xABu8; 20]);

        // account = "acct" ++ addr ++ 8 zero
        let mut want = [0u8; 32];
        want[..4].copy_from_slice(b"acct");
        want[4..24].copy_from_slice(a.as_slice());
        assert_eq!(account_key(a), B256::new(want));

        // position = "pos\0" ++ addr ++ market(8) — fills all 32 bytes (tightest key)
        let mut wp = [0u8; 32];
        wp[..4].copy_from_slice(b"pos\x00");
        wp[4..24].copy_from_slice(a.as_slice());
        wp[24..32].copy_from_slice(&7u64.to_be_bytes());
        assert_eq!(position_key(a, 7), B256::new(wp));

        // market = "mkt\0" ++ market(8) ++ 20 zero
        let mut wm = [0u8; 32];
        wm[..4].copy_from_slice(b"mkt\x00");
        wm[4..12].copy_from_slice(&7u64.to_be_bytes());
        assert_eq!(market_key(7), B256::new(wm));

        // bid_level = "bidl" ++ market(8) ++ price(8) ++ 12 zero
        let mut wl = [0u8; 32];
        wl[..4].copy_from_slice(b"bidl");
        wl[4..12].copy_from_slice(&7u64.to_be_bytes());
        wl[12..20].copy_from_slice(&100u64.to_be_bytes());
        assert_eq!(bid_level_key(7, 100), B256::new(wl));

        // user market index = "umkt" ++ addr ++ 8 zero
        let mut wu = [0u8; 32];
        wu[..4].copy_from_slice(b"umkt");
        wu[4..24].copy_from_slice(a.as_slice());
        assert_eq!(user_markets_key(a), B256::new(wu));

        // cross legs = "xleg" ++ addr ++ 8 zero
        let mut wx = [0u8; 32];
        wx[..4].copy_from_slice(b"xleg");
        wx[4..24].copy_from_slice(a.as_slice());
        assert_eq!(cross_legs_key(a), B256::new(wx));

        // order = raw id (no prefix, no hash)
        let id = [0x42u8; 32];
        assert_eq!(order_key(&id), B256::new(id));

        // parameterless globals = prefix ++ 28 zero
        let mut wadmin = [0u8; 32];
        wadmin[..4].copy_from_slice(b"admn");
        assert_eq!(admin_key(), B256::new(wadmin));
        let mut wcmit = [0u8; 32];
        wcmit[..4].copy_from_slice(b"cmit");
        assert_eq!(commitment_slot(), B256::new(wcmit));
        let mut wrebate = [0u8; 32];
        wrebate[..4].copy_from_slice(b"mrbt");
        assert_eq!(max_maker_rebate_key(), B256::new(wrebate));
        let mut wgard = [0u8; 32];
        wgard[..4].copy_from_slice(b"gard");
        assert_eq!(guardian_key(), B256::new(wgard));
        let mut wgsts = [0u8; 32];
        wgsts[..4].copy_from_slice(b"gsts");
        assert_eq!(global_status_key(), B256::new(wgsts));
        let mut wvalt = [0u8; 32];
        wvalt[..4].copy_from_slice(b"valt");
        assert_eq!(vault_key(), B256::new(wvalt));
        let mut wpvlt = [0u8; 32];
        wpvlt[..4].copy_from_slice(b"pvlt");
        assert_eq!(pending_vault_key(), B256::new(wpvlt));
        let mut wpadm = [0u8; 32];
        wpadm[..4].copy_from_slice(b"padm");
        assert_eq!(pending_admin_key(), B256::new(wpadm));
        let mut wfrcp = [0u8; 32];
        wfrcp[..4].copy_from_slice(b"frcp");
        assert_eq!(fee_recipient_key(), B256::new(wfrcp));
        let mut wwdlm = [0u8; 32];
        wwdlm[..4].copy_from_slice(b"wdlm");
        assert_eq!(withdrawal_limit_key(), B256::new(wwdlm));
        let mut wpifw = [0u8; 32];
        wpifw[..4].copy_from_slice(b"pifw");
        assert_eq!(pending_if_withdrawal_key(), B256::new(wpifw));

        // seen log: meta = "snlm" ++ 28 zero; page = "snlp" ++ page(8 BE) ++ 20 zero
        let mut wsnlm = [0u8; 32];
        wsnlm[..4].copy_from_slice(b"snlm");
        assert_eq!(seen_log_meta_key(), B256::new(wsnlm));
        let mut wsnlp = [0u8; 32];
        wsnlp[..4].copy_from_slice(b"snlp");
        wsnlp[4..12].copy_from_slice(&7u64.to_be_bytes());
        assert_eq!(seen_log_page_key(7), B256::new(wsnlp));
        // seen marker = "seen" ++ hash[..28], and a page entry (the 28-byte suffix) rebuilds it
        let h: [u8; 32] = core::array::from_fn(|i| 0xA0 ^ i as u8);
        let mut wseen = [0u8; 32];
        wseen[..4].copy_from_slice(b"seen");
        wseen[4..].copy_from_slice(&h[..28]);
        assert_eq!(seen_sig_key(&h), B256::new(wseen));
        let suffix: [u8; 28] = h[..28].try_into().unwrap();
        assert_eq!(seen_sig_key_from_suffix(&suffix), seen_sig_key(&h));
    }

    /// The replay-guard predicate names exactly the guard's key families, whatever their fields.
    #[test]
    fn the_replay_guard_predicate_covers_exactly_the_guard_families() {
        let a = Address::from([0x33u8; 20]);
        for k in [
            seen_sig_key(&[9u8; 32]),
            seen_sig_key_from_suffix(&[0u8; 28]),
            seen_log_meta_key(),
            seen_log_page_key(0),
            seen_log_page_key(u64::MAX),
        ] {
            assert!(is_replay_guard_key(&k), "{k}");
        }
        for k in [
            account_key(a),
            position_key(a, 1),
            market_key(1),
            api_key_key(a, 0),
            trail_link_key(&[9u8; 32]),
            commitment_slot(),
            insurance_fund_key(),
            // the custody vault is an ordinary key: a reverting vault tx must undo its write
            vault_key(),
            // so are the pending vault change and the nominated admin
            pending_vault_key(),
            pending_admin_key(),
            // and the separately set fee recipient
            fee_recipient_key(),
            // and the global withdrawal limit (a reverting vault tx must undo its record)
            withdrawal_limit_key(),
            // and the pending insurance-fund withdrawal
            pending_if_withdrawal_key(),
            B256::ZERO,
            // the retired per-bucket index ("snbk" ++ bucket(8 BE) ++ 20 zero)
            B256::new(core::array::from_fn(|i| if i < 4 { b"snbk"[i] } else { 0 })),
        ] {
            assert!(!is_replay_guard_key(&k), "{k}");
        }
    }

    /// Same fields under different families must differ; the raw-order namespace must not equal
    /// any structured key (spot-check — full injectivity holds by construction).
    #[test]
    fn no_cross_family_collision() {
        let a = Address::from([0x22u8; 20]);
        assert_ne!(position_key(a, 3), user_buy_orders_key(a, 3));
        assert_ne!(position_key(a, 3), user_sell_orders_key(a, 3));
        assert_ne!(user_buy_orders_key(a, 3), user_sell_orders_key(a, 3));
        assert_ne!(market_key(3), market_hot_key(3));
        // per-user market index shares `pack_addr`'s shape with the account/api-key-ids families
        assert_ne!(user_markets_key(a), account_key(a));
        assert_ne!(user_markets_key(a), api_key_ids_key(a));
        assert_ne!(cross_legs_key(a), account_key(a));
        assert_ne!(cross_legs_key(a), user_markets_key(a));
        assert_ne!(bid_prices_key(3), ask_prices_key(3));
        // The two trigger directions, and the trigger index against the book it mirrors.
        assert_ne!(algo_up_prices_key(3), algo_down_prices_key(3));
        assert_ne!(algo_up_level_key(3, 7), algo_down_level_key(3, 7));
        assert_ne!(algo_up_prices_key(3), bid_prices_key(3));
        assert_ne!(algo_up_level_key(3, 7), bid_level_key(3, 7));
        assert_ne!(
            user_algo_orders_key(a, 3),
            user_buy_orders_key(a, 3),
            "an algo order list must not alias the book order list for the same user+market"
        );
        assert_ne!(bid_level_key(3, 100), ask_level_key(3, 100));
        // Trailing: the two sides of every per-side family, and the families against each other
        // and against the fixed-trigger index they sit beside.
        for (a, b) in [
            (trail_dir_key(3, 0), trail_dir_key(3, 1)),
            (trail_pending_prices_key(3, 0), trail_pending_prices_key(3, 1)),
            (trail_stack_page_key(3, 0, 7), trail_stack_page_key(3, 1, 7)),
            (trail_stack_page_key(3, 1, 7), trail_stack_page_key(3, 1, 8)),
            (trail_bucket_key(3, 0, 10), trail_bucket_key(3, 1, 10)),
            (trail_bucket_key(3, 1, 10), trail_bucket_key(3, 1, 20)),
            (trail_pending_level_key(3, 0, 7), trail_pending_level_key(3, 1, 7)),
            (trail_pending_level_key(3, 1, 7), algo_up_level_key(3, 7)),
            (trail_pending_prices_key(3, 1), algo_up_prices_key(3)),
            (trail_stack_page_key(3, 1, 0), trail_pending_level_key(3, 1, 0)),
            (trail_bucket_key(3, 1, 0), trail_stack_page_key(3, 1, 0)),
            (trail_dir_key(3, 1), trail_pending_prices_key(3, 1)),
            (trail_meta_key(3), market_key(3)),
            (trail_link_key(&[7u8; 32]), order_key(&[7u8; 32])),
            (trail_link_key(&[7u8; 32]), seen_sig_key(&[7u8; 32])),
            // The seen log's page and meta against each other and a same-shaped family.
            (seen_log_page_key(0), seen_log_meta_key()),
            (seen_log_page_key(7), market_key(7)),
        ] {
            assert_ne!(a, b);
        }
        // Each field lands where the layout comment says.
        let k = trail_stack_page_key(0x0102, 1, 0x0a0b);
        assert_eq!(&k.0[..4], b"trls");
        assert_eq!(&k.0[4..12], &0x0102u64.to_be_bytes());
        assert_eq!(k.0[12], 1);
        assert_eq!(&k.0[13..21], &0x0a0bu64.to_be_bytes());
        assert_eq!(&k.0[21..], &[0u8; 11]);
        let l = trail_link_key(&[0x5au8; 32]);
        assert_eq!(&l.0[..4], b"trlo");
        assert_eq!(&l.0[4..], &[0x5au8; 28]);
        // raw order id vs a structured key
        let id = [0x01u8; 32];
        assert_ne!(order_key(&id), position_key(a, 3));
    }
}
