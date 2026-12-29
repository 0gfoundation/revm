# Off-trie PerpDEX namespace → codec inventory (Stage B ground truth)

**Generated:** 2026-07-22, branch `perpdex` @ 4049bca8 (agent-audited against
`storage/mod.rs` 2505 lines, `storage/keys.rs`, `types/*`, rmp-serde 1.3.0 + alloy-primitives
sources). Line numbers refer to that commit.

**Updated 2026-11-29** (VERSION 40, umi `perpdex`): the replay guard's rows (`seen`, the new
`snlm` / `snlp`, the retired `snbk` — TS-1, TS-3b) and the funding-clock writers of `fund` /
`pacc` / `idxh` (SIDE-1). Those cells name functions, not line numbers.

**Updated 2026-12-02** (VERSION 41, emergency stop, `docs/perpdex-emergency-stop-spec.md`):
`mkt` field 10 is the `u8` trading status (was `bool active`), and two new global rows, `gard`
(the guardian address) and `gsts` (the global status and the withdrawal pause). Those cells name
functions, not line numbers.

**Updated 2026-12-04** (custody vault round, `docs/perpdex-vault-custody-spec.md`, stage S1 — the
round's VERSION bump to 42 lands with its later stages): a new global row, `valt` (the current
custody vault); the engine no longer reads or writes any ERC-20 storage, so `erc20` leaves the
Excluded line. The round's other new rows (`pvlt`, `padm`, `pifw`) and the `infd` re-encode land
with their stages. Those cells name functions, not line numbers.

**Updated 2026-12-04** (custody vault round, stage S2 — the vault change and the two-step admin):
two new global rows, `pvlt` (the pending vault change, 72-hour timelock) and `padm` (the nominated
admin); `admn` itself is unchanged (key and encoding — a genesis writes it). Both are ordinary
(non-sticky) writes, and both delete their key (write `&[]`) for "none". Still to land: `pifw` and
the `infd` re-encode.

**Updated 2026-12-04** (custody vault round, stages S3+S4 — the signed insurance fund and the
72-hour fund withdrawal): `infd` is re-encoded as a SIGNED compact `i128` (`encode_compact_i128`:
a plain msgpack int while it fits an `i64` — byte-identical to the former unsigned compact form on
`[0, i64::MAX]` — and a 16-byte `bin` beyond; it may be negative), and a new global row, `pifw`
(the pending insurance-fund withdrawal), an ordinary (non-sticky) write that deletes its key for
"none". With it the round's new rows are complete.

**Updated 2026-12-04** (custody vault round, stage S5): the round ships as `BLOCK_COMMITMENT_VERSION`
42 (one bump for `valt` / `pvlt` / `padm` / `pifw`, the `infd` re-encode and the round's execution
changes; both goldens re-pinned). No row changed in this stage.

**Updated 2026-12-08** (freeze round, `docs/perpdex-freeze-round-spec.md`, stage S1 — the round's
VERSION bump to 43 lands with its later stage): `mkt` gains two appended fields, `mf` / `tf` (the
market's default maker / taker fee rate, `u32` ppm, serde default 0), and a new global row, `frcp`
(the separately set fee recipient). The row below also corrects the stale `fixarray(15)`. Those
cells name functions, not line numbers. Still to land with the round: `wdlm` and the `mhot` OI.

**Updated 2026-12-08** (freeze round, stage S2): `mhot`'s `oi` is now a compact `u128` (a plain uint
— the former `u64`'s exact bytes — while it fits a `u64`, rmp's 16-byte `bin` past it), written by
`save_position` alone; and a new global row, `wdlm` (the global rolling-24-hour withdrawal limit and
its hourly window). The round's VERSION bump to 43 lands with its later stage.

**Updated 2026-12-08** (freeze round, stage S3): the round ships as `BLOCK_COMMITMENT_VERSION` 43
(one bump for the `mkt` rate fields, the `mhot` OI, `wdlm`, `frcp` and the round's execution
changes; both goldens re-pinned). The four rows name VERSION 43; no encoding changed in this stage.

**Updated 2026-12-09** (freeze round, net-outflow limit — spec §10 H1, owner decision 「改成净流出吧」):
`wdlm`'s bucket grows from fixarray(2) `[hour, amount]` to fixarray(3) `[hour, withdrawn, deposited]`,
and `vaultDeposit` now writes it too (every deposit). Still VERSION 43 (nothing at 43 was deployed);
both goldens re-pinned within 43.

**Updated 2026-12-09** (freeze round, net-outflow review — spec §6.4, Q18): `wdlm`'s bucket grows
again, to fixarray(4) `[hour, withdrawn, deposited, peak]` (`peak`: the hour's highest running net
outflow, floored at 0 — the window's oldest hour counts only what came after its low), and the
window holds up to 26 buckets. While a vault change is pending and unexpired, `vaultDeposit` does
not write `wdlm` and `vaultWithdraw` writes it only when the window's surplus covers part of the
withdrawal. Still VERSION 43; both goldens re-pinned within 43 (only the `wdlm` value moves).

**Updated 2026-12-13** (v44 round V2c, `docs/perpdex-v44-spec.md` Q13-Q14, §4): `padm` is a
`PendingAdmin` record, fixarray(2) `[bin8(20) pending, uint nominated_at]` like `pvlt` (was a bare
bin8(20) address): every non-zero `transferAdmin` writes the nominee with its block time, so a
nomination expires `ADMIN_NOMINATION_TTL_SECS` (604_800 s) later. Zero is still written as a
delete. VERSION 44. (The `mkt` row's v44 field lands with its own item.)

**Updated 2026-12-13** (v44 round V4, `docs/perpdex-v44-spec.md` Q24-Q26, §4): `mkt` gains one
appended field, `mn` (the market's minimum order notional, `u64` quote units, serde default 0 = no
minimum), so the market blob is 22 elements. `addMarket` writes 10_000_000 (10 USDC, +5 bytes) and
`setMarketMinNotional` any value up to 100_000_000_000; a blob without `mn` decodes as 0. VERSION
44.

**Updated 2026-12-21** (v46 round C, `docs/perpdex-v46-spec.md` Q38, §4): `mkt` gains one appended
field, `mw` (the WINDOW of the market's mark, `u64` unix seconds — a mirror of
`IndexPriceState::mark_ts`, serde default 0 = never pushed), so the market blob is 23 elements. The
normal oracle push writes it with the mark in the same `mutate_market` (`save_mark`); `addMarket`
writes 0; a halted push and `updateMarket` leave it. No key is added to any block delta (the push
rewrites the blob anyway). VERSION 46 with the round's bump.

**Updated 2026-12-21** (v46 round D, `docs/perpdex-v46-spec.md` Q54, §4): `apik` gains two
fields, `P` (the GRANT mask, `u8`, bit 0 = TRANSFER; serde default 0x01, the legacy set) and `M`
(the market whitelist, `Vec<u64>` ascending, at most 30; empty = every market). A custom
`Serialize` writes them TOGETHER and only for a scoped key — fixarray(4) — while a key with the
legacy scope `(0x01, [])` writes neither, keeping the pre-v46 fixarray(2) bytes exactly (one value,
one encoding; the `lq` precedent), so every key `registerApiKey` writes is byte-identical to
VERSION 45. The `mkt` row's array16 header now reads `0xdc 0x00 0x17` (23 elements).

**Updated 2026-12-21** (v46 round, the bump): the round ships as `BLOCK_COMMITMENT_VERSION` 46 (one
bump for `mkt`'s `mw`, `apik`'s scoped form and the round's execution changes; both goldens
re-pinned). No row changed in this stage; no key was added.

**Updated 2026-12-27** (v47 round, attached TP/SL, `docs/perpdex-v47-attached-tpsl-spec.md` §4):
the conditional orders' trigger levels, `aupl` / `adnl`, are raw concatenated ids and their price
lists, `aupp` / `adnp`, raw 8-byte prices; an emptied one of either is deleted (their two rows are
new here). The order record and the `bord` / `sord` entries each gain one trailing element that is
written only for an order with TP/SL. The rows of those three were stale (they gave 9 and 4 elements) and are rewritten;
they name functions, not line numbers. Both goldens' business snapshots are unchanged. The
VERSION is 47. Still without a row: `ualg`, the trailing-stop family
(`trl*`, `tpn*`), `umkt`, `xleg`, `idxm`, `bsew`, `mrbt`.

**Purpose:** the typed store's `take_delta` must reproduce each namespace's canonical bytes AND
delta key-set semantics EXACTLY (both feed the block commitment). This table is the ground truth
for the Stage B cutover.

## Codec ground rules (verified against rmp-serde 1.3.0)

- `encode<T>()` (mod.rs:38) = positional msgpack: structs = fixarray of field values in
  declaration order, no field names (`#[serde(rename)]` inert).
- Integers: minimal-width msgpack int — positive fixint ≤0x7f, else 0xcc/0xcd/0xce/0xcf;
  negative fixint ≥−32, else 0xd0..0xd3. Signed fields holding non-negative values use UINT markers.
- **i128 = `serialize_bytes(to_be_bytes())` → `0xC4 0x10 ++ 16 BE bytes`** (PerpPosition.last_funding_index,
  FundingState.cumulative_funding_index, PremiumIndexAccumulator.weighted_sum).
- bool = 0xc2/0xc3. serde_bytes fixed arrays = bin8 (`0xC4 len ++ raw`). `Address` = bin8(20)
  (`0xC4 0x14 ++ 20B`). `[u64;30]` = array16 (`0xDC 0x00 0x1E ++ 30 uints`). serde_repr enums = u8 fixint.
- `store_blob(key, &[])` = delete/absent. `save_cached` defers (struct overlay + `ser_blob` at block
  end — byte-identical to immediate `encode`).

## Namespace table

| ns | key fn | value type | codec | writers | readers |
|---|---|---|---|---|---|
| admn | `admin_key()` :158 | `Address` | msgpack bin8(20) | save_admin :460 (save_cached; written by `initAdmin` and, since the vault round, `acceptAdmin` — `transferAdmin` only nominates, into `padm`) | load_admin :456 (cached; absent→ZERO) |
| acct | `account_key(user)` :171 | `UserAccount` | fixarray(5): [bin(usdc decimal-string), int pwb(i64), uint mf, uint tf, uint nonce] | save_account :487, mutate_account :502, save_user_fee_rates :534, save_user_nonce :911 | load_account :469, load_account_ref :479, load_user_fee_rates :523, load_user_nonce :904 |
| mfee | `market_fee_total_key(mid)` :177 | `u64` | msgpack uint (VARIABLE width 1–9B, not 8B BE) | add_market_fee_total :552 (**encode+store_blob direct :564; NO-OP when amount==0**) | load_market_fee_total :545 (cached) |
| tcnt | `trade_count_key(mid)` :165 | `u64` | msgpack uint (save_cached deferred) | next_trade_id :893 (ALWAYS writes; returns pre-increment) | (internal) |
| pos | `position_key(user,mid)` :183 | `PerpPosition` | fixarray(12), last = bin8(16) i128 BE | save_position :637 (**side effect: registry_add/remove on amount ZERO-CROSSING :648-653**) | load_position :614 (absent→default leverage=1), load_position_ref :626 |
| bord | `user_buy_orders_key(u,mid)` | `Vec<OrderEntry>` price DESC, FIFO within a price | msgpack array of positional elements, fixarray(7): [bin8(32) order_id, uint price, uint amount, int maker_fee_ppm (i64: negative = rebate), uint assuming_price, bool reduce_only, uint stp] — the former "fixarray(4)" here was stale. **v47: fixarray(8) with a trailing uint `attached_legs` (bit 0 take-profit, bit 1 stop-loss) only when it is not 0** (skip-serialized otherwise, so an entry without TP/SL keeps its VERSION 46 bytes). **Empty vec = `0x90` (1B, NOT delete)** | save_buy_orders, insert_order_entry (rest), remove_order_entry (cancel) | load_buy_orders, load_buy_orders_ref |
| sord | `user_sell_orders_key` | `Vec<OrderEntry>` price ASC, FIFO within a price | identical to bord | save_sell_orders, insert_order_entry, remove_order_entry | load_sell_orders, load_sell_orders_ref |
| (order) | `order_key(&[u8;32])` = RAW order id | `Order` (a book order, or an untriggered conditional: `trigger_price` ≠ 0) | 16 positional elements, on the wire an array16 `0xdc 0x00 0x10`: [bin8(20) owner, uint mid, uint side, uint price, uint quantity, uint filled, uint order_type, uint tif, uint status, bool reduce_only, uint trigger_price, bool trigger_up, bool close_position, uint stp, uint position_generation, uint trail_bps] — the former "fixarray(9)" here was stale. **v47: `0xdc 0x00 0x11` with a trailing `attached` = fixarray(3) [uint tp, uint sl, uint opened] only when it is not all 0** (skip-serialized otherwise, so an order without TP/SL keeps its VERSION 46 bytes) | save_order, save_order_owned; **delete_order = store_blob(&[])** (delete-on-terminal) | load_order → Option, load_order_ref |
| mkt | `market_key(mid)` :216 | `Market` | positional fixarray(23) (v46 C; 22 at VERSION 44–45, v44 V4; was 21 at VERSION 43, 19 before — the former "fixarray(15)" here was stale; on the wire past 15 elements it is an array16, `0xdc 0x00 0x17` — `0x16` at 22): field 10 = uint `status` (VERSION 41: 0 normal / 1 reduce-only / 2 halted, a fixint; was `bool active`, so every market blob moved); fields 20 / 21 = uint `mf` / `tf` (`u32` ppm, written by `addMarket` as 0 / 0 and by `setMarketFeeRates`, `0..=5_000`; +2 bytes at 0 / 0, +5 at 200 / 500); field 22 = uint `mn` (`u64` quote units, the minimum order notional: written by `addMarket` as 10_000_000 and by `setMarketMinNotional`, `0..=100_000_000_000`; absent decodes as 0, no minimum; +5 bytes at 10 USDC, +1 at 0); field 23 = uint `mw` (`u64`, the mark's window: written with the mark by the normal push, `save_mark`, and 0 by `addMarket`; absent decodes as 0, never pushed; +5 bytes at a unix-time window) | save_market :937 (`addMarket`, `updateMarket`, `setMarginTiers`, `setBasisMode`, `setMarketFeeRates`, `setMarketMinNotional` — all read-modify-write but `addMarket`), mutate_market :949, save_mark (v46: mark + `mw`), save_mark_price :1013 (fixtures: `save_mark` at the block time) | load_market :921 → Option, _ref :930, load_mark_price :1004 |
| mhot | `market_hot_key(mid)` :222 | `MarketHot` | fixarray(4): [bb, ba, last, oi] — `oi` a compact u128 (VERSION 43, freeze round, `as_bin::u128_halves`: held in memory as `[u64; 2]` halves so the undo record stays 8-byte aligned; byte-identical to the former `u64` while ≤ `u64::MAX`, the 16-byte bin past it) | mutate_market_hot :982 via save_best_bid/ask :1584/:1598, save_last_traded :1801, refresh_* :1609/:1621, and (VERSION 43) `apply_open_interest_delta` from **save_position only, and only when the position's long side `max(amount, 0)` moved** — so ADL fills now write it too; a margin-only / short-only write never does | load_market_hot :972 (absent→zeros) + field accessors, load_open_interest (`getOpenInterest`) |
| preg | `position_registry_key(mid)` :229 | `Vec<Address>` insertion order | **RAW: concatenated 20B addresses; empty = delete** | save_position_registry :689 via registry_add :701 / registry_remove :714 (**write ONLY on membership change**; driven only by save_position hook) | load_position_registry :681 (**raw load_blob + unpack every read, no cache tier**) |
| bidp | `bid_prices_key(mid)` :236 | `Vec<u64>` ASC (best = .last()) | msgpack array of uints | save_bid_prices :1090, mutate :1133 (always writes), **insert_bid_price :1433 (writes ONLY on actual insert)**, remove_bid_price :1476 (always writes) | load_bid_prices :1072, _ref :1082 |
| askp | `ask_prices_key(mid)` :241 | `Vec<u64>` ASC (best = .first()) | identical | save :1116, mutate :1150, insert :1456, remove :1487 | load :1099, _ref :1108 |
| bidl | `bid_level_key(mid,price)` :246 | `LevelBlob{count,ids}` :1221 | **RAW pack_level :1227: count==0 → EMPTY (delete); else count(8B BE) ++ 32B ids.** Deferred via perp_store_struct w/ custom ser_level :1253 | save_level :1347 (via save_bid_level :1375, the match walk's rewrite), push_bid_order :1499, remove_level_ids (since v47 every other removal: the ids leave and the count goes down in one write; at 0 the blob is deleted). `ids` lists exactly the live orders, so `count == ids.len()` | load_level :1281, load_level_arc :1312, load_bid_level :1357, _arc :1366, load_bid_count :1532 |
| askl | `ask_level_key` :251 | `LevelBlob` | identical | save_ask_level :1412, push_ask_order :1512, remove_level_ids | load_ask_level :1394, _arc :1403, load_ask_count :1540 |
| aupp / adnp | `algo_up_prices_key(mid)` / `algo_down_prices_key(mid)` | `Vec<u64>`, the trigger prices that hold a conditional order: `aupp` ASC (fires on mark ≥ trigger), `adnp` DESC (mark ≤ trigger), so the sweep walks from the front | **RAW since v47: 8B BE per price, no count; empty = delete**; a length that is not a multiple of 8 is refused (`corrupt trigger-price list blob`). Through VERSION 46 it was a msgpack array of uints, left as `0x90` when emptied. Byte tier: decoded and encoded whole, in the two loads and `save_algo_prices` only | algo_index_insert_many, algo_index_remove_many (and the single forms, which call them), algo_index_remove_front — each writes it once per direction, and ONLY when a price joins or leaves | load_algo_up_prices, load_algo_down_prices |
| aupl / adnl | `algo_up_level_key(mid,price)` / `algo_down_level_key(mid,price)` | the conditional orders armed at one trigger price, in placement order | **RAW since v47: concatenated 32B ids, no count; empty = delete** (every removal that takes the last id); a length that is not a multiple of 32 is refused (`corrupt order-id queue blob`, as for bidl/askl). Through VERSION 46 it was a msgpack array of 32-integer arrays, left as `0x90` by the ordinary removal. Byte tier: edited on the packed bytes, never decoded into the typed store | algo_index_insert_many (always writes), algo_index_remove_many (writes ONLY when it held one of the ids), algo_index_remove_front | load_algo_level |
| apik | `api_key_key(user,key_id)` :264 | `ApiKey` | fixarray(2) legacy scope / fixarray(4) scoped (P, M): [bin8(32) pubkey, uint expiry] for a key with the legacy scope `(0x01, [])` — the pre-v46 bytes; [bin8(32) pubkey, uint expiry, uint `P` (grant mask, bit 0 = TRANSFER), array of uint `M` (market whitelist, ascending, ≤ 30; empty = every market)] for any other scope (VERSION 46, v46 D: a custom `Serialize` writes `P` and `M` together or not at all; a fixarray(2) blob decodes as `(0x01, [])`). **Direct encode+store_blob :1651** | save_api_key :1644 (also RMWs akid; `registerApiKey` writes the legacy scope, `registerApiKeyWithPermissions` the scope given — `(0x01, [])` included, which encodes as legacy), delete_api_key :1662 (&[] + RMWs akid; `revokeApiKey`, v46 `revokeApiKeySigned`) | load_api_key :1632 (raw+decode every read) → Option |
| akid | `api_key_ids_key(user)` :269 | `Vec<u8>` key_ids sorted ASC | **msgpack ARRAY of uints (NOT bin — no serde_bytes)**. **Empty after last delete = `0x90` (1B) — key NOT deleted** | save_api_key_ids :1684 (from save_api_key :1657 only when id newly added; from delete_api_key :1670 always) | load_api_key_ids :1673 |
| orcl | `oracle_key()` :280 | `Address` | msgpack bin8(20), direct store_blob :1708 | save_oracle :1703 | load_oracle :1695 (raw; absent→ZERO) |
| mkgr | `market_manager_key()` :289 | `Address` | same, direct :1724 | save_market_manager :1719 | load_market_manager :1711 |
| gard | `guardian_key()` (VERSION 41) | `Address` | same as orcl, direct store_blob | save_guardian (`setGuardianAddress`; always writes, zero = no guardian) | load_guardian (raw; absent→ZERO) |
| valt | `vault_key()` (VERSION 42, vault round) | `Address` | same as orcl, direct store_blob — **ordinary (non-sticky) writes only**: a reverting vault transaction must undo it | save_vault (`initVault`, once, while absent; `executeVaultChange`) | load_vault (raw; absent→ZERO = no vault yet: `vaultDeposit` / `vaultWithdraw` refuse every caller, `internalTransfer`'s vault-recipient check compares against it) |
| pvlt | `pending_vault_key()` (VERSION 42, vault round) | `PendingVaultChange` | fixarray(2): [bin8(20) new_vault (`as_bin::address_bin`), uint executable_at], direct store_blob — **ordinary (non-sticky) writes only**; **"none pending" is written as &[] (delete)** | save_pending_vault_change (`proposeVaultChange` writes; `cancelVaultChange`, `executeVaultChange` and `setWithdrawalsPaused(true)`'s auto-cancel delete; an empty cancel writes nothing) | load_pending_vault_change (raw; absent→None; an expired change still reads back — expiry is the caller's comparison) |
| frcp | `fee_recipient_key()` (VERSION 43, freeze round) | `Address` | same as orcl, direct store_blob — **ordinary (non-sticky) writes only**; **zero (none set — the fees follow the admin) is written as &[] (delete)** | save_fee_recipient_raw (`setFeeRecipient`: always writes) | load_fee_recipient_raw (raw; absent→ZERO), load_fee_recipient (effective: raw, else `admn` — every fee credit, once per match) |
| wdlm | `withdrawal_limit_key()` (VERSION 43, freeze round) | `WithdrawalWindow` | fixarray(2): [compact u128 `limit` (`u128::MAX` = no limit — a 16-byte bin), array of fixarray(4) `[uint hour, compact u128 withdrawn, compact u128 deposited, compact u128 peak]`] — the buckets ascending by `hour` (`⌊ts / 3600⌋`), one per hour, at most 26, never both amounts 0, `withdrawn − deposited ≤ peak ≤ withdrawn`; direct store_blob — **ordinary (non-sticky) writes only** (a reverting vault transaction undoes its record); **the default state (no limit, no bucket) is written as &[] (delete)** | save_withdrawal_window (`vaultWithdraw`: each withdrawal the limit admits, the window pruned and the amount recorded in `withdrawn`, `peak` raised to the running net outflow; under the pending-vault-change exemption only the part the window's surplus covers, no write when that is 0; `vaultDeposit`: every deposit, recorded in `deposited` — none under the exemption; `setWithdrawalLimit`: always writes, the window pruned) | load_withdrawal_window (raw; absent→default: unlimited, empty), `getWithdrawalLimit` (prunes in memory only; `usedInWindow` = `max(0, withdrawn − deposited − peak of the oldest hour)`, which can exceed `limit`) |
| padm | `pending_admin_key()` (VERSION 42, vault round; `PendingAdmin` since VERSION 44) | `PendingAdmin` | fixarray(2): [bin8(20) pending (`as_bin::address_bin`), uint nominated_at], direct store_blob — **ordinary (non-sticky) writes only**; **"no nomination" is written as &[] (delete)**, so a stored `pending` is never zero | save_pending_admin (`transferAdmin`: always writes — non-zero = `{newAdmin, block time}`, re-nominating restarts the clock; zero = cancel (delete), an expired record included; `acceptAdmin` deletes) | load_pending_admin (raw; absent→None; `acceptAdmin` checks a record exists BEFORE comparing the caller, the expiry `now > nominated_at + 604_800` last; an expired record still reads back — `getPendingAdmin` returns its nominee, `getPendingAdminTransfer` its times) |
| gsts | `global_status_key()` (VERSION 41) | `GlobalTradingState` | fixarray(2): [uint global_status, bool withdrawals_paused], direct store_blob; **the default state (0, false) is written as &[] (delete)** | save_global_trading_state (`setGlobalStatus`, `setWithdrawalsPaused`; neither writes when the value is unchanged) | load_global_trading_state (raw; absent→default), `effective_trading_status` |
| idxp | `index_price_state_key(mid)` :294 | `IndexPriceState` | fixarray(2): [uint price, uint ts], direct :1746; **VERSION 41: fixarray(3) [price, ts, uint mark_lag] only when `mark_lag` ≠ 0 (a halted push; skip-serialized when 0, so every normal-path blob is byte-identical)**. `idxh` checkpoints always store fixarray(2) (insert zeroes the lag) | save :1740 | load :1729 (raw; absent→default) |
| idxh | `index_price_history_key(mid)` :299 | `IndexPriceHistory` | **fixarray(1) WRAPPING** [array of fixarray(2)] (single-field struct), direct :1768 | save :1762 (since SIDE-1, 2026-11-29, the window basis pushes through `push_retaining`: right after a `priceUpdateInterval` raise the list can briefly hold more than ⌈30/P⌉+2 checkpoints — no codec change) | load :1751 |
| bswn | `price_basis_window_key(mid)` :304 | `PriceBasisWindow` | fixarray(6): [array16(30), array16(30), uint u8, uint u8, uint, uint], direct :1788 | save :1782; `clear_price_basis` (VERSION 44, v44 V5b): an empty-value DELETE, only when present, by the `cancelMarketOrders` call that ends `done` — the market's EWMA basis blob (`price_basis_ewma_key`) is deleted the same way | load :1771 (absent → the empty window, basis 0) |
| fund | `funding_state_key(mid)` :309 | `FundingState` | fixarray(3): [int rate(i64), uint next_ts, bin8(16) i128 BE], direct :1828 | save :1822 — the index push, and (SIDE-1, 2026-11-29) `updateMarket` when `fundingInterval` changes (`risk::market::funding_clock_change`: D3 resize, D4 off, D5 on) | load :1811 |
| pacc | `premium_accumulator_key(mid)` :314 | `PremiumIndexAccumulator` | fixarray(5): [bin8(16) i128 BE, uint, uint, int i64, uint], direct :1949 | save :1943; `clear_premium_accumulator` (SIDE-1, 2026-11-29): an empty-value DELETE by `updateMarket` when funding is switched off or on (D4/D5) | load :1932 (absent → default, "no epoch running") |
| infd | `insurance_fund_key()` | **`i128`** (VERSION 42; SIGNED — negative = the uncovered shortfall, O15) | compact i128 (`encode_compact_i128`: msgpack int within `i64`, `bin16` beyond), direct store_blob | save_insurance_fund; absorb_from_insurance_fund (load → `b − d`, saturating → save: the whole deficit, never capped); clear_negative_wallet (`saturating_sub_unsigned`) | load_insurance_fund (raw; `decode::<i128>` reads both forms; absent→0) |
| pifw | `pending_if_withdrawal_key()` (VERSION 42, vault round) | `PendingIfWithdrawal` | fixarray(2): [uint amount, uint executable_at], direct store_blob — **ordinary (non-sticky) writes only**; **"none pending" is written as &[] (delete)** | save_pending_if_withdrawal (`proposeInsuranceFundWithdrawal` writes; `cancelInsuranceFundWithdrawal` and `executeInsuranceFundWithdrawal` delete; an empty cancel writes nothing) | load_pending_if_withdrawal (raw; absent→None; an expired withdrawal still reads back — expiry is the caller's comparison) |
| seen | `seen_sig_key(&h)` = "seen"++keccak(sig)[..28] (packed, not hashed) | presence marker | **RAW single byte `[0x01]`**; delete = &[] | **STICKY only** (`store_blob_sticky`, survives the call's rollback): `storage::seen_log::mark_signature_seen` — the burn, by every signed selector right after its duplicate check (TS-3b, 2026-11-29); `gc_seen_buckets` deletes a collected page's markers by the key REBUILT from the page's 28-byte suffix (`seen_sig_key_from_suffix`) | is_signature_seen (!is_empty) |
| snlm | `seen_log_meta_key()` = "snlm"++28 zero (TS-1, 2026-11-29) | seen-log meta | **RAW 36 B, BE: head(8) ‖ next(8) ‖ tail_bucket(8) ‖ head_ready(8) ‖ head_pos(4)**; head == next (the empty log) = &[] (delete) | STICKY only: mark_signature_seen (on a roll: a full tail or a new 15 s block-clock bucket), gc_seen_buckets (once, last, when anything moved) | `seen_log::load_meta` (absent → the empty log) |
| snlp | `seen_log_page_key(page)` = "snlp"++page(8 BE)++20 zero (TS-1) | seen-log page | **RAW: max_sig_ts(8 BE) ‖ suffix(28) × n, 1 ≤ n ≤ 32**, mark order; a collected page = &[] (delete) | STICKY only: mark_signature_seen (append to the open tail, or a fresh page), gc_seen_buckets (delete) | mark (the open tail), gc (the head page) |
| snbk | — | — | **RETIRED (TS-1, VERSION 40)**: the per-15 s signature bucket, a raw 32-byte-concat list of full seen keys; `keys::prefixes_distinct` fails if the prefix is ever reused | — | — |

Excluded: `cmit` (on-trie sstore, finalize_block_commitment :259). (`erc20` — the engine's on-trie
USDC sload/sstore — is gone: the custody vault holds and moves the tokens.)

## Traps the typed store MUST honor

1. **Delta KEY-SET semantics** — the commitment hashes every WRITTEN key (changed or not).
   Dirty-marking must fire under EXACTLY today's write conditions:
   - `insert_bid/ask_price`: dirty only on actual insert;
   - `registry_add/remove`: dirty only on membership change;
   - `add_market_fee_total`: no write when amount==0;
   - `remove_*_price`, `mutate_*` slow paths, `next_trade_id`, `delete_api_key`: write unconditionally.
2. **Empty ≠ delete for lists**: bord/sord empty vec = `0x90` key present; akid empty = `0x90` key
   present. A delete-on-empty typed store forks the commitment. (Contrast: LevelBlob count==0 →
   EMPTY bytes = delete; preg empty = delete; aupl/adnl and aupp/adnp empty = delete.)
3. **Raw codecs** (never msgpack): preg (20B concat), bidl/askl (pack_level), aupl/adnl (32B
   concat, since v47), aupp/adnp (8B BE concat, since v47), seen ([0x01]),
   snlm (36B fixed) and snlp (8B header + 28B entries) — TS-1 replaced snbk (32B concat).
   bidl/askl already flow through `perp_store_struct` with the custom `ser_level` fn-ptr — the
   typed store arm reuses `pack_level`.
4. **Bare-value msgpack**: mfee/tcnt = variable-width uint; infd = variable-width int (compact
   i128, may be negative); admn/orcl/mkgr/gard/valt/frcp = bin8(20) Address (padm too until
   VERSION 44, now a fixarray(2) `PendingAdmin` like pvlt);
   bidp/askp = bare `Vec<u64>`; akid = array-of-uints (adding serde_bytes would fork).
5. **save_position side effect**: registry_add/remove on amount zero-crossing — the typed
   `set_position` path must keep this hook (single choke point for preg).
6. **gc_seen_buckets deletes keys it rebuilds** — a seen-log page stores each marker's 28-byte
   suffix, and the GC deletes `seen_sig_key_from_suffix(suffix)` (before TS-1 it deleted the raw
   32-byte keys the snbk bucket stored). Every replay-guard write (seen, snlm, snlp) is STICKY —
   it must survive a rejected call's rollback — so the seen-ns deletion API must accept a raw
   B256 and keep the sticky flag.
7. **Misc**: the open interest (`mhot`'s `oi`) is written only by save_position's long-side delta
   (freeze round S2; the old unused save_open_interest is gone); UserFeeRates is a view
   (never stored); load_position_registry re-unpacks every read (no cache — typed store improves
   this legitimately, value-identical); order tombstone = &[] used by 4 modules (delete-on-terminal).
