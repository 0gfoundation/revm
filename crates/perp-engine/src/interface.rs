//! Solidity ABI definitions for the PerpDEX precompile.
use alloy_sol_types::sol;

sol! {
    interface IPerpDex {
        // ⚠️ ABI CHANGE (v47 round, `docs/perpdex-v47-attached-tpsl-spec.md`; ONE
        // `BLOCK_COMMITMENT_VERSION` 47 wipe). Take-profit / stop-loss attached to an entry order,
        // the OKX way. Additions only: every existing selector, event, signed message and text is
        // unchanged.
        //   * Selectors. `placeOrderWithTpsl(…, flags, tpTriggerPrice, slTriggerPrice)` is
        //     `placeOrder` plus two mark-price triggers (0 = that one absent, not both), and
        //     `placeOrderWithTpslSigned` its signed twin (prefix `perpdex_v1_tpsl_order`, 126
        //     bytes; EOA-direct only, spent by submission, key scope as `placeOrderSigned`).
        //     `getOrderTpsl(orderId)` reads an open entry's triggers and the ids its legs will
        //     have. Gas 600_000 for both placements, 5_000 for the view. The direct one is allowed
        //     through `asSubAccount`. Not for the items of a batch or of `modifyOrders`, which
        //     carry no TP/SL.
        //   * Life. While the entry is open, filled in part or not, its TP/SL are data on it and no
        //     conditional order exists. When it ends (filled, cancelled, expired), the engine
        //     creates one reduce-only TAKE_PROFIT_MARKET and / or STOP_MARKET conditional — a LEG —
        //     for what the entry opened and that is still open; none if that is nothing. So a part
        //     already filled has no TP/SL while the rest of the entry is open (as on OKX). The ids
        //     are known in advance: `h = keccak256(orderId(32) || 0x01)`, the take-profit's is `h`
        //     with the top bit of byte 0 cleared, the stop-loss's with it set.
        //   * Legs are ordinary conditionals (`getAlgoOrder`, `getOpenAlgoOrders`,
        //     `cancelAlgoOrder`), with two rules. One cancels the other: when a leg closes quantity,
        //     the other is cut to what the first left open (`AlgoOrderReduced`) and cancelled
        //     (`AlgoOrderCancelled` reason 14) when that is nothing. And both end with the
        //     position, like every conditional bound to it (next point).
        //   * ⚠️ Conditionals that END WITH THE POSITION: a closePosition order, a trailing stop
        //     (waiting, activated or re-armed) and a leg. The match that closes or flips the
        //     position now cancels them at once, within a per-match limit (`placeAlgoOrder`). Until
        //     v46 a closePosition order and a trailing stop stayed listed, dead, until their
        //     trigger. A fixed-quantity conditional still outlives the position.
        //   * Events. `OrderTpslAttached` directly after the entry's `OrderPlaced`, and again when
        //     `modifyOrder` changes them (below); `OrderTpslResolved(quantity, outcome)`, exactly
        //     one after the last `OrderTpslAttached`, in the call that ends the entry — which can be
        //     another user's — or takes its TP/SL off; `AlgoOrderReduced`. A leg's creation is the
        //     usual `AlgoOrderPlaced`, with `clientAlgoId` 0.
        //   * Reasons (`AlgoOrderCancelled` only). 14 is new: the other leg of the pair filled. 11
        //     now usually appears with no `AlgoOrderTriggered` before it, for any conditional whose
        //     position ended, also inside another user's transaction.
        //   * Caps. Each attached trigger counts as a conditional order from the moment its entry is
        //     accepted, in the 32 per market and in the 200 open orders, for `placeOrder` and
        //     `placeAlgoOrder` too: at most 16 open entries with both triggers per account and
        //     market.
        //   * Revert texts, the same from both selectors: `placeOrderWithTpsl: a take-profit or
        //     stop-loss trigger is required`; `placeOrderWithTpsl: a reduce-only order cannot carry
        //     TP/SL`; `placeOrderWithTpsl: tpTriggerPrice must be a multiple of tickSize`,
        //     `placeOrderWithTpsl: tpTriggerPrice exceeds maxPrice` and the two with
        //     `slTriggerPrice`; `placeOrderWithTpsl: take-profit trigger must be above the order
        //     price`, `… above the mark price`, `placeOrderWithTpsl: stop-loss trigger must be
        //     below the order price`, `… below the mark price` (for a SELL `below` and `above`
        //     change places); `placeOrderWithTpsl: too many open conditional orders in this
        //     market`; and every text of `placeOrder`. Of their own: `placeOrderWithTpsl: invalid
        //     calldata`, `placeOrderWithTpslSigned: invalid calldata`, `getOrderTpsl: invalid
        //     calldata`, and the signed preamble's `placeOrderWithTpslSigned: …`.
        //   * State (no new key): an order and its book entry gain the TP/SL, stored only when
        //     there is any; the lists of ids per trigger price are now raw 32-byte ids, and the
        //     lists of trigger prices raw 8-byte prices.
        // In the same round, on its own (`docs/perpdex-v47-batch-price-spec.md`):
        //   * Batch price update. `updateIndexPrices(marketIds, indexPrices, timestamp)` writes the
        //     prices of up to 16 markets, then runs the stops of all of them, then the liquidations
        //     of all of them, so no account is judged on some of the call's new prices and not on
        //     the others. A market without a new price counts at its last one. Oracle only. Gas
        //     `20_000 + 50_000` per market. A market whose item is refused, or whose step hits an
        //     engine fault, is skipped alone and reported by the new event
        //     `IndexPriceStepSkipped(marketId, stage, reason)`. `updateIndexPrice`,
        //     `updateIndexPriceFromBook` and `drainDeferredWork` are unchanged.
        // In the same round, on its own (`docs/perpdex-v47-modify-order-spec.md`):
        //   * Modify one order. `modifyOrder(orderId, price, totalQuantity, tpslMode,
        //     tpTriggerPrice, slTriggerPrice)` and `modifyOrderSigned(…)` (prefix
        //     `perpdex_v1_single_modify`, 134 bytes) change the price, the TOTAL quantity or the
        //     TP/SL of one resting order, which keeps its id, what it has filled and its TP/SL. A
        //     refused call leaves it as it was, its place in the queue included. Gas 680_000. The
        //     direct one is allowed through `asSubAccount`. `modifyOrders` is unchanged: there a
        //     moved order is a new one.
        //   * ⚠️ AN ORDER ID CAN NOW REST MORE THAN ONCE, and an order's price and quantity can
        //     change. The new event `OrderModified` says that the order has left its place in the
        //     book, under new terms; `OrderRested` follows if it rests again. Handle it before the
        //     selector is used.
        //   * `OrderTpslAttached` can appear more than once for an order (the latest holds), and
        //     `OrderTpslResolved` gains outcome 4, `Removed`: the owner took the TP/SL off.
        //   * Revert texts of its own, the same from both selectors: `modifyOrder: totalQuantity
        //     must be > 0`, `modifyOrder: invalid tpslMode`, `modifyOrder: a trigger price needs
        //     its tpslMode bit`, `modifyOrder: order not found`, `modifyOrder: not owner`,
        //     `modifyOrder: order not modifiable`, `modifyOrder: unknown market`, `modifyOrder:
        //     nothing to change`, `modifyOrder: market halted`, `modifyOrder: reduce-only capacity
        //     is smaller than the order`, `modifyOrder: the order would meet your own order`;
        //     signed only, `modifyOrder: api key not permitted for this market`. And
        //     `modifyOrder: invalid calldata`, `modifyOrderSigned: invalid calldata`, the signed
        //     preamble's `modifyOrderSigned: …`, and every text of `placeOrder` and
        //     `placeOrderWithTpsl`.
        //   * Constants. `MODIFY_TPSL_SET_TP = 1`, `MODIFY_TPSL_SET_SL = 2`.
        //
        // ⚠️ ABI CHANGE (v46 round, `docs/perpdex-v46-spec.md`; ONE `BLOCK_COMMITMENT_VERSION` 46
        // wipe). Additions, and new refusals on existing selectors:
        //   * Signed twins. `addPositionMarginSigned` / `removePositionMarginSigned` (prefixes
        //     `perpdex_v1_margin_add`, 82 bytes, and `perpdex_v1_margin_remove`, 85) do what the
        //     direct calls do, for `account`, with the direct calls' refusal texts after the
        //     signature is spent. `revokeApiKeySigned` (prefix `perpdex_v1_key_revoke`, 66 bytes)
        //     revokes the signing key itself — there is no target argument. All three: EOA-direct
        //     only, refused through `asSubAccount` (a sub's own key signs with `account` = the
        //     sub), spent by submission (one signature per payload per second).
        //   * Modify. `modifyOrders(mode, cancelOrderIds, newOrders)` and `modifyOrdersSigned(…)`
        //     (prefix `perpdex_v1_modify`, `71 + 32·Nc + 44·Np` bytes): ONE call cancels up to 256
        //     of the caller's book orders, THEN places up to 64 new orders (new ids, back of the
        //     queue), and returns `(cancelStatuses, placeStatuses)` — the batch selectors' 34-byte
        //     records, one blob each. `mode` 0 = STOP_ON_FAILURE: if any target is not the caller's
        //     live book order (unknown, filled, cancelled, another account's, an untriggered
        //     conditional's id, a market gone, listed twice) or any new order fails a static check
        //     (market, trading status, side / type / tif, size, price, step, tick, minimum
        //     notional, `-2023`, its own market's stale price, and on the signed path the key's
        //     markets, for both lists), the call reverts and nothing is cancelled or placed (a
        //     signed call's signature stays spent). `mode` 1 = ALLOW_FAILURE: gone targets are
        //     tag-0 records (reasons 1–4; 5 for a signed target outside the key's markets) and the
        //     orders are placed anyway. In both modes an order refused by the market (PostOnly
        //     would cross, FOK, margin, the open-order and reduce-only caps, the touch caps) or by
        //     the account-wide stale rule (reason 40, never pre-checked: the call's own cancels can
        //     lift it) is a tag-0 record and the cancels stand. Released margin and order slots are
        //     available to the new orders. Gas `20_000 + 80_000·Nc + 200_000·Np`, from the
        //     pre-decode lengths. `modifyOrders` is allowed through `asSubAccount`. The book's mid
        //     is sampled for the basis window once per market the call moved, after the call, from
        //     the final book.
        //   * Stale price. A market's price is STALE when its oracle never pushed or the block is
        //     more than `5 × priceUpdateInterval` s past its mark's window (`getPriceStaleness`; a
        //     halted market's frozen mark ages). While stale: a non-reduce-only order there is
        //     refused on every placement path (`placeOrder: market price is stale; only reduce-only
        //     orders are accepted`, batch reason 38); `removePositionMargin` there is refused;
        //     `setLeverage` may not raise leverage there; and, while any market where the account
        //     holds a CROSSED position or book orders is stale (a HALTED market excepted; a market
        //     holding only conditional orders does not count), every non-reduce-only order of the
        //     account is refused, on EVERY market and whatever its margin type (`placeOrder: a
        //     cross market's price is stale; only reduce-only orders are accepted`, batch reason
        //     40), and `transferFromPerp(+Signed)` / `internalTransfer` from the PERP wallet are
        //     refused. For 38 and 40 an IOC / FOK / market order on the closing side, no larger
        //     than the position, counts as reduce-only. Cancels, conditionals, adding margin,
        //     deposits and `vaultWithdraw` are unaffected; a resting order can still be filled. It
        //     is not a status: it ends with the next accepted push. Outside a push, an ISOLATED
        //     position whose mark is older than 3 intervals is not liquidated (`drainDeferredWork`
        //     passes it over; `liquidate()` refuses `liquidate: mark price is stale`, a flagged
        //     account taking the episode instead), as cross legs already were not; a cross episode
        //     outside a push may still flag and cancel before it skips a stale leg.
        //   * API key permissions. `registerApiKeyWithPermissions(keyId, pubkey, expiry,
        //     permissions, marketIds)`: `permissions` bit 0 = TRANSFER (the two signed transfers);
        //     other bits refused. `marketIds` (≤ 30, no duplicates, listed markets; empty = all)
        //     binds every signed call that touches a market — orders, cancels (the target's
        //     market), conditionals (`cancelAlgoOrderSigned` by its `marketId` argument),
        //     cancel-all, leverage, margin type, position margin. Refusals come after the signature
        //     is spent: `placeOrder: api key not permitted for this market` (place reason 39),
        //     `cancelOrder: api key not permitted for this market` (cancel reason 5; an unknown,
        //     foreign or conditional target keeps its own text), `<sel>: api key not permitted for
        //     this market`, `<sel>: api key lacks the transfer permission`. `revokeApiKeySigned` is
        //     never restricted. Keys from `registerApiKey` get the v46 set, TRANSFER and every
        //     market (`getApiKeyPermissions` → `(true, 0x01, [])`); a permission added by a later
        //     round is not granted to them by default; re-registering through `registerApiKey`
        //     widens a restricted slot to that set. Events: `ApiKeyRegistered`, then
        //     `ApiKeyPermissionsSet` at the next log index (an `ApiKeyRegistered` without it
        //     registered a legacy key). A narrowed key cannot cancel its orders in markets it
        //     dropped. Allowed through `asSubAccount`. Both registration selectors now refuse
        //     `expiry != 0 && expiry <= block time` (`<sel>: expiry must be 0 or in the future`).
        //   * Liquidation quarantine. `getLiquidationQuarantine(user)` returns `(inLiquidation,
        //     crossQuarantined, isolatedMarketIds)`. `rearmLiquidation(user, marketId, kind)`
        //     (admin; `kind` as in the `SweepItemSkipped` row: 0 the ISOLATED position's
        //     quarantine, 1 the account's cross quarantine, refused if that flag is not set) clears
        //     it and judges nothing, so the next sweep judges the candidate normally; emits
        //     `LiquidationRearmed(user, marketId, kind, by)`.
        //   * Sweep backlog. `SweepBacklog(marketId, moreRemaining, deferredLegs,
        //     uncheckedPositions, liquidationSteps, placingFires, noopFires)` ends a push or a
        //     `drainDeferredWork` (the handler's last log; end-of-call `AccountBalanceChanged`
        //     snapshots, if any, follow it) that left work behind, the one that clears it, one that
        //     the 4-fault cap stopped, and one where a stale mark left something unexamined
        //     (`deferredLegs` bit 5, value 32: an isolated position on this market, or a cross
        //     episode's stale leg); never otherwise — not on a halted market, not on the drain's
        //     fast path.
        //   * Constants. `MODIFY_MODE_STOP_ON_FAILURE = 0`, `MODIFY_MODE_ALLOW_FAILURE = 1`,
        //     `STALE_PRICE_INTERVALS = 5`, `API_KEY_PERM_TRANSFER = 1`,
        //     `API_KEY_PERMISSIONS_LEGACY = 0x01`, `MAX_API_KEY_MARKETS = 30`,
        //     `SWEEP_LEG_*` = 1 / 2 / 4 / 8 / 16 / 32. Batch reasons 5, 38, 39, 40.
        //   * Revert texts. `<sel>: invalid calldata` for each new selector; the signed preamble's
        //     `<sel>: no api key registered for account`, `<sel>: timestamp is in the future`,
        //     `<sel>: timestamp expired (outside recvWindow)`, `<sel>: api key has expired`,
        //     `<sel>: signature verification failed` (and the two key / length texts), `<sel>:
        //     duplicate signature (already submitted)`; `modifyOrders(Signed): invalid mode`, `…:
        //     empty batch`, `…: too many cancels (max 256)`, `…: too many orders (max 64)`, `…:
        //     cancel item {k}: <cancelOrder text>`, `…: cancel item {k}: duplicate order id`, `…:
        //     order item {k}: <placeOrder text>`; an engine fault `batch item {k}: …` with `k` over
        //     cancels then orders; `registerApiKeyWithPermissions: pubkey cannot be zero` /
        //     `unknown permission bits` / `too many markets (max 30)` / `duplicate marketId` /
        //     `unknown market`; `rearmLiquidation: unknown market` / `invalid kind` / `position not
        //     quarantined` / `account not quarantined`; `liquidate: mark price is stale`;
        //     `getPriceStaleness: unknown market`; `removePositionMargin: market price is stale`;
        //     `setLeverage: market price is stale; leverage cannot be raised`; `transferFromPerp: a
        //     cross market's price is stale` and its `internalTransfer:` twin; and the C / D texts
        //     above.
        //   * State (no new key): `Market` gains its mark's window; an API key with a permission
        //     scope gains the mask and the whitelist, while a key with the legacy scope keeps its
        //     pre-v46 bytes.
        //
        // NO ABI CHANGE (v45 round, `docs/perpdex-v45-flip-fee.md`; ONE `BLOCK_COMMITMENT_VERSION`
        // 45 wipe). Business change, TAKER fills on ISOLATED positions only: when a taker order's
        // fills close an isolated position and open the opposite side (a flip), the new
        // position's margin pays only the opening leg's share of the taker fee,
        // `⌊fee × openingValue / (closingValue + openingValue)⌋` (capped at that margin), and the
        // wallet pays the rest. It used to pay the whole fee up to its margin, so a flip whose new
        // leg was small next to the closed one was refused with `placeOrder: open would breach
        // maintenance margin` whatever the wallet held. So such a flip's `PositionChanged.margin`
        // is higher and its `AccountBalanceChanged` wallet lower, by up to the closing leg's share
        // of the fee. The wallet pays that share only out of what it holds beyond the new margin
        // and beyond what the account's resting orders (any market) can still draw if filled
        // (`Σ ⌈(bid + ask value) / leverage⌉ + 10%` of that value per market); the new margin pays
        // the rest, as before. The taker pays nothing extra (v44's split exactly) when its account
        // has ANY cross exposure (a CROSSED position, or a resting order on a CROSSED market) or
        // ANY armed conditional order (stop / take-profit, closePosition, trailing) in any market,
        // or when the order may rest a remainder (GTC with quantity left). So no flip v44 accepted
        // is refused, the closing share never takes a wallet below zero, and — while the account
        // takes no action of its own — no later fill of its resting orders is funded worse than
        // under v44.
        // MAKER fills are unchanged (v44's split): a resting order whose fill would flip an
        // isolated position into a new leg too small to carry the whole maker fee can still be
        // cancelled `MakerInsolvent` (reason 2), as in v44 — the known limitation.
        // `Trade.takerFee` / `makerFee` and every pure open, pure close and CROSSED fill are
        // unchanged.
        //
        // ⚠️ ABI CHANGE (v44 round, `docs/perpdex-v44-spec.md`; ONE `BLOCK_COMMITMENT_VERSION` 44
        // wipe). All additions:
        //   * Selectors. `getPriceBand(marketId)` returns `(stored, effective)` bps.
        //     `getPendingAdminTransfer()` returns `(pendingAdmin, nominatedAt, expiresAt)`.
        //     `setMarketMinNotional` / `getMarketMinNotional` (quote units; admin or market
        //     manager; a new market starts at 10 USDC = 10_000_000). `cancelAllOrders(marketId)`
        //     and `cancelAllOrdersSigned(...)` (prefix `perpdex_v1_mass_cancel`) return the
        //     cancelled book and algo counts; `cancelAllOrders` is allowed through
        //     `asSubAccount`. `cancelMarketOrders(marketId)` (admin or guardian, HALTED markets
        //     only, ≤ 256 per call) returns `(orders, algoOrders, done)`.
        //   * Events. `MarketMinNotionalUpdated`, `MarketOrdersCancelled`.
        //   * Enum values. `CancelReason` 13 (`MarketCancel`). Batch reason 37
        //     (`NotionalBelowMinimum`).
        // Business changes:
        //   * `updateIndexPrice(FromBook)` is ORACLE-ONLY.
        //   * The WINDOW basis of price2 is clamped to ±300 bps of the index. On every market that
        //     is not HALTED, each push publishes a mark within ±3% of that push's index (less up
        //     to one tick of flooring). On a halted market the mark stays frozen while the index
        //     updates, and from the resume until the first push the stored mark can differ from
        //     the stored index by more; before a market's first push its mark is
        //     `initialMarkPrice`.
        //   * Per tick or drain, trigger fires that place an order use at most 30 of the 50 sweep
        //     actions; liquidations always get the rest. Fires that place nothing (position gone
        //     or fully committed: `AlgoOrderCancelled` 6 or 11 right after `AlgoOrderTriggered`)
        //     have their own cap of 64.
        //   * `priceBandBps` must be 0 or within [100, 5000], so a band is at most ±50% (0 still
        //     means the default ±10%). A value above 5000 — including the 1_000_000 earlier
        //     scripts used to "disable" the band — is refused by `addMarket` and `updateMarket`; a
        //     script that re-sends a market's band reads it with `getPriceBand(m).storedBps`.
        //   * An admin nomination expires 604_800 s after `transferAdmin` (`expiresAt = block
        //     time of AdminTransferStarted + 604_800`). `getPendingAdmin` still returns an expired
        //     nominee; compare `expiresAt` from `getPendingAdminTransfer`.
        //   * Non-reduce-only orders below the market's minimum notional are refused.
        //   * `cancelMarketOrders`: read `done` from `MarketOrdersCancelled.done`; a successful
        //     call that emits none left the market done (a call that ends with `done = false`
        //     always cancelled 256 and emitted). The call that ends `done` resets the market's
        //     basis, so price2 restarts at the index.
        //   * Revert texts. On both push selectors `not authorised: oracle not set` /
        //     `not authorised: caller is not oracle` replace `not authorised: caller is not admin
        //     or oracle`, and `not authorised: admin not initialised` is no longer returned there.
        //     New: `placeOrder: notional below minimum` (batch reason 37); `addMarket: priceBandBps
        //     must be 0 or within [100, 5000]` and its `updateMarket:` twin; `acceptAdmin: the
        //     admin nomination has expired`; `cancelAllOrders: unknown market` /
        //     `cancelAllOrdersSigned: unknown market`; `cancelMarketOrders: unknown market`,
        //     `cancelMarketOrders: market is not halted` (role: `not authorised: caller is not
        //     admin or guardian`); `setMarketMinNotional: minNotional exceeds 100000 USDC`,
        //     `setMarketMinNotional: unknown market` (role: `not authorised: caller is not admin
        //     or market manager`); `getMarketMinNotional: unknown market`; `getPriceBand: unknown
        //     market`; and `<selector>: invalid calldata` for each new selector.
        //
        // ⚠️ ABI CHANGE (freeze round, `docs/perpdex-freeze-round-spec.md` §3; the whole round
        // ships as ONE `BLOCK_COMMITMENT_VERSION` 43 wipe, v43): MARKET DEFAULT FEE RATES and a
        // separate FEE RECIPIENT. NEW: `setMarketFeeRates` / `getMarketFeeRates` (each
        // market's default maker and taker rate, ppm, `0..=5_000`; admin or market manager; a new
        // market starts at 0 / 0), `getEffectiveFeeRates(user, marketId)` (the rates that account
        // actually pays there), `setFeeRecipient` (admin; zero = follow the admin) /
        // `getFeeRecipient` (`(stored, effective)`; `stored` is zero while unset — the fees then
        // follow whoever is admin), and the events `MarketFeeRatesUpdated`,
        // `FeeRecipientUpdated`. Business change: the rate charged is now taken PER FIELD — an
        // account's own `setUserFeeRates` rate when it is non-zero, else the market's — so an
        // account with no rates of its own pays the market's rates (it used to trade free), and
        // one with only one side set pays the market's rate on the other. `getUserFeeRates` still
        // returns the account's OWN stored rates (0 = use the market's). Trading fees are credited
        // to the EFFECTIVE recipient (`getFeeRecipient().effective`), no longer always the admin.
        // `proposeVaultChange` / `initVault` each refuse the fee recipient's address
        // (`proposeVaultChange: new vault is the fee recipient`, `initVault: vault is the fee
        // recipient` — the latter only reachable before the first vault is set). `addMarket`,
        // `updateMarket`, `getMarket`, `MarketAdded` and `MarketUpdated` are UNCHANGED.
        // The same round adds a GLOBAL WITHDRAWAL LIMIT and real OPEN INTEREST. NEW:
        // `setWithdrawalLimit(uint128)` (admin; any value — `0` = no withdrawal at all,
        // `type(uint128).max` = no limit, the default) / `getWithdrawalLimit()` (`limit`,
        // `usedInWindow`, `remaining`), the event `WithdrawalLimitUpdated`, and
        // `getOpenInterest(marketId)` (`Σ` of every long position, base units; no event, no cap).
        // Business change: `vaultWithdraw` gains a LAST refusal, `vaultWithdraw: exceeds the global
        // 24h withdrawal limit, try again later` — the NET OUTFLOW (withdrawals minus deposits) of
        // a rolling window of hourly buckets is held to the limit (none is set on a fresh chain);
        // every `vaultDeposit` and admitted `vaultWithdraw` is recorded in that window (during a
        // pending vault change, only as `setWithdrawalLimit` says), and both keep their 40_000 gas.
        //
        // ⚠️ ABI CHANGE (custody vault, `docs/perpdex-vault-custody-spec.md`; the whole round ships
        // as ONE `BLOCK_COMMITMENT_VERSION` 42 wipe, v42): the engine no longer moves tokens.
        // `deposit(uint256)` (0xb6b55f25) and `withdraw(uint256)` (0x2e1a7d4d) are
        // DELETED with no tombstone — a call to either is now an unknown selector (an empty revert)
        // — and so is the engine's `USDC_ADDRESS`. User USDC sits in the PerpDexVault contract,
        // which calls `vaultDeposit` / `vaultWithdraw` (only the CURRENT vault may; each returns
        // its own selector as a magic value) and moves the tokens itself. The admin sets the first
        // vault with `initVault` (once, immediate; the target must hold contract code that is not
        // an EIP-7702 delegation, created in an earlier transaction) and anyone reads it with
        // `getVaultAddress`. `Deposit` /
        // `Withdraw` keep their topic0 and are emitted by `vaultDeposit` / `vaultWithdraw`; their
        // `user` is now the CREDITED account (with the vault's `depositFor`, not the payer — the
        // payer is only in the vault's own `Deposited` event). The withdrawal pause refuses
        // `vaultWithdraw` (`vaultWithdraw: withdrawals are paused`, was `withdraw: …`).
        // `internalTransfer` refuses the current vault as recipient (was: the USDC token).
        //
        // ⚠️ ABI CHANGE (vault change timelock + two-step admin, same spec §3 / §5): the vault is
        // CHANGED through a 72-hour timelock — `proposeVaultChange` (admin), then, from
        // `executableAt` through `expiresAt` (7 days later), the CURRENT vault's `migrate()` calls
        // `executeVaultChange`, which switches the vault and returns `(magic, newVault)`; the admin
        // or the guardian may `cancelVaultChange` meanwhile, and `getPendingVaultChange` reads it.
        // New events `VaultChangeProposed`, `VaultChangeCancelled`. The withdrawal pause refuses a
        // proposal and an execution, and PAUSING cancels a pending change (`VaultChangeCancelled`
        // in the same call). `transferAdmin` keeps its selector but now only NOMINATES (emitting
        // the new `AdminTransferStarted`; a nomination of zero cancels, so `transferAdmin: new
        // admin cannot be zero address` is gone); the nominee takes over with the new
        // `acceptAdmin`, and `AdminTransferred` moved there. `getPendingAdmin` reads the
        // nomination.
        //
        // ⚠️ ABI CHANGE (insurance fund + clearance fee, same spec §11–§13; v42): the INSURANCE
        // FUND IS SIGNED — `getInsuranceFund` returns `int128` (same selector) and
        // `InsuranceFundChanged(int64 delta, int128 newBalance)` has a NEW topic0 (0xfd87ccdf…). A
        // deficit the fund cannot cover takes it below zero instead of being socialised, every
        // absorption is published in full, and `InsuranceFundDepleted` (unchanged signature) now
        // reports the part the fund's positive balance did not cover — already in the negative
        // balance, never to be added to conservation again. An old `uint128` binding decodes a
        // negative balance as `2^128 − x` with no error. `withdrawInsuranceFund(uint64)`
        // (0x53b0f02a) is DELETED with no tombstone; a withdrawal waits 72 hours:
        // `proposeInsuranceFundWithdrawal` → `executeInsuranceFundWithdrawal` (admin, who receives
        // it), `cancelInsuranceFundWithdrawal` (admin or guardian),
        // `getPendingInsuranceFundWithdrawal`, and the events `InsuranceFundWithdrawalProposed` /
        // `…Cancelled` / `…Executed`. `liquidationFeeRateBps` keeps its type and bound but now
        // means a share of the value left after the close (5000 = 50%, the testnet setting) — see
        // `addMarket`.
        //
        // ⚠️ ABI CHANGE (cross P3): THE DEFAULT MARGIN TYPE IS CROSSED. Cross margin is live
        // (`types::CROSS_MARGIN_ENABLED = true`). A `(user, marketId)` whose owner never called
        // `setMarginType` is CROSSED — Binance's default ("All contracts and positions are
        // defaulted to the Cross Margin mode"); until this change every position was ISOLATED in
        // force. A CROSSED position holds no isolated silo (`isolatedMargin` / `isolatedWallet`
        // 0): its initial margin is derived into `availableBalance`, its realized PnL, fees and
        // funding settle into the cross wallet (`totalCrossWalletBalance`, which may go negative),
        // and it is liquidated at ACCOUNT level, across every cross market at once, when
        // `crossMarginBalance < totalCrossMaintMargin` (`CrossLiquidationStarted` …
        // `CrossLiquidationEnded`). Every surface that reports a margin type — the
        // `AccountPosition` row, `PositionChanged`, `getSymbolConfig`, `Liquidation` — reports `0`
        // for such a position. A client that wants isolated margin calls
        // `setMarginType(marketId, 1)` in each market while it holds no position and no open order
        // there (`-4048` / `-4047` otherwise); the choice is kept across flat, like `leverage`.
        //
        // ⚠️ T2 (overflow → that tx fails, never halt): an arithmetic overflow fails only its own
        // transaction, decided before its first write. Every such revert reason now reads
        // `arithmetic overflow (<site>)` — about a hundred texts changed (the reason string is not
        // ABI, but a backend matching an old text must update), and a batch item refused for one
        // reports reason 253 (`ArithmeticGuard`). Four topic0s moved (`FundingSettled`,
        // `FundingRateComputed`, `CrossLiquidationStarted`, `CrossLiquidationEnded`), and the
        // widened return values (`getAveragePremiumIndex`, `AccountPosition`, `getPosition`) are
        // wire-identical for every in-range value. Business changes: a funding-bankrupt isolated
        // position is liquidated (its silo floored, the excess to the insurance fund — see
        // `FundingSettled`); a maker-side arithmetic fault cancels only that maker (reason 2); the
        // `interestRate`, `liquidationFeeRateBps` and `transferFromPerp` spot bounds (see each).
        //
        // ⚠️ ABI CHANGE (emergency stop, `docs/perpdex-emergency-stop-spec.md`): a market's
        // `bool active` is replaced by a TRADING STATUS (`uint8`: 0 normal, 1 reduce-only,
        // 2 halted; the `TRADING_STATUS_*` constants after this block), plus a GLOBAL status and a
        // withdrawal pause, flipped by the admin, a new GUARDIAN role and (per market) the market
        // manager — see "Emergency stop" below. NEW: `setGuardianAddress`, `getGuardianAddress`,
        // `setMarketStatus`, `setGlobalStatus`, `setWithdrawalsPaused`, `getTradingStatus`, and
        // the events `GuardianUpdated`, `MarketStatusChanged`, `GlobalStatusChanged`,
        // `WithdrawalsPausedChanged`. `updateMarket` LOSES its `bool active` parameter, so its
        // selector moved; `MarketUpdated` loses `active`, so its topic0 moved. `getMarket` keeps
        // its selector but returns `uint8 status` (the market's OWN status) where it returned
        // `bool active`: an old decoder reads 0 (normal) as `active = false` and 1 / 2 as
        // `active = true` — exactly inverted — with no error, so a backend must upgrade with the
        // chain. On a HALTED market `MarkPriceUpdated` keeps firing on every accepted push but
        // carries the FROZEN mark (not a median), the last settled rate and
        // `nextFundingTime = 0` — see that event. Reason texts: `placeOrder: market not active`
        // is now `placeOrder: market halted` (batch reason 17, renamed `MarketHalted`), and
        // `placeAlgoOrder(Signed): market is not active` is now `placeAlgoOrder(Signed): market
        // halted`; every new text, and the new batch reason 36, is listed under "Emergency stop".

        // ── Admin ─────────────────────────────────────────────────────────────
        /// Initialise the admin address. Can only be called once (when no admin is set).
        function initAdmin(address admin) external;
        /// NOMINATE `newAdmin` as the next admin — step one of a two-step transfer. Only the
        /// current admin may call. The current admin keeps every power until the nominee accepts,
        /// and may nominate again (replacing the nomination) or cancel it with `transferAdmin(0)`
        /// (an expired nomination too). Nominating oneself is allowed (accepting it changes
        /// nothing). Records the nomination (`getPendingAdmin`, `getPendingAdminTransfer`) and
        /// emits `AdminTransferStarted(admin, newAdmin)` — `newAdmin` zero for a cancel.
        /// ⚠️ v44 (V2c): a nomination EXPIRES 604_800 s (7 days) after it is made — `expiresAt =
        /// block time of AdminTransferStarted + 604_800`, inclusive — and every nomination, the
        /// same address again included, records its own block time, so re-nominating restarts the
        /// clock. (It used to never expire.)
        /// Reverts, nothing written, in this order: `transferAdmin: invalid calldata`,
        /// `transferAdmin: admin not yet initialised`, `transferAdmin: caller is not admin`.
        /// ⚠️ BEHAVIOUR CHANGE (two-step admin): this used to hand the role over at once and refuse
        /// zero (`transferAdmin: new admin cannot be zero address`, gone); `AdminTransferred` is
        /// now emitted by `acceptAdmin`.
        function transferAdmin(address newAdmin) external;
        /// Step two of the transfer: the NOMINEE (`getPendingAdmin`) takes the admin role, from its
        /// own address. Clears the nomination and emits `AdminTransferred(previousAdmin, caller)`.
        /// While no separate fee recipient is set (`setFeeRecipient`), the fees follow the admin,
        /// so from this moment they go to the new admin; a recipient that IS set stays (the new
        /// admin may change it), and no `FeeRecipientUpdated` is emitted here. A pending vault
        /// change (and anything else the previous admin set up) is NOT cancelled by the handover.
        /// Reverts, nothing written, in this order: `acceptAdmin: invalid calldata`, `acceptAdmin:
        /// no admin transfer pending` (checked FIRST, so a zero caller — an `eth_call` without
        /// `from` — can never become the admin), `acceptAdmin: caller is not the pending admin`,
        /// then ⚠️ v44 (V2c) `acceptAdmin: the admin nomination has expired` (the block time is
        /// past `expiresAt`; the nomination stays stored, the admin keeps every power and may
        /// re-nominate or cancel). ⚠️ The handover moves the admin role only: the oracle, the
        /// guardian and the market manager stay where they are, so a new admin calls
        /// `setOracleAddress` FIRST (since v44 the oracle is the only key that moves prices), then
        /// `setGuardianAddress` and `setMarketManagerAddress`.
        function acceptAdmin() external;
        /// The nominated admin (`transferAdmin`); the zero address while none is nominated. An
        /// EXPIRED nomination is still returned (v44: unchanged meaning — the stored nominee);
        /// read `getPendingAdminTransfer().expiresAt` to tell.
        function getPendingAdmin() external view returns (address pendingAdmin);
        /// ⚠️ ABI CHANGE (v44, V2c): NEW. The stored nomination: `pendingAdmin`, the block time
        /// of its `transferAdmin` (`nominatedAt`) and the last second `acceptAdmin` takes it
        /// (`expiresAt = nominatedAt + 604_800`, inclusive); `(0, 0, 0)` when none is stored. An
        /// expired nomination is reported as it is, like `getPendingVaultChange`.
        function getPendingAdminTransfer() external view returns (address pendingAdmin, uint64 nominatedAt, uint64 expiresAt);
        /// Query the current admin address. Returns zero if not yet initialised.
        function getAdmin() external view returns (address admin);

        // ── Custody vault ───────────────────────────────────────────────────
        // User USDC is held by the PerpDexVault contract, never by this precompile: the engine
        // only keeps the ledger. Money enters and leaves the exchange ONLY through the current
        // vault, which pulls / pays the tokens itself and tells the engine to credit / debit the
        // SPOT balance (`usdcBalance`) of an account. The vault calls with a plain CALL (it is a
        // contract; DELEGATECALL / CALLCODE into this precompile are refused for every caller).
        // Both custody calls are atomic with the vault's transaction: if the vault reverts after
        // the engine returned (its token transfer failed, say), the engine's ledger write is
        // undone with it.

        /// Credit `amount` (6 dp) to `account`'s SPOT balance — called by the vault after it has
        /// taken the tokens in (`deposit` / `depositFor`). Only the CURRENT vault
        /// (`getVaultAddress`) may call. Returns this function's own selector as a magic value
        /// (the vault checks it, so an empty return — a call that never reached the precompile —
        /// cannot pass). Emits `Deposit(account, amount)`, then (at the end of the call) the
        /// account's `AccountBalanceChanged` (reason 2, `DEPOSIT`). The deposit is also recorded in
        /// the withdrawal limit's window, where it offsets that window's withdrawals
        /// (`setWithdrawalLimit`) — not while a vault change is pending and unexpired; it is never
        /// refused by the limit.
        /// Reverts, nothing written, in this order: `vaultDeposit: invalid calldata`,
        /// `vaultDeposit: caller is not the current vault` (also while no vault is set — a zero
        /// caller never passes), `vaultDeposit: amount must be > 0`, `vaultDeposit: invalid
        /// account` (the zero address, this precompile, or the current vault itself),
        /// `vaultDeposit: total balance would exceed i64::MAX` (the spot cap every spot credit
        /// holds), `arithmetic overflow (vaultDeposit: spot balance)`.
        /// Not refused by any trading status or by the withdrawal pause. A sub-account may be
        /// credited (the vault's `depositFor(sub, x)`): the money then belongs to its master's
        /// family; the engine does not check `master` here.
        function vaultDeposit(address account, uint256 amount) external returns (bytes4 magic);
        /// Debit `amount` (6 dp) from `account`'s SPOT balance — called by the vault before it pays
        /// the tokens out (`withdraw` / `withdrawTo`, with `account` = the vault's `msg.sender`).
        /// Only the CURRENT vault may call. Returns this function's own selector as a magic value.
        /// Emits `Withdraw(account, amount)`, then the account's `AccountBalanceChanged` (reason 3,
        /// `WITHDRAW`).
        /// Reverts, nothing written, in this order: `vaultWithdraw: invalid calldata`,
        /// `vaultWithdraw: caller is not the current vault`, `vaultWithdraw: withdrawals are paused`
        /// (`setWithdrawalsPaused`, "Emergency stop" — the vault bubbles the reason up to the
        /// user), `vaultWithdraw: amount must be > 0`, `vaultWithdraw: insufficient internal
        /// balance`, and LAST `vaultWithdraw: exceeds the global 24h withdrawal limit, try again
        /// later` (`setWithdrawalLimit`: the window's net outflow — withdrawals minus deposits —
        /// is held to the limit; `getWithdrawalLimit().remaining` is the headroom — not refused
        /// while a vault change is pending and unexpired, and such a withdrawal is counted only as
        /// far as earlier deposits cover it).
        /// No trading status refuses it.
        function vaultWithdraw(address account, uint256 amount) external returns (bytes4 magic);
        /// Set the FIRST custody vault. Admin only; usable ONCE — while no vault is set — and
        /// effective immediately (a vault once set never returns to zero). Emits
        /// `VaultChanged(0, vault)`.
        /// Reverts, nothing written, in this order: `initVault: invalid calldata`, `not authorised:
        /// admin not initialised` / `not authorised: caller is not admin`, `initVault: vault
        /// already set`, `initVault: invalid vault address` (zero, or this precompile),
        /// `initVault: vault is the fee recipient` (the separately set one — `setFeeRecipient`: a
        /// vault's own balance can never be moved, so every fee after it would be stuck; it can
        /// only fire while no vault is set yet — the recipient set first, then `initVault` of that
        /// address; afterwards `initVault` stops at `vault already set`, `setFeeRecipient` refuses
        /// the current vault and `proposeVaultChange` refuses the recipient),
        /// `initVault: vault created in this transaction` (its code is not final yet: EIP-6780
        /// lets a SELFDESTRUCT in the same transaction delete it — deploy in an earlier
        /// transaction) / `initVault: vault is not a contract` (the address holds no code, or an
        /// EIP-7702 delegation designator — an EOA whose key can re-point it at any time).
        /// ⚠️ The current vault can credit ANY account out of thin air: the engine checks only
        /// that it is a contract. Verify its bytecode (audited source, same `token` / `engine`
        /// constructor arguments) before and after the call; a wrong vault can only be undone by
        /// wiping the chain.
        function initVault(address vault) external;
        /// The current custody vault; the zero address while none is set.
        function getVaultAddress() external view returns (address vault);
        /// PROPOSE changing the custody vault to `newVault` — the 72-hour timelock. Admin only.
        /// Records `{newVault, executableAt = now + 259_200}` (`getPendingVaultChange`) and emits
        /// `VaultChangeProposed(currentVault, newVault, executableAt, executableAt + 604_800)`. A
        /// proposal while another is pending REPLACES it and restarts the clock: the old one's
        /// `VaultChangeCancelled(oldNewVault, caller)` comes first. Until the change executes the
        /// current vault keeps working, and anyone who distrusts `newVault` can withdraw.
        /// Reverts, nothing written, in this order: `proposeVaultChange: invalid calldata`,
        /// `not authorised: admin not initialised` / `not authorised: caller is not admin`,
        /// `proposeVaultChange: no vault is set; use initVault`, `proposeVaultChange: invalid vault
        /// address` (zero, or this precompile), `proposeVaultChange: new vault is the current
        /// vault`, `proposeVaultChange: new vault is the fee recipient` (the separately set one —
        /// once it became the vault its balance could never move), `proposeVaultChange:
        /// withdrawals are paused` (a change and the withdrawal pause
        /// exclude each other — see `setWithdrawalsPaused`), `proposeVaultChange: new vault
        /// created in this transaction` / `proposeVaultChange: new vault is not a contract` (no
        /// code, or an EIP-7702 delegation designator).
        /// The code is checked at proposal time, and a `newVault` created in the proposing
        /// transaction is refused: under EIP-6780 a contract created and self-destructed in ONE
        /// transaction is still deleted, so one deployed, proposed and destroyed in one batch would
        /// be empty for the whole delay and could be re-created with any code before `migrate()`.
        /// Code present between transactions is permanent, so the code at `newVault` when the
        /// proposal lands is the code that receives the tokens. Deploy it in an earlier
        /// transaction; the runbook still cancels if it is ever found empty.
        function proposeVaultChange(address newVault) external;
        /// Cancel the pending vault change. Admin or guardian. Clears it and emits
        /// `VaultChangeCancelled(newVault, caller)`; with none pending (an expired one still counts
        /// as pending) it is a success that writes and logs nothing, so pressing it twice never
        /// reverts. A cancel must land BEFORE `executableAt`: from then on anyone may run the
        /// current vault's `migrate()`.
        /// Reverts, nothing written: `cancelVaultChange: invalid calldata`, `not authorised: admin
        /// not initialised` / `not authorised: caller is not admin or guardian`.
        function cancelVaultChange() external;
        /// EXECUTE the pending vault change — callable by the CURRENT vault only (its `migrate()`,
        /// which then moves all its tokens to `newVault` in the same transaction), from
        /// `executableAt` through `expiresAt` inclusive. Switches the vault, clears the pending
        /// change, emits `VaultChanged(oldVault, newVault)` and returns this function's selector as
        /// `magic` with the vault switched to (the vault pays out to exactly that address).
        /// Reverts, nothing written, in this order: `executeVaultChange: invalid calldata`,
        /// `executeVaultChange: caller is not the current vault` (also while no vault is set),
        /// `executeVaultChange: withdrawals are paused`, `executeVaultChange: no vault change
        /// pending`, `executeVaultChange: the 72-hour delay has not passed`, `executeVaultChange:
        /// the vault change has expired` (propose it again).
        function executeVaultChange() external returns (bytes4 magic, address newVault);
        /// The pending vault change; `(0, 0, 0)` while none is pending. A change past `expiresAt`
        /// that nobody cleared is STILL returned — compare `expiresAt` with the block time.
        function getPendingVaultChange() external view returns (address newVault, uint64 executableAt, uint64 expiresAt);

        // ── Account ────────────────────────────────────────────────────────
        /// Move USDC from spot balance into the perp trading wallet.
        function transferToPerp(uint64 amount) external;
        /// Move USDC from the perp trading wallet back to spot balance.
        ///
        /// Gated on the withdrawable balance `getAccount.maxWithdrawAmount` (see
        /// `transferFromPerpSigned`). The SPOT balance is held to `int64` max (2^63 − 1), like
        /// every other spot credit (`vaultDeposit`, `internalTransfer`): a move that would pass it
        /// reverts `transferFromPerp: spot balance would exceed i64::MAX`, nothing written. A perp wallet
        /// past that bound (the fee recipient's, a large realised profit) leaves in steps —
        /// `transferFromPerp` then a vault withdrawal, each keeping the spot balance within it.
        /// ⚠️ BEHAVIOUR CHANGE (T2): the spot balance used to be credited past `int64` max.
        ///
        /// ⚠️ v46 (C): refused, nothing written, while the account holds a CROSSED position or book
        /// orders on a market whose price is stale (`getPriceStaleness`) and that is not HALTED —
        /// `transferFromPerp: a cross market's price is stale` (also on `transferFromPerpSigned`,
        /// after the burn), checked before the balance. An isolated position's stale market does
        /// not block it. The next push of that market lifts it.
        function transferFromPerp(uint64 amount) external;
        /// Move USDC from spot balance into `account`'s perp trading wallet, authenticated by
        /// ed25519 signature.
        /// Message: "perpdex_v1_xfer_to"(18) || chainId(8) || account(20) || amount(8)
        ///          || timestamp(8) || recvWindow(8) || keyId(1)
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        /// keyId: which API key slot to verify against.
        /// A signature is single-use and is spent by SUBMISSION, not by success: once this call has
        /// passed the key, recvWindow, expiry, signature and duplicate checks, resubmitting the
        /// same signature reverts with "duplicate signature" EVEN IF this call was then rejected.
        /// To retry, sign again with a LATER second's timestamp.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`): a
        /// transfer has no client id, so the same amount signed twice within one second is the same
        /// signature and the second reverts "duplicate signature". To move the same amount again
        /// within that second, wait for the next one, or change any signed field — another amount,
        /// or another `recvWindow`.
        /// v46 (D): a key registered without the TRANSFER bit (`registerApiKeyWithPermissions`)
        /// is refused after the burn, `transferToPerpSigned: api key lacks the transfer
        /// permission`. Not market-scoped.
        function transferToPerpSigned(
            address account,
            uint64 amount,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;
        /// Move USDC from `account`'s perp trading wallet back to spot balance, authenticated by
        /// ed25519 signature.
        /// Message: "perpdex_v1_xfer_from"(20) || chainId(8) || account(20) || amount(8)
        ///          || timestamp(8) || recvWindow(8) || keyId(1)
        ///
        /// ⚠️ The two transfer directions carry DIFFERENT domain prefixes on purpose. A shared
        /// prefix would make a signature over "move 100 in" byte-identical to one over
        /// "move 100 out", so a relayer could submit either against whichever selector it liked.
        /// Any future signed selector must keep its prefix distinct from all of these, and must not
        /// be a proper prefix of another — unless both messages have a FIXED length and the two
        /// lengths differ, so neither can be read as the other (the one such pair today:
        /// `perpdex_v1_algo`, 114 bytes, and `perpdex_v1_algocancel`, 106).
        ///
        /// This is the money-OUT direction of the pair: it is gated on the withdrawable balance
        /// `getAccount.maxWithdrawAmount` (`X`, `margin::view::derived_withdrawable_balance` —
        /// `perp_wallet_balance − Σ ooIM` for an account with no CROSSED position; cross
        /// unrealised profit never counts, and cross maintenance margin stays behind), so an API
        /// key holding this signature can pull collateral out from under nothing — resting orders
        /// keep their requirement — but it CAN move the free balance back to spot. Scope API keys
        /// accordingly.
        ///
        /// The spot cap is `transferFromPerp`'s (T2): a move that would take the spot balance past
        /// `int64` max reverts `transferFromPerp: spot balance would exceed i64::MAX` — that exact
        /// text, with no `transferFromPerpSigned:` prefix — and the signature is still spent.
        ///
        /// A signature is single-use and is spent by SUBMISSION, not by success: once this call has
        /// passed the key, recvWindow, expiry, signature and duplicate checks, resubmitting the
        /// same signature reverts with "duplicate signature" EVEN IF this call was then rejected.
        /// To retry, sign again with a LATER second's timestamp.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`): a
        /// transfer has no client id, so the same amount signed twice within one second is the same
        /// signature and the second reverts "duplicate signature". To move the same amount again
        /// within that second, wait for the next one, or change any signed field — another amount,
        /// or another `recvWindow`.
        /// v46 (D): a key registered without the TRANSFER bit (`registerApiKeyWithPermissions`)
        /// is refused after the burn, `transferFromPerpSigned: api key lacks the transfer
        /// permission`. Not market-scoped.
        /// v46 (C): `transferFromPerp`'s stale-price refusal applies, after the burn, with its
        /// text (`transferFromPerp: a cross market's price is stale`).
        function transferFromPerpSigned(
            address account,
            uint64 amount,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;
        /// **THE per-market margin row, and the ONLY one.** Binance-shaped, computed on demand,
        /// stores nothing.
        ///
        /// # THIS COMMENT IS THE FIELD-BY-FIELD CONTRACT — every surface points here
        ///
        /// Two selectors return this struct and there is exactly ONE encoder behind both
        /// (`margin::view::AccountPositionRow::to_abi`), so it is also the one place the fields are
        /// specified:
        ///
        /// * `getPositionRisk(user, marketId)` — ONE row. The single-market accessor, the analogue
        ///   of Binance's `/positionRisk`.
        /// * `getAccount(user).positions[]` — one row PER MARKET in the user's index, in ONE call
        ///   and ONE state. **Prefer it** over `1 + N` reads; see `getAccount` for why `1 + N`
        ///   cannot be made consistent.
        ///
        /// Every field of every row comes from one `margin::view::MarginInfo`, produced by
        /// `margin::view::margin_info_of` — the single implementation of the per-market margin
        /// arithmetic. There is no second derivation to drift from and no second encoder to drop a
        /// field, and `margin::view::tests::get_account_positions_agree_with_get_position_risk_field_for_field`
        /// asserts the two ACCESS PATHS agree positionally over all 19 numbers, on a live
        /// multi-market index, rather than trusting it.
        ///
        /// ⚠️ **REPLACES `getMarginInfo`**, which returned these same numbers minus `marketId` and
        /// `liquidationPrice` as a flat tuple, through a second ABI encoder. It is DELETED, not
        /// deprecated. Migration: `getPositionRisk` for one market, `getAccount` for an account.
        ///
        /// Unlike Binance's own `v3 account.positions[]` — which reports `notional`,
        /// `initialMargin` and `maintMargin` while omitting every input needed to check them (no
        /// mark, no entry, no leverage, no bid/ask notional), forcing two more endpoint calls — the
        /// six INPUT fields are returned, so a client can recompute every derived value locally and
        /// byte-exactly.
        ///
        /// Formula source: `misc/binance-margin-verified-model.md` §1.1/§2 and
        /// `misc/binance-v3-account-balance-field-reference.md` §4 (Binance USDⓈ-M mainnet,
        /// ISOLATED + ONE-WAY, measured to 8 decimals).
        ///
        /// Identity:
        ///   marketId        which market this row is for. On `getPositionRisk` it echoes the
        ///                   argument, which is not redundancy: it makes the row SELF-DESCRIBING, so
        ///                   one row and a row out of `positions[]` are interchangeable to the code
        ///                   that consumes them.
        ///
        /// Inputs:
        ///   markPrice       market's current mark, in `priceDecimals` fixed-point units.
        ///   positionAmt     signed net position (base units). Positive = long.
        ///   vQuoteBalance   virtual quote balance; `entryPrice = -vQuoteBalance / positionAmt`,
        ///                   and that quotient is also returned outright as `entryPrice` below.
        ///   leverage        the position's leverage setting (never 0 — floored at 1).
        ///   bidNotional     `Bid` = Σ over the user's resting BUYS in this market of
        ///                   `qty × that order's LIMIT price` (NOT mark), each term floored to
        ///                   quote units exactly as the engine's own aggregate fold floors it.
        ///                   A LONG order's Assuming Price IS its limit price, so no markup.
        ///   askNotional     `Ask` = Σ over resting SELLS of `qty × max(T, that order's LIMIT
        ///                   price)`, where `T = max(ROUND_UP(lastTraded × 1.0015), markPrice)` is
        ///                   the Assuming-Price floor. A SHORT order resting at or below `T` is
        ///                   charged at `T`, not at its own price — Binance's vendor Cost formula,
        ///                   measured on mainnet (run9 admission probes; R10 measured the reported
        ///                   `askNotional / qty == limit × 1.0015` for a sell resting below `T`).
        ///                   `T` is resolved ONCE, when the order is placed (v47: again when
        ///                   `modifyOrder` moves it), and the term is FROZEN at `max(T, limit)` for
        ///                   as long as the order rests there — never re-resolved
        ///                   (MEASURED, R12; `types::OrderEntry::assuming_price`, and see the
        ///                   `margin::view` module docs). So this field does NOT move with the
        ///                   mark: it changes only when an order of this user's is placed, moved,
        ///                   cancelled or filled. Fields DERIVED from it do move with the mark, but
        ///                   through `N` (the live position notional) — never through this one.
        ///
        /// Derived (Binance formulas, Binance rounding):
        ///   entryPrice            Binance `entryPrice` — the position's volume-weighted average
        ///                         entry, `-vQuoteBalance / positionAmt` scaled into
        ///                         `priceDecimals` units. **0 when `positionAmt == 0`** (a flat
        ///                         position has no entry; it is not a price of zero). Derived, not
        ///                         stored: `vQuoteBalance` is the accumulated `-(qty × price)` and
        ///                         this is its per-unit inverse, so the two are consistent by
        ///                         construction. It comes from `math::calc_entry_price` — the SAME
        ///                         function the `PositionChanged` event uses for its own
        ///                         `entryPrice`, so the event and the row agree digit for digit and
        ///                         there is no second derivation to drift.
        ///   notional              `trunc(|positionAmt| × markPrice)` — TRUNCATED, and every
        ///                         field below uses this truncated value, not raw mark.
        ///   unrealizedProfit      `positionAmt × (markPrice − entryPrice)`, TRUNCATED TOWARD
        ///                         ZERO (not floor). Computed here as
        ///                         `signedNotional + vQuoteBalance`, where `signedNotional` is
        ///                         `notional` carrying `positionAmt`'s sign.
        ///   isolatedMargin        `isolatedWallet + unrealizedProfit`, where `isolatedWallet` is
        ///                         the field two below. This is position EQUITY at mark, not a
        ///                         balance: it may sit below `isolatedWallet`, and it may go
        ///                         negative. **`0` on a CROSSED row** (cross P2, `marginType == 0`):
        ///                         a cross position has no equity of its own — its equity is the
        ///                         account's `crossMarginBalance` (`getAccount`) — exactly as
        ///                         Binance's V3 cross rows report it.
        ///                         ⚠️ ABI CHANGE (T2): `int128` (was `int64`), the exact sum of two
        ///                         `int64`s — a silo near `2^63` in profit is reported, where the
        ///                         row (and `removePositionMargin`, which prices it) used to revert.
        ///                         The return word is the same 32 bytes for every value that fits
        ///                         `int64`.
        ///   positionInitialMargin `ROUND_UP(notional / leverage)` — ROUND_UP, not truncate.
        ///   initialMargin         `ROUND_UP( max(|N + Bid|, |N − Ask|) / leverage )` — the
        ///                         JOINT requirement over position AND resting orders, a genuine
        ///                         `max()` (neither branch always wins). `N` is the SIGNED
        ///                         notional: the two branches are "exposure if every buy fills"
        ///                         and "exposure if every sell fills".
        ///                         NOTE this deliberately mixes bases — `N` at mark, `Bid` at
        ///                         limit price, `Ask` at the Assuming Price. That is Binance's
        ///                         formula, and this row reports Binance's numbers.
        ///                         ⚠️ ABI CHANGE (T2): `uint128` (was `uint64`) — at leverage 1 a
        ///                         full side resting beside a position at the bound passes `2^64`;
        ///                         the row, and every gate that priced it, used to revert there.
        ///                         Wire-identical for every value that fits `uint64`.
        ///   openOrderInitialMargin  `initialMargin − positionInitialMargin`. Computed as that
        ///                         DIFFERENCE OF TWO ROUND_UPs, never as a single round-up of a
        ///                         difference — the convenience form
        ///                         `ROUND_UP(max(0, Bid, Ask − 2N) / L)` is not equivalent at
        ///                         1 ulp, because `ceil(a) − ceil(b) != ceil(a − b)`.
        ///                         ⚠️ ABI CHANGE (T2): `uint128` (was `uint64`), with
        ///                         `initialMargin`; wire-identical in range.
        ///   maintMargin           maintenance margin at `notional` under this market's tier
        ///                         table (`getMarginTiers`). The tier table affects THIS field
        ///                         and `liquidationPrice` only — it is NOT an input to
        ///                         `initialMargin`, which divides by the position's own `leverage`,
        ///                         uncapped.
        ///   isolatedWallet        the position's own allocated margin BALANCE — `isolatedMargin`
        ///                         one level down, before unrealised PnL. The only margin quantity
        ///                         physically held anywhere: it was moved out of the perp wallet
        ///                         when the position opened, and it moves only on open /
        ///                         add-or-remove-margin / funding settlement / close (including
        ///                         forced closes), never with the mark. May be NEGATIVE: a funding
        ///                         charge lands on it whole, so it can become a debt (see
        ///                         `FundingSettled`), and `totalWalletBalance` can then fall below
        ///                         `totalCrossWalletBalance`.
        ///                         `openOrderInitialMargin` by contrast is escrowed NOWHERE — it
        ///                         is subtracted arithmetically at the admission gate.
        ///                         WAS named `positionMargin` (ours) until it took Binance's name;
        ///                         bindings generated before that are looking for the old one.
        ///                         **Always `0` on a CROSSED row** (cross P2): a cross position
        ///                         holds no silo — its collateral is the cross wallet, its initial
        ///                         margin is derived into `availableBalance`, and its funding and
        ///                         PnL settle against `totalCrossWalletBalance`.
        ///   liquidationPrice      the mark price at which this position **IS** liquidatable — for a
        ///                         LONG the GREATEST such price, for a SHORT the LEAST.
        ///                         **Conservative by construction: at this price liquidation
        ///                         FIRES**, and one tick the other way (`+1` for a long, `−1` for a
        ///                         short) it does not. `0` when there is no such price, which covers
        ///                         three states — a FLAT position, a fully-funded LONG
        ///                         (`vQuoteBalance + margin >= 0`, i.e. 1× or lower: as the price
        ///                         falls both notional and requirement go to zero together, so it
        ///                         never becomes liquidatable), and a SHORT so small that its
        ///                         notional cannot outgrow its funding anywhere in the representable
        ///                         price range. `0` is the ABSENCE of a price, not a price of zero;
        ///                         `positionAmt` in the same row separates the flat case.
        ///                         **On a CROSSED row (cross P2) it is the CROSS liquidation
        ///                         price**: the mark of THIS market at which the whole cross account
        ///                         becomes liquidatable (`crossMarginBalance < totalCrossMaintMargin`),
        ///                         every other cross position held at its own current mark —
        ///                         Binance's `LP1` with `WB = totalCrossWalletBalance`,
        ///                         `TMM1`/`UPNL1` = the other cross positions' maintenance margin and
        ///                         unrealised PnL. Same search (`margin::view::cross_liquidation_price`
        ///                         hands `calc_liquidation_price` the account's other terms as the
        ///                         position's margin), same conservative rounding, same `0`s. It
        ///                         therefore MOVES when any other cross position's mark, the cross
        ///                         wallet or a pending funding amount moves, not only this market's.
        ///                         ⚠️ IT IS A SEARCH, NOT A FORMULA, AND THAT IS DELIBERATE.
        ///                         `math::calc_liquidation_price` bisects
        ///                         `math::is_above_maintenance_margin` — the predicate `liquidate()`
        ///                         and the auto-liquidation sweep actually enforce — over the mark
        ///                         price, which is exact by construction and needs no closed form. A
        ///                         closed form would have to solve a FIXED POINT (the maintenance
        ///                         rate depends on the tier, the tier on the notional, the notional
        ///                         on the price being solved for), reproduce `maintenance_margin`'s
        ///                         integer SLICE form (whose subtractive twin is off by one at 53.1%
        ///                         of tier boundaries), and get both signs of a truncate-toward-zero
        ///                         right. See that function for the monotonicity argument the
        ///                         bisection rests on.
        ///                         ⚠️ WHY IT IS ON-CHAIN. It was computed OFF-chain against a flat
        ///                         1% maintenance ratio while this chain liquidates off the market's
        ///                         margin-tier table — `1/6` on today's default tier, sixteen times
        ///                         that rate. Real liquidation therefore fired far earlier than
        ///                         users were shown. Deriving it here kills the whole class, because
        ///                         it now comes from the same code path `liquidate()` enforces.
        ///                         It costs ZERO storage loads: the search runs on the tier table
        ///                         and the `(amount, vQuote, margin)` triple `margin_info_of` is
        ///                         already holding, which is why carrying it on every row of the
        ///                         bulk path left `getAccount`'s flat gas unchanged.
        ///
        /// Derived, ours (continued):
        ///   cumulativeRealizedPnl the LIFETIME realised PnL for this `(user, marketId)` — the same
        ///                         `ACCOUNT_UPDATE.a.P[].cr` the `PositionChanged` event carries,
        ///                         read off the same stored field, so the row and the event agree by
        ///                         construction. **The one field in this row that is NOT a statement
        ///                         about the position open right now**: it is a lifetime total and is
        ///                         deliberately not reset when the position goes flat, so a row
        ///                         reporting `positionAmt == 0` with a non-zero value here is the
        ///                         intended state, not stale data. Excludes released margin, trading
        ///                         fees and funding (exactly as `PositionChanged.realizedPnl` does).
        ///                         ⚠️ It is readable here indefinitely after a close — the position
        ///                         blob is never deleted — but a flat market with no resting orders
        ///                         LEAVES the per-user index, so it stops appearing in
        ///                         `getAccount().positions[]` and the SET of markets a user has
        ///                         history in is not enumerable on chain. See the note on
        ///                         `PositionChanged`; a consumer wanting that set must keep its own.
        ///                         ⚠️ ABI CHANGE (overflow → tx fails, never halt; T1): `int128`
        ///                         (was `int64`), like the stored field, which is accumulated
        ///                         exactly. The return word is the same 32 bytes for every value
        ///                         that fits `int64`.
        ///
        /// Setting (cross P1):
        ///   marginType            the margin type IN FORCE for this `(user, marketId)`: `0` =
        ///                         CROSSED, `1` = ISOLATED — Binance's `marginType` (and its V2
        ///                         `isolated == (marginType == 1)`). The EFFECTIVE type — since
        ///                         the cross flip (P3) the stored choice itself, `0` for a market
        ///                         whose owner never chose (Binance's default). One function
        ///                         decides it (`margin_type::effective_margin_type`), and
        ///                         `getSymbolConfig` and `PositionChanged` report the same value.
        ///                         Like `leverage` it is a setting that survives the position
        ///                         going flat; only `setMarginType` changes it.
        ///                         ⚠️ ABI CHANGE: appended LAST in cross P1, so the struct is one
        ///                         word longer. Inside `getAccount().positions[]` the row STRIDE
        ///                         grows, so a binding generated before it mis-decodes every row
        ///                         after the first — regenerate.
        ///
        /// A CROSSED row (cross P2) differs from an ISOLATED one in exactly three fields —
        /// `isolatedMargin = isolatedWallet = 0` and `liquidationPrice` is the cross one, see each;
        /// everything else is a property of the position alone and is computed identically.
        ///
        /// A user with no position and no orders reads back all zeros with `leverage = 1` and
        /// `marginType = 0` (CROSSED: a market the user never called `setMarginType` on is CROSSED
        /// since the flip). Both selectors REVERT if the market does not exist — the decimals and
        /// the tier table are required INPUTS, so a fabricated zero market would report a full row
        /// of plausible zeros. (`getPosition` differs here on purpose; see it.)
        struct AccountPosition {
            uint64 marketId;         // which market this row is for
            // ── inputs: every field below is recomputable from these six — except a CROSSED
            //    row's `liquidationPrice`, which also depends on the ACCOUNT (the cross wallet and
            //    every other cross leg: Binance's LP1, see the field) ──
            uint64 markPrice;
            int64  positionAmt;
            int64  vQuoteBalance;
            uint64 leverage;
            uint64 bidNotional;
            uint64 askNotional;
            // ── derived ──
            uint64 entryPrice;       // `-vQuoteBalance / positionAmt`; 0 when flat
            uint64 notional;
            int64  unrealizedProfit;
            int128 isolatedMargin;          // T2: was int64 (wire-identical in range)
            uint64 positionInitialMargin;
            uint128 openOrderInitialMargin; // T2: was uint64 (wire-identical in range)
            uint128 initialMargin;          // T2: was uint64 (wire-identical in range)
            uint64 maintMargin;
            int64  isolatedWallet;
            // ── derived, ours ──
            uint64 liquidationPrice;
            int128 cumulativeRealizedPnl;
            // ── setting (cross P1, appended) ──
            uint8  marginType;       // 0 CROSSED, 1 ISOLATED — the type IN FORCE
        }
        /// Query a user's spot USDC plus the full account-level margin roll-up, over the markets
        /// the user is actually active in. **INDEX-DRIVEN**: the caller passes no market list —
        /// this walks the per-user market index (`umkt`, at most MAX_USER_MARKETS = 16 ids), which
        /// is exactly the support of every sum below (a market the user has left contributes
        /// `N = Bid = Ask = 0`). So unlike `getAccountMargin`, whose totals are only as complete as
        /// the list handed to it, these totals are COMPLETE by construction.
        ///
        /// This is the `GET /fapi/v3/account` account-level scalar set, less two fields we
        /// deliberately do not have (see the end of this comment). Every balance-like field is
        /// signed and **UNCLAMPED**.
        ///
        /// ⚠️ ABI CHANGE (overflow → tx fails, never halt; T1): the six fields derived from the
        /// wallet — `totalWalletBalance`, `totalCrossWalletBalance`, `totalMarginBalance`,
        /// `availableBalance`, `crossMarginBalance` (`int128`, were `int64`) and
        /// `maxWithdrawAmount` (`uint128`, was `uint64`) — are carried exactly like the stored
        /// `i128` wallet and `Σ pos.margin` they come from, so no balance an account can reach
        /// makes this call revert. The unrealized-profit and margin totals, which never involve the
        /// wallet, keep their widths. The selector and, for every value that fits the old width,
        /// every return word are unchanged.
        ///
        /// ⚠️ THE OLD `uint64 availablePerpBalance` IS GONE, replaced by the signed `availableBalance`.
        /// It floored at 0, which made a deficit invisible through this call: an operator polling
        /// only `getAccount` could not distinguish "exactly covered" from "under-covered by any
        /// amount". That is the identical trap Binance's own clamped `availableBalance` has, and
        /// `misc/binance-v3-account-balance-field-reference.md` §1 is explicit that their field
        /// therefore **cannot be used to tell whether an account is under-covered** (measured:
        /// reported `0.00000000` against a true `−0.00085981`). We had no reason to inherit it.
        ///
        ///   usdcBalance                 spot / withdrawal-layer USDC held inside the DEX. This is
        ///                               the SPOT side and is NOT part of any total below — it is
        ///                               also the balance `vaultWithdraw` actually gates on.
        ///   totalWalletBalance          Binance `totalWalletBalance` — the GROSS perp wallet:
        ///                               `totalCrossWalletBalance + Σ isolatedWallet`. THIS call
        ///                               walks the index for it (it is loading every position blob
        ///                               anyway); `AccountBalanceChanged` reads the same number off
        ///                               the stored `Σ pos.margin` aggregate
        ///                               (`UserAccount::total_position_margin`) with no walk at all,
        ///                               and the two are cross-checked against each other in debug
        ///                               builds on every snapshot published off the store. (A maker's
        ///                               per-fill snapshot is published off the match working copy
        ///                               instead, and `MatchRegistry::flush` asserts THAT formula
        ///                               converges on the same stored aggregate.) (Not to be confused with
        ///                               the deleted `total_perp_collateral` "TC" field, which also
        ///                               carried the open-order ESCROW and therefore had to be
        ///                               rewritten on every order rest and cancel; `Σ pos.margin`
        ///                               does not move on either.)
        ///   totalCrossWalletBalance     Binance `totalCrossWalletBalance` — our stored
        ///                               `perpWalletBalance`, signed, PLUS the funding every
        ///                               CROSSED position has accrued and not yet settled (cross P2:
        ///                               funding settles lazily, so the stored wallet lags Binance's
        ///                               instant settlement by exactly that; this field does not).
        ///                               With no cross position it is the stored wallet verbatim —
        ///                               the number `AccountBalanceChanged` carries, which reports
        ///                               the settled ledger. Isolated position margin has physically
        ///                               left it; the open-order requirement has not.
        ///   totalMarginBalance          Binance `totalMarginBalance` =
        ///                               `totalWalletBalance + totalUnrealizedProfit`. Total account
        ///                               EQUITY. GROSS-based, so it is NOT
        ///                               `totalCrossWalletBalance + totalUnrealizedProfit`.
        ///   totalUnrealizedProfit       Σ `positions[].unrealizedProfit`.
        ///   totalInitialMargin          Σ `initialMargin` (== the next two, summed).
        ///   totalPositionInitialMargin  Σ `positionInitialMargin`.
        ///   totalOpenOrderInitialMargin Σ `openOrderInitialMargin`. Escrowed NOWHERE — derived.
        ///   totalMaintMargin            Σ `maintMargin`. Below it, positions are liquidatable.
        ///   availableBalance            Binance `availableBalance` = `totalCrossWalletBalance +
        ///                               Σ_cross (unrealizedProfit − positionInitialMargin) −
        ///                               totalOpenOrderInitialMargin` (cross P2: cross unrealised
        ///                               profit COUNTS toward opening, cross positions' initial
        ///                               margin is charged here instead of being moved into a silo),
        ///                               i.e. `totalCrossWalletBalance − totalOpenOrderInitialMargin`
        ///                               for an account with no CROSSED position. Signed and
        ///                               UNCLAMPED. The exact quantity every admission gate enforces
        ///                               (`derived_available_balance`), so it is the real headroom,
        ///                               not a parallel reporting number. CROSS-based on purpose:
        ///                               the silos are already out of the cross wallet.
        ///                               A negative value is not by itself distress — a mark move
        ///                               alone reaches it, and resting orders are not torn down for
        ///                               it — but new risk-INCREASING actions are refused until it
        ///                               recovers.
        ///   positions                   one row PER MARKET in the index, ascending — the exact
        ///                               market set every total above was summed over, carrying the
        ///                               per-market numbers those totals are made OF. At most
        ///                               MAX_USER_MARKETS = 16 rows, so the array is bounded by the
        ///                               same constant that bounds the walk. A market is in the
        ///                               index while the account holds a position, a resting order
        ///                               or (⚠️ cross P3 review) an untriggered conditional order
        ///                               there — so a market holding only a conditional has a
        ///                               zero row. Empty for an account with no positions and no
        ///                               open orders of either kind, in which case
        ///                               every total is 0 and the call still succeeds — an empty
        ///                               array is the "no markets" signal, distinguishable from a
        ///                               market set that happened to sum to zero.
        ///                               Every total above is SELF-CHECKABLE against it without a
        ///                               second call: `Σ positions[i].<field>` must reproduce the
        ///                               matching `total…` field exactly.
        ///                               ⚠️ **REPLACES `uint64[] marketIds`.** That array was this
        ///                               same set with every per-market number deleted, so it is a
        ///                               projection of this one —
        ///                               `marketIds == [r.marketId for r in positions]` — and a
        ///                               caller that only wants the ids can still take it from here.
        ///                               Bindings generated before this are looking for the old
        ///                               name and will not find it.
        ///   crossMarginBalance          `totalCrossWalletBalance + totalCrossUnPnl` — the CROSS
        ///                               margin balance `E`, the left side of the account's cross
        ///                               liquidation condition. Equals `totalCrossWalletBalance` for
        ///                               an account with no CROSSED position. `getAccountMargin`'s
        ///                               field of the same name is this same `E` over the markets
        ///                               listed to it (since the cross flip, R8 — it used to be
        ///                               `totalCrossWalletBalance + totalUnrealizedProfit`,
        ///                               isolated PnL included); over the account's index the two
        ///                               agree.
        ///                               ⚠️ ABI CHANGE (cross P2): APPENDED after `positions`, so the
        ///                               return's head grows by one word — regenerate the binding.
        ///   totalCrossMaintMargin       Σ `maintMargin` over the CROSSED positions. The account is
        ///                               liquidatable (cross liquidation, P3) when
        ///                               `crossMarginBalance < totalCrossMaintMargin`; `0` with no
        ///                               CROSSED position.
        ///                               ⚠️ ABI CHANGE (cross P2): APPENDED after
        ///                               `crossMarginBalance`.
        ///
        /// ⚠️ WHY THE ROWS ARE IN HERE AND NOT FETCHED PER MARKET: **`1 + N` READS CANNOT BE MADE
        /// CONSISTENT.** `getAccount` for the totals followed by one per-market row call per id was the
        /// only way to assemble a full account picture, and those `N + 1` calls are `N + 1` separate
        /// `eth_call`s that can land on DIFFERENT BLOCKS. The identity
        /// `totalWalletBalance == totalCrossWalletBalance + Σ isolatedWallet` then fails for a
        /// perfectly healthy account — the left side was read at block `n`, the silos at `n+k`, and a
        /// fill in between moved one of them. A backend seeing that mismatch cannot tell a race from
        /// a bug in this precompile, and the only fixes available to it are wrong (pin a block tag,
        /// and it serves stale balances; retry until the numbers agree, and it stalls on an active
        /// account). One call is ONE STATE: every field here, scalar and row, is read from the same
        /// store at the same block, so the identities hold by construction and a mismatch is
        /// unambiguously our bug.
        ///
        /// This costs nothing: the walk behind the totals ALREADY computes each row in full and
        /// discarded everything but the sums. No extra load, no second pass — see
        /// `margin::view::fold_account_margin`. The same holds for `liquidationPrice`, the one row
        /// field with no `total…` counterpart: its search consumes only the tier table and position
        /// triple that walk is already holding.
        ///
        /// ⚠️ NUMBERS ONLY — the rows deliberately do NOT mirror Binance's `positions[]` JSON
        /// literally, and three of its fields are absent on purpose. `symbol`: we key by
        /// `marketId`, and the backend maps id → symbol itself from the `MarketAdded` log (a string
        /// repeated in 16 rows is calldata spent on data the caller already has). `isolated`:
        /// DERIVED from the row's `marginType` (`isolated == (marginType == 1)`) — no longer a
        /// constant since cross P1, and `false` by default since the cross flip (P3), as on
        /// Binance. `positionSide`: always `BOTH` — one-way mode only. A backend serving a
        /// Binance-shaped `/account` fills those three in itself, from the row, a constant and its
        /// own market table.
        ///
        /// ⚠️ `totalCrossUnPnl` AND `maxWithdrawAmount`: real since cross P2, but DEGENERATE for an
        /// account with no CROSSED position (one that chose ISOLATED in every market). Read
        /// this before using either — both were once deliberately omitted, and one of those reasons
        /// still bites.
        ///
        /// They were added for RESPONSE-SHAPE COMPATIBILITY: a client written against Binance's
        /// account payload can bind to this selector without a special case. That was an explicit
        /// product decision, taken knowing the objections below.
        ///
        /// * `totalCrossUnPnl` — Binance's `Σ uPnL` over the account's CROSSED positions — the
        ///   real sum since cross P2 (`Σ positions[i].unrealizedProfit` over the rows with
        ///   `marginType == 0`; a row whose mark is `0` contributes `0`). It is ZERO only for an
        ///   account with no CROSSED position, whose unrealised PnL is all in
        ///   `totalUnrealizedProfit`. It is **NOT a constant** — since the cross flip (P3) every
        ///   position is CROSSED unless its owner chose ISOLATED, so it is non-zero for most
        ///   accounts. Bind to it like Binance's field and keep the cross-vs-isolated split; do not
        ///   hardcode `0`.
        ///   NAME: this was `crossUnPnl` until the rename below. Binance has BOTH spellings and
        ///   they live at different levels — `crossUnPnl` on an `assets[]` ROW, `totalCrossUnPnl`
        ///   as the ACCOUNT-LEVEL scalar. This is the account-level one, so the per-asset spelling
        ///   was simply wrong. Same class of error as the `walletBalance` collision in §7.1.2.
        /// * `maxWithdrawAmount` — Binance's
        ///   `max(0, min(totalCrossWalletBalance − Σ isolated openOrderInitialMargin −
        ///   totalCrossMaintMargin, availableBalance))` (cross P2), with a third term of ours inside
        ///   the `min`: `crossMarginBalance − Σ isolated openOrderInitialMargin −
        ///   totalCrossMaintMargin`, so no money out can take a healthy account below cross
        ///   maintenance (Binance's two terms allow it once a cross position's maintenance margin
        ///   exceeds its initial margin — a notional the mark carried into a higher-MMR tier). Cross
        ///   unrealised PROFIT does not withdraw (only the wallet term and `availableBalance` bound
        ///   it, and `availableBalance` already nets cross losses), and the cross positions'
        ///   maintenance margin stays behind. For an account with no CROSSED position it is
        ///   `max(0, availableBalance)`, i.e. the most that `transferFromPerp` lets out of the PERP
        ///   wallet right now.
        ///   ⚠️ **THE NAME IS WRONG FOR OUR TWO-LAYER MODEL AND WE KEPT IT ANYWAY.** `vaultWithdraw`
        ///   gates on `usdcBalance` — the SPOT layer — not on this number. So "max withdraw" here
        ///   does NOT tell you how much you can withdraw from the protocol; it tells you how much
        ///   you can move perp → spot. To actually withdraw you then need a second step whose
        ///   limit is `usdcBalance`. The name is kept only because Binance uses it for the
        ///   same-shaped field.
        ///   ⚠️ **It is NOT `availableBalance` clamped** once the account holds a CROSSED position:
        ///   `availableBalance` counts cross unrealised profit (it may back an ORDER), this field
        ///   never does (it may not LEAVE), and it also keeps the cross maintenance margin back. Use
        ///   `availableBalance` to predict what an order may draw and THIS field to predict what a
        ///   money-out call may move; they coincide (before the clamp) only for an account with no
        ///   CROSSED position.
        ///   The clamp matters: `availableBalance` is signed and can be negative (an
        ///   under-covered account), but "you may withdraw a negative amount" is meaningless, so
        ///   this field floors at zero. **The un-clamped truth stays visible in
        ///   `availableBalance` right next to it** — that is why clamping here costs no
        ///   information, and why it must NOT be done to `availableBalance` itself. The money-out
        ///   gates (`transferFromPerp`, `internalTransfer` from the perp wallet,
        ///   `depositInsuranceFund`, `addPositionMargin`) enforce exactly THIS number
        ///   (`margin::view::derived_withdrawable_balance`), so cross unrealized profit and a
        ///   negative cross wallet can never leave; for an account with no CROSSED position that is
        ///   the same decision `availableBalance` gave for a positive amount.
        ///
        /// One earlier objection has dissolved and is recorded so it is not re-raised: the docs
        /// note `maxWithdrawAmount == availableBalance` on Binance as an OBSERVATION over 69
        /// readings rather than a published formula, so mirroring it would have been presenting an
        /// extrapolation as a rule. That applies to predicting *Binance*. Here we are not
        /// predicting anything — the field is DEFINED by the published formula above (its two-term
        /// form, cross report §1.2, plus our maintenance floor), which for an isolated-only account
        /// is `max(0, availableBalance)`, so there is no extrapolation left in it.
        ///
        /// ⚠️ PORTING PITFALLS FROM §7 THAT WE DO NOT REPRODUCE.
        ///
        /// Two are structurally impossible for us, one took discipline:
        /// * §7.0 (the same semantic zero serialised three ways — `"0"`, `"0.00000000"`, `"0.000"`
        ///   — inside ONE object): IMPOSSIBLE. Every field here is a fixed-width ABI integer in
        ///   base units; zero has exactly one 32-byte encoding and there is no decimal-string
        ///   surface anywhere in this precompile to disagree with itself.
        /// * §7.1.1 (`unrealizedProfit` on one endpoint vs `unRealizedProfit` on another, same
        ///   quantity, so one shared deserialiser silently reads zero): DISCIPLINE, not structure —
        ///   nothing in `sol!` would catch a second spelling. We use the lowercase-`r`
        ///   `unrealizedProfit` / `totalUnrealizedProfit` on every selector, and there is no second
        ///   spelling in the ABI.
        /// * §7.1.2 (the same quantity under different names on different endpoints — Binance's
        ///   `balance` vs `walletBalance`): DISCIPLINE, and we had this bug. `getAccountMargin`
        ///   used to call the cross wallet `walletBalance`, colliding with Binance's name for the
        ///   GROSS wallet — an error of a full position's margin for anyone comparing them. Both
        ///   selectors now say `totalCrossWalletBalance` for that one quantity, and the gross one is
        ///   only ever `totalWalletBalance`.
        ///   **We had it a SECOND time and it survived longer:** `getAccount` returned the
        ///   account-level cross unrealised PnL under `crossUnPnl`, which is Binance's name for the
        ///   PER-ASSET row; the account-level scalar is `totalCrossUnPnl`. Renamed. It cost nothing
        ///   here only because the value is structurally zero — the same mistake on a live field is
        ///   what §7.1.2 is about. When adding a Binance-shaped field, check WHICH LEVEL the name
        ///   belongs to, not just that Binance uses it somewhere.
        /// * §7.1.3 (v3's `positions[]` reports derived quantities while deleting every input, so a
        ///   caller cannot self-check): WE DO NOT — and `positions[]` is now where we most visibly
        ///   do not. Each row's first six numbers after `marketId` are the raw INPUTS
        ///   (`markPrice, positionAmt, vQuoteBalance, leverage, bidNotional, askNotional`), so every
        ///   derived field in the row AND every total above it can be recomputed from this ONE
        ///   response, byte-exactly, with no second call. That round-trip is pinned by
        ///   `margin::view::tests::get_account_totals_equal_the_sum_of_per_market_position_risk`,
        ///   and the rows' agreement with the single-market accessor by
        ///   `margin::view::tests::get_account_positions_agree_with_get_position_risk_field_for_field`.
        function getAccount(address user) external view returns (
            uint256  usdcBalance,
            int128   totalWalletBalance,
            int128   totalCrossWalletBalance,
            int128   totalMarginBalance,
            int64    totalUnrealizedProfit,
            uint64   totalInitialMargin,
            uint64   totalPositionInitialMargin,
            uint64   totalOpenOrderInitialMargin,
            uint64   totalMaintMargin,
            int128   availableBalance,
            int64    totalCrossUnPnl,
            uint128  maxWithdrawAmount,
            AccountPosition[] positions,
            int128   crossMarginBalance,
            uint64   totalCrossMaintMargin
        );
        /// Set per-user trading fee rates in PARTS PER MILLION of notional (1 ppm = 0.0001%;
        /// 1 bp = 100 ppm). Only callable by admin.
        ///
        /// 0 means "use the market's rate" (`setMarketFeeRates`), PER FIELD: an account whose own
        /// maker rate is non-zero pays it, any other pays the market's maker rate, and the same for
        /// taker (`getEffectiveFeeRates`). So an account cannot be set to EXACTLY 0% — use 1 ppm —
        /// and `setUserFeeRates(user, 0, 0)` returns it to the market's rates.
        ///
        /// `makerFeePpm` is SIGNED (a negative rate is a maker rebate); `takerFeePpm` is not.
        /// Bounds: `0 ≤ takerFeePpm ≤ 100_000` (10%) and `−R ≤ makerFeePpm ≤ 100_000`, where `R`
        /// is `getMaxMakerRebate()` AT THE TIME OF THIS CALL. There is no rule tying a maker rate
        /// to any taker rate.
        ///
        /// A negative maker rate is a CEILING on the rebate, not a promise: each fill's rebate is
        /// capped at that fill's share of the taker fee (see `Trade.makerFee`), so it is paid in
        /// full only where the counterparty taker's rate covers it. That cap is the protocol's
        /// solvency guarantee; fee schedules are expected to be designed so it rarely binds.
        ///
        /// A new MAKER rate applies to orders that START RESTING afterwards: a resting order keeps
        /// the maker rate it snapshotted, until it fills out, is cancelled, or `modifyOrder` moves
        /// it (v47: it then takes the rate of that moment; a change of its TP/SL alone keeps the
        /// old one). A new TAKER rate applies from the next match.
        ///
        /// Sub-accounts inherit their master's rates: setting a MASTER's rates also writes them to
        /// every one of its sub-accounts (one `UserFeeRatesUpdated` per account written, master
        /// first, then subs in index order), and setting a SUB's rates directly is rejected — set
        /// the master's.
        function setUserFeeRates(address user, int64 makerFeePpm, uint64 takerFeePpm) external;
        /// Query the account's OWN trading fee rates in ppm of notional (maker signed), as
        /// `setUserFeeRates` stored them. 0 = the market's rate applies to that field (unset users
        /// read 0 / 0); the rates an account actually pays in a market are `getEffectiveFeeRates`.
        function getUserFeeRates(address user) external view returns (int64 makerFeePpm, uint64 takerFeePpm);
        /// Query total trading fees collected for one market, NET of maker rebates: it rises by
        /// `Σ (Trade.takerFee + Trade.makerFee)` per match, exactly the fee recipient's intake,
        /// and never falls.
        ///
        /// ⚠️ ABI CHANGE (overflow → tx fails, never halt; T1): `uint128` (was `uint64`). The
        /// stored total is a `u128` added to exactly. As a `u64` its `checked_add` could refuse
        /// after the match's writes, a liquidation's book leg inside the sweep included. The
        /// selector and, for every value that fits `uint64`, the return word are unchanged.
        function getMarketFeeTotal(uint64 marketId) external view returns (uint128 totalFee);
        /// Set the maker-rebate bound `R`, in ppm: the most negative maker rate `setUserFeeRates`
        /// accepts is `−R`. Admin only; `R ≤ 10_000` (1%). Default 0 = rebates disabled.
        ///
        /// Lowering `R` does NOT touch rates already set below `−R`, nor the rate an already
        /// resting order snapshotted (until `modifyOrder` moves it), nor the rate a sub-account
        /// created later inherits from its master: those keep earning their rebate. Solvency does
        /// not rest on `R` — every fill's rebate is capped at that fill's share of the taker fee.
        function setMaxMakerRebate(uint64 maxMakerRebatePpm) external;
        /// The current maker-rebate bound `R`, in ppm.
        function getMaxMakerRebate() external view returns (uint64 maxMakerRebatePpm);
        /// Set a market's DEFAULT maker and taker fee rates, in ppm of notional — what every
        /// account pays in this market on each field its own `setUserFeeRates` rate leaves at 0.
        /// Admin or market manager. Both `0..=5_000` (0.5%); the maker rate is never negative (a
        /// rebate is only an account's own rate). A market starts at 0 / 0 (`addMarket` writes no
        /// rates — provisioning calls this right after `addMarket`), and `updateMarket` keeps them.
        /// Takes effect like `setUserFeeRates`: the taker rate from the next match, the maker rate
        /// for orders that START RESTING afterwards (a resting order keeps the rate it
        /// snapshotted, until `modifyOrder` moves it). Emits `MarketFeeRatesUpdated` on every
        /// success, the rates unchanged included.
        /// Reverts, nothing written, in this order: `setMarketFeeRates: invalid calldata`,
        /// `not authorised: admin not initialised` / `not authorised: caller is not admin or market
        /// manager`, `setMarketFeeRates: taker fee exceeds 5000 ppm (0.5%)`, `setMarketFeeRates:
        /// maker fee exceeds 5000 ppm (0.5%)`, `setMarketFeeRates: unknown market`.
        function setMarketFeeRates(uint64 marketId, uint64 makerFeePpm, uint64 takerFeePpm) external;
        /// A market's default fee rates in ppm (`setMarketFeeRates`); `(0, 0)` until set.
        /// Reverts: `getMarketFeeRates: invalid calldata`, `getMarketFeeRates: unknown market`.
        function getMarketFeeRates(uint64 marketId) external view returns (uint64 makerFeePpm, uint64 takerFeePpm);
        /// ⚠️ ABI CHANGE (v44, V4): NEW. Set a market's MINIMUM ORDER NOTIONAL, in quote units
        /// (6 decimals: 10_000_000 = 10 USDC). Admin or market manager. `0` = no minimum; at most
        /// 100_000_000_000 (100_000 USDC — a typo guard). A new market starts at 10 USDC
        /// (`addMarket`), and `updateMarket` and the oracle keep it. Applies only to orders
        /// SUBMITTED afterwards: resting orders and armed conditionals are not re-checked, except
        /// an order that `modifyOrder` moves (v47), on its new total (see `placeOrder` for the
        /// rule). Emits `MarketMinNotionalUpdated` on every success, the value unchanged included.
        /// Reverts, nothing written, in this order: `setMarketMinNotional: invalid calldata`,
        /// `not authorised: admin not initialised` / `not authorised: caller is not admin or market
        /// manager`, `setMarketMinNotional: minNotional exceeds 100000 USDC`,
        /// `setMarketMinNotional: unknown market`.
        function setMarketMinNotional(uint64 marketId, uint64 minNotional) external;
        /// ⚠️ ABI CHANGE (v44, V4): NEW. A market's minimum order notional in quote units
        /// (`setMarketMinNotional`; 10_000_000 = 10 USDC for a new market, `0` = none) — the value
        /// in force, never a "0 means default" placeholder.
        /// Reverts: `getMarketMinNotional: invalid calldata`, `getMarketMinNotional: unknown
        /// market`.
        function getMarketMinNotional(uint64 marketId) external view returns (uint64 minNotional);
        /// The fee rates `user` actually pays in `marketId`, in ppm, merged PER FIELD: the
        /// account's own rate when it is non-zero (a negative maker rate is a rebate), else the
        /// market's. Not included: the taker fee a liquidation close waives (a per-order
        /// exception), and the snapshot an already resting order keeps.
        /// Reverts: `getEffectiveFeeRates: invalid calldata`, `getEffectiveFeeRates: unknown
        /// market`.
        function getEffectiveFeeRates(address user, uint64 marketId) external view returns (int64 makerFeePpm, uint64 takerFeePpm);
        /// Set a SEPARATE trading-fee recipient — an EOA or a contract (a multisig). Admin only.
        /// Zero clears it: the fees then follow the admin again (the default). Takes effect from
        /// the next fee credited; fees already credited stay where they are. The recipient
        /// withdraws like any account (`transferFromPerp`, then the vault's `withdraw`). Emits
        /// `FeeRecipientUpdated(previous, recipient)` on every success — both STORED values, zero
        /// meaning "the admin". The insurance-fund calls stay the ADMIN's (`depositInsuranceFund`
        /// draws on the admin's wallet; an executed withdrawal pays the admin).
        /// Reverts, nothing written, in this order: `setFeeRecipient: invalid calldata`,
        /// `not authorised: admin not initialised` / `not authorised: caller is not admin`,
        /// `setFeeRecipient: invalid recipient address` (this precompile, the current vault, or the
        /// vault of a pending vault change — an expired one included: a vault's balance can never
        /// move).
        function setFeeRecipient(address recipient) external;
        /// The fee recipient, both ways. `stored` is the value `setFeeRecipient` last stored —
        /// zero when none is set, and the fees then follow whoever is admin, across `acceptAdmin`
        /// too. `effective` is where the next fee is credited: `stored` when non-zero, else the
        /// current admin; zero only before an admin exists. `effective` alone cannot tell "unset"
        /// (moves to the new admin at a handover) from "explicitly set to the current admin"
        /// (stays with that address); `stored` can. Same selector as before (`0x4ccb20c0`), but
        /// two words returned where there was one.
        function getFeeRecipient() external view returns (address stored, address effective);
        /// Set the GLOBAL withdrawal limit on the NET OUTFLOW (6 dp), all accounts together: a
        /// `vaultWithdraw` of `x` passes iff `max(0, withdrawn − deposited − peak) + x ≤ limit`,
        /// over a window of hourly buckets — the current hour and the 25 before it. The 25 newest
        /// count in full; the oldest counts only what came after its low (`peak` is how far its
        /// running net outflow rose). So a withdrawal counts for at least 24 and less than 25
        /// hours, a deposit and a withdrawal of the same hour cancel for as long as either counts
        /// (a deposit → withdraw loop consumes nothing), and moving money in just before an hour
        /// ends and out just after consumes nothing either. No admitted withdrawal leaves the
        /// vaults holding more than the limit less than their lowest point during that oldest
        /// hour (24 to 26 hours before); with no deposits, at most the limit leaves in any 24
        /// hours. No single withdrawal passes the limit, and `0` admits none however much was
        /// deposited. Admin only. Any value: `0` = no withdrawal at all, `type(uint128).max` = no
        /// limit (the default on a fresh chain). Effective from the next withdrawal, judged
        /// against the window as it stands (it is NOT cleared — a limit below its net outflow
        /// refuses every withdrawal until old hours roll out or deposits offset them). While a
        /// vault change is pending and unexpired (`getPendingVaultChange`, through `expiresAt`)
        /// the limit refuses nothing and the window only tightens: deposits are not counted, and
        /// a withdrawal only as far as earlier deposits cover it. Emits `WithdrawalLimitUpdated`
        /// on every success, the value unchanged included.
        /// Reverts, nothing written, in this order: `setWithdrawalLimit: invalid calldata`,
        /// `not authorised: admin not initialised` / `not authorised: caller is not admin`.
        function setWithdrawalLimit(uint128 limit) external;
        /// The withdrawal limit (`type(uint128).max` = none), the window's net outflow the limit
        /// counts (`max(0, withdrawn − deposited − peak)` — it can exceed `limit`), and the largest
        /// withdrawal it admits now — `max(limit − usedInWindow, 0)`, or `type(uint128).max` while
        /// there is no limit or a pending vault change suspends it. Reverts: `getWithdrawalLimit:
        /// invalid calldata`.
        function getWithdrawalLimit() external view returns (uint128 limit, uint128 usedInWindow, uint128 remaining);
        /// A market's OPEN INTEREST in base units: the sum of every LONG position (isolated and
        /// cross), which equals the sum of every short. Maintained exactly on every position
        /// change (fills, liquidations, ADL). 0 for an unknown market. No event: poll this, or sum
        /// `PositionChanged`. Reverts: `getOpenInterest: invalid calldata`.
        function getOpenInterest(uint64 marketId) external view returns (uint128 openInterest);

        // ── Sub-accounts (P1) ──────────────────────────────────────────────────
        /// Create the caller's next sub-account. Direct call only; the caller becomes its master.
        ///
        /// The sub's address is DERIVED, not chosen, and has no private key:
        ///   `sub = address(keccak256("perpdex_subaccount_v1" ‖ master(20) ‖ index(1))[12..32])`
        /// with `index` = the caller's current sub-account count (0, 1, 2, … — sequential, never
        /// reused). At most 10 per master. A sub cannot create sub-accounts, and an address that is
        /// a sub can never become a master. The new sub inherits the master's fee rates.
        ///
        /// `name` is a label only: it is NOT stored — it lives solely in the `SubAccountCreated`
        /// event — and must be 1..=32 bytes. There is no rename and no delete.
        ///
        /// ⚠️ A new sub may start with a NON-ZERO SPOT balance. Until it is created, the next
        /// derived address (`derive(master, getSubAccounts(master).length)`, public) is an ordinary
        /// address, so anyone can credit it with an external `internalTransfer`; creation adopts
        /// that balance as the sub's (i.e. the family's) money rather than refusing, because
        /// refusing would let anyone block a master's next sub, and every later one, for 1 USDC.
        /// Only state that needs the address's own key refuses the create.
        function createSubAccount(string name) external returns (address subAccount);
        /// Execute one inner call AS `subAccount`. Caller must be `subAccount`'s master.
        ///
        /// `data` is a complete inner calldata (4-byte selector + ABI args) for one of the
        /// whitelisted direct per-user selectors — placeOrder, placeOrderWithTpsl (v47),
        /// cancelOrder, batchPlaceOrders, batchCancelOrders, modifyOrders (v46), modifyOrder (v47),
        /// cancelAllOrders (v44), placeAlgoOrder, cancelAlgoOrder, setLeverage, setMarginType,
        /// addPositionMargin, removePositionMargin, transferToPerp, transferFromPerp,
        /// registerApiKey, registerApiKeyWithPermissions (v46), revokeApiKey, internalTransfer —
        /// which then runs exactly as if `subAccount` had called it directly.
        /// Everything else is rejected: the custody calls (`vaultDeposit` / `vaultWithdraw` take the
        /// vault as their caller, never a user; a sub's money leaves through its master via
        /// `internalTransfer`), createSubAccount, asSubAccount, every `*Signed`
        /// selector (those authenticate an `account` argument, not the caller), every admin / role
        /// / market / oracle / insurance-fund selector (`updateIndexPriceFromBook` among them: it
        /// is oracle-only, like `updateIndexPrice`), the permissionless protocol-work
        /// selectors (`liquidate`, `drainDeferredWork` — call them directly), and every view.
        ///
        /// ⚠️ NEVER send ERC-20 USDC to a sub-account address (e.g. as an exchange withdrawal
        /// destination): it has no private key, so it can neither approve the vault nor call it,
        /// and that USDC is unrecoverable. Clients must never offer a sub address as an ERC-20
        /// destination. (The vault's `depositFor(sub, x)` IS accepted: it credits the sub's SPOT
        /// balance, which its master then moves with `internalTransfer`.)
        ///
        /// The return data is the inner call's return data VERBATIM — not wrapped in a `bytes` —
        /// so decode it with the INNER function's ABI (e.g. `placeOrder`'s `bytes32 orderId`). That
        /// is why no output is declared here. An inner revert reverts this call with the inner
        /// reason, unchanged. Gas = the inner selector's own cost (incl. a batch's per-item cost)
        /// + a fixed 5_000 overhead, decided from the CALLDATA before anything else runs (like a
        /// batch's): a call refused for the wrong caller or the wrong `subAccount` still pays the
        /// full inner charge. Only an undecodable envelope or a non-whitelisted inner selector —
        /// visible in the calldata alone — pays just the 5_000.
        function asSubAccount(address subAccount, bytes calldata data) external;
        /// Move `amount` (quote units, 6 dp) from the caller's `fromWallet` to `to`'s `toWallet`.
        /// Wallets: 0 = SPOT (the vault deposit/withdraw balance, `usdcBalance`), 1 = PERP (the perp
        /// wallet). A sub-account reaches this through `asSubAccount`. Not signable.
        ///
        /// * Within a FAMILY (master ↔ its sub, sub ↔ sibling sub, or one account between its own
        ///   two wallets): any wallet combination.
        /// * To anyone else (EXTERNAL): only master/ordinary account → master/ordinary account,
        ///   SPOT → SPOT, and at least 1 USDC (1_000_000). A sub can neither send outside its family
        ///   nor receive from outside it. (That binds once the sub EXISTS: a master's next derived
        ///   address is an ordinary account until `createSubAccount`, so a sub can be born holding
        ///   SPOT credited from outside — see `createSubAccount`.)
        ///
        /// A PERP source is gated on the withdrawable balance `getAccount.maxWithdrawAmount` (`X` —
        /// `perp_wallet_balance − Σ ooIM` for an account with no CROSSED position; never cross
        /// unrealised profit), the same gate as `transferFromPerp`. No token moves; the sum of
        /// internal balances is unchanged. The CURRENT custody vault is refused as recipient
        /// (`internalTransfer: recipient is the vault contract, which can never use its balance`):
        /// the vault never calls `internalTransfer` or withdraws for itself, so a credit to it would
        /// be stranded for good. Emits `InternalTransfer`, then one
        /// `AccountBalanceChanged` (reason 8) per account touched, in ascending address order.
        ///
        /// ⚠️ v46 (C): a PERP source is refused, nothing written, while the SOURCE account holds a
        /// CROSSED position or book orders on a market whose price is stale and that is not
        /// HALTED — `internalTransfer: a cross market's price is stale` (`transferFromPerp`'s
        /// rule), checked before the balance. A SPOT source is never refused for it.
        function internalTransfer(address to, uint8 fromWallet, uint8 toWallet, uint64 amount) external;
        /// The sub-accounts of `master`, in index order (empty if none). Derived from the stored
        /// count — `subs[i] == derive(master, i)`.
        function getSubAccounts(address master) external view returns (address[] subs);
        /// The master of `account`, or the zero address if `account` is not a sub-account.
        function getMaster(address account) external view returns (address master);

        // ── Market management (admin only) ─────────────────────────────────
        /// Register a new perpetual market.
        ///
        /// `liquidationFeeRateBps` — ⚠️ MEANING CHANGED (owner decision O17,
        /// `docs/perpdex-vault-custody-spec.md` §13; type and bound unchanged): the liquidation
        /// CLEARANCE FEE as a share of the VALUE LEFT AFTER THE CLOSE, in basis points — 5000 =
        /// 50% (the testnet setting), 10_000 = all of it, 0 = no fee. It used to be a rate on the
        /// NOTIONAL closed (Binance's `liquidationFee`, 125 = 1.25%); a calibration on that basis
        /// must not be carried over. Charged from the liquidated wallet to the insurance fund:
        /// * ISOLATED: `⌊min(closeCredit, max(0, wallet after)) × bps / 10_000⌋` — `closeCredit`
        ///   is the silo margin plus PnL the close returned to the wallet. A pass that closed
        ///   nothing pays nothing.
        /// * CROSSED: per close phase of an episode (each market's IOC, then its ADL), the
        ///   phase's share of the post-close equity by maintenance margin,
        ///   `due = ⌊max(0, E_after) × ΔMM × bps / (ΣMM_before × 10_000)⌋`, capped at the same
        ///   fraction of what the account then holds above maintenance,
        ///   `⌊max(0, E_after − ΣMM_after) × bps / 10_000⌋` (0 while it is still below it). So
        ///   an account closed out in full pays exactly `⌊E_final × bps / 10_000⌋` whatever its
        ///   number of legs, a phase that does not restore it pays nothing, and the fee never
        ///   changes which positions an episode closes. A phase whose post-close health check has
        ///   a leg it cannot evaluate pays nothing.
        /// A bankrupt liquidation pays that fraction of DUST — not 0 by rule: its close at the
        /// bankruptcy price, rounded in the account's favour, leaves up to one price unit's worth
        /// of the closed size (at most `|amount| · 10^(6 − priceDecimals − baseDecimals) − 1`
        /// quote units where `priceDecimals + baseDecimals ≤ 6`: 99 for 0.01 at 3 / 2 decimals,
        /// of which 5000 bps takes 49). At most 10,000: more reverts `addMarket:
        /// liquidationFeeRateBps must be <= 10000` (and `updateMarket: …`), nothing written (T2 —
        /// it bounds the fee, so the fee's own arithmetic cannot fail inside a liquidation).
        /// Same meaning on `updateMarket`, `getMarket`, `MarketAdded` and `MarketUpdated`.
        ///
        /// `interestRate` (FUNDING_RATE_ONE = 1e6 units, per funding interval) is at most 500 in
        /// absolute value — 0.05%, 50× Binance's 0.01% — on `addMarket` and `updateMarket` alike:
        /// more reverts `addMarket: |interestRate| must be <= 500` (`updateMarket: …`), nothing
        /// written (T2). Within it the funding-rate formula cannot overflow and its clamp at
        /// ±0.75% is exact (`math::calc_funding_rate`, `math::PI_CAP`).
        ///
        /// `priceUpdateInterval` (> 0) and `fundingInterval` (0 = funding off, else a multiple of
        /// `priceUpdateInterval`) are each at most one year, 31,536,000 s; `updateMarket` too.
        ///
        /// `baseDecimals` and `priceDecimals` are each at most 18, and together at most 18 —
        /// reverts `addMarket: baseDecimals + priceDecimals must be <= 18`, nothing written (an
        /// 18-decimal base takes integer prices, `priceDecimals = 0`; an 8-decimal one up to 10).
        /// Entry and bankruptcy prices, position values and funding payments are computed in
        /// int128 / uint128 scaled by `10^(baseDecimals + priceDecimals)`; at 18 none of those can
        /// overflow before its result leaves int64 / uint64, while from 20 they overflow on
        /// positions the size bound admits — after the call's writes, as a reverted call that
        /// changed state, or, in the oracle's liquidation sweep, as a skipped and quarantined
        /// candidate (`SweepItemSkipped`; `getLiquidationQuarantine` / `rearmLiquidation`, v46).
        /// Both are fixed for the market's lifetime.
        ///
        /// `priceBandBps` — the price band's half-width around the mark, in basis points; `0`
        /// means the default 1_000 (±10%). It is enforced at FILL time, not at placement: no
        /// taker or liquidation fill executes outside `[mark × (1 − bps/10_000), mark × (1 +
        /// bps/10_000)]` (the upper edge held at `maxPrice`), a resting order that would become
        /// the best outside it is refused as too good (the placement reverts), and the band GC
        /// expires orders stranded outside it at each oracle tick (`OrderCancelled` reason 4). The
        /// same edges bound a cross liquidation's IOC limit and its bankruptcy-price ADL. ⚠️ v44
        /// (V2a): it must be `0` or within [100, 5000] — at most ±50%, so a sell fills no lower
        /// than `⌊mark/2⌋` and a buy no higher than `⌊mark × 1.5⌋`; anything else reverts
        /// `addMarket: priceBandBps must be 0 or within [100, 5000]` (`updateMarket: …`), nothing
        /// written, checked right after `liquidationFeeRateBps`. The values `>= 10_000` that used
        /// to disable the band's lower edge (`1_000_000` in older scripts) are refused. Read a
        /// market's band with `getPriceBand`.
        ///
        /// ⚠️ v44 (V4): a new market's MINIMUM ORDER NOTIONAL is 10 USDC (10_000_000 quote units),
        /// stored as the value in force: a non-reduce-only order worth less is refused (see
        /// `placeOrder`). Not a parameter here and announced by no event; retune it with
        /// `setMarketMinNotional` right after this call, read it with `getMarketMinNotional`.
        /// `updateMarket` and the oracle keep it.
        ///
        /// ⚠️ v46 (C): `initialMarkPrice` is not an oracle price: the new market's mark has no
        /// window, so its price is STALE (`getPriceStaleness`) until the oracle's first accepted
        /// push — only reduce-only orders until then (see `placeOrder`). Push before trading.
        function addMarket(uint64 marketId, uint32 baseDecimals, uint32 priceDecimals, uint64 tickSize, uint64 stepSize, uint64 minQuantity, uint64 maxQuantity, uint64 maxPrice, uint64 priceUpdateInterval, uint64 fundingInterval, int64 interestRate, uint32 liquidationFeeRateBps, uint64 initialMarkPrice, uint32 priceBandBps) external;
        /// Update mutable market parameters (tick/step/quantity/price limits and funding config).
        /// The market's trading status is NOT a parameter here and is left as it is: it is set by
        /// `setMarketStatus` (⚠️ ABI CHANGE, emergency stop: the `bool active` parameter is gone,
        /// so this selector moved).
        /// baseDecimals and priceDecimals cannot be changed after creation (the bounds `addMarket`
        /// lists are re-checked on the stored pair, which only a market stored before them can fail).
        /// `liquidationFeeRateBps`: a share of the value left after the close (⚠️ MEANING CHANGED,
        /// O17 — see `addMarket`).
        ///
        /// `priceBandBps`: `0` (the default ±10%) or within [100, 5000], as on `addMarket` (v44
        /// V2a); anything else reverts `updateMarket: priceBandBps must be 0 or within [100,
        /// 5000]`, nothing written. Every call REPLACES every field, the band included, so a
        /// script that only means to change another parameter re-sends the market's own band, read
        /// with `getPriceBand(marketId).storedBps` — never a literal. Narrowing the band strands
        /// resting orders outside it; the band GC expires them, up to 64 per oracle tick.
        ///
        /// `maxPrice` bounds positions as well as prices: every opening fill keeps the position
        /// worth at most `int64` max quote units at `max(maxPrice, mark)` (`placeOrder`'s `-2027`;
        /// a resting order whose fill would pass it is cancelled at its first touch, reason 2). So
        /// RAISING `maxPrice` past what an open position can be worth there reverts
        /// `updateMarket: maxPrice too high for an open position (its value there exceeds
        /// i64::MAX)`, nothing written; lowering it is always accepted. After a lowering, no BOOK
        /// fill executes above the new `maxPrice` — an order left resting above it can no longer
        /// trade there, and a bid above it is expired at the next oracle tick (or at a
        /// `drainDeferredWork`, when the market already has deferred work: `OrderCancelled` reason
        /// 4) — and the stored mark stays where it was until the next oracle push clamps it. An
        /// ADL fill — ISOLATED or CROSSED — is held at or below `maxPrice` too (owner
        /// decisions 2026-11-19): it executes at `min(its price, maxPrice)`. An isolated position's
        /// price is the mark while it still has equity there, its bankruptcy price otherwise, so a
        /// long whose bankruptcy price a lowering left above `maxPrice` is ADL'd AT `maxPrice`, its
        /// winner pays no more, and the gap is the liquidated position's bad debt
        /// (`InsuranceFundChanged`, and `InsuranceFundDepleted` for what takes the fund below
        /// zero). A
        /// cross account's is the stored mark while its `crossMarginBalance >= 0` (or a leg is
        /// unpriced), its bankruptcy price clamped into the price band (upper edge `maxPrice`)
        /// otherwise; at a stored mark above a lowered `maxPrice` a long sells at `maxPrice`, and
        /// what that leaves its account short stays in its cross wallet like any cross deficit —
        /// its other cross legs close off it, and the insurance fund clears what is left once it
        /// holds no position. Either way a winner that cannot absorb a sale at
        /// `maxPrice` (an isolated long whose equity there is below zero, a cross account whose
        /// balance cannot carry the move from the mark) is filled only after every holder that
        /// can, the fund taking its shortfall. A lowering bounds what a position may grow to, not
        /// the entry value it already carries: an opening fill that would take that past `int64`
        /// is refused (a resting order cancelled, `OrderCancelled` reason 2).
        ///
        /// INTERVAL CHANGES while a funding epoch runs (SIDE-1; fixed — before, a
        /// `priceUpdateInterval` change could freeze the epoch's premium samples, an F change left
        /// the epoch on its old schedule, and re-enabling funding settled a phantom epoch):
        /// * `priceUpdateInterval` (P). An epoch's premium samples are SLOTS on the grid of the P in
        ///   force when each is filled — its multiples (see `updateIndexPrice`) — so a change takes
        ///   effect from the epoch's last filled slot: earlier slots stay on the old grid, every
        ///   later one is on the new grid, and every accepted push lands its own sample. The epoch
        ///   rate stays SLOT-weighted (the k-th slot weighs k), with no time weighting, so a finer
        ///   grid after a change carries more slots per second: with `fundingInterval` 8 h and P cut
        ///   from 15 s to 1 s at mid-epoch, the first half's 960 slots carry 0.39% of the epoch's
        ///   weight (25.0% at a constant 15 s). To keep an epoch on ONE grid, change P right after a
        ///   boundary push whose window is a multiple of the new P too (1560 for 15 s → 10 s): the
        ///   epoch that push started then runs on the new grid whole. Otherwise that epoch is the
        ///   transitional one — its first slot (that window) is on the old grid — and the epoch after
        ///   it runs on the new grid whole (F being a multiple of the new P, either every boundary of
        ///   the running schedule is on the new grid or none is). Only the epoch running at the
        ///   change can settle late — at the first price window after its boundary, which may be off
        ///   the new grid (up to the new P − 1 s late); every later `nextFundingTime` is a multiple
        ///   of the new P and settles exactly there. A CUT tightens at once the
        ///   `3 × priceUpdateInterval` age past which a liquidation treats this market's mark as
        ///   stale (a cross leg; since v46 C, an ISOLATED position outside a push), and with it the
        ///   `5 × priceUpdateInterval` stale-price guard (v46 C, see `getPriceStaleness`):
        ///   non-reduce-only orders and cross money-out can be refused until the feed pushes at the
        ///   new cadence (a raise only relaxes both).
        /// * `fundingInterval` (F), funding on before and after: the running epoch is RESIZED at once
        ///   — `nextFundingTime` becomes the epoch's start + the new F (price1 and `getFundingState`
        ///   follow immediately; later boundaries are start + k × new F). If that is not after the
        ///   last accepted price window the epoch is OVERDUE: the next accepted push settles it ONCE,
        ///   at that push's mark, over every slot it holds, and moves `nextFundingTime` to the first
        ///   start + k × new F after that push (rounded up onto the P grid). The epoch ending there
        ///   opens with that push's sample, so it can be much shorter than the new F — an 8 h → 1 h
        ///   cut 7.5 h into an epoch leaves it 30 minutes — and it still settles one full per-epoch
        ///   rate, as the first epoch after an oracle silence does. To change F "from the next
        ///   epoch", call right after a boundary push. Without an epoch running (no push since
        ///   funding started) nothing moves.
        /// * F set to 0 (funding OFF) FORFEITS the running epoch — no `FundingRateComputed`, no
        ///   funding-index step — and clears the clock: `nextFundingTime` 0 and no premium average
        ///   (`getAveragePremiumIndex` (0, 0)). The last SETTLED rate is kept, so
        ///   `MarkPriceUpdated.fundingRate` and `estimatedSettlePrice` keep reporting it while funding
        ///   is off (the market charges nothing); positions still settle the funding accrued before.
        /// * F set from 0 (funding ON) starts the clock as on a new market: the settled rate is
        ///   zeroed, and the first accepted push starts the first epoch (`nextFundingTime` = its
        ///   window + F, price1 = the index). A lazy settle of funding accrued before an OFF then
        ///   reports `FundingSettled.fundingRate` 0 (the market's settled rate at the touch).
        /// * No event beyond `MarketUpdated`: `getFundingState` reflects the clock at once, and the
        ///   next `MarkPriceUpdated` carries it.
        /// * ⚠️ GOVERNANCE: whoever may call `updateMarket` (admin or market manager) decides when a
        ///   funding epoch ends — a resize whose boundary is already past settles the running epoch
        ///   at the next push, and an OFF forfeits it — even with funding switched back on in the
        ///   same block.
        /// * `interestRate` is a PER-EPOCH rate (like the rate's ±0.05% inner and ±0.75% outer
        ///   clamps) and is not rescaled when F changes: retune it in the same call. It applies at
        ///   settlement, to the epoch in progress.
        /// * A call that keeps F writes the market alone. One that changes it decides the clock
        ///   before writing anything; it can revert `arithmetic overflow (updateMarket: next funding
        ///   timestamp)` (not on a real clock), nothing written.
        function updateMarket(uint64 marketId, uint64 tickSize, uint64 stepSize, uint64 minQuantity, uint64 maxQuantity, uint64 maxPrice, uint64 priceUpdateInterval, uint64 fundingInterval, int64 interestRate, uint32 liquidationFeeRateBps, uint32 priceBandBps) external;
        /// Read the current mark price for a market.
        function getMarkPrice(uint64 marketId) external view returns (uint64 price);
        /// ⚠️ ABI CHANGE (v44, V2a): NEW. A market's price band: `storedBps` is the
        /// `priceBandBps` last set by `addMarket` / `updateMarket` (`0` = the default) and
        /// `effectiveBps` the half-width the band uses (`0` → 1_000 = ±10%; otherwise the stored
        /// value, within [100, 5000]). `getMarket` and `MarketAdded` / `MarketUpdated` are
        /// unchanged; this is the band's only view (the logs may be pruned). Read `storedBps` to
        /// re-send a market's band through `updateMarket`. Reverts: `getPriceBand: invalid
        /// calldata`, `getPriceBand: unknown market`.
        function getPriceBand(uint64 marketId) external view returns (uint32 storedBps, uint32 effectiveBps);
        /// Read the configuration of a registered market. Reverts if the market does not exist.
        /// `liquidationFeeRateBps`: a share of the value left after the close (⚠️ MEANING CHANGED,
        /// O17 — see `addMarket`).
        /// `status`: the market's OWN trading status (0 normal, 1 reduce-only, 2 halted), not the
        /// one in force — that also depends on the global status (`getTradingStatus`). ⚠️ ABI
        /// CHANGE (emergency stop): it replaced `bool active` at the same position, and the
        /// selector did not change, so an old decoder silently reads 0 (normal) as
        /// `active = false` and 1 / 2 as `active = true`.
        function getMarket(uint64 marketId) external view returns (
            uint32 baseDecimals,
            uint32 priceDecimals,
            uint64 tickSize,
            uint64 stepSize,
            uint64 minQuantity,
            uint64 maxQuantity,
            uint64 maxPrice,
            uint64 priceUpdateInterval,
            uint8  status,
            uint64 fundingInterval,
            int64  interestRate,
            uint32 liquidationFeeRateBps
        );
        /// Drain the work a previous sweep left behind — the band GC, the conditional-order
        /// triggers (fixed and trailing), trailing-stop activations and the liquidation sweep,
        /// nothing else. **PERMISSIONLESS**: any caller, no admin or oracle role.
        ///
        /// # Why it exists
        ///
        /// Every sweep is capped per run (30 placing trigger fires (no-op fires: own cap 64), then
        /// liquidations on the remaining ≥ 20 of 50 (v44); 64 trailing activations, 128 ADL fills,
        /// 64 band expiries, 128 distinct makers per liquidation close) and its overflow is
        /// deferred, not recorded — the next run re-derives its candidates from scratch. But they
        /// only run inside an oracle push, which is itself rate-limited to one effective push of a
        /// market per `priceUpdateInterval`, so a backlog drained at most once per interval however
        /// deep it was. This decouples the two: the backlog can be drained every block.
        ///
        /// A liquidation close stopped by its maker cap after filling something leaves the rest of
        /// the position open and does NOT ADL it — the book still holds liquidity for it — and a
        /// cross episode stops at that market instead of moving on to the account's next one. This
        /// call (or the next tick, or `liquidate`) closes the rest against the book; only what the
        /// book then cannot take (band, empty book) is ADL'd. A close whose capped walk filled
        /// NOTHING (every maker it reached was refused at its fill and cancelled) is ADL'd in the
        /// same pass, as one the book cannot take. Each deferred pass takes at least 128 resting
        /// orders off the book AND closes at least one lot, so the loop ends — at a fixed book, and
        /// however the book is restuffed, within `|position|` deferred passes. Orders refused at
        /// every fill can be rested at will — an order is not judged against its fill's per-open
        /// guards (or an isolated maker's K9) when it rests, see `placeOrder` — so such "phantom"
        /// makers can still make a capped pass fill nothing (its rest is then ADL'd in that pass,
        /// the outcome before the cap deferred anything) or hold a deferred liquidation to one lot
        /// per pass.
        ///
        /// # What it does NOT do
        ///
        /// No index price, no mark recompute, no premium-index sample, no funding, no
        /// `MarkPriceUpdated`. Running those a second time between oracle ticks would double-count
        /// the funding epoch. Trailing stops' best marks are folded again but cannot move: the
        /// mark is the one the tick already folded in. It reuses the mark already stored, which
        /// has not moved since the tick that set it — so the band centre and the maintenance check
        /// are the same ones the sweep would have used had it not run out of budget.
        ///
        /// # Returns
        ///
        /// `moreRemaining` — true when a sweep stopped on its budget again (a liquidation close on
        /// its maker cap included), or a conditional was re-armed for more (a touch-capped fire, a
        /// `maxQuantity` tranche — see `placeAlgoOrder`), i.e. call again. A keeper can loop on
        /// this without re-reading state; at a fixed mark the loop ends, since every re-arm closed
        /// `maxQuantity` or consumed 64 resting orders, and every maker-capped close 128 (and
        /// closed at least one lot). An item SKIPPED for an engine fault (`SweepItemSkipped`, T4)
        /// is never deferred work: a drain would only meet the same fault (a skipped fire is spent,
        /// a skipped expiry or liquidation candidate is retried by the next tick).
        ///
        /// # Cost
        ///
        /// When `Market.deferred_work` is 0 this is one market read and a return — that is the
        /// common case and what makes polling it per block affordable. When it is 1 the call does
        /// the same bounded work a sweep does, and because every unit of that budget is permanent
        /// progress, repeated calls cannot be spun for unbounded work: they drain the backlog and
        /// then become no-ops.
        ///
        /// For TRAILING STOPS this call is load-bearing rather than a nicety: stops with one
        /// callback rate share the market's best mark, so they cross TOGETHER, and a crash
        /// routinely fires more than one tick's budget. Fires are not latched (see
        /// `placeAlgoOrder`), so any a keeper does not drain before the next tick are re-tested
        /// at the next mark — and skipped if it bounced.
        ///
        /// ⚠️ A `false` return is NOT a proof the market is clean. The flag only records that a
        /// sweep hit a CAP; work can appear with no cap ever being hit — funding accrual alone
        /// pushes a position under maintenance between oracle ticks. That is safe only because this
        /// is ADDITIVE: the sweeps still run inside every oracle push, so anything this
        /// misses waits for the next tick exactly as it does today.
        ///
        /// Emergency stop: on a market whose EFFECTIVE trading status is halted it returns `false`
        /// and does nothing — no sweep, no write, no event — whatever the flag says, so a keeper's
        /// loop ends at once and need not know about the halt. The flag stays as it was; the first
        /// drain or tick after the market resumes does the work.
        ///
        /// ⚠️ v46 (C): the drain judges at the STORED mark, so it does not liquidate an ISOLATED
        /// position whose mark is older than 3 × `priceUpdateInterval` (the rule cross legs
        /// follow): it passes it over — no flag, no budget, no deferral — and the market's next
        /// push judges it at a fresh mark. A keeper loop on such a market ends after one call.
        ///
        /// ⚠️ v46 (F): a drain that runs its sweeps (the flag was set) ends its handler with a
        /// `SweepBacklog` row: what is still left (`moreRemaining`), or the closing row
        /// (`moreRemaining = false`). End-of-call `AccountBalanceChanged` snapshots, if any,
        /// follow it. The fast path and a halted market emit none.
        function drainDeferredWork(uint64 marketId) external returns (bool moreRemaining);

        // ── Conditional (algo) orders — stop-loss / take-profit ─────────────────────────────────
        //
        // Binance moved this whole family OFF `/fapi/v1/order` onto the Algo Order API: `STOP`,
        // `TAKE_PROFIT`, `STOP_MARKET` and `TRAILING_STOP_MARKET` all return `-4120` on the old
        // endpoint ("Please use the Algo Order API endpoints instead"), measured on a live account
        // four-for-four. The precompile analogue of "a different endpoint" is a different SELECTOR,
        // which is why these are not extra parameters on `placeOrder`.
        //
        // Naming follows Binance's domain nouns (`algoType`, `clientAlgoId`, `workingType`) with
        // our own verb, so it reads alongside `placeOrder` / `placeOrderSigned`.

        /// Place a conditional order. It rests OUTSIDE the book until its trigger fires, costs no
        /// margin and no open-order requirement until then, and at trigger becomes an ordinary
        /// order that matches by the ordinary rules.
        ///
        /// It DOES count as an open order: at most 32 untriggered conditionals per (user, market),
        /// and those count toward the 200 per-market open-order cap shared with resting orders
        /// (see `placeOrder`) — `placeAlgoOrder: max open orders reached`. Its trigger is never
        /// refused by that cap: firing takes it off the conditional list as it enters the book.
        /// v47: a TP/SL trigger on one of the account's open entries (`placeOrderWithTpsl`) counts
        /// in both caps like a conditional already placed. The conditionals such an entry becomes
        /// are created by the engine without this call.
        /// ⚠️ ABI CHANGE (cross P3 review): it also makes its market one the account is ACTIVE in
        /// (the per-user market index `getAccount` walks, and that a cross liquidation's cancel-all
        /// walks — Binance cancels every open order of a liquidated account, conditionals
        /// included), so a conditional in a market the account is not in yet counts toward the
        /// 16-market cap: `placeAlgoOrder: user market limit reached (16 markets)`.
        ///
        /// algoType: must be 0 (`CONDITIONAL`). Binance's Algo API also serves TWAP/VP execution
        ///   algos; the field is carried so adding those later needs no new selector.
        ///
        /// orderType: 0 STOP, 1 STOP_MARKET, 2 TAKE_PROFIT, 3 TAKE_PROFIT_MARKET,
        ///   4 TRAILING_STOP_MARKET (see "Trailing stops" below).
        ///   * the `_MARKET` types take the book at trigger; any remainder the fill-time price band
        ///     will not let through **EXPIRES** (Binance parity — a market order means "now or not
        ///     at all", and Binance expires the unfilled part for the same reason).
        ///   * the limit pair RESTS at `price` and survives until filled or cancelled. The two
        ///     types ARE the two policies; pick the one whose failure mode you want.
        ///   Either way the fired order walks the book like any taker, under the STP mode it
        ///   inherited (see `placeOrder`): it can cancel its owner's own crossing orders, or stop
        ///   at them and expire (reason 9). If the matcher REFUSES the placement it became (an
        ///   unfillable FOK, a crossing PostOnly, a refused rest), the conditional is spent and
        ///   reported as `AlgoOrderCancelled` reason 10 — the oracle transaction still succeeds.
        ///   Maker-touch cap (Q1, see `placeOrder`): a fired order stops at 64 touched resting
        ///   orders. Of a `_MARKET` type or a GTC limit pair, the fills up to the cap stand, the
        ///   fired order's remainder EXPIRES (`OrderExpired` reason 0 — a fired GTC does not rest
        ///   behind the makers it crosses), and the conditional is RE-ARMED under the same id: for
        ///   `quantity − filled` (a closePosition keeps its quantity), at the tail of its trigger
        ///   price, still listed in `getOpenAlgoOrders`, with no event of its own. A trailing stop
        ///   is re-armed as a plain stop at the price that fired it (see `getAlgoOrder`). The
        ///   market's deferred-work flag is set, so `drainDeferredWork` fires it again in the same
        ///   block; each fire emits its own `AlgoOrderTriggered`. A FOK limit pair the cap stops is
        ///   not re-armed: it is the refusal above (reason 10). A closePosition over `maxQuantity`
        ///   (or a fixed quantity over a since-lowered one) is re-armed the same way between its
        ///   tranches (see quantity / flags bit 1); a tranche the cap stops is simply this re-arm,
        ///   and each fire re-sizes.
        ///
        /// triggerPrice: fires on the MARK price, per (orderType, side):
        ///     STOP BUY / TAKE_PROFIT SELL   ->  mark >= triggerPrice
        ///     STOP SELL / TAKE_PROFIT BUY   ->  mark <= triggerPrice
        ///   Must be non-zero, a multiple of tickSize and at most the market's `maxPrice` —
        ///   `placeAlgoOrder: triggerPrice exceeds maxPrice` (every oracle update holds the mark at
        ///   or below `maxPrice`, so a higher trigger could never fire upward and would fire on any
        ///   mark downward; an `updateMarket` that lowers `maxPrice` leaves the stored mark above it
        ///   until the next update, and a trigger there is then either already satisfied or behaves
        ///   the same from that update on) — and
        ///   must NOT already be satisfied by the stored mark — that is
        ///   refused with `placeAlgoOrder: order would immediately trigger` (Binance `-2021`).
        ///   Equality counts as satisfied, exactly as at the sweep. Before the first oracle tick
        ///   the stored mark is the market's `initialMarkPrice` (`addMarket` refuses 0; a zero mark
        ///   would skip the check, as the price band does). A trailing stop's `triggerPrice` is its
        ///   ACTIVATION price instead — see below.
        ///
        /// Trailing stops (orderType 4, Binance `TRAILING_STOP_MARKET`):
        ///   * `triggerPrice` = the ACTIVATION price: a SELL activates once mark >= it, a BUY once
        ///     mark <= it (reaching it counts). 0 = activate NOW, at the stored mark — Binance's
        ///     "default: the latest price"; the order then records that mark as its activation
        ///     price (`AlgoOrderPlaced.triggerPrice`, `getAlgoOrder.triggerPrice`), and
        ///     `AlgoOrderActivated` follows `AlgoOrderPlaced` in the same transaction. A non-zero
        ///     activation price must be a multiple of tickSize, at most `maxPrice`
        ///     (`placeAlgoOrder: triggerPrice exceeds maxPrice`) and NOT already reached by the
        ///     stored mark: `placeAlgoOrder: order would immediately trigger` (Binance `-2021` for
        ///     an activatePrice on the wrong side). Send 0 to activate now.
        ///   * `price` = the CALLBACK RATE in basis points, i.e. Binance's `callbackRate` × 100:
        ///     10 (0.1 %) to 1000 (10 %) in steps of 10. Anything else: `placeAlgoOrder:
        ///     callbackRate (price) must be 10..=1000 bps in steps of 10`.
        ///   * Activated, it tracks the BEST mark since activation — the highest for a SELL (`H`),
        ///     the lowest for a BUY (`L`) — and fires when
        ///         SELL:  mark <= H × (1 − callbackRate)      BUY:  mark >= L × (1 + callbackRate)
        ///     evaluated EXACTLY (integer cross-multiplication, no rounding) and inclusively. It
        ///     cannot fire on the tick it activates or makes a new best: its stop is then strictly
        ///     beyond the mark. At trigger it becomes a reduce-only MARKET order (implicitly IOC,
        ///     inheriting the STP mode) for `quantity`, bounded by |position|; whatever the band
        ///     blocks EXPIRES, as for STOP_MARKET.
        ///   * The REPORTED stop (`AlgoOrderActivated.stopPrice`,
        ///     `AlgoOrderTriggered.triggerPrice`, `getAlgoOrder.currentStop`) is that threshold
        ///     rounded onto the tick grid AWAY from the mark (down for a SELL, up for a BUY). A mark is on the grid, so it fires exactly
        ///     when the mark reaches the reported stop. On a low-priced market where `H ×
        ///     callbackRate` is under a tick, the stop moves in whole ticks: the effective callback
        ///     is coarser than asked, never finer — it never fires early.
        ///   * `quantity` is required (> 0, a multiple of stepSize, ≤ maxQuantity, no minQuantity —
        ///     the reduce-only exemption); `tif` and `workingType` must be 0. flags: reduceOnly is
        ///     REQUIRED (`placeAlgoOrder: TRAILING_STOP_MARKET requires reduceOnly`) and
        ///     closePosition REFUSED (`placeAlgoOrder: closePosition is not supported for
        ///     TRAILING_STOP_MARKET` — Binance offers it only on STOP_MARKET / TAKE_PROFIT_MARKET);
        ///     the STP bits as for every conditional.
        ///   * It is BOUND TO THE POSITION like a closePosition order (next paragraph but one):
        ///     placement needs an open position with `side` its closing side (`placeAlgoOrder:
        ///     TRAILING_STOP_MARKET requires an open position on the closing side`), and the match
        ///     that closes or flips that position cancels the order (`AlgoOrderCancelled` reason
        ///     11), whether it waits for its activation price, trails, or was re-armed as a plain
        ///     stop. One the match did not reach goes the same way with a later match that ends the
        ///     account's position there, or is spent with reason 11 when it would have ACTIVATED
        ///     (that event alone: it never triggered), or when it FIRES (`AlgoOrderTriggered`, then
        ///     reason 11, nothing placed).
        ///   * ⚠️ SAMPLING — a deliberate divergence. The best mark is taken over the STORED mark,
        ///     written once per oracle tick (`priceUpdateInterval`, 15 s on our markets) as
        ///     `median(price1, price2, contract)`; Binance trails `CONTRACT_PRICE` continuously by
        ///     default. A spike or dip between two ticks is invisible here, and a gap through the
        ///     stop fires at the gapped mark. In exchange the trail is public data: a consumer
        ///     reconstructs it exactly as `H = max(AlgoOrderActivated.markPrice, every later
        ///     MarkPriceUpdated.markPrice of the market)` (min for a BUY). There is no per-tick
        ///     event.
        ///   * ⚠️ NOT LATCHED, like every conditional here. Fires share the oracle tick's trigger
        ///     caps with the fixed conditionals (served first): at most 30 fires that place an
        ///     order, and at most 64 that place nothing (`AlgoOrderCancelled` 6 or 11 right after
        ///     `AlgoOrderTriggered`); the liquidation sweep then gets the rest of 50, at least 20
        ///     (v44). Activations have a cap of their own (64), so crossings that need no position
        ///     cannot starve stop-losses or liquidations. Overflow sets the deferred-work flag and
        ///     `drainDeferredWork` finishes it at the SAME mark — for trailing stops, which cross
        ///     together, overflow is the normal case, so keepers should drain. A fire nobody drains
        ///     before the next tick is re-tested at that tick's mark: if the mark bounced back
        ///     above the stop it does not fire (Binance would have) and keeps trailing from the
        ///     same best mark. An activation carried past a tick activates at that tick's mark if
        ///     the price is still reached, and otherwise keeps waiting. The best mark itself is
        ///     never deferred.
        ///   * Cancelled like any conditional (`cancelAlgoOrder`, `cancelAllOrders`,
        ///     `cancelMarketOrders`, liquidation / ADL cancel-all) and by the match that ends its
        ///     position (above), pending or activated. Cost per tick does not grow with the number
        ///     of trailing orders (see the `trailing` module for the bound).
        ///
        /// workingType: must be 0 (`MARK_PRICE`). ⚠️ Binance's DEFAULT is `CONTRACT_PRICE` (the
        ///   last trade), so a client ported from Binance that omits the field is relying on
        ///   contract-price semantics — this REJECTS that loudly rather than silently substituting
        ///   a different trigger basis. Contract price moves on every fill (evaluating it would
        ///   mean running triggers inside the match loop) and a single wick on a thin book moves
        ///   it, which is exactly why Binance needs its `priceProtect` flag. Our mark is
        ///   `median(price1, price2, contract)` and is already wick-resistant, so `priceProtect`
        ///   has nothing to protect against here and is deliberately absent.
        ///
        /// quantity / flags bit 1 (closePosition): exactly one of the two. `closePosition` takes
        ///   the owner's whole |position| AT TRIGGER TIME and is valid only for the `_MARKET` pair.
        ///   One fire closes `min(|position|, maxQuantity)` — an order may not exceed
        ///   `maxQuantity`. A larger position closes in TRANCHES: a tranche that FILLED IN FULL with
        ///   position left is re-armed under the same id like a touch-capped fire (above) — no
        ///   event of its own, the deferred-work flag set, and `drainDeferredWork` fires the next
        ///   tranche at the same mark, each with its own `AlgoOrderTriggered` and `OrderPlaced`
        ///   (quantity = that tranche). Between tranches `getAlgoOrder` reads exactly as before the
        ///   first fire (quantity 0, closePosition, status Open). If the mark leaves the trigger
        ///   first, it waits armed (not latched) and the next tick on which the trigger holds fires
        ///   the next tranche. A tranche the book or the band cannot fill in full expires its
        ///   remainder and ENDS the conditional, as any closePosition fire does. A position reduced
        ///   by hand between tranches just makes the next tranche smaller; closing or flipping it
        ///   cancels the order as below (reason 11). A fixed `quantity` above `maxQuantity` is
        ///   refused at placement; if `updateMarket` lowers `maxQuantity` below it afterwards, a
        ///   fire whose child is MARKET or a limit IOC closes in tranches the same way (each
        ///   `min(quantity left, |position|, maxQuantity)`; the re-armed record's quantity is what
        ///   is left, and a trailing stop re-arms as the fixed stop at the price that fired it),
        ///   while a FOK or resting (GTC / PostOnly) child is refused and the order voided with
        ///   reason 10.
        ///   A closePosition order is BOUND TO THE POSITION open when it is placed (Binance's
        ///   `GTE_GTC`): placement needs an open position with `side` its closing side, else
        ///   `placeAlgoOrder: closePosition requires an open position on the closing side`.
        ///   ⚠️ v47: when that position goes flat or flips, the match that ends it cancels the
        ///   order at once: `AlgoOrderCancelled` reason 11, no `AlgoOrderTriggered`, also inside
        ///   another user's transaction. (Until v46 the order stayed listed until its trigger.) A
        ///   match looks at a bounded number of conditional orders for this. One it did not reach
        ///   closes nothing any more, even if a new position is opened the same way, but it still
        ///   lists in `getOpenAlgoOrders` and counts toward the caps until it is cancelled, a later
        ///   match that ends the account's position there reaches it, or its trigger fires
        ///   (`AlgoOrderTriggered`, then reason 11, nothing placed). There is no one-per-direction
        ///   limit. A trailing stop is bound the same way (above). A fixed-quantity conditional is
        ///   not: it outlives the position and stays until it fires or is cancelled.
        ///   There is no one-shot "close my position now" conditional either, and none is needed:
        ///   a reduce-only MARKET `placeOrder` with `|position| ≤ quantity ≤ maxQuantity` closes the
        ///   whole position at once (it is truncated to |position| — see `placeOrder` flags bit 0);
        ///   a position above `maxQuantity` takes one such order per `maxQuantity`.
        ///
        /// price: the resting price for the limit pair — a multiple of tickSize, at most `maxPrice`
        ///   (`placeAlgoOrder: price exceeds maxPrice`: the order it fires would be refused above
        ///   it); the callback rate in bps for TRAILING_STOP_MARKET; must be 0 for STOP_MARKET /
        ///   TAKE_PROFIT_MARKET.
        /// tif: applies to the limit pair only. A limit-pair conditional with tif GTC (0) or
        ///   PostOnly (3) — one whose child would REST — takes one of the owner's 10 reduce-only
        ///   slots in this market when it is PLACED (see `placeOrder` flags bit 0, "Reduce-only
        ///   cap"): at 10 it is refused with `placeAlgoOrder: too many reduce-only orders (at most
        ///   10 resting per market); cancel one first`. Its trigger is therefore never refused by
        ///   the cap — the child inherits the slot. The `_MARKET` pair, trailing stops and a limit
        ///   pair with IOC / FOK never rest and take no slot.
        /// clientAlgoId: caller-assigned tracking id, emitted but not stored. bytes16(0) if unused.
        /// flags: bit 0 reduceOnly, bit 1 closePosition, bits 3:2 self-trade-prevention mode
        ///   (same values as `placeOrder`'s; the order the trigger produces INHERITS it). Unknown
        ///   bits REJECTED, and the reserved mode `0b11` is refused with
        ///   `placeAlgoOrder: invalid self-trade prevention mode`. Bits 0 and 1 are EXCLUSIVE —
        ///   `placeAlgoOrder: reduceOnly cannot be sent with closePosition` (Binance parity; a
        ///   closePosition order is reduce-only by construction, and its trigger places it so).
        ///   ⚠️ This build accepts only reduce-only / closePosition conditionals — a conditional
        ///   that would OPEN exposure is rejected. Binance performs no margin check before trigger,
        ///   which leaves "triggered but cannot afford to open" as a case its own docs do not
        ///   describe; a reduce-only conditional has a zero open-order requirement before AND after
        ///   trigger, so the case cannot arise here.
        ///
        /// Trading status ("Emergency stop"): refused on a market whose EFFECTIVE status is halted
        /// (`placeAlgoOrder: market halted`, nothing written). A reduce-only market accepts it —
        /// every conditional is reduce-only or closePosition, and the order its trigger places is
        /// reduce-only, which a reduce-only market accepts.
        function placeAlgoOrder(
            uint8 algoType,
            uint64 marketId,
            uint8 side,
            uint8 orderType,
            uint64 triggerPrice,
            uint64 price,
            uint64 quantity,
            uint8 tif,
            uint8 workingType,
            bytes16 clientAlgoId,
            uint8 flags
        ) external returns (bytes32 algoId);

        /// Cancel an untriggered conditional order. Once it has triggered it is an ordinary order —
        /// cancel it with `cancelOrder` (which, the other way round, refuses an untriggered one).
        /// There is no modify: Binance's Algo API has none either.
        function cancelAlgoOrder(bytes32 algoId, uint64 marketId) external;

        /// Full record of an UNTRIGGERED conditional order (a triggered one is an ordinary order:
        /// `getOrder`). The fields echo `placeAlgoOrder`'s: for TRAILING_STOP_MARKET (orderType 4)
        /// `triggerPrice` is the effective activation price (the stored mark at placement when 0
        /// was sent) and `price` the callback rate in bps.
        function getAlgoOrder(bytes32 algoId) external view returns (
            address owner,
            uint64 marketId,
            uint8 side,
            uint8 orderType,
            uint64 triggerPrice,
            uint64 price,
            uint64 quantity,
            uint8 tif,
            uint8 status,
            bool reduceOnly,
            bool closePosition,
            /// `flags` bits 3:2 as a value: 0 EXPIRE_MAKER, 1 EXPIRE_TAKER, 2 EXPIRE_BOTH.
            /// Appended last; every field of the tuple is static, so a decoder for the older
            /// eleven-field tuple still reads the first eleven unchanged.
            uint8 selfTradePreventionMode,
            /// The four below are TRAILING_STOP_MARKET only — 0 / false / 0 / 0 for every other
            /// type. Appended after the twelve above, all static, so older decoders are
            /// unaffected. `callbackRateBps`: the callback rate (= `price` for this type).
            uint16 callbackRateBps,
            /// `false` while it waits for its activation price.
            bool activated,
            /// The best SAMPLED mark since activation (highest for a SELL, lowest for a BUY); 0
            /// while pending. Derived on read — no per-order peak is stored.
            uint64 peakPrice,
            /// The stop it fires at now, rounded onto the tick grid away from the mark (see
            /// `placeAlgoOrder`); 0 while pending.
            ///
            /// A trailing stop that fired and was RE-ARMED by the maker-touch cap (see
            /// `placeAlgoOrder`) no longer trails: it is a fixed stop at `triggerPrice`. It still
            /// reports orderType 4 and its callback rate, with `activated = true`, `peakPrice = 0`
            /// (no peak is tracked any more) and `currentStop = triggerPrice`.
            uint64 currentStop
        );

        /// Ids of the UNTRIGGERED conditional orders a user holds in a market.
        function getOpenAlgoOrders(address user, uint64 marketId) external view returns (bytes32[] memory algoIds);

        /// `placeAlgoOrder` for `account`, authenticated by ed25519 signature — the API-key path,
        /// so a trader signs locally and anyone may relay and pay the gas.
        /// A signature is single-use and is spent by SUBMISSION, not by success: once the key,
        /// recvWindow, expiry, signature and duplicate checks pass it is spent, whatever happens
        /// next. Every refusal `placeAlgoOrder` can give — an unknown or halted market, an invalid
        /// parameter, `order would immediately trigger`, the position binding, the order caps —
        /// comes AFTER the burn (each reads the stored market, the mark or the owner's state, all
        /// of which can change under the same message), and resending the same signature is then
        /// `duplicate signature`.
        /// ⚠️ BEHAVIOUR CHANGE (TS-3b): the market, its trading status and the parameter checks
        /// used to come before the burn, so a signature refused on a halted market stayed live and
        /// could be relayed, and placed, once the market was resumed.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`):
        /// the same conditional order signed twice within one second is the same signature, and
        /// the second reverts "duplicate signature". To place an identical one again within that
        /// second, give it another `clientAlgoId` (it is signed: the signature, and with it the
        /// algoId, change).
        /// Message: "perpdex_v1_algo"(15) || chainId(8) || account(20) || algoType(1) || marketId(8)
        ///          || side(1) || orderType(1) || triggerPrice(8) || price(8) || quantity(8)
        ///          || tif(1) || workingType(1) || clientAlgoId(16) || flags(1)
        ///          || timestamp(8) || recvWindow(8) || keyId(1)
        /// v46 (D): a key whose whitelist excludes `marketId` is refused first after the burn,
        /// `placeAlgoOrderSigned: api key not permitted for this market`.
        function placeAlgoOrderSigned(
            address account,
            uint8 algoType,
            uint64 marketId,
            uint8 side,
            uint8 orderType,
            uint64 triggerPrice,
            uint64 price,
            uint64 quantity,
            uint8 tif,
            uint8 workingType,
            bytes16 clientAlgoId,
            uint8 flags,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external returns (bytes32 algoId);

        /// `cancelAlgoOrder` for `account`, authenticated by ed25519 signature.
        /// Message: "perpdex_v1_algocancel"(21) || chainId(8) || account(20) || algoId(32)
        ///          || marketId(8) || timestamp(8) || recvWindow(8) || keyId(1)
        /// A signature is single-use and spent by SUBMISSION, as on `placeOrderSigned`:
        /// resubmitting it reverts with "duplicate signature" even if the cancel was refused.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`): a
        /// cancel has no client id, so the same cancel signed twice within one second is the same
        /// signature, and the second reverts "duplicate signature" — never "not found". Wait for
        /// the next second, or change `recvWindow`, to sign it again.
        /// v46 (D): scoped by the `marketId` ARGUMENT (the core refuses an order of another
        /// market): a key whose whitelist excludes it is refused first after the burn,
        /// `cancelAlgoOrderSigned: api key not permitted for this market`. A key narrowed
        /// after placing a conditional cannot cancel it in a dropped market; it still fires.
        function cancelAlgoOrderSigned(
            address account,
            bytes32 algoId,
            uint64 marketId,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;

        /// Query the current average premium index for the active funding epoch.
        ///
        /// `avgPremiumIndex` — the linearly-weighted average of this epoch's premium-index samples,
        /// in FUNDING_RATE_ONE (1e6) units, each sample taken at most `2^70` (T2, `math::PI_CAP`;
        /// the cap never changes the funding rate — see `FundingRateComputed`).
        /// ⚠️ ABI CHANGE (overflow → tx fails, never halt; T2): `int128` (was `int64`). The
        /// selector is unchanged and the return word is identical for every in-range value (an
        /// `int64` and an `int128` are both one sign-extended 32-byte word); the average past
        /// `int64` used to revert the oracle tick, which can no longer happen.
        function getAveragePremiumIndex(uint64 marketId) external view returns (int128 avgPremiumIndex, uint64 sampleCount);

        /// Replace a market's margin-tier table (admin or market manager). One tier is one
        /// Binance `GET /fapi/v1/leverageBracket` row.
        ///
        /// Three index-aligned parallel arrays (same shape as the batch calls): tier `i` is
        /// `{lowerBounds[i], maxLeverages[i], maintMarginRatesPpm[i]}` — Binance's
        /// `notionalFloor` (quote units), `initialLeverage` and `maintMarginRatio` (in parts per
        /// million: Binance `0.004` is `4000`). Deliberately NOT part of `updateMarket`, so
        /// retuning tick/step/funding can never reset the risk table.
        ///
        /// `maintMarginRatesPpm[i] == 0` means DERIVED: the tier's rate is `1 / (2 ·
        /// maxLeverages[i])`, the rule every table followed before the column existed, so a
        /// table sent with an all-zero column behaves exactly as it always did. A non-zero entry
        /// is used verbatim. Binance's `cum` is not an input — it follows from the bounds and the
        /// rates and `getMarginTiers` returns it.
        ///
        /// `notionalCap` is the LAST bracket's Binance `notionalCap` (quote units): the largest
        /// position the market admits at ANY leverage — every other bracket's cap is the next
        /// floor, so this is the only one the arrays cannot express. `0` (or
        /// `type(uint64).max`, what `getMarginTiers` reports for an unbounded last band) means
        /// UNBOUNDED, and is stored as `0`. A capped table refuses, exactly like a tier cap, any
        /// OPENING fill that leaves `|notional at mark| >= notionalCap` (taker: revert `-2027`;
        /// maker: the resting order is cancelled), and `setLeverage` on a position already that
        /// large (`-2027`). Closing is never refused; maintenance past the cap continues at the
        /// last tier's rate.
        ///
        /// Rejected (whole call, zero writes) unless ALL hold: the market exists;
        /// `lowerBounds` and `maxLeverages` are the same length; `1 <= length <=
        /// MAX_MARGIN_TIERS (16)`; `lowerBounds[0] == 0`; `lowerBounds` strictly increasing;
        /// every `maxLeverages[i]` in `1..=MAX_LEVERAGE_HARD_CAP (150)`; `maxLeverages`
        /// non-increasing; `maintMarginRatesPpm` the same length as `lowerBounds`; every
        /// tier's EFFECTIVE rate strictly below its initial-margin rate, i.e. an explicit
        /// `maintMarginRatesPpm[i] < 1e6 / maxLeverages[i]` (IM > MM in every tier — a derived
        /// rate always is); the effective rates non-decreasing across the table (compared
        /// exactly, so a derived `1/(2L)` meets an explicit ppm without rounding); a bounded
        /// `notionalCap` strictly above the last `lowerBounds` entry.
        ///
        /// Maintenance margin is the SLICE form of Binance's `notional · mmr − cum`: each band's
        /// share is floored once, so the requirement is continuous at every bound
        /// (`perp_core::math::maintenance_margin`).
        ///
        /// Tier 0's `maxLeverage` becomes the market's `setLeverage` cap. Existing positions
        /// are NOT re-checked: an over-levered position keeps running and is only refused
        /// when it next tries to OPEN. Nor are stored leverages: a FLAT user whose leverage
        /// is above the new tier-0 cap is refused on every opening fill too (a crossing order
        /// reverts; an opening order that rests is accepted and cancelled at its first touch,
        /// `OrderCancelled` reason 2), and `getSymbolConfig` reports `maxNotionalValue = 0` for
        /// them until `setLeverage` lowers it (a flat user or a CROSSED position may; an open
        /// ISOLATED position cannot lower its leverage, `-4161`, and can only reduce).
        ///
        /// ⚠️ ABI CHANGE (cross P0): `maintMarginRatesPpm` and then `notionalCap` were APPENDED as
        /// parameters, so the SELECTOR moved `0x34364f71` → `0x643093a5`. The old three-argument
        /// call now matches no selector and REVERTS, so the market keeps whatever table it had.
        /// Regenerate the binding, and update every provisioning script that installs tables.
        function setMarginTiers(
            uint64 marketId,
            uint64[] lowerBounds,
            uint32[] maxLeverages,
            uint32[] maintMarginRatesPpm,
            uint64 notionalCap
        ) external;

        /// Select which basis mechanism feeds Price 2 of this market's mark.
        ///
        ///   0 = the 30-second time-weighted window, sampled at the first best-quote change of
        ///       each block-SECOND (each new block timestamp: blocks that share a second share
        ///       one sample), the average clamped to +/-300bps of the index (v44).
        ///       Every market is created on this (the default).
        ///   1 = an oracle-cadence EWMA of `mid - index` (tau 150s, clamped to +/-300bps of the
        ///       index). For markets whose index can come from their own book, where the window
        ///       form's index-velocity bias and 30-second reach are both wrong.
        ///
        /// Both modes share the one +/-300bps bound, against the index the push publishes, so
        /// price2 — and with it every mark a normal push computes — stays within +/-3% of that
        /// index (the mark less up to one tick of flooring).
        ///
        /// Per MARKET, not per selector: an equity market uses the external path on a weekday
        /// and `updateIndexPriceFromBook` at the weekend, and switching basis formula between
        /// them would jump price2 at exactly the handover the index ramp exists to smooth.
        ///
        /// Changing this on a live market is a DISCONTINUITY in price2 — the two mechanisms
        /// carry independent state. Set it at listing time.
        ///
        /// Callable by admin or the market manager.
        function setBasisMode(uint64 marketId, uint8 mode) external;
        /// Read a market's margin-tier table: the three index-aligned arrays `setMarginTiers`
        /// takes, exactly as stored (so they round-trip), followed by three DERIVED arrays that
        /// complete Binance's `leverageBracket` row. Reverts if the market does not exist.
        ///
        ///   lowerBounds                   Binance `notionalFloor`, quote units.
        ///   maxLeverages                  Binance `initialLeverage`.
        ///   maintMarginRatesPpm           the stored column: `0` = derived (see `setMarginTiers`).
        ///   effectiveMaintMarginRatesPpm  Binance `maintMarginRatio`, ppm: the column when set;
        ///                                 a derived `1/(2L)` rounded UP to whole ppm (`3x` →
        ///                                 166667) — the engine itself uses the exact `1/(2L)`.
        ///   cums                          Binance `cum`, the "maintenance amount", quote units:
        ///                                 `cum_0 = 0`, `cum_i = cum_{i-1} + lowerBounds[i] ·
        ///                                 (rate_i − rate_{i-1}) / 1e6` over the effective column,
        ///                                 evaluated exactly and floored once.
        ///   notionalCaps                  Binance `notionalCap`: the next tier's `lowerBounds`;
        ///                                 for the last tier the `notionalCap` `setMarginTiers`
        ///                                 took, or `type(uint64).max` when that is unbounded
        ///                                 — as `getSymbolConfig.maxNotionalValue` reports it.
        ///
        /// ⚠️ `maintMarginRatesPpm` HERE IS THE STORED COLUMN, NOT BINANCE'S `maintMarginRatio`.
        /// It is named after the `setMarginTiers` parameter it round-trips with, so writing back
        /// what was read leaves the table unchanged and a derived tier stays derived. That makes it
        /// `0` for every derived tier, which today means every tier on every devnet market. A
        /// consumer mapping Binance's `maintMarginRatio`, or evaluating `N · MMR − cum`, must bind
        /// to `effectiveMaintMarginRatesPpm`. Reading the stored column as the rate gives MM = 0.
        ///
        /// With these, `maintMargin = notional · effectiveRate / 1e6 − cum` for a notional in
        /// `[lowerBound, notionalCap)` is Binance's formula. The engine enforces its integer slice
        /// form, which is NEVER ABOVE that value: it floors once per band (under one quote unit
        /// per tier reached), and a derived rate is reported rounded up. For an explicit table
        /// with whole-dollar bounds — any Binance table — the rates and `cum` are exact.
        ///
        /// ⚠️ ABI CHANGE (cross P0): the return grew from `(lowerBounds, maxLeverages)` to these
        /// six arrays. The original two are still FIRST, so a decoder that reads only them still
        /// finds them where they were. The selector is unchanged because the input did not move.
        /// Regenerate the binding to see the other four.
        function getMarginTiers(uint64 marketId) external view returns (
            uint64[] lowerBounds,
            uint32[] maxLeverages,
            uint32[] maintMarginRatesPpm,
            uint32[] effectiveMaintMarginRatesPpm,
            uint64[] cums,
            uint64[] notionalCaps
        );

        // ── Leverage ───────────────────────────────────────────────────────
        /// Set the leverage for the caller's position in a market. Bounded by the tier the
        /// position's notional sits in (`-2027` past the table's `notionalCap`). Under an open
        /// position: ISOLATED may only RAISE it (`setLeverage: cannot reduce leverage with open
        /// position`, Binance's `-4161`); CROSSED may move it either way — raising always, lowering
        /// only while the available balance covers the extra initial margin
        /// (`setLeverage: -2028 Leverage is smaller than permitted: insufficient margin balance.`).
        /// Refused on a market whose EFFECTIVE trading status is halted (`setLeverage: market
        /// halted`, "Emergency stop"), also on `setLeverageSigned` — after its signature is spent;
        /// allowed under reduce-only.
        ///
        /// ⚠️ v46 (C): while the market's price is stale (`getPriceStaleness`), leverage cannot be
        /// RAISED there — `setLeverage: market price is stale; leverage cannot be raised` (also on
        /// `setLeverageSigned`, after the burn), checked after the range check; the same or a lower
        /// leverage stays allowed. The next push lifts it.
        function setLeverage(uint64 marketId, uint64 leverage) external;
        /// Set leverage for `account`, authenticated by ed25519 signature.
        /// Message: "perpdex_v1_leverage"(19) || chainId(8) || account(20) || marketId(8) || leverage(8)
        ///          || timestamp(8) || recvWindow(8) || keyId(1)
        /// A signature is single-use and is spent by SUBMISSION, not by success: once this call has
        /// passed the key, recvWindow, expiry, signature and duplicate checks, resubmitting the
        /// same signature reverts with "duplicate signature" EVEN IF this call was then rejected.
        /// To retry, sign again with a LATER second's timestamp.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`):
        /// there is no client id, so the same leverage signed twice within one second is the same
        /// signature — leverage 10, then 3, then 10 again inside one second: the third reverts
        /// "duplicate signature". Wait for the next second, or change `recvWindow`, to sign it
        /// again.
        /// v46 (D): a key whose whitelist excludes `marketId` is refused first after the burn,
        /// `setLeverageSigned: api key not permitted for this market`.
        function setLeverageSigned(
            address account,
            uint64 marketId,
            uint64 leverage,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;
        /// A user's leverage and margin type in one market, together with the largest position the
        /// market's risk table permits AT that leverage. Binance's `/fapi/v1/symbolConfig` row,
        /// less the constants. Reverts if the market does not exist.
        ///
        ///   leverage          the position's `leverage` setting, `1` when unset — the same
        ///                     floored value `getPosition` and every `AccountPosition` row report, so this selector cannot disagree
        ///                     with them about which leverage is in force.
        ///   maxNotionalValue  the largest `|notional|` (quote units, at MARK, the same basis
        ///                     `AccountPosition.notional` reports) the tier table admits while
        ///                     `leverage` is in force: the upper bound of the highest tier whose
        ///                     `maxLeverage` is still `>= leverage`; when that tier is the last
        ///                     one, the table's `notionalCap` (`setMarginTiers`).
        ///                     **`type(uint64).max` MEANS UNBOUNDED** — the last band of an
        ///                     uncapped table, the same value `getMarginTiers.notionalCaps`
        ///                     reports for it. **`0` MEANS NONE**: no tier admits `leverage` at
        ///                     all — a leverage set before `setMarginTiers` lowered tier 0's
        ///                     `maxLeverage` under it (a flat user keeps it too). Every opening
        ///                     FILL is then refused until `setLeverage` brings it back under the
        ///                     cap: a crossing order reverts (`placeOrder: leverage exceeds the
        ///                     margin tier for this position size`; for an ISOLATED position
        ///                     whose stored leverage is so far above the cap — about twice it or
        ///                     more — that its fresh silo is already under maintenance, the
        ///                     maintenance refusal comes first: `placeOrder: open would breach
        ///                     maintenance margin`, K9), and an opening order that
        ///                     RESTS is accepted — it is not judged when it rests — and is
        ///                     cancelled at its first touch (`OrderCancelled` reason 2,
        ///                     MakerInsolvent). `leverage` above still reports the stored value,
        ///                     which is what the chain applies. Every market today ships the
        ///                     single default tier `{0, 3}`, so every market today returns
        ///                     `type(uint64).max` at every legal leverage; the field only becomes
        ///                     informative once `setMarginTiers` installs a real table.
        ///                     ⚠️ ENCODING CHANGE (test review Q13): unbounded was `0`, and a
        ///                     leverage no tier admits had no encoding (it reported a band edge,
        ///                     or `0` = unbounded). Update any reader of this word.
        ///   marginType        the margin type IN FORCE: `0` = CROSSED, `1` = ISOLATED — the
        ///                     same effective value every `AccountPosition` row and
        ///                     `PositionChanged` carry. `0` for a market whose owner never chose
        ///                     (Binance's default, since the cross flip — P3).
        ///                     ⚠️ ABI CHANGE (cross P1): APPENDED as a third return word, after the
        ///                     two existing ones, rather than first as in Binance's JSON — so a
        ///                     decoder reading the old two words still finds them where they were.
        ///
        /// ⚠️ WHY THIS IS A SELECTOR AND NOT `getMarginTiers` PLUS CLIENT ARITHMETIC. The chain
        /// enforces the tier table in ONE direction — given a notional, which leverage is still
        /// allowed (`math::max_leverage_for_notional`, the quantity `setLeverage` and every
        /// per-open guard compare against). `maxNotionalValue` is that table read BACKWARDS, and
        /// nothing in the engine needs the inverse, so a consumer wanting it had to reimplement the
        /// band walk from `getMarginTiers`. That is a second implementation of a rule this engine
        /// enforces, in a language the engine cannot test, and it drifts silently: the failure is a
        /// user shown a position size the chain will refuse (or worse, not shown one it will).
        /// `math::max_notional_for_leverage` is the inversion, it lives next to the forward lookup
        /// it inverts, and this selector is how it gets out.
        ///
        /// ⚠️ NUMBERS ONLY — `isAutoAddMargin` is deliberately ABSENT. Binance's row carries it;
        /// ours would be the constant `false` for every user in every market forever (this venue
        /// has no auto-margin-add), and encoding a constant into a return value spends calldata on
        /// data the caller already has. The `AccountPosition` comment states the same rule for
        /// `symbol` / `positionSide`. A backend serving a Binance-shaped `/symbolConfig` fills it
        /// in itself. (`marginType` was absent on the same grounds until cross P1 made it a real
        /// per-user setting.)
        function getSymbolConfig(address user, uint64 marketId) external view returns (
            uint64 leverage,
            uint64 maxNotionalValue,
            uint8 marginType
        );

        // ── Margin type (cross P1) ─────────────────────────────────────────
        /// Change the caller's margin type in one market — Binance's `POST /fapi/v1/marginType`
        /// ("Change symbol level margin type"). `marginType`: `0` = CROSSED, `1` = ISOLATED; any
        /// other value reverts. The setting lives on the `(user, marketId)` position record and
        /// survives the position going flat, like `leverage`; leverage is left unchanged.
        ///
        /// Refusals, in this order, every one BEFORE any write; the revert string carries Binance's
        /// code where Binance has one (`"setMarginType: -4047 ..."`):
        ///   0. a `marginType` other than 0 / 1 — `setMarginType: invalid marginType`;
        ///   1. unknown market — `setMarginType: unknown market`;
        ///   2. the type already IN FORCE was requested — `-4046 No need to change margin type.`;
        ///   3. any open order of the caller's in the market, a resting book order OR an
        ///      untriggered conditional / trailing stop — `-4047 Margin type cannot be changed if
        ///      there exists open orders.` Counting conditional orders is OUR conservative reading;
        ///      Binance does not say. A position-bound conditional (closePosition, a trailing stop,
        ///      a TP/SL leg) is cancelled when its position closes; one that match did not reach
        ///      (see `placeAlgoOrder`) still lists in `getOpenAlgoOrders` and counts — cancel it
        ///      first;
        ///   4. a non-zero position in the market — `-4048 Margin type cannot be changed if there
        ///      exists position.`;
        ///   5. the account is being liquidated — `-2023 User in liquidation mode now.` (its
        ///      liquidation flag, set and cleared by cross liquidation, P3 — between
        ///      `CrossLiquidationStarted` and `CrossLiquidationEnded`).
        /// Between 1 and 2 (1b): a market whose EFFECTIVE trading status is halted —
        /// `setMarginType: market halted` ("Emergency stop"); a reduce-only market allows the call.
        /// "In force" in 2 is the EFFECTIVE type `getSymbolConfig` reports: CROSSED for a market
        /// the caller never switched (Binance's default, since the cross flip — P3), so the first
        /// call a new user makes to go isolated is `setMarginType(marketId, 1)`, and
        /// `setMarginType(marketId, 0)` is `-4046` until then. (Before the flip a sixth refusal,
        /// `setMarginType: CROSSED margin is not enabled yet`, refused every CROSSED request after
        /// 3–5; the build no longer reaches it.)
        ///
        /// Success writes only the position record's type byte and emits `MarginTypeChanged`. It
        /// emits NO `AccountBalanceChanged`: with no position and no order in the market, no
        /// balance any snapshot carries can move (the same reason `setLeverage` emits none).
        /// Allowed through `asSubAccount`.
        function setMarginType(uint64 marketId, uint8 marginType) external;
        /// `setMarginType` for `account`, authenticated by ed25519 signature.
        /// Message: "perpdex_v1_margintype"(21) || chainId(8) || account(20) || marketId(8)
        ///          || marginType(1) || timestamp(8) || recvWindow(8) || keyId(1)
        /// Refused BEFORE the signature is spent: undecodable calldata, refusal 0, an unregistered
        /// api key, recvWindow / expiry / signature failures, an already-spent signature. Every
        /// other refusal — 1 (unknown market), 1b (market halted), 2–5 and the gate, in the same
        /// order and with the same strings as `setMarginType` — comes AFTER the burn: each reads
        /// stored state that can change under the same message (`addMarket` lists a market, a
        /// halt is lifted, the owner's last order or position goes away), and a refused signature
        /// must not stay replayable until it does.
        /// ⚠️ BEHAVIOUR CHANGE (TS-3b): refusal 1 used to come before the burn.
        /// A signature is single-use and is spent by SUBMISSION, not by success: once this call has
        /// passed the key, recvWindow, expiry, signature and duplicate checks, resubmitting the
        /// same signature reverts with "duplicate signature" EVEN IF this call was then rejected.
        /// To retry, sign again with a LATER second's timestamp.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`):
        /// there is no client id, so the same type signed twice within one second is the same
        /// signature — ISOLATED, then CROSSED, then ISOLATED again inside one second: the third
        /// reverts "duplicate signature". Wait for the next second, or change `recvWindow`, to sign
        /// it again.
        /// v46 (D): a key whose whitelist excludes `marketId` is refused first after the burn,
        /// `setMarginTypeSigned: api key not permitted for this market`.
        function setMarginTypeSigned(
            address account,
            uint64 marketId,
            uint8 marginType,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;

        // ── Trading ────────────────────────────────────────────────────────
        /// Place a limit or market order.
        /// side:      0 = Buy, 1 = Sell
        /// orderType: 0 = Limit, 1 = Market
        /// tif:       0 = GTC, 1 = IOC, 2 = FOK, 3 = PostOnly
        ///
        /// Only SIX of the eight `(orderType, tif)` pairs are products, and the engine holds them
        /// as ONE value internally (`types::OrderKind`):
        ///   * LIMIT takes all four TIFs.
        ///   * MARKET is *inherently* immediate-or-cancel, bounded by the market's price band. It
        ///     accepts `tif = 0` (GTC — the unset placeholder; Binance's own spot response echoes
        ///     this on a market order) or `tif = 1` (IOC, the explicit spelling), and both mean the
        ///     same thing: match from the best price inward, discard any remainder, never rest.
        ///   * MARKET + FOK (2) and MARKET + PostOnly (3) are REJECTED — neither names a product
        ///     that exists. Reverts with `placeOrder: tif not allowed for market order`.
        /// A market order always reports `tif = 1` (IOC) in `OrderPlaced`, whichever of the two
        /// accepted bytes was sent.
        ///
        /// PLACEMENT ENTRYPOINT, in the rules below: `placeOrder`, `placeOrderWithTpsl`, their signed
        /// forms, the items of a batch, the new orders of `modifyOrders(+Signed)`, and an order that
        /// `modifyOrder(+Signed)` moves (v47; the slots it held are free for itself). The direct
        /// ones also through `asSubAccount`.
        ///
        /// Open-order cap: a user may hold at most `MAX_OPEN_ORDERS_PER_MARKET` (200) open orders
        /// per market — resting orders on BOTH sides plus untriggered conditional orders (Binance's
        /// `MAX_NUM_ORDERS`). An order that can rest (GTC, PostOnly) is refused at the cap with
        /// `placeOrder: max open orders reached`, judged on the count BEFORE it matches, so at the
        /// cap even a GTC that would have filled completely is refused. IOC, FOK and market orders
        /// are never refused by it (a user at the cap can always close), and nothing already open
        /// is cancelled by it. v47: a TP/SL trigger on an open entry (`placeOrderWithTpsl`) counts
        /// as the conditional order it may become.
        /// clientOrderId: optional caller-assigned tracking ID; pass bytes16(0) if unused.
        ///   Emitted in events but not stored or validated on-chain.
        /// Returns a unique order ID.
        /// flags: bitfield of per-order modifiers. Unknown bits are REJECTED rather than ignored,
        ///   so a caller that sets a bit this build does not implement finds out immediately
        ///   instead of silently getting a plain order.
        ///     bit 0  reduceOnly — the order may only REDUCE the caller's position in this market.
        ///            Admission is gated on the whole prefix of the caller's same-side book ahead
        ///            of this order (normal AND reduce-only, since both consume the position when
        ///            they fill) plus this order's own quantity fitting inside |position|, and the
        ///            request is SILENTLY TRUNCATED to whatever fits — `quantity` is a request, not
        ///            a promise. Read the accepted size from `OrderPlaced.quantity`, which fires on
        ///            every accepted order; `OrderRested` only fires when a remainder rests, so an
        ///            IOC or a fully-filled order has no `OrderRested` to read.
        ///            A MARKET, IOC or FOK order has no place in that queue — it fills before
        ///            everything resting — so it is bounded by |position| alone, and the resting
        ///            reduce-only orders it leaves over-committed are evicted after the fill
        ///            (farthest from the touch first; at one price, the first to arrive there). That
        ///            makes a reduce-only MARKET order with `|position| ≤ quantity ≤ maxQuantity`
        ///            the ONE-SHOT CLOSE: it is accepted and truncated to |position| (floored to
        ///            `stepSize`) — Binance's own recipe; there is no separate close selector.
        ///            `maxQuantity` is checked first, on the quantity as sent, so a position above
        ///            `maxQuantity` takes one such order per `maxQuantity`.
        ///            Reduce-only cap: an account may hold at most 10 reduce-only orders RESTING
        ///            per market, counting in the same budget its untriggered limit conditionals
        ///            with tif GTC / PostOnly (see `placeAlgoOrder` tif). A reduce-only order whose
        ///            remainder would rest as the 11th is refused whole and write-clean — its fills
        ///            do not happen either — with `placeOrder: too many reduce-only orders (at most
        ///            10 resting per market); cancel one first` (batch reason 255), on every
        ///            placement entrypoint (through `asSubAccount` the count is the sub-account's
        ///            own). The count is taken before the order matches. An order that never rests
        ///            is never refused: IOC, FOK, market, a GTC that fills completely, a GTC whose
        ///            remainder expires (self-trade prevention, the maker-touch cap). Nothing
        ///            already open is cancelled by it, and a triggered conditional is never refused
        ///            by it.
        ///     bits 3:2  self-trade-prevention mode, an ENUM (not two independent bits):
        ///                 00 EXPIRE_MAKER (the default — `flags = 0` means this)
        ///                 01 EXPIRE_TAKER
        ///                 10 EXPIRE_BOTH
        ///                 11 reserved — REJECTED with `placeOrder: invalid self-trade prevention
        ///                    mode` (batch reason 34); never a "no STP" mode
        ///               Decoded, validated, stored on the order and echoed by `OrderPlaced`,
        ///               `OrderRested`, `getOrder` and `getOpenOrders`. One encoding per mode, so
        ///               every echo equals the byte that was sent.
        ///     bit 1, bits 4-7  reserved; must be 0.
        ///
        /// Self-trade prevention (STP). When the walk meets a resting order of the SAME ADDRESS
        /// (a sub-account is a different address: it trades with its master as usual), the
        /// TAKER's mode decides — a resting order's own mode and kind are never read, so a resting
        /// PostOnly is cancelled like any other. The check is per resting ORDER in FIFO: an order
        /// of someone else queued ahead of the caller's own at the same price fills first.
        ///   * EXPIRE_MAKER: the resting order is cancelled for its WHOLE remaining quantity
        ///     (`OrderCancelled` reason 9) and the walk goes on; the taker's quantity is untouched.
        ///   * EXPIRE_TAKER: the walk STOPS. Fills before it stand; the remainder EXPIRES
        ///     (`OrderExpired` reason 9) — a GTC included, which then never rests — and the
        ///     resting order keeps its place.
        ///   * EXPIRE_BOTH: the resting order is cancelled (reason 9), then the walk stops and the
        ///     remainder expires (reason 9).
        /// It applies to GTC, IOC and market takers (and to a fired conditional, which inherits
        /// the mode). It does NOT apply to FOK — a FOK still trades with its owner's own orders
        /// (Binance: "STP won't take effect"; it is the only way left to self-trade) — nor to
        /// PostOnly, which is refused (`PostOnly order would match`) when it would cross any order,
        /// its owner's included. An IOC / market remainder that ran out of book after STP cancels
        /// expires with reason 0, not 9: STP did not stop it. A blocked match prints nothing — no
        /// `Trade`, fee, last-traded price or trade id — and a user whose only part in it is a
        /// cancelled order gets no `ORDER`-reason `AccountBalanceChanged` (Binance: cancelled
        /// orders push no `ACCOUNT_UPDATE`). A funding payment realised when the walk first touches
        /// that user still publishes its own `FundingSettled` group, including its `FUNDING_FEE`
        /// `AccountBalanceChanged`.
        /// Maker-touch cap (Q1). One placement's walk may touch at most 64 LIVE resting orders —
        /// every fill, STP cancel or stop, and protocol cancel of a maker it meets (K9, a maker in
        /// liquidation) counts once; an id of an order already gone does not. At the 65th:
        ///   * GTC and FOK are REFUSED whole, write-clean: `placeOrder: order would match more than
        ///     64 resting orders; split it into smaller orders` (batch reason 255). A GTC that
        ///     needs exactly 64 is not affected.
        ///   * IOC and market orders keep the fills up to the cap; the remainder EXPIRES
        ///     (`OrderExpired` reason 0), and the 65th order keeps its place.
        /// A fired conditional order is covered in `placeAlgoOrder`, a batch in
        /// `batchPlaceOrders`; a liquidation close is exempt. The cap also bounds STP cancels.
        /// It counts walk touches only: the reduce-only evictions that run after the fill (see
        /// bit 0) are not counted. They are bounded by the reduce-only cap instead: at most 10 per
        /// account whose position the walk changed.
        /// The pre-walk affordability filter judges the FULL size, so when it applies (only when
        /// the order reduces no position and the caller has no resting order on its own side) an
        /// EXPIRE_TAKER / EXPIRE_BOTH order the caller could not afford to rest in full is refused
        /// even though its remainder would only expire. Otherwise only the fills before the stop
        /// are margin-checked, and the remainder expires.
        /// While the caller's account is in liquidation (its liquidation flag, set and cleared by
        /// cross liquidation) only a reduce-only order is accepted; any other is refused
        /// `placeOrder: -2023 User in liquidation mode now. …` (batch reason 35), on every
        /// placement entrypoint. Of the account's RESTING orders meanwhile, one that can open is
        /// cancelled when the walk meets it (`OrderCancelled` reason 3) and the walk goes on, while
        /// a reduce-only / closePosition one FILLS (R1 — it can only shrink the position, which is
        /// what the liquidation wants): so a reduce-only GTC placed while flagged rests and fills
        /// like any other.
        ///
        /// Trading status ("Emergency stop"), from the market's EFFECTIVE status, before any write
        /// and on every placement entrypoint (on a signed one after its signature is spent):
        ///   * halted: every order is refused, the reduce-only one included — `placeOrder: market
        ///     halted` (batch reason 17);
        ///   * reduce-only: an order WITHOUT the reduce-only flag (bit 0) is refused —
        ///     `placeOrder: market is reduce-only; only reduce-only orders are accepted` (batch
        ///     reason 36). The flag decides, not the order's effect: a plain order that would only
        ///     reduce is refused too.
        /// Orders already resting are left alone by either status.
        /// ⚠️ ABI CHANGE (emergency stop): the halted text was `placeOrder: market not active`
        /// (batch reason 17, then `MarketNotActive`); reason 36 is new.
        ///
        /// ⚠️ v44 (V4) Minimum notional: an order WITHOUT the reduce-only flag (bit 0) worth less
        /// than the market's minimum (`getMarketMinNotional`; 10 USDC on a new market, `0` = none)
        /// is refused `placeOrder: notional below minimum` (batch reason 37), before any write, on
        /// every placement entrypoint (on a signed one after its signature is spent). The order is
        /// valued on its WHOLE submitted quantity at the LESS aggressive of its limit and the
        /// current mark — a buy at `min(price, mark)`, a sell at `max(price, mark)`, a MARKET order
        /// at the mark (its `price` is ignored) — capped at `maxPrice`, rounded down, and passes at
        /// exactly the minimum. So the verdict of a market order or a crossing limit depends on the
        /// mark when the order executes. A reduce-only order is exempt, and so is every fired
        /// conditional (stop / take-profit / closePosition / trailing — all placed reduce-only); a
        /// plain order that would only close is NOT, so a client closing dust sets the flag.
        /// Checked once: a remainder left after a partial fill, and a resting order, are not
        /// re-checked, and a change of the minimum touches neither; `modifyOrder` (v47) checks an
        /// order it moves again, on its new total. It is the last validation step: an order also
        /// below `minQuantity` reports that (reason 21), and a too-small order from an account in
        /// liquidation reports this (37), not `-2023` (35).
        ///
        /// Margin refusals. ISOLATED: `placeOrder: insufficient perp wallet for margin` (batch
        /// reason 29) and `placeOrder: open would breach maintenance margin` (K9, 30).
        /// ⚠️ ABI CHANGE (cross P2) — on a position CROSSED in force (or an account holding one),
        /// all with Binance's `-2019`:
        ///   * `placeOrder: -2019 Margin is insufficient. The available balance does not cover the
        ///     order` (29): the available balance (`getAccount.availableBalance`, cross unrealised
        ///     PnL included) does not cover a cross OPEN's initial margin plus fee, or a cross
        ///     order's resting cost — its `openOrderInitialMargin` delta PLUS its Open Loss
        ///     (Binance F8: for its opening part, `qty × (limit − mark)` on a buy above the mark,
        ///     `qty × (mark − limit)` on a sell below it, at the mark at placement);
        ///   * `placeOrder: -2019 Margin is insufficient. The open would leave the cross margin
        ///     balance below the cross maintenance margin` (30): an opening TAKER fill of an
        ///     account with cross exposure must leave `crossMarginBalance ≥ totalCrossMaintMargin`
        ///     — and (cross P3, R2: J1 at rest) so must an order that can open and would REST, its
        ///     Open Loss included (`crossMarginBalance − OpenLoss ≥ totalCrossMaintMargin` after
        ///     it), isolated orders of such an account included; a reduce-only one never is;
        ///   * `placeOrder: -2019 Margin is insufficient. An ISOLATED position is funded from the
        ///     wallet balance, never from cross unrealized profit` (29): an isolated open's margin
        ///     must be in the wallet itself.
        /// A pure REDUCE of a CROSSED position — or of any position of an account that still holds
        /// cross exposure — is never margin-refused: its fee comes out of the cross wallet, which
        /// may go negative (the account is judged on `crossMarginBalance`).
        ///
        /// Position-size refusals (batch reason 255), both margin types, on the position an OPEN
        /// would leave:
        ///   * `placeOrder: -2027 position exceeds the market's maximum notional`: past the margin
        ///     tier table's `notionalCap` (`setMarginTiers`), or worth more than `int64` max quote
        ///     units at `max(maxPrice, mark)` — the market's position bound, which keeps every
        ///     valuation of a position representable (see `updateMarket`);
        ///   * `placeOrder: leverage exceeds the margin tier for this position size`: that
        ///     notional's tier caps leverage below the account's leverage for the market (as after
        ///     a `setMarginTiers` that lowered it — `getSymbolConfig` then reports
        ///     `maxNotionalValue = 0` for a flat account).
        /// Both judge an opening FILL, at the mark: a taker's opening fill reverts the whole order;
        /// a maker's is refused, and its order cancelled when the walk meets it (`OrderCancelled`
        /// reason 2, MakerInsolvent), and the walk goes on. An order is NOT judged when it rests:
        /// an opening order its fill would refuse is accepted, rests, and is cancelled at its first
        /// touch (reason 2). (A rest-time check is a TODO, to be designed with multi-tier leverage
        /// tables.) A pure reduce, and a reduce-only order, is never refused by either; an order
        /// that would flip the position is judged on the side it opens.
        ///
        /// ⚠️ v46 (C) — the stale-price guard (`getPriceStaleness`): a market's price is STALE
        /// when its oracle never pushed, or the block is more than `STALE_PRICE_INTERVALS` (5) ×
        /// `priceUpdateInterval` past its mark's window. Every placement entrypoint refuses an order
        /// WITHOUT the reduce-only flag:
        ///   * `placeOrder: market price is stale; only reduce-only orders are accepted` (batch
        ///     reason 38): on a stale market. After the market status (17 / 36) and the side /
        ///     orderType / tif / pair checks, before the size, price and minimum-notional ones;
        ///   * `placeOrder: a cross market's price is stale; only reduce-only orders are accepted`
        ///     (reason 40): on ANY market, cross or isolated, while the account holds a CROSSED
        ///     position or book orders on a stale market that is not HALTED (a market holding only
        ///     its conditional orders does not count). After `-2023` (35).
        /// For these two refusals only, an order without the flag counts as reducing when it is
        /// IOC, FOK or a market order, on the closing side of the position, for at most its size:
        /// such a close passes. A GTC or PostOnly order without the flag does not. Resting orders
        /// are untouched and can still be filled. It is not a status: the next accepted push lifts
        /// it.
        function placeOrder(uint64 marketId, uint8 side, uint64 price, uint64 quantity, uint8 orderType, uint8 tif, bytes16 clientOrderId, uint8 flags) external returns (bytes32 orderId);
        /// ⚠️ ABI CHANGE (v47): NEW. `placeOrder` for an entry that carries a take-profit trigger, a
        /// stop-loss trigger or both, the OKX way. The first eight arguments, the returned id and
        /// every rule and refusal are `placeOrder`'s.
        ///
        /// tpTriggerPrice / slTriggerPrice: MARK prices; 0 = that one is absent. The accepted order
        ///   emits `OrderPlaced`, then `OrderTpslAttached`.
        ///
        /// While the entry is open, its TP/SL are only data on it (`getOrderTpsl`): no conditional
        /// order exists, not even for a part already filled. When it ends — filled, cancelled or
        /// expired, in this call or in anybody's later one — one `OrderTpslResolved` says what
        /// became of them. If something the entry opened is still open, the engine creates one
        /// conditional order, a LEG, per trigger: reduce-only, the closing side,
        /// TAKE_PROFIT_MARKET / STOP_MARKET, the entry's self-trade-prevention mode, for
        /// `min(what the entry opened, |position|)`. A fill that only closes an opposite position
        /// opens nothing, and what an entry opened into a position that has ended since does not
        /// count. Legs are created whatever the market's status and even if the mark already
        /// satisfies the trigger: the next sweep fires those.
        ///
        /// Leg ids are `h = keccak256(orderId(32) || 0x01)` with the top bit of byte 0 cleared (the
        /// take-profit) or set (the stop-loss), so they are known as soon as the order's id is.
        ///
        /// A leg behaves like a conditional placed with `placeAlgoOrder`, plus:
        ///   * one cancels the other: what one leg closes, the other no longer protects. It is cut
        ///     to the rest (`AlgoOrderReduced`), or cancelled when nothing is left
        ///     (`AlgoOrderCancelled` reason 14). Cancelling one leg by hand leaves the other;
        ///   * a leg ends with the position, like a closePosition order: the match that closes or
        ///     flips it cancels both legs (reason 11), within the per-match limit that
        ///     `placeAlgoOrder` describes, with what becomes of a leg it did not reach.
        ///
        /// `cancelAllOrders(+Signed)`, the cancel-all of a liquidation or of ADL, and
        /// `cancelMarketOrders` drop the TP/SL of the entries they remove and create no legs: they
        /// cancel the conditional orders as well. (An entry of an account in liquidation that a taker
        /// meets in the book is cancelled with the same reason 3, but its legs are created.)
        /// `modifyOrder` changes, adds or removes the TP/SL of an open entry, and keeps them when it
        /// moves one.
        ///
        /// Checked before anything is written. After `placeOrder`'s checks of the market status, the
        /// market's stale price, the size, the price and the minimum notional, and `-2023`; before
        /// the stale cross market, the market cap and the match:
        ///   1. `placeOrderWithTpsl: a take-profit or stop-loss trigger is required`;
        ///   2. `placeOrderWithTpsl: a reduce-only order cannot carry TP/SL`;
        ///   3. for each trigger sent, the take-profit first: `placeOrderWithTpsl: tpTriggerPrice
        ///      must be a multiple of tickSize`, `placeOrderWithTpsl: tpTriggerPrice exceeds
        ///      maxPrice` (`slTriggerPrice` for the stop-loss);
        ///   4. the side, strictly. For a BUY: `placeOrderWithTpsl: take-profit trigger must be
        ///      above the order price` (limit orders), `placeOrderWithTpsl: take-profit trigger
        ///      must be above the mark price` (only an order that can fill at once: a market order,
        ///      or a limit order other than PostOnly that reaches the best ask),
        ///      `placeOrderWithTpsl: stop-loss trigger must be below the order price` (limit
        ///      orders), `placeOrderWithTpsl: stop-loss trigger must be below the mark price`
        ///      (always). A SELL is the mirror image, `above` and `below` exchanged. A resting
        ///      order's take-profit may lie between its price and the mark; if the mark is still
        ///      past it when the entry ends, the next sweep fires it.
        /// In the place of the open-order cap, for EVERY order kind:
        ///   5. `placeOrderWithTpsl: too many open conditional orders in this market` (32, the
        ///      triggers of all open entries included), then `placeOrder: max open orders reached`
        ///      (200, this order and its triggers included). Legs are created where nothing can be
        ///      refused, so their room is taken here: at most 16 open entries with both triggers
        ///      per account and market.
        /// The TP/SL cost no margin and no fee. Allowed through `asSubAccount`. The items of a batch
        /// and of `modifyOrders` carry no TP/SL.
        function placeOrderWithTpsl(
            uint64 marketId, uint8 side, uint64 price, uint64 quantity, uint8 orderType, uint8 tif,
            bytes16 clientOrderId, uint8 flags, uint64 tpTriggerPrice, uint64 slTriggerPrice
        ) external returns (bytes32 orderId);
        /// Cancel an open order (caller must be the owner).
        /// marketId is accepted for ABI compatibility but ignored — orders are looked up globally by orderId.
        /// The id of an UNTRIGGERED conditional order is refused (`order not cancellable`, also in
        /// `cancelOrderSigned` and as a `batchCancelOrders` item): it is not in the book — cancel it
        /// with `cancelAlgoOrder`. Once it has triggered, its id names an ordinary order and this
        /// cancels it.
        /// v47: cancelling an entry with TP/SL creates its legs for what it opened, as every end of
        /// it does (`placeOrderWithTpsl`), on every cancel selector but `cancelAllOrders(+Signed)`
        /// and `cancelMarketOrders`.
        /// To move an order, `modifyOrder` (v47); to get out of the way for certain, this: a refused
        /// modify leaves the order in the book, where it can still fill at its old price.
        function cancelOrder(bytes32 orderId, uint64 marketId) external;
        /// Cancel up to MAX_BATCH_CANCEL (256) open orders in one call (caller must be the owner of each).
        ///
        /// Each id is attempted in calldata order. A per-item reject decided BEFORE the item writes
        /// (not found / not owner / not cancellable / unknown market) is a tag-0 record and does NOT
        /// undo the items before it: the batch continues. An item that fails AFTER it started
        /// writing — an engine fault (an invariant, an overflow), never a market condition —
        /// reverts the WHOLE transaction (T4) with `Error("batch item {k}: <the item's error>")`
        /// (`k` 0-based; an `[INVARIANT] ` prefix stays first), with no statuses and no logs.
        ///
        /// `statuses` = N concatenated 34-byte records, index-aligned to `orderIds`:
        ///   byte 0     tag       0 = Rejected, 1 = Accepted (cancelled)
        ///                        (3 / 4 were Aborted / NotAttempted until T4; retired, never reused)
        ///   bytes 1..33 orderId  the input id, echoed
        ///   byte 33    reason    numeric reason code; 0 when accepted
        /// Reason codes are NUMERIC (never strings) — see `PerpBatchReason` in `crate::batch`.
        ///
        /// Gas: BASE_BATCH + N * cancelOrder-cost, charged up front from the pre-decode array length.
        /// Reverts as a whole (zero writes) for: bad calldata, N == 0, N > 256, insufficient gas, and
        /// an item that fails after writing (above).
        function batchCancelOrders(bytes32[] orderIds) external returns (bytes statuses);
        /// ⚠️ ABI CHANGE (v44, V5a): NEW. Cancel ALL of the caller's open orders in `marketId`:
        /// its resting book orders on both sides AND every untriggered conditional (algo) order
        /// it holds there — STOP / TAKE_PROFIT (market and limit), closePosition, and trailing
        /// stops pending, activated or re-armed. Returns how many of each it cancelled.
        /// Every order emits the usual `OrderCancelled` / `AlgoOrderCancelled` with reason 0
        /// (User), in a fixed order: the buys, then the sells (each in the account's stored
        /// order), then the conditionals. No summary event, and no `AccountBalanceChanged`: no
        /// money moves — the available balance rises as the derived open-order requirement falls.
        /// Nothing to cancel returns `(0, 0)` and writes nothing.
        /// v47: an entry with TP/SL (`placeOrderWithTpsl`) loses them with everything else, whatever
        /// it had filled: `OrderTpslResolved` outcome 3 follows its `OrderCancelled`, no leg is
        /// created, and the counts say nothing about it.
        /// Allowed under every trading status (normal, reduce-only, halted, the global halt),
        /// under the withdrawal pause, and while the account is being liquidated: a cancel is
        /// always allowed. Allowed through `asSubAccount` (the sub's own orders only); a contract
        /// cancels its own orders by CALL. At most 200 removals (`MAX_OPEN_ORDERS_PER_MARKET`
        /// counts book and conditional orders together), at a flat 200_000 gas.
        /// Reverts, nothing written: `cancelAllOrders: invalid calldata`,
        /// `cancelAllOrders: unknown market`.
        function cancelAllOrders(uint64 marketId) external returns (uint32 cancelledOrders, uint32 cancelledAlgoOrders);
        /// One order of a batch placement — the same eight arguments `placeOrder` takes. All fields
        /// are STATIC, so `PlaceItem[]` encodes as an offset word, a length word, then N * 256
        /// bytes inline (8 words per item, no per-element offset table).
        /// That fixed stride is what makes the pre-decode length bound in `BatchArrayLayout` sound.
        struct PlaceItem {
            uint64  marketId;
            uint8   side;       // 0 = Buy, 1 = Sell
            uint64  price;      // ignored for Market orders
            uint64  quantity;
            uint8   orderType;  // 0 = Limit, 1 = Market
            uint8   tif;        // 0 = GTC, 1 = IOC, 2 = FOK, 3 = PostOnly
                                // Market accepts only 0/1 — see `placeOrder` for the legal matrix
            bytes16 clientOrderId;
            uint8   flags;      // see `placeOrder` (bit 0 reduceOnly, bits 3:2 STP mode); unknown
                                // bits / the reserved STP mode are rejected per item
    }
        /// Place up to MAX_BATCH_PLACE (64) orders in one call, on behalf of the caller.
        ///
        /// Items run in strict calldata order. A per-item reject decided BEFORE the item writes
        /// (unknown market, a halted market (reason 17), a non-reduce-only item on a reduce-only
        /// market (reason 36), bad side/orderType/tif, an illegal
        /// (orderType, tif) pair, qty or price
        /// out of range, a non-reduce-only item below the market's minimum notional (reason 37,
        /// v44; every item is valued against the same mark — nothing in a batch moves it), the
        /// open-order cap (counting the items before it that rested), the
        /// reduce-only cap (likewise; reason 255 — see `placeOrder` flags bit 0), PostOnly
        /// would cross, FOK unfillable, insufficient margin, K9
        /// open-into-insolvency, and — cross P2 — the cross margin refusals listed on `placeOrder`
        /// (reasons 29 / 30) and `-2023` for an account in liquidation (reason 35), and — v46
        /// (C) — the stale-price refusals of `placeOrder`, reason 38 (the item's market) and 40 (a
        /// stale cross market of the account, re-judged per item: an earlier item that closes it
        /// lets the later ones pass)) is a tag-0
        /// record and does NOT undo the items before it: the batch continues. A rejected item is
        /// write-clean AND log-clean — it emits no `OrderPlaced`. An item that fails AFTER it
        /// started writing — an engine fault (an invariant, an overflow, a post-write failure),
        /// never a market condition — reverts the WHOLE transaction (T4) with
        /// `Error("batch item {k}: <the item's error>")` (`k` 0-based; an `[INVARIANT] ` prefix
        /// stays first), with no statuses and no logs: the earlier items' fills and orders are
        /// undone too.
        ///
        /// Items execute in order, and each matches the book **as left by the previous item**: a
        /// later item is the TAKER against earlier ones, exactly as if the items were separate
        /// transactions in that order. So self-trade prevention applies inside a batch too — under
        /// the default EXPIRE_MAKER a later GTC / IOC / market item that crosses an earlier item's
        /// resting order CANCELS it (`OrderCancelled` reason 9) — a FOK item still self-fills, and
        /// a PostOnly item is rejected. ⚠️ This is stricter than Binance, which does not promise
        /// any matching order within a batch ("processed concurrently"); do not port a strategy
        /// that relies on Binance batch semantics here, or vice versa.
        ///
        /// Maker-touch cap (Q1, see `placeOrder`): each item has the 64-order cap, and the items
        /// together may touch at most 256 resting orders. An item gets `min(64, what is left)`, and
        /// EVERY item uses up what its walk touched — a rejected one too (the cap's own refusal, an
        /// unfillable FOK, an insufficient-margin refusal after the walk). When the batch total is
        /// what stops it, a GTC / FOK item is refused with `placeOrder: batch would match more than
        /// 256 resting orders in total; split the batch` (reason 255) and an IOC / market item
        /// fills what is left and expires the rest (reason 0); an item that crosses nothing is
        /// unaffected.
        ///
        /// `statuses` = N concatenated 34-byte records, index-aligned to `orders`:
        ///   byte 0      tag      1 = Accepted (rests: Open/PartiallyFilled),
        ///                        2 = Accepted and terminal (fully Filled, or a remainder that
        ///                            Expired — an IOC / market remainder, or any order self-trade
        ///                            prevention STOPPED, a GTC included; `OrderExpired.reason`
        ///                            tells which — no resting record is left),
        ///                        0 = Rejected
        ///                        (3 / 4 were Aborted / NotAttempted until T4; retired, never
        ///                        reused)
        ///   bytes 1..33 orderId  tags 1/2: the id the order was placed under; ZERO for tag 0 (a
        ///                        rejected item consumed no id, so none exists)
        ///   byte 33     reason   numeric reason code; 0 when accepted
        /// Reason codes are NUMERIC (never strings) — see `PerpBatchReason` in `crate::batch`;
        /// place-path rejects occupy the 16..=63 band. `statuses` is the outcome AT THE TIME the item
        /// ran: the taker wallet-cover path, or a later item's self-trade prevention, can cancel an
        /// order an earlier item just rested (its tag stays 1), and the logs (`Trade` /
        /// `OrderCancelled` / `PositionChanged`) are the authority on final state.
        ///
        /// orderId derivation is the SAME per-user nonce chain `placeOrder` uses —
        /// keccak256(account || nonce) — and the nonce advances by exactly the number of accepted
        /// items. A rejected item consumes nothing; a whole revert leaves the nonce untouched.
        ///
        /// An item refused for an arithmetic overflow (its reason text `arithmetic overflow (…)`,
        /// T2) reports reason 253 (`ArithmeticGuard`). ⚠️ BEHAVIOUR CHANGE (T2): the former
        /// `… exceeds u64` texts (math: value / trading fee / assuming price / position initial
        /// margin / initial margin / entry price / bankruptcy price, and the getAccount*
        /// narrowing) reported 255 (`Other`).
        /// A rest that would overtake reduce-only orders whose transient pre-eviction aggregate
        /// passes `u64` is one such per-item 253 (T2, RS11): it used to revert the whole batch.
        ///
        /// Gas: BASE_BATCH + N * placeOrder-cost, charged up front from the pre-decode array length.
        /// Reverts as a whole (zero writes) for: bad calldata, N == 0, N > 64, insufficient gas, and
        /// an item that fails after writing (above).
        function batchPlaceOrders(PlaceItem[] orders) external returns (bytes statuses);
        /// ⚠️ ABI CHANGE (v46, B): NEW. "Modify orders", Binance-style: ONE call cancels up to
        /// MAX_BATCH_CANCEL (256) of the caller's book orders, THEN places up to MAX_BATCH_PLACE
        /// (64) new orders, in that order, with nothing else in between. A new order is an
        /// ordinary order with its OWN quantity (the size to place now — not Binance's total
        /// including what already filled, which is what `modifyOrder` takes): it gets a NEW order
        /// id and joins the back of its level's queue, so queue priority is lost, as on Binance.
        /// Either list may be empty, not both. A target may be in any market and the new orders in
        /// any markets: nothing ties a new order to a cancelled one (reuse the old `clientOrderId`
        /// to keep a link).
        ///
        /// `mode` (`MODIFY_MODE_*`, after this block):
        ///   0 = STOP_ON_FAILURE — if any target is not one of the caller's live BOOK orders
        ///       (unknown, already filled, cancelled or expired, another account's, an untriggered
        ///       conditional's id, a market gone, or listed twice) or any new order fails a
        ///       static check — its market, the market's trading status, its side / orderType /
        ///       tif and their pair, quantity, price, step and tick, the minimum notional, `-2023`
        ///       for an account in liquidation — the call reverts and NOTHING is cancelled or
        ///       placed: `modifyOrders: cancel item {k}: <cancelOrder text>`, `modifyOrders:
        ///       cancel item {k}: duplicate order id` or `modifyOrders: order item {k}: <placeOrder
        ///       text>` (`k` 0-based in its own list; the first failure in calldata order, cancels
        ///       first). Use it for a one-order "move my order": when the original has just
        ///       filled, its replacement must not be placed.
        ///   1 = ALLOW_FAILURE — a target that is gone is a tag-0 cancel record (reasons 1–4) and
        ///       the new orders are placed anyway, each judged on its own. Use it to re-quote a
        ///       ladder.
        ///   Any other value reverts `modifyOrders: invalid mode`.
        /// In BOTH modes a new order refused by the market itself — PostOnly would cross (27), FOK
        /// unfillable (28), margin (29 / 30), the open-order cap (33), the reduce-only cap and
        /// admission, the maker-touch caps — is a tag-0 place record and the cancels STAND: those
        /// verdicts depend on the book and on the cancels just made, so no pre-check can promise
        /// them.
        ///
        /// The cancels run first and release before any new order runs: the margin they free (in
        /// every market of the account) and the per-market order slots they free are available to
        /// the new orders. A new order that crosses the caller's REMAINING orders meets self-trade
        /// prevention as in a batch (reason 9 under EXPIRE_MAKER); a cancelled order is gone and
        /// cannot meet it. Every rule of `batchPlaceOrders` applies to each new order, and the new
        /// orders share its 256-order maker-touch budget. Market orders, IOC, FOK, PostOnly, GTC
        /// and reduce-only are all allowed as new orders; conditional (algo) orders are neither
        /// cancelled nor placed here (`cancelAlgoOrder` + `placeAlgoOrder`), but a TRIGGERED
        /// conditional's child is an ordinary order and can be a target.
        /// v47: an entry with TP/SL (`placeOrderWithTpsl`) can be a target, and that is a cancel:
        /// what it had opened gets its legs, and the new orders never carry TP/SL. `modifyOrder`
        /// moves ONE order and keeps its TP/SL, its id and what it has filled; it also leaves the
        /// order in the book when its new terms are refused.
        ///
        /// Returns two blobs, each the batch selectors' 34-byte records index-aligned to its own
        /// list: `cancelStatuses` exactly as `batchCancelOrders` (tag 1 cancelled, the id echoed;
        /// tag 0 with reason 1 not found — unknown, filled, cancelled, expired or listed twice —
        /// 2 not owner, 3 not cancellable, 4 unknown market), `placeStatuses` exactly as
        /// `batchPlaceOrders` (tag 1 rests, tag 2 terminal, tag 0 refused with id 0). An item that
        /// fails AFTER it started writing — an engine fault, never a market condition — reverts the
        /// WHOLE call with `Error("batch item {k}: …")`, `k` counted over the cancels (0..Nc) then
        /// the new orders (Nc..).
        /// Events: per order only — `OrderCancelled(…, reason 0)` per cancel, then each new order's
        /// `OrderPlaced` / `Trade` / `OrderRested` / `OrderExpired` / `PositionChanged` as on
        /// `batchPlaceOrders`. No summary event, and no money moves in the cancel phase.
        /// The book's mid is sampled for the basis window (price2) ONCE, after the call, from the
        /// final best bid / ask of each market the call moved — never from the transient book
        /// between the cancels and the new orders.
        /// orderIds: the per-user nonce chain of `placeOrder`, advanced by the number of ACCEPTED
        /// new orders; cancels consume nothing.
        /// Gas: BASE_BATCH + Nc * cancelOrder-cost + Np * placeOrder-cost (20_000 + 80_000·Nc +
        /// 200_000·Np), charged up front from the pre-decode lengths. Reverts as a whole (zero
        /// writes) for bad calldata, both lists empty (`modifyOrders: empty batch`), Nc > 256
        /// (`modifyOrders: too many cancels (max 256)`), Np > 64 (`modifyOrders: too many orders
        /// (max 64)`), an invalid mode, insufficient gas, a STOP_ON_FAILURE refusal, and an item
        /// that fails after writing. Allowed through `asSubAccount` (the sub's orders and nonce).
        /// Trading status: cancels are never refused; under ALLOW_FAILURE each new order is judged
        /// as a `batchPlaceOrders` item (halted 17, reduce-only 36); under STOP_ON_FAILURE such a
        /// new order reverts the whole call.
        /// v46 (C): a stale price (see `placeOrder`) is judged per new order like a status —
        /// reason 38 under ALLOW_FAILURE; under STOP_ON_FAILURE an UNFLAGGED item on a stale
        /// market reverts the call: a resting one (GTC / PostOnly) always, a non-resting one
        /// (IOC / FOK / market) unless it is a close (Q76: judged on the position before the call,
        /// and again when it runs). A reduce-only item is unaffected. The account-wide rule
        /// (reason 40) is NOT pre-checked: the call's own cancels can remove the stale exposure,
        /// and every later item is re-judged.
        function modifyOrders(uint8 mode, bytes32[] cancelOrderIds, PlaceItem[] newOrders)
            external returns (bytes cancelStatuses, bytes placeStatuses);
        /// ⚠️ ABI CHANGE (v47): NEW. Change the price, the total quantity or the TP/SL of one of the
        /// caller's resting orders. It stays the SAME order: its id, market, side, tif, reduce-only
        /// flag, self-trade-prevention mode and client id, what it has filled, and what its TP/SL
        /// protect are all kept.
        ///
        /// orderId: a live BOOK order, open or filled in part. Not an untriggered conditional, a leg
        ///   of an entry's TP/SL included (`cancelAlgoOrder` and `placeAlgoOrder` change those).
        /// price: the new limit price.
        /// totalQuantity: the new TOTAL size of the order, everything it has filled since it was
        ///   placed included (Binance's `quantity`). Over any chain of modifies the order never
        ///   fills more than the last total, unless it had filled more before.
        /// tpslMode: two bits (`MODIFY_TPSL_*`, after this block). Bit 0: `tpTriggerPrice` replaces
        ///   the take-profit, 0 removes it. Bit 1: the same for the stop-loss. So 0 keeps both and 3
        ///   sets both. The argument of a bit that is not set must be 0.
        ///
        /// What has filled is read when the call runs. Then exactly one of three things happens:
        ///   (i) `totalQuantity <= filled`: the order ENDS, as if its owner had cancelled it
        ///       (`OrderCancelled` reason 0), and its TP/SL, kept or new, become legs for what it
        ///       opened. `price` is not looked at. Accepted under every trading status;
        ///   (ii) the price and the total are the order's own and only the TP/SL change: they are
        ///       changed IN PLACE, and the order keeps its place in the queue;
        ///   (iii) otherwise the order MOVES. It leaves its level and is placed again under the new
        ///       terms: what it has not filled matches and rests like a new order, at the back of
        ///       its level, so it can fill at once. The margin and the order slots it held are free
        ///       for itself. A new total, a smaller one too, moves it even at the same price.
        ///
        /// ALL OR NOTHING: a refused call leaves the order exactly as it was, in its place in the
        /// queue — where it can still fill at its old price (use `cancelOrder` to be out of the
        /// market). That includes a PostOnly order whose new price would cross, which Binance
        /// cancels. An order that fills completely in its move is not a refusal.
        ///
        /// A move is judged as placing the order, by `placeOrder`'s rules and texts: the market's
        /// status and stale price, `-2023`, the caps, the margin, the touch cap. So a reduce-only
        /// order can be moved on a reduce-only market, with a stale price and in liquidation, and
        /// any other cannot, not even to a smaller total. `minQuantity`, `stepSize` and the minimum
        /// notional are judged on the TOTAL. It takes the maker fee rate and the Assuming Price of
        /// the moment, as a new order would. The margin it held counts as free; if the available
        /// balance is short even so, a smaller total or a cheaper price is refused as well
        /// (`cancelOrder` always works). Two outcomes a new order would accept are refused, because
        /// they would lose or shrink the order:
        ///   * `modifyOrder: reduce-only capacity is smaller than the order`: a reduce-only order
        ///     that would be truncated below both what it asks for and what it had left. Truncated
        ///     to no less than it had left, it is accepted, and `OrderModified.quantity` has the
        ///     total. ⚠️ That can be the total it had: asked to grow at its own price where there is
        ///     no room, it only goes to the back of its level;
        ///   * `modifyOrder: the order would meet your own order`: self-trade prevention would end
        ///     it (EXPIRE_TAKER, EXPIRE_BOTH) with nothing filled in this call.
        ///
        /// TP/SL. While the order is open nothing changes in what they are: data on it, no
        /// conditional order, not even for what has filled. They are checked by
        /// `placeOrderWithTpsl`'s rules and texts, the kept ones too, against the new price: moving
        /// a buy with a take-profit at 120 to 125 is refused. In (i) there is no order price: only a
        /// trigger this call sets is checked, for its tick, `maxPrice` and its side of the MARK, and
        /// only if a leg will be created. A reduce-only order takes none. An order that had none
        /// when it was placed has not counted what it opened: triggers added later cover only what
        /// it opens from then on, and the same after both were removed and added again. Protect the
        /// part already filled with `placeAlgoOrder`.
        ///
        /// Refusals, in this order: `modifyOrder: invalid calldata`; `modifyOrder: totalQuantity
        /// must be > 0`; `modifyOrder: invalid tpslMode`; `modifyOrder: a trigger price needs its
        /// tpslMode bit`; `modifyOrder: order not found` (unknown, filled, cancelled or expired);
        /// `modifyOrder: not owner`; `modifyOrder: order not modifiable` (an untriggered conditional
        /// or a leg); `modifyOrder: unknown market`; `modifyOrder: nothing to change` (the price,
        /// the total and the resulting TP/SL are the order's own); then (i) the TP/SL checks, (ii)
        /// `modifyOrder: market halted` and the TP/SL checks, (iii) the placement's.
        ///
        /// Events: (i) the TP/SL event, if they changed, then those of a cancel. (ii) the TP/SL
        /// event. (iii) `OrderModified`; the TP/SL event, if they changed; the match, with this
        /// order as the taker; then `OrderRested` if something rests, or `OrderExpired`. The TP/SL
        /// event is `OrderTpslAttached` with the resulting pair, or `OrderTpslResolved` outcome 4
        /// when both were removed. The book's mid is sampled for the basis window (price2) at most
        /// once per call: from the book the call leaves, if it moved a best quote. No nonce is
        /// used. Gas: a flat 680_000. Allowed through `asSubAccount`.
        function modifyOrder(
            bytes32 orderId, uint64 price, uint64 totalQuantity, uint8 tpslMode, uint64 tpTriggerPrice, uint64 slTriggerPrice
        ) external;
        /// Query order details.
        /// marketId is accepted for ABI compatibility but ignored — orders are looked up globally by orderId.
        function getOrder(bytes32 orderId, uint64 marketId) external view returns (
            address owner,
            uint64  marketId,
            uint8   side,
            uint64  price,
            uint64  quantity,
            uint64  filled,
            uint8   status,
            /// The accepted modifier bitfield (bit 0 = reduceOnly, bits 3:2 = STP mode). Binance's
            /// `/fapi/v1/order` returns `reduceOnly` and `selfTradePreventionMode`, so this is
            /// REST-facing, not engine internals.
            uint8   flags
        );
        /// Query a user's open order entries in one market.
        /// Buy orders are returned first, sorted by price descending; sell orders follow, sorted by price ascending.
        /// Orders at one price are in the order they came to it, oldest first (placed there, or moved
        /// there by `modifyOrder`).
        function getOpenOrders(address user, uint64 marketId) external view returns (
            bytes32[] orderIds,
            uint8[]   sides,
            uint64[]  prices,
            uint64[]  remainingQuantities,
            /// Index-aligned modifier bitfields (bit 0 = reduceOnly, bits 3:2 = STP mode), for
            /// `/fapi/v1/openOrders`'s `reduceOnly` / `selfTradePreventionMode`. Read off the entry
            /// list, never by loading each order.
            uint8[]   flags
        );
        /// ⚠️ ABI CHANGE (v47): NEW. The TP/SL of an open entry (`placeOrderWithTpsl`): its two
        /// trigger prices and the ids its legs will have, each 0 for an absent one.
        /// Zeros when the id is not a live entry with TP/SL: unknown, ended, without TP/SL, or a
        /// conditional order, a leg included (`getAlgoOrder` reads those). Never reverts for any id.
        function getOrderTpsl(bytes32 orderId) external view returns (
            uint64 tpTriggerPrice, uint64 slTriggerPrice, bytes32 tpAlgoId, bytes32 slAlgoId
        );
        /// Query one side's active price levels in matching priority order.
        /// side: 0 = Buy returns bid prices descending; 1 = Sell returns ask prices ascending.
        function getBookPrices(uint64 marketId, uint8 side) external view returns (
            uint64[] prices
        );
        /// Query the FIFO order-id queue at one price level.
        /// side: 0 = Buy reads the bid level; 1 = Sell reads the ask level.
        ///
        /// The queue is LAZY: cancelling an order that is not first at its price only drops the
        /// level's live count, and its id stays here until a match walk sweeps it (or the level
        /// empties) — while the order record itself is already deleted, so `getOrder` on such an
        /// id REVERTS ("order not found"). A consumer rebuilding the book skips those ids. An order
        /// that `modifyOrder` moves leaves no id behind, so an id whose order is live rests here.
        function getBookLevel(uint64 marketId, uint8 side, uint64 price) external view returns (
            bytes32[] orderIds
        );

        // ── Positions ─────────────────────────────────────────────────────
        /// Query a user's perpetual position in a market.
        ///
        /// `openOrderMargin` is the DERIVED open-order requirement this position's resting orders
        /// add — `AccountPosition`'s `openOrderInitialMargin`, repeated here so the common
        /// "position + what its orders cost me" query is one call. It occupies the slot the old
        /// `marginReserved` escrow field had, and answers the same question, but nothing is
        /// escrowed: it is recomputed from `(N, Bid, Ask, L)` on every read and moves when the
        /// mark moves. `0` when the market does not exist.
        ///
        /// ⚠️ ABI CHANGE (T2): `openOrderMargin` is `uint128` (was `uint64`), like
        /// `AccountPosition.openOrderInitialMargin`; the return word is the same 32 bytes for every
        /// value that fits `uint64`.
        function getPosition(address user, uint64 marketId) external view returns (
            int64  amount,
            int64  vQuoteBalance,
            int64  margin,
            uint128 openOrderMargin,
            uint64 leverage
        );

        // ── Derived margin view (Binance-shaped; pure read, stores nothing) ───
        //
        // Binance stores only a small ledger (`walletBalance`, per-position `isolatedWallet`,
        // `positionAmt`, `entryPrice`) and DERIVES every margin quantity on read. So do we: the
        // six escrow fields that used to be stored per position (`margin_reserved`,
        // `margin_reserved_notional`, `buy/sell_side_margin_reserved`,
        // `buy/sell_side_reserved_notional`) are deleted, and nothing is debited from the wallet
        // when an order rests.
        //
        // These views therefore report the numbers the ENGINE ITSELF enforces — there is one
        // ooIM definition, not a reported one and an enforced one. They move no money and write
        // no storage.
        //
        // The per-market row they report is `AccountPosition`, and ITS doc comment is the
        // field-by-field contract (formula source included) for every field in this section.
        // `getPositionRisk` returns one row; `getAccount` returns one per market. `getMarginInfo`
        // used to return the same numbers as a flat tuple through a second encoder and is DELETED.

        /// The full Binance `/positionRisk` row for one `(user, marketId)` — returned as ONE
        /// [`AccountPosition`], the very struct `getAccount().positions[]` is an array of.
        ///
        /// ⚠️ **THE RETURN IS A STRUCT, NOT A FLAT TUPLE.** It used to be fifteen loose returns plus
        /// `liquidationPrice`, i.e. an `AccountPosition`'s numbers with the `marketId` dropped and
        /// the braces removed. That was a SECOND ABI ENCODER for a row this interface already had a
        /// type for, and the duplication is what §7.1.2 exists to fight: two encoders writing the
        /// same seventeen numbers is a field silently dropped from one of them, waiting to happen.
        /// There is now exactly one — `margin::view::AccountPositionRow::to_abi` — reached by both
        /// the single-market and the bulk path.
        ///
        /// So read [`AccountPosition`] — that comment IS the field-by-field contract, including the
        /// rounding mode of every derived value. Nothing is recomputed per surface: every field comes
        /// from ONE `margin::view::MarginInfo` produced by ONE `margin::view::margin_info_of` call,
        /// `liquidationPrice` included.
        ///
        /// `marketId` is now returned, and it is deliberately not "redundant with the argument": it
        /// makes the row SELF-DESCRIBING, so a caller can hand it to the same code that consumes a
        /// `getAccount()` row without carrying the id alongside it — which is the point of the two
        /// paths sharing a type at all.
        ///
        ///   liquidationPrice  the mark price at which this position **IS** liquidatable — for a
        ///                     LONG the GREATEST such price, for a SHORT the LEAST. **Conservative
        ///                     by construction: at this price liquidation FIRES**, and one tick the
        ///                     other way (`+1` for a long, `−1` for a short) it does not. `0` when
        ///                     there is no such price, which covers three states —
        ///                     a FLAT position, a fully-funded LONG (`vQuoteBalance + margin >= 0`,
        ///                     i.e. 1× or lower: as the price falls both notional and requirement
        ///                     go to zero together, so it never becomes liquidatable), and a SHORT
        ///                     so small that its notional cannot outgrow its funding anywhere in
        ///                     the representable price range. `0` is the ABSENCE of a price, not a
        ///                     price of zero; `positionAmt` in the same response separates the flat
        ///                     case.
        ///
        /// ⚠️ WHY THIS IS ON-CHAIN NOW. `liquidationPrice` was being computed OFF-chain against a
        /// flat 1% maintenance ratio, while this chain liquidates off the market's margin-tier
        /// table — `1/6` on today's default tier, sixteen times that rate. Real liquidation
        /// therefore fired far earlier than users were shown. Moving the number here kills the
        /// whole class, because it now comes from the same code path `liquidate()` and the
        /// liquidation sweep enforce.
        ///
        /// ⚠️ IT IS A SEARCH, NOT A FORMULA, AND THAT IS DELIBERATE. `math::calc_liquidation_price`
        /// bisects `math::is_above_maintenance_margin` — the predicate itself — over the mark price,
        /// which is exact by construction and needs no closed form. A closed form would have to
        /// solve a FIXED POINT (the maintenance rate depends on the tier, the tier on the notional,
        /// the notional on the price being solved for), reproduce `maintenance_margin`'s integer
        /// SLICE form (whose subtractive twin is off by one at 53.1% of tier boundaries), and get
        /// both signs of a truncate-toward-zero right. See that function for the monotonicity
        /// argument the bisection rests on, and for what `0` does and does not distinguish.
        /// It costs no storage loads at all — the whole search runs on values this call already
        /// read.
        ///
        /// Reverts if the market does not exist. Note this is UNLIKE `getPosition`, which reports
        /// all-zeros for an unknown market: the decimals and the tier table are required INPUTS here,
        /// so a fabricated zero market would report a full row of plausible zeros.
        ///
        /// ⚠️ **THIS SELECTOR REPLACED `getMarginInfo`, WHICH IS DELETED.** It is a strict superset:
        /// the same fifteen numbers, plus `marketId` and `liquidationPrice`, in a struct instead of a
        /// tuple. A backend rendering SEVERAL markets should use neither — `getAccount().positions[]`
        /// carries this identical row for every market in ONE state, so this selector is for the
        /// genuinely single-market query.
        ///
        /// A CROSSED position's row (cross P2) is a function of the whole cross account — its
        /// `liquidationPrice` depends on the cross wallet and every other cross position — so for
        /// an OPEN cross position this call also walks the user's market index, the same walk
        /// `getAccount` makes and priced at the same flat 20_000. An ISOLATED or flat row costs the
        /// two loads it always did.
        function getPositionRisk(address user, uint64 marketId) external view returns (
            AccountPosition position
        );

        /// Account-level roll-up of [`AccountPosition`] over an EXPLICIT list of markets.
        ///
        /// **Prefer `getAccount`** unless you specifically want a SUBSET: it takes no list, walks
        /// the per-user market index itself, and its totals are therefore complete. This selector
        /// exists for the "just these markets" query and for paging past MAX_USER_MARKETS.
        ///
        /// The arithmetic is literally shared with `getAccount` — one set of Σ walkers
        /// (`margin::view::account_margin_scalars`), differing only in where the market set comes
        /// from. Duplicate ids are counted ONCE. At most MAX_MARGIN_INFO_MARKETS (64) ids; an
        /// unknown market id reverts. NOTE the engine's own admission gate sums over the per-user
        /// market index, so a SHORT list under-counts `totalOpenOrderInitialMargin` here and
        /// therefore over-reports `availableBalance` relative to what the engine will enforce.
        ///
        ///   totalCrossWalletBalance   the user's perp wallet, SIGNED and unclamped, plus the
        ///                             unsettled funding of the CROSSED positions among the listed
        ///                             markets (cross P2; see `getAccount`). Binance's
        ///                             `totalCrossWalletBalance` — see the ⚠️ below for why this is
        ///                             NOT Binance's `totalWalletBalance`, which it used to be
        ///                             misnamed after.
        ///   crossMarginBalance        the cross margin balance `E` over the listed markets:
        ///                             `totalCrossWalletBalance` + the unrealised PnL of the listed
        ///                             CROSSED positions only — `getAccount`'s field of the same
        ///                             name, the left side of the cross liquidation test
        ///                             (`E < totalCrossMaintMargin`). NOT Binance's
        ///                             `totalMarginBalance` (that one is GROSS-based and counts
        ///                             every position's PnL; `getAccount` returns it).
        ///                             ⚠️ ABI CHANGE (cross P3, the flip — R8): until then this
        ///                             field was `totalCrossWalletBalance + totalUnrealizedProfit`,
        ///                             ISOLATED positions' PnL included. The two differ by the
        ///                             listed ISOLATED positions' unrealised PnL.
        ///   totalInitialMargin        Σ `initialMargin`         (== the next two, summed).
        ///   totalPositionInitialMargin Σ `positionInitialMargin`.
        ///   totalOpenOrderInitialMargin Σ `openOrderInitialMargin`.
        ///   totalMaintMargin          Σ `maintMargin`.
        ///   totalUnrealizedProfit     Σ `unrealizedProfit`.
        ///   availableBalance          `totalCrossWalletBalance − totalOpenOrderInitialMargin`, plus
        ///                             `Σ (unrealizedProfit − positionInitialMargin)` over the listed
        ///                             CROSSED positions (cross P2) — `getAccount`'s formula over the
        ///                             listed markets.
        ///
        /// `totalWalletBalance` is deliberately absent here: `Σ isolatedWallet` over a PARTIAL list
        /// under-counts the silos, so the gross wallet it implies would be a "total" that is not
        /// total. `getAccount` walks the whole index and can name it honestly.
        ///
        /// ⚠️ WHAT `totalCrossWalletBalance` IS NET OF — AND THE NAMING BUG THIS FIXES.
        ///
        /// This field was called `walletBalance` until the index-driven `getAccount` landed. That
        /// was wrong: Binance's `walletBalance` / `totalWalletBalance` is the GROSS wallet, ours is
        /// the CROSS wallet, and the two differ by `Σ isolatedWallet` — a full position's margin.
        /// Anyone lining our field up against Binance's same-named one was off by exactly that.
        /// `marginBalance` → `crossMarginBalance` is the same fix one level up.
        ///
        /// Binance keeps THREE nested balances and derives the innermost on read:
        ///
        /// ```text
        /// walletBalance                                                (gross)
        /// crossWalletBalance = walletBalance      - SUM isolatedWallet (net of positions)
        /// availableBalance   = crossWalletBalance - SUM ooIM           (net of open orders)
        ///                      + SUM_cross (uPnL - PIM)                (CROSSED, cross P2)
        /// ```
        ///
        /// Only the outer two are ledger state there; `SUM ooIM` is never debited from anything,
        /// it is recomputed from the resting book on every read.
        ///
        /// We keep exactly ONE stored balance, and it is the MIDDLE one. `perp_wallet_balance`
        /// has had the POSITION leg physically applied to it (each position's `margin` is debited
        /// when it opens) and the OPEN-ORDER leg NOT — the escrow that used to debit a
        /// `margin_reserved` delta at placement is gone. So:
        ///
        /// ```text
        /// our     totalCrossWalletBalance == Binance totalCrossWalletBalance
        /// our     availableBalance        == Binance availableBalance   (both spendable headroom)
        /// Binance totalWalletBalance      == our cross + SUM isolatedWallet
        ///                                    ^ getAccount returns this, over the whole index
        /// ```
        ///
        /// `availableBalance` here is therefore the REAL headroom — the very quantity the
        /// engine's ORDER admission gates compare against — and not, as it was under the escrow, a
        /// figure that subtracted the open-order requirement twice. It is the headroom for ORDERS:
        /// for an account with a CROSSED position it counts cross unrealised profit, which no
        /// money-out call can move. Those (`transferFromPerp`, `internalTransfer` from the perp
        /// wallet, `depositInsuranceFund`, `addPositionMargin`) are gated on `getAccount`'s
        /// `maxWithdrawAmount` instead, which this selector does not report.
        ///
        /// ⚠️ One deliberate departure: **we do NOT truncate `availableBalance` at zero.**
        /// Binance does — it was measured reporting `0.00000000` where the true value was
        /// `-0.00085981`, and the reference doc's verdict is that you therefore cannot use their
        /// field to tell whether an account is under-covered. Ours is `int64` and may go
        /// negative. That is not by itself a distress signal: a mark move alone can push it
        /// there, and like Binance we do not tear resting orders down mid-life for it. What it
        /// does mean is that new risk-INCREASING actions are refused until it recovers.
        ///
        /// A resting order that fills while the wallet cannot fund its margin still FILLS — and the
        /// shortfall lands on the POSITION, not here: `isolatedWallet` is funded
        /// with `min(requirement, cash at hand)` and left short by the rest (model **M1**, measured
        /// on Binance by R11 — `derived-ooim-plan.md` §3a). Consumers must therefore expect
        /// `isolatedWallet < positionInitialMargin` after such a fill — as they must after an
        /// ordinary opening fill (the fee comes out of the silo, so at mark ≈ fill price it starts
        /// one fee short), a mark rise, a funding charge, or a `removePositionMargin` against
        /// unrealized profit — and must not read the gap as
        /// an error: the position's liquidation price is computed from the SHORT margin, which is the
        /// honest one. (Two earlier versions of this comment were wrong: one said such a fill "will be
        /// cancelled at fill time" (pre-escrow-removal behaviour), the next said the shortfall lands
        /// on the cross wallet (model M1′, a conjecture R11 refuted).)
        ///
        /// `totalCrossWalletBalance` is signed, and a negative value is a NORMAL state for an
        /// account holding CROSSED positions (cross margin P2): their realized losses, funding and
        /// fees all settle into the cross wallet whatever its sign, backed by the account's other
        /// cross positions. For an isolated-only account one narrow case remains: a maker commission
        /// the capped opening margin could not absorb — on a pure close, the whole fee. Either way a
        /// NEGATIVE cross wallet is a RECEIVABLE, not protocol bad debt: it is a negative claim
        /// inside the custody identity, it blocks every money-out gate (`maxWithdrawAmount` is 0),
        /// and it nets against the user's next deposit or profit. See
        /// `types::UserAccount::perp_wallet_balance` for the derivation, the no-double-count
        /// argument, and why absorbing it from the Insurance Fund before the account holds no
        /// position would be strictly worse.
        ///
        /// There is no longer any clamped surface to work around: `AccountBalanceChanged` used to
        /// project the cross wallet through a `uint64` floored at 0, which hid a deficit from anyone
        /// watching only the event stream. That field is now the signed `totalCrossWalletBalance` on all
        /// three surfaces (the event, this selector and `getAccount`), so they report the same signed
        /// number. The event carries ONLY the balances, though — the six margin totals below are
        /// REST-only, on this selector and `getAccount`; see the note on `AccountBalanceChanged` for
        /// why a stream cannot keep them fresh.
        ///
        /// ⚠️ ABI CHANGE (overflow → tx fails, never halt; T1): `totalCrossWalletBalance`,
        /// `crossMarginBalance` and `availableBalance` are `int128` (were `int64`), exactly as on
        /// `getAccount`: derived from the `i128` wallet, carried unnarrowed. The selector and, for
        /// every value that fits `int64`, every return word are unchanged.
        ///
        /// Like every selector in this section this is a pure read: it stores nothing and moves no money.
        function getAccountMargin(address user, uint64[] marketIds) external view returns (
            int128 totalCrossWalletBalance,
            int128 crossMarginBalance,
            uint64 totalInitialMargin,
            uint64 totalPositionInitialMargin,
            uint64 totalOpenOrderInitialMargin,
            uint64 totalMaintMargin,
            int64  totalUnrealizedProfit,
            int128 availableBalance
        );

        /// Add isolated margin from the caller's perp wallet to an open position. Capped by the
        /// withdrawable balance (`getAccount`'s `maxWithdrawAmount`, which no unrealized profit
        /// reaches): above it `addPositionMargin: -4050 Cross balance insufficient.`. A market
        /// CROSSED in force has no isolated margin to add to: `addPositionMargin: -4049 Add margin
        /// only support for isolated position.` (`removePositionMargin` likewise, `-4049`).
        ///
        /// ⚠️ ABI CHANGE (cross P2), visible with cross margin gated OFF: the cap refusal was
        /// `addPositionMargin: insufficient perp wallet balance`; it is now the `-4050` string
        /// above for every account (the accept/refuse decision of an isolated-only account is
        /// unchanged). Update any matcher on the old text. The `-4049` strings are new and
        /// reachable only on a market CROSSED in force. (`removePositionMargin`'s cap refusals
        /// gained their code, `-4051`, at the cross flip — see there.)
        /// T2: the pending funding is settled EXACTLY, and only the silo the call LEAVES has to lie
        /// in [−(2^63 − 1), 2^63 − 1] — a funding debt may take the intermediate `isolatedWallet`
        /// below it (the call is then the owner's way to bring it back). Such a settle's
        /// `FundingSettled` group is its `AccountBalanceChanged(FUNDING_FEE)` header alone, with no
        /// `PositionChanged` (its margin is not an int64); the call's own group right after
        /// carries the final row. A call that would leave the silo out of that range is refused
        /// before any write with `arithmetic overflow (funding: position margin)` (the landing out
        /// of range too) or `arithmetic overflow (addPositionMargin: margin)` (past int64 max).
        /// No trading status refuses it ("Emergency stop"): adding margin only makes a position
        /// safer, so it is allowed on a halted market too.
        function addPositionMargin(uint64 marketId, uint64 amount) external;
        /// Remove isolated margin from an open position back to the caller's perp wallet.
        ///
        /// The withdrawable cap, in `getPositionRisk`'s fields at the live mark:
        /// `max(0, min(isolatedWallet − maintMargin,
        ///             isolatedMargin − max(positionInitialMargin, maintMargin)))`.
        /// Binance's cap is this with `positionInitialMargin` alone in the second term, so a
        /// position in profit can withdraw down to a balance below its initial margin; the
        /// `maintMargin` inside the `max()` is our liquidation guard (never leave the position
        /// liquidatable at this mark) and binds only when `maintMargin > positionInitialMargin`
        /// and the position is at a loss — a tier table lowered under the position by
        /// `setMarginTiers` (which re-checks no open position), or a notional grown into a
        /// lower-leverage tier. Pending funding is settled into `isolatedWallet` (and so
        /// `isolatedMargin`) FIRST, which `getPositionRisk` does not do: its row gives the cap
        /// exactly only when no funding is pending. An `amount` above the cap is refused WHOLE
        /// (never clipped) and leaves everything, funding included, as it was, with Binance's
        /// `-4051` followed by the term that refused it:
        ///   `removePositionMargin: -4051 Isolated balance insufficient. ` + one of
        ///   * `The amount exceeds the position margin` (`amount > isolatedWallet`);
        ///   * `The resulting margin would be below maintenance margin`;
        ///   * `The resulting equity would be below the initial margin requirement`;
        ///   * `The resulting position would be below maintenance margin` (the liquidation guard).
        /// A market CROSSED in force has no silo: `-4049 Remove margin only support for isolated
        /// position.`
        /// ⚠️ ABI CHANGE (cross P3, the flip): the four cap refusals were the uncoded
        /// `removePositionMargin: insufficient position margin` / `resulting margin below
        /// maintenance margin` / `resulting equity below initial margin requirement` / `resulting
        /// position below maintenance margin`. The accept/refuse decision is unchanged; update any
        /// matcher on the old text.
        /// T2: the pending funding is settled EXACTLY, and only the silo the call LEAVES has to fit
        /// int64 — a funding credit may take the intermediate `isolatedWallet` past it (the call is
        /// then the owner's way to bring it back). Such a settle's `FundingSettled` group is its
        /// `AccountBalanceChanged(FUNDING_FEE)` header alone, with no `PositionChanged` (its margin
        /// is not an int64); the call's own group right after carries the final row. A call that
        /// would leave the silo past int64 is refused before any write with `arithmetic overflow
        /// (funding: position margin)`.
        /// Refused on a market whose EFFECTIVE trading status is halted, before anything else is
        /// read (`removePositionMargin: market halted`, "Emergency stop"): a halted market's
        /// positions cannot be liquidated, so no margin may leave them. Allowed under reduce-only.
        ///
        /// ⚠️ v46 (C): refused, nothing written, while the market's price is stale
        /// (`getPriceStaleness`) — `removePositionMargin: market price is stale` (also on
        /// `removePositionMarginSigned`, after the burn) — after `no open position` and the
        /// `-4049` refusal, before the cap. The next push lifts it; adding margin stays allowed.
        function removePositionMargin(uint64 marketId, uint64 amount) external;
        /// ⚠️ ABI CHANGE (v46, A1): NEW. `addPositionMargin` for `account`, authenticated by
        /// ed25519 signature — so an API key (a bot, a one-click-trading frontend, a relayer for a
        /// wallet with no native gas) can top up an isolated position to save it. It runs the
        /// direct call's own body for `account`: the same checks in the same order, the same
        /// writes and the same events (`PositionMarginAdjusted`, the
        /// `AccountBalanceChanged(MarginTransfer)` group, `PositionChanged`).
        /// Message: "perpdex_v1_margin_add"(21) || chainId(8) || account(20) || marketId(8)
        ///          || amount(8) || timestamp(8) || recvWindow(8) || keyId(1)
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        /// keyId: which API key slot to verify against.
        ///
        /// ⚠️ The two margin directions carry DIFFERENT domain prefixes on purpose (as the two
        /// transfers do): the rest of the two messages is byte-identical, so a shared prefix would
        /// let a relayer run a signature over "add 100" as "remove 100".
        ///
        /// A signature is single-use and is spent by SUBMISSION, not by success: once this call has
        /// passed the key, recvWindow, expiry, signature and duplicate checks, resubmitting the
        /// same signature reverts with "duplicate signature" EVEN IF this call was then refused.
        /// Every refusal of the direct call comes AFTER that point, with the direct call's own
        /// text — `addPositionMargin: amount must be > 0`, `addPositionMargin: unknown market`,
        /// `addPositionMargin: no open position`, `-4049`, `-4050`, the overflow texts — and no
        /// `addPositionMarginSigned:` prefix. Sign again to retry.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`): no
        /// client id, so the same add signed twice within one second is the same signature; change
        /// `recvWindow` (or wait a second) to sign another.
        /// Not refused by any trading status, like `addPositionMargin`. EOA-direct only, like
        /// every signed selector; refused through `asSubAccount` (a sub's own API key signs with
        /// `account` = the sub).
        /// v46 (D): a key whose whitelist excludes `marketId` is refused first after the burn,
        /// `addPositionMarginSigned: api key not permitted for this market`. No permission bit:
        /// moving margin is trading.
        function addPositionMarginSigned(
            address account,
            uint64 marketId,
            uint64 amount,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;
        /// ⚠️ ABI CHANGE (v46, A1): NEW. `removePositionMargin` for `account`, authenticated by
        /// ed25519 signature: the direct call's own body for `account` — its caps (`-4051` G1–G4,
        /// judged at execution against the live mark, so a delayed remove can never leave the
        /// position liquidatable), its writes and its events.
        /// Message: "perpdex_v1_margin_remove"(24) || chainId(8) || account(20) || marketId(8)
        ///          || amount(8) || timestamp(8) || recvWindow(8) || keyId(1)
        /// ⚠️ SCOPE: an API key holding this can move margin between `account`'s perp wallet and
        /// one of its position silos, never out of the account — money leaves the exchange only
        /// through `vaultWithdraw`, which the wallet calls, never a key (the perp → spot move is
        /// already `transferFromPerpSigned`'s).
        /// Spent by submission, as on `addPositionMarginSigned`; every refusal of the direct call
        /// — `removePositionMargin: market halted` included ("Emergency stop") — comes after the
        /// burn with its own `removePositionMargin: …` text. One signature per payload per second.
        /// EOA-direct only; refused through `asSubAccount`.
        /// v46 (D): a key whose whitelist excludes `marketId` is refused first after the burn,
        /// `removePositionMarginSigned: api key not permitted for this market`.
        function removePositionMarginSigned(
            address account,
            uint64 marketId,
            uint64 amount,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;

        // ── Liquidation ───────────────────────────────────────────────────
        /// Liquidate an under-margined position (anyone can call).
        ///
        /// An ISOLATED position below maintenance is closed through the book (a market order
        /// bounded by the price band), the rest the book cannot take ADL'd (at the mark while it
        /// has equity there, at its bankruptcy price otherwise, either held at `maxPrice` — see
        /// `Adl`), in ONE PASS that may leave part of it open. Its close touches at most 128
        /// distinct makers: a rest left by that cap after the close filled something is NEVER
        /// ADL'd — the book still holds liquidity for it — and is closed against the book by
        /// `drainDeferredWork` (the call sets the market's deferred-work flag), the next tick or a
        /// repeated `liquidate`, each re-judging maintenance first; a capped close that filled
        /// nothing (every maker it reached refused at its fill) is ADL'd at once. Orders refused
        /// at every fill can be rested at will (see `drainDeferredWork`), so such makers can still
        /// make a pass fill nothing (ADL'd at once) or hold the close to one lot per pass. A rest
        /// left because ADL ran out of budget sets the flag too. Each pass emits its own
        /// `Liquidation`.
        ///
        /// An ISOLATED position is refused, with no write, when it is at or above its own
        /// maintenance (`liquidate: position is above maintenance margin`). Its pending funding is
        /// judged EXACTLY (T2: `int128`), so a position whose funding takes its silo past `int64` is
        /// LIQUIDATED, never refused: the settle floors a debt at `−(2^63 − 1)`, the excess to the
        /// insurance fund (rows between its `FundingSettled` and the group header), and caps a credit
        /// at `2^63 − 1`, the excess to the owner's perp wallet (see `FundingSettled`). The refusal
        /// `liquidate: position cannot be valued at the mark price` is DEFENSIVE only: it answers a
        /// notional the market cannot value, and every position is held to a value of at most
        /// `int64` max at `max(maxPrice, mark)` (`placeOrder`'s `-2027`, `updateMarket`); the
        /// liquidation sweep would skip such a position the same way rather than halting. ⚠️
        /// BEHAVIOUR CHANGE (T2): a funding-bankrupt position used to get that refusal. Either way
        /// a FLAGGED account's episode runs instead (see below).
        ///
        /// A position CROSSED in force is judged on its ACCOUNT (cross P3): at or above cross
        /// maintenance (`crossMarginBalance >= totalCrossMaintMargin`) it is refused with
        /// `liquidate: account is above cross maintenance margin` (no write); below it the call
        /// runs the account's liquidation episode starting at `marketId` — cancel every open order
        /// of the account, close its cross markets one by one (this one first) until it is back at
        /// maintenance, ADL what the book does not take (at the stored mark or the account's
        /// bankruptcy price, either held at `maxPrice` — see `Adl`) — within a 16-step budget, the
        /// rest left to the next tick (`CrossLiquidationStarted` / `Liquidation` /
        /// `CrossLiquidationEnded`). A
        /// close stopped by the 128-maker cap after filling something is not ADL'd either: the
        /// episode stops at that market, flags it for `drainDeferredWork`, and resumes there
        /// against the book. An
        /// account flagged by an earlier unfinished episode is resumed — or, recovered since,
        /// un-flagged — through ANY `marketId`: one where it holds no position, a CROSSED one, or
        /// an ISOLATED one whose position is not itself below maintenance (one that is, is
        /// liquidated by the call as an isolated position — call again for the episode). ⚠️ ABI
        /// CHANGE (cross P3): the P2 refusal `liquidate: position is CROSSED —
        /// account-level cross liquidation is not live yet` is gone.
        ///
        /// T4: a candidate the liquidation sweep had to skip after its attempt started writing
        /// (`SweepItemSkipped` with `quarantined = true`) is QUARANTINED and refused, with no write:
        /// an ISOLATED position with `liquidate: position quarantined`, an account (its CROSSED
        /// positions) with `liquidate: account quarantined` — through any market where the account
        /// holds nothing or a CROSSED position. The quarantine lasts until the position (CROSSED:
        /// the account's last cross position) closes, or until the admin re-arms it after a fixing
        /// release (`rearmLiquidation`, v46); meanwhile the position (the account) trades
        /// reduce-only. A keeper should stop retrying on either string: `getPositionRisk` still
        /// reports the position below maintenance, and `getLiquidationQuarantine` (v46) shows the
        /// quarantine. A FLAGGED account whose position in `marketId` is the quarantined isolated
        /// one still has its episode run through it.
        ///
        /// Emergency stop: refused, with no write, when `marketId`'s EFFECTIVE trading status is
        /// halted — `liquidate: market halted`, ahead of every other check after the market lookup,
        /// so a FLAGGED account's episode cannot be resumed through a halted market either (resume
        /// it through another). A reduce-only market liquidates as normal. An episode run through
        /// another market SKIPS the account's legs in halted markets — not closed, charged or
        /// ADL'd — as it skips a stale one (while any leg is skipped no deficit sets an ADL price),
        /// and still cancels its orders there; the halted market's own first tick after it resumes
        /// (or a call like this one, once that tick has made its mark fresh) finishes the episode.
        /// A resumed market's frozen mark is judged by its OWN age — the window it was computed
        /// at, which halted pushes do not advance — so until that market's first push a cross
        /// episode run through ANY market (this call included) skips its leg as stale once the
        /// mark is older than 3 price intervals; so is an ISOLATED position there (below).
        ///
        /// ⚠️ v46 (C): an ISOLATED position is not liquidated at a mark older than 3 ×
        /// `priceUpdateInterval` either — the rule cross legs already followed: a liquidatable one
        /// is refused, with no write, `liquidate: mark price is stale`, after the checks above (so
        /// `no open position` and `position is above maintenance margin` keep their precedence).
        /// A FLAGGED account takes the episode instead. The market's next push liquidates it at a
        /// fresh mark.
        function liquidate(address user, uint64 marketId) external;
        /// ⚠️ ABI CHANGE (v46, E): NEW. ADMIN ONLY. Clears a liquidation QUARANTINE — the standard
        /// procedure after a release that fixes the fault which caused it. `kind` is the
        /// `SweepItemSkipped.kind` of the `quarantined = true` row: 0 = the ISOLATED position of
        /// `(user, marketId)` (refused `rearmLiquidation: position not quarantined` unless it is
        /// non-zero, ISOLATED and quarantined), 1 = the account's CROSS quarantine (refused
        /// `rearmLiquidation: account not quarantined` unless set; `marketId` must name a market
        /// and is echoed). A wrong kind is refused, never redirected to the other flag. Other
        /// refusals, all write-free: `rearmLiquidation: invalid calldata`, `not authorised: …`,
        /// `rearmLiquidation: unknown market`, `rearmLiquidation: invalid kind` (> 1).
        /// NOTHING is judged in the call and there is no force-close: the next sweep that reaches
        /// the candidate (that market's next oracle push, or a `drainDeferredWork`) judges
        /// it under the normal rules — liquidated if below maintenance, left alone if healthy, and
        /// QUARANTINED AGAIN if the fault recurs (costing that sweep call one of its 4 fault
        /// slots).
        /// From the re-arm on, the candidate is an ADL counterparty and `liquidate()` accepts it
        /// again, and a kind-0 re-arm lifts the position's own reduce-only rule; `-2023` (and a
        /// flagged maker's resting orders being cancelled rather than filled) stays while ANY
        /// account flag remains set — the in-liquidation bit after either kind, the cross
        /// quarantine after a kind-0 re-arm. Allowed under every trading status (on a halted market
        /// the judging waits for the resume). Emits `LiquidationRearmed(user, marketId, kind, by)`.
        /// RUNBOOK: collect the rows; confirm with `getLiquidationQuarantine`; deploy the fix;
        /// check `getPositionRisk`; re-arm at most 3 per market per push (a kind-1 re-arm counts
        /// toward every market where the account holds a cross position); watch for a repeat
        /// `SweepItemSkipped`.
        function rearmLiquidation(address user, uint64 marketId, uint8 kind) external;
        /// ⚠️ ABI CHANGE (v46, E): NEW. The liquidation quarantine of `user`: `inLiquidation` (the
        /// cross episode's flag, `-2023`), `crossQuarantined` (the account's cross quarantine,
        /// `SweepItemSkipped` kind 1) and `isolatedMarketIds` — the markets, ascending, whose
        /// ISOLATED position is quarantined (kind 0). There is no global list: find candidates by
        /// `SweepItemSkipped(quarantined = true)` and confirm here, since a quarantine also ends
        /// silently (with its position, or the account's last cross position).
        function getLiquidationQuarantine(address user)
            external view
            returns (bool inLiquidation, bool crossQuarantined, uint64[] isolatedMarketIds);

        // ── Insurance Fund ────────────────────────────────────────────────
        // The fund is SIGNED (owner decision O15): a deficit it cannot cover takes it below zero
        // instead of being socialised, and the negative balance is the on-chain record of that
        // shortfall. Every inflow (`depositInsuranceFund`, the liquidation clearance fee) fills it
        // first. A negative fund stops NOTHING — no trade, liquidation, ADL, transfer or
        // `vaultWithdraw` reads it; withdrawals stay first come, first served. The one thing that
        // reads the balance to decide is the withdrawal below (refused at `≤ 0` or short).
        //
        // ⚠️ ABI CHANGE (insurance fund, `docs/perpdex-vault-custody-spec.md` §11–§12):
        // `withdrawInsuranceFund(uint64)` (0x53b0f02a) is DELETED with no tombstone (an unknown
        // selector now: an empty revert). A withdrawal waits 72 hours:
        // `proposeInsuranceFundWithdrawal` → `executeInsuranceFundWithdrawal`, cancellable by the
        // admin or the guardian.

        /// Deposit USDC from the caller's perp wallet into the global insurance fund. Admin only.
        /// Immediate. A negative fund is filled first: `InsuranceFundChanged.newBalance` may still
        /// be negative after it.
        function depositInsuranceFund(uint64 amount) external;
        /// PROPOSE moving `amount` (6 dp) from the insurance fund to the admin's perp wallet — step
        /// one of the 72-hour withdrawal (owner decision O16). Admin only. The withdrawal may be
        /// executed from `executableAt = now + 259_200` through `expiresAt = executableAt +
        /// 604_800` (7 days) by the admin AT THAT TIME, who receives it. One withdrawal is pending
        /// at a time: a new proposal REPLACES the pending one (an expired one included) and
        /// restarts the clock, emitting `InsuranceFundWithdrawalCancelled(oldAmount, caller)`
        /// first, then `InsuranceFundWithdrawalProposed(amount, executableAt, expiresAt)`.
        /// Not affected by the withdrawal pause or any trading status; not cancelled by an admin
        /// handover (`acceptAdmin`) — the new admin executes it, or cancels it.
        /// Reverts, nothing written (the pending one untouched), in this order:
        /// `proposeInsuranceFundWithdrawal: invalid calldata`, `not authorised: admin not
        /// initialised` / `not authorised: caller is not admin`,
        /// `proposeInsuranceFundWithdrawal: amount must be > 0`,
        /// `proposeInsuranceFundWithdrawal: amount must be <= i64::MAX`,
        /// `proposeInsuranceFundWithdrawal: fund balance is not positive`,
        /// `proposeInsuranceFundWithdrawal: amount exceeds fund balance`.
        function proposeInsuranceFundWithdrawal(uint64 amount) external;
        /// Cancel the pending insurance-fund withdrawal. Admin or guardian (a zero caller never
        /// passes, even with no guardian set). Clears it and emits
        /// `InsuranceFundWithdrawalCancelled(amount, caller)`; with none pending it is a success
        /// that writes and logs nothing (the admin and the guardian may both press it).
        /// A cancel must land BEFORE `executableAt`: from then on the admin may execute at once.
        /// Reverts, nothing written: `cancelInsuranceFundWithdrawal: invalid calldata`,
        /// `not authorised: admin not initialised` / `not authorised: caller is not admin or
        /// guardian`.
        function cancelInsuranceFundWithdrawal() external;
        /// Execute the pending insurance-fund withdrawal: the fund falls by its amount, the
        /// CALLER's (the admin's) perp wallet rises by it, and the pending withdrawal is cleared.
        /// Admin only, from `executableAt` through `expiresAt` inclusive. Events, in this fixed
        /// order: `InsuranceFundChanged(−amount, newBalance)`,
        /// `InsuranceFundWithdrawalExecuted(admin, amount)`, then (at the end of the call) the
        /// admin's `AccountBalanceChanged` (reason 7, `INSURANCE_CLEAR`).
        /// Reverts, nothing written (the pending withdrawal KEPT), in this order:
        /// `executeInsuranceFundWithdrawal: invalid calldata`, `not authorised: admin not
        /// initialised` / `not authorised: caller is not admin`,
        /// `executeInsuranceFundWithdrawal: no withdrawal pending`,
        /// `executeInsuranceFundWithdrawal: the 72-hour delay has not passed`,
        /// `executeInsuranceFundWithdrawal: the withdrawal has expired`,
        /// `executeInsuranceFundWithdrawal: amount exceeds fund balance` (the fund fell — an
        /// absorption — since the proposal, a fund at or below zero included),
        /// `perp wallet: balance overflow` (the admin wallet's credit, checked before any write).
        function executeInsuranceFundWithdrawal() external;
        /// The pending insurance-fund withdrawal; `(0, 0, 0)` while none is pending. One that
        /// expired untouched is still returned — compare `expiresAt` with the block time.
        function getPendingInsuranceFundWithdrawal() external view
            returns (uint64 amount, uint64 executableAt, uint64 expiresAt);
        /// Query the current insurance fund balance (USDC micro-units). NEGATIVE when the fund has
        /// absorbed more than it held: the uncovered shortfall (O15).
        ///
        /// ⚠️ ABI CHANGE (signed insurance fund, spec §11): `int128` (was `uint128`). The selector
        /// and, for every balance `≥ 0`, the return word are unchanged; a negative balance is the
        /// sign-extended `int128` word, which an old `uint128` binding SILENTLY decodes as
        /// `2^128 − x`. (T1 had widened it from `uint64`.)
        function getInsuranceFund() external view returns (int128 balance);

        // ── Oracle & mark price ───────────────────────────────────────────
        // ── Roles ─────────────────────────────────────────────────────────────
        /// Set the market manager address. Admin only. Zero address revokes the role.
        /// The market manager can call addMarket and updateMarket.
        function setMarketManagerAddress(address manager) external;
        /// Query the current market manager address (zero if not set).
        function getMarketManagerAddress() external view returns (address manager);

        /// Set the authorized oracle address. Admin only. Zero address revokes the role.
        /// ⚠️ v44 (V2b): the oracle is the ONLY address allowed to call `updateIndexPrice`,
        /// `updateIndexPriceFromBook` and (v47) `updateIndexPrices` — the admin no longer may. With
        /// no oracle set every push reverts `not authorised: oracle not set` (prices, funding and
        /// the per-push sweeps stop until this is called; it takes effect at once). Any address is
        /// accepted, the admin's own included: a compromised admin can make itself the oracle, in
        /// one visible `OracleAddressUpdated` — alert on it. `acceptAdmin` does NOT move this role:
        /// a new admin rotates the oracle FIRST (it is the only key that moves prices), then the
        /// guardian and the market manager.
        function setOracleAddress(address oracle) external;
        /// Query the current oracle address (zero if not set).
        function getOracleAddress() external view returns (address oracle);

        /// Set the guardian address. Admin only. Zero address revokes the role (no guardian).
        /// Emits `GuardianUpdated` (also when the address is unchanged, like `setOracleAddress`).
        /// The guardian may call exactly the emergency switches — `setMarketStatus`,
        /// `setGlobalStatus` and `setWithdrawalsPaused`, in either direction (stricter, or back to
        /// normal) — `cancelMarketOrders` (v44: clear a HALTED market's orders), and
        /// `cancelVaultChange` and `cancelInsuranceFundWithdrawal`, and no other admin selector. It may be a contract (a multisig): see the caller gate on contract
        /// callers. ⚠️ The admin can replace the guardian at once, so its cancels guard against a
        /// mistaken proposal, or an attacker who did not replace it first — alert on
        /// `GuardianUpdated` too.
        function setGuardianAddress(address guardian) external;
        /// Query the current guardian address (zero if not set).
        function getGuardianAddress() external view returns (address guardian);

        // ── Emergency stop ─────────────────────────────────────────────────
        // Trading status codes, for a market and for the whole exchange alike: 0 = normal,
        // 1 = reduce-only, 2 = halted (`TRADING_STATUS_*` after this block). The status IN FORCE
        // for a market — its EFFECTIVE status — is the stricter (larger) of its own status and the
        // global status, so a market halted on its own stays halted when the global status returns
        // to normal. The withdrawal pause is a separate, global switch. Every setter below is
        // idempotent: setting the value already stored succeeds and writes and emits NOTHING, so a
        // second press in an emergency never reverts. A new market starts normal.
        //
        // What each status allows — "the market" is the one a call names, and its status is the
        // EFFECTIVE one:
        //   * new orders (`placeOrder`, `placeOrderSigned`, `placeOrderWithTpsl(+Signed)` — never
        //     reduce-only, so refused under both statuses —, both batch selectors item by item, and
        //     `modifyOrders(+Signed)`'s new orders — under STOP_ON_FAILURE such a refusal reverts
        //     the whole modify, `modifyOrders: order item {k}: <text>`), and an order that
        //     `modifyOrder(+Signed)` moves (v47; refused, it stays where it was):
        //     reduce-only accepts only an order carrying the reduce-only flag (`placeOrder: market
        //     is reduce-only; only reduce-only orders are accepted`, batch reason 36); halted
        //     accepts none (`placeOrder: market halted`, batch reason 17);
        //   * conditionals (`placeAlgoOrder(+Signed)`): accepted under reduce-only (every
        //     conditional is reduce-only or closePosition); refused when halted
        //     (`placeAlgoOrder: market halted` / `placeAlgoOrderSigned: market halted`). A halted
        //     market's conditional orders neither fire nor activate (its mark is frozen and no
        //     sweep runs, so an activated trailing stop's peak does not move either) and nothing is
        //     spent — the first oracle tick after it resumes re-tests them all at its own mark, as
        //     for any untriggered conditional (NOT latched). Cancelling an entry with TP/SL on a
        //     halted market still creates its legs (v47);
        //   * cancels of every form (orders and conditionals; direct, signed, batch, a modify's
        //     cancels, and a `modifyOrder` whose total is not above what has filled): never refused;
        //   * `modifyOrder(+Signed)` changing only TP/SL (v47): refused when halted (`modifyOrder:
        //     market halted`), allowed under reduce-only;
        //   * `removePositionMargin(+Signed)`, `setLeverage(+Signed)`, `setMarginType(+Signed)`:
        //     refused when halted (`<selector>: market halted`, the signed forms with the direct
        //     form's text, after the signature is spent), allowed under reduce-only;
        //     `addPositionMargin(+Signed)` is never refused;
        //   * `liquidate(user, marketId)`: refused when halted (`liquidate: market halted`);
        //   * orders already resting stay in the book under either status (under reduce-only they
        //     still match; on a halted market nothing can take them) — until the admin or the
        //     guardian clears a HALTED market with `cancelMarketOrders` (v44; reason 13).
        // A HALTED market is FROZEN — its price, its funding and its liquidations:
        //   * `updateIndexPrice` is authorised and validated exactly as before (the same refusals,
        //     the same stale-window no-op) and an accepted push records the INDEX only:
        //     `getIndexPrice` follows the feed, the MARK stays where the halt found it (the oracle
        //     feeds no premium sample and runs no sweep — no trailing peaks, band expiry,
        //     conditional fires or activations, liquidations), and `MarkPriceUpdated` is still
        //     emitted, carrying the frozen mark (see that event). The feeder needs no change. An
        //     item of `updateIndexPrices` (v47) is the same push, and its halted market has no part
        //     in the call's stops and liquidations;
        //   * funding: the first push a halted market receives — `updateIndexPrice`,
        //     `updateIndexPrices` or `updateIndexPriceFromBook` alike — FORFEITS the running epoch,
        //     exactly as switching funding off does (`updateMarket`, SIDE-1 rule D4) —
        //     `nextFundingTime` 0, the premium accumulator cleared, no `FundingRateComputed`; the
        //     settled rate and the cumulative funding index are kept, so funding accrued BEFORE the
        //     halt still settles. No funding accrues during the halt, and the forfeited part-epoch
        //     is never charged. The first push after the market resumes starts a fresh epoch (as on
        //     a new market). A halt no push observes (lifted before the next push) forfeits
        //     nothing;
        //   * `updateIndexPriceFromBook` is the same halted push with the index ALREADY STORED
        //     (its input, the book, is frozen, so it derives no new index): the index re-recorded
        //     at the new window, the epoch forfeited, `MarkPriceUpdated` with the frozen mark — so
        //     a halt fed only by book pushes (a US-equity closed session) freezes funding too. A
        //     market with no index yet: success, nothing written (no `market has no index price
        //     yet` refusal while halted); `drainDeferredWork` returns false and does nothing — a
        //     `deferred_work` bit set before the halt waits for the first drain or tick after it;
        //   * no position in it is liquidated, closed or ADL'd: its sweep does not run, `liquidate`
        //     through it is refused, and a cross episode started elsewhere skips its legs (see
        //     `liquidate`);
        //   * on resume (to normal or reduce-only), the first push moves the mark to the market
        //     price in one step, and every sweep runs against it — expect liquidations there.
        //     UNTIL that push the market's mark is still the frozen one: an ISOLATED `liquidate`
        //     and `drainDeferredWork` on it act on that mark (as on any market between two
        //     ticks), while a cross episode — started through any market, the resumed one included
        //     — skips the resumed market's leg as stale once its mark is older than 3 price
        //     intervals: the mark's age counts from the push that computed it, not from the
        //     halted pushes, which advance the index only (`getIndexPrice.lastTimestamp` is the
        //     index's). Suggested operation: have the feeder push in the same block as the resume
        //     (or resume just before its next scheduled push), and go halted → reduce-only for a
        //     while → normal, announced in advance.
        // While halted, cross accounts are still valued at the frozen mark: their equity may back
        // orders and transfers elsewhere (each still net of the halted positions' requirements). A
        // reduce-only market's oracle, funding, sweeps and liquidations run exactly as a normal
        // market's.
        // A signed call refused by a status has SPENT its signature, like every refusal that can
        // lift later: resubmitting it is `duplicate signature`; sign again once the market resumes.
        // The withdrawal pause refuses `vaultWithdraw` (`vaultWithdraw: withdrawals are paused`):
        // money moved inside the exchange (`transferToPerp`, `transferFromPerp`,
        // `internalTransfer`) is not paused, and no trading status refuses a withdrawal. It also
        // keeps a vault change from completing while users cannot withdraw: `proposeVaultChange`
        // and `executeVaultChange` are refused while it is on, and turning it on cancels a pending
        // change. Unaffected by every switch: `vaultDeposit`, `initVault`, `cancelVaultChange`, the
        // whole 72-hour insurance-fund withdrawal (propose / cancel / execute — and the pause does
        // not cancel a pending one), the transfers, `createSubAccount`, `registerApiKey` / `revokeApiKey`, and every other admin
        // and view selector — the switches themselves included, so any holder can always lift one.
        // `asSubAccount` applies the rules of the call it wraps.
        //
        // Every status refusal (reason strings are not ABI, but a backend maps them):
        //   `placeOrder: market halted`              placeOrder, placeOrderSigned (after the burn),
        //                                            placeOrderWithTpsl(+Signed), modifyOrder(+Signed)
        //                                            moving the order, asSubAccount;
        //                                            batch and modify items:
        //                                            reason 17 (`MarketHalted`); a STOP_ON_FAILURE
        //                                            modify: `<sel>: order item {k}: <that text>`
        //   `placeOrder: market is reduce-only; only reduce-only orders are accepted`
        //                                            the same selectors; batch and modify items:
        //                                            reason 36 (`MarketReduceOnly`); a
        //                                            STOP_ON_FAILURE modify: `<sel>: order item
        //                                            {k}: <that text>`
        //   `modifyOrder: market halted`             modifyOrder, modifyOrderSigned (after the burn)
        //                                            changing only TP/SL
        //   `placeAlgoOrder: market halted`          placeAlgoOrder
        //   `placeAlgoOrderSigned: market halted`    placeAlgoOrderSigned (after the burn)
        //   `removePositionMargin: market halted`    removePositionMargin,
        //                                            removePositionMarginSigned (after the burn)
        //   `setLeverage: market halted`             setLeverage, setLeverageSigned (after the
        //                                            burn)
        //   `setMarginType: market halted`           setMarginType, setMarginTypeSigned (after the
        //                                            burn)
        //   `liquidate: market halted`               liquidate
        //   `vaultWithdraw: withdrawals are paused`  vaultWithdraw
        //   `proposeVaultChange: withdrawals are paused`
        //                                            proposeVaultChange
        //   `executeVaultChange: withdrawals are paused`
        //                                            executeVaultChange
        // and the switches' own: `not authorised: caller is not admin` (`setGuardianAddress`),
        // `not authorised: caller is not admin, guardian or market manager` (`setMarketStatus`),
        // `not authorised: caller is not admin or guardian` (`setGlobalStatus`,
        // `setWithdrawalsPaused`), `setMarketStatus: invalid status` / `setGlobalStatus: invalid
        // status` (a code above 2), `setMarketStatus: unknown market`, `getTradingStatus: unknown
        // market`, and `<selector>: invalid calldata` for each of the six.

        /// Set one market's OWN trading status (0 normal, 1 reduce-only, 2 halted). Admin, guardian
        /// or market manager. Reverts, nothing written, checked in this order: `not authorised:
        /// caller is not admin, guardian or market manager`, `setMarketStatus: invalid status`
        /// (above 2), `setMarketStatus: unknown market`. Setting the status the market already has
        /// is a success with no write and no event; otherwise emits `MarketStatusChanged`. Moving
        /// the market's own status does not move its EFFECTIVE status while the global one is
        /// stricter (`getTradingStatus`).
        function setMarketStatus(uint64 marketId, uint8 status) external;
        /// Set the GLOBAL trading status (0 normal, 1 reduce-only, 2 halted), applied to every
        /// market on top of its own. Admin or guardian (`not authorised: caller is not admin or
        /// guardian`). Reverts `setGlobalStatus: invalid status` (above 2), nothing written. The
        /// same value again is a success with no write and no event; otherwise emits
        /// `GlobalStatusChanged`.
        function setGlobalStatus(uint8 status) external;
        /// Pause (`true`) or resume (`false`) withdrawals. Admin or guardian (`not authorised:
        /// caller is not admin or guardian`). The same value again is a success with no write and
        /// no event; otherwise emits `WithdrawalsPausedChanged`. PAUSING also cancels a pending
        /// vault change in the same call (then `VaultChangeCancelled(newVault, caller)`): a change
        /// may only execute after 72 hours in which withdrawals stayed open.
        function setWithdrawalsPaused(bool paused) external;
        /// Read a market's trading status: its OWN status (also `getMarket.status`), the global
        /// status, the EFFECTIVE status (`max` of the two — the stricter, the one every rule
        /// reads) and whether withdrawals are paused. Reverts `getTradingStatus: unknown market`.
        function getTradingStatus(uint64 marketId) external view returns (uint8 marketStatus, uint8 globalStatus, uint8 effectiveStatus, bool withdrawalsPaused);
        /// ⚠️ ABI CHANGE (v44, V5b): NEW. Cancel EVERY order of a HALTED market — every user's
        /// book orders on both sides and conditional orders of every kind (fixed, closePosition,
        /// pending / activated / re-armed trailing) — at most 256 per call, for an emergency or
        /// ahead of a settlement. Admin, or the guardian when one is set (the market manager may
        /// not). Only while the market's EFFECTIVE status is halted (its own halt or the global
        /// one): nothing can be placed then, so the drain converges. (v47: an owner's own cancel of
        /// a part-filled entry with TP/SL, or a `modifyOrder` to a total already filled, still
        /// creates its legs, at most two per entry and only once. A repeated call clears them too,
        /// and after `done` no entry is left to create one.) The operator sequence is halt →
        /// `cancelMarketOrders` until `done` → resume / reduce-only / settle.
        ///
        /// Each call walks from the far end with no stored cursor: asks from the highest level,
        /// then bids from the lowest (FIFO within a level), then the conditional index (the
        /// trigger-up prices ascending, then the trigger-down prices descending), then the
        /// trailing stops (SELL, then BUY). Each order is cancelled exactly as its owner's cancel
        /// would be — `OrderCancelled` / `AlgoOrderCancelled` with reason 13 (`MarketCancel`), the
        /// owner's open-order requirement released, no money moved and no `AccountBalanceChanged`
        /// (v47: an entry's TP/SL are dropped, `OrderTpslResolved` outcome 3, and no leg is
        /// created) — and costs one of the 256; an id left behind by a filled or cancelled order
        /// costs nothing. A call that cancelled at least one order emits one
        /// `MarketOrdersCancelled` with its counts and `done`.
        ///
        /// `done` is true when the market holds no order any more (both book sides, both trigger
        /// lists and the trailing stops are empty). The call that ends `done` also RESETS the
        /// market's price2 basis (the 30 s mid window and the EWMA basis), so the first push
        /// after the resume publishes price2 = index instead of the last one-sided quote of the
        /// drain; the index, the last traded price and the mark are left alone. Reading `done`
        /// from a mined call: return data is not in the receipt, so read
        /// `MarketOrdersCancelled.done` — and a successful call that emits NO event left the
        /// market done (a call ends `done = false` only when its 256 ran out, so it cancelled 256
        /// and emitted). A call with nothing live returns `(0, 0, true)`, emits nothing, and
        /// writes only what it drops (stale index entries) or resets (the basis); a repeat writes
        /// nothing. Gas: a flat 50_000.
        ///
        /// Reverts, nothing written, in this order: `cancelMarketOrders: invalid calldata`,
        /// `not authorised: admin not initialised` / `not authorised: caller is not admin or
        /// guardian`, `cancelMarketOrders: unknown market`, `cancelMarketOrders: market is not
        /// halted`. A corrupt book, conditional index or trailing structure reverts the whole
        /// call with an `[INVARIANT] …` reason: page an operator (nothing trades meanwhile).
        function cancelMarketOrders(uint64 marketId) external returns (uint32 cancelledOrders, uint32 cancelledAlgoOrders, bool done);

        /// Push a new index price and recompute the mark price using:
        ///   Mark Price = Median(Price1, Price2, ContractPrice)
        ///   Price1 = indexPrice * [1 + fundingRate * (timeUntilNext / fundingInterval)]
        ///   Price2 = indexPrice + basis, where the basis is the market's `setBasisMode`:
        ///     0 (every market's default) — the time-weighted average of (midPrice - indexPrice)
        ///       over the 30 s before the floored timestamp, the mid recorded at the first
        ///       best-quote change of each block-second (blocks sharing a second share one sample)
        ///       and the index the one in force at the time;
        ///     1 — an EWMA of (midPrice - indexPrice) sampled by this call (tau 150 s);
        ///     either one clamped to +/-300 bps of the index this call publishes (v44: the window
        ///     average too).
        ///   ContractPrice = last on-chain fill price (falls back to indexPrice if no trades yet)
        ///
        /// The mark is floored to tickSize and held within [tickSize, maxPrice]. The median lies
        /// between Price1 (about +/-0.75% of the index at most: the funding-rate clamp) and
        /// Price2, so on a market that is not HALTED the mark this call computes lies within
        /// +/-3% of the index it publishes, less up to one tick of flooring. A HALTED market keeps
        /// its frozen mark.
        ///
        /// `timestamp` (unix seconds) may be at most 60 s ahead of the block timestamp, judged
        /// as sent, before flooring (`MAX_ORACLE_FUTURE_SKEW_SECS`); a later one reverts
        /// `updateIndexPrice: timestamp is more than 60 s ahead of the block` and changes nothing
        /// (a millisecond timestamp is refused this way). There is no lower bound: the timestamp
        /// is floored to the market's priceUpdateInterval, and if that floored window is not
        /// newer than the stored index timestamp the update is accepted and ignored (no revert,
        /// no event).
        ///
        /// However long the oracle was silent, a push that crosses the funding boundary settles
        /// ONE epoch (at this push's mark) and moves `nextFundingTime` to the first boundary after
        /// the floored timestamp — rounded up to a multiple of `priceUpdateInterval`, which it
        /// already is unless `updateMarket` changed the interval (SIDE-1).
        ///
        /// The epoch's premium samples are SLOTS at the multiples of the `priceUpdateInterval` in
        /// force (an absolute grid, SIDE-1): every accepted push is one, with its own premium; the
        /// slots between two pushes are forward-filled with the earlier one's premium; and the push
        /// that crosses the boundary first fills every slot strictly before `nextFundingTime` that
        /// way, then starts the next epoch with its own premium. The k-th slot of an epoch weighs k
        /// (`FundingRateComputed`).
        ///
        /// On a market whose EFFECTIVE trading status is HALTED ("Emergency stop") the checks above
        /// are unchanged and an accepted push records the INDEX only: `getIndexPrice` returns it,
        /// the mark is NOT recomputed (it stays frozen), no premium is sampled, no sweep runs, the
        /// first such push forfeits the running funding epoch, and `MarkPriceUpdated` carries the
        /// frozen mark. A reduce-only market is updated exactly as a normal one.
        ///
        /// ⚠️ v44 (V2b): callable by the configured oracle address ONLY (`getOracleAddress`), on
        /// a halted market too; the admin is refused like anyone else. Checked before the market
        /// is read: `not authorised: oracle not set` when none is set, else `not authorised:
        /// caller is not oracle` (they replace `not authorised: caller is not admin or oracle`).
        ///
        /// ⚠️ v46 (C): an accepted push on a market that is not HALTED is what makes its price
        /// FRESH: the mark's window becomes this push's floored window (`getPriceStaleness`), and
        /// the stale-price guard lifts in the same block. A stale-window no-op refreshes nothing.
        /// Its liquidation sweep judges at the mark it just computed, whatever the stamp's age.
        ///
        /// ⚠️ v46 (F): when the sweeps leave work behind, clear the `deferredWork` they found, are
        /// stopped by the 4-fault cap, or pass something over at a stale mark, the handler's last
        /// log is `SweepBacklog` (after `MarkPriceUpdated` and any `FundingRateComputed`);
        /// end-of-call `AccountBalanceChanged` snapshots, if any, follow it. In normal operation
        /// there is none. Never on a HALTED market (no sweep runs).
        function updateIndexPrice(uint64 marketId, uint64 indexPrice, uint64 timestamp) external;

        /// ⚠️ ABI CHANGE (v47): NEW. `updateIndexPrice` for 1 to 16 markets in one transaction:
        /// `indexPrices[i]` is the price of `marketIds[i]`, `timestamp` is that of every one of
        /// them. `marketIds` must be strictly ascending.
        ///
        /// Three stages. Each goes through the markets in ascending id and finishes before the next
        /// one starts:
        ///   0. PRICES: for each market everything `updateIndexPrice` does before its sweeps. The
        ///      timestamp is floored to the market's own `priceUpdateInterval`, and a window that
        ///      is not newer is ignored (no event, no sweep). A HALTED market records its index and
        ///      has no part in the later stages. The price events, `MarkPriceUpdated` and
        ///      `FundingRateComputed` if an epoch ended, are logged here, before any sweep (a
        ///      single push logs them after its sweeps).
        ///   1. STOPS, for each market whose mark stage 0 computed: the trailing stops' best marks,
        ///      the expiry of orders outside the band, the stop-loss / take-profit and trailing
        ///      fires, the trailing activations.
        ///   2. LIQUIDATIONS, for each market that finished stage 1: its liquidation sweep, its
        ///      `deferredWork` flag and, under `updateIndexPrice`'s rule, its `SweepBacklog`.
        /// So every margin check of the call sees all the new prices of the call, and every stop
        /// has had its turn before the first liquidation. The caps are those of a single push, for
        /// each market (`drainDeferredWork` lists them).
        ///
        /// A market WITHOUT A NEW PRICE (not listed, its window not newer, or its item skipped)
        /// keeps its mark, and the positions in it are judged and closed at that mark as usual:
        /// nothing waits for the missing price. Only the age rules apply to it: once its mark is
        /// older than 3 `priceUpdateInterval`s another market's sweep does not close its cross
        /// legs, though they still count in the account's margin; past 5 its price is stale
        /// (`getPriceStaleness`). A mark this call computed is exempt from the first rule in every
        /// sweep of the call, whatever the stamp's age.
        ///
        /// One market's failure leaves the others alone: `IndexPriceStepSkipped(marketId, stage,
        /// reason)`, for a price `updateIndexPrice` would refuse or an engine fault. So a
        /// successful call does not mean that every listed market was updated: read the events.
        /// One part is no market's: at the end of the call the accounts it touched are settled (the
        /// insurance fund clears the negative wallet of one left without a position) and their last
        /// `AccountBalanceChanged` rows are logged. An engine fault there reverts the whole call.
        ///
        /// Sending a call again is safe. A market already written at that window is ignored and not
        /// swept again; only the missing ones do work. So a market skipped at stage 0 is tried
        /// again, and one skipped at stage 1 or 2 is not: its price is recorded, and its sweeps run
        /// again at its next window.
        ///
        /// Reverts, nothing written, in this order:
        ///   `updateIndexPrices: invalid calldata` (also for a length word the calldata cannot
        ///     hold, or a non-canonical offset)
        ///   `not authorised: oracle not set` / `not authorised: caller is not oracle`
        ///   `updateIndexPrices: expected 1 to 16 markets`
        ///   `updateIndexPrices: marketIds and indexPrices differ in length`
        ///   `updateIndexPrices: marketIds must be strictly ascending`
        ///   `updateIndexPrices: timestamp is more than 60 s ahead of the block` (judged as sent)
        ///
        /// Gas: `20_000 + 50_000` per market, from the calldata's length word (a call refused for
        /// its lengths pays the 20_000 alone).
        function updateIndexPrices(uint64[] marketIds, uint64[] indexPrices, uint64 timestamp) external;

        /// Advance the index price from THIS MARKET'S OWN BOOK, for use while the external
        /// price feed has nothing to publish (a US-equity weekend, say).
        ///
        ///   IPD = max(bestBid - index, 0) - max(index - bestAsk, 0)
        ///   index += alpha * IPD,   alpha = 1 - exp(-dt/1800s), capped at 9.5% per update
        ///
        /// IPD is zero while the index sits inside the spread, so moving the index requires
        /// pushing an entire best quote past it. An empty side collapses to the side that
        /// exists; a book with no quotes leaves the index untouched.
        ///
        /// Takes NO timestamp: there is no external observation to stamp, so the block
        /// timestamp is used (floored to the market's priceUpdateInterval, like
        /// `updateIndexPrice`). A caller-supplied timestamp, even one within
        /// `updateIndexPrice`'s 60 s bound, would let one caller apply several EWMA steps
        /// inside a single block, because alpha is derived from the elapsed time.
        ///
        /// When the external feed returns, `updateIndexPrice` blends linearly from the last
        /// book-derived value to the external price over 300 seconds rather than jumping.
        ///
        /// On a market whose EFFECTIVE trading status is HALTED ("Emergency stop") it is
        /// `updateIndexPrice`'s halted push with the index ALREADY STORED: after the same
        /// stale-window no-op, the stored index is re-recorded unchanged at the new window (no EWMA
        /// step — the book it reads is frozen), the first such push forfeits the running funding
        /// epoch, and `MarkPriceUpdated` carries the frozen mark. A market with no index yet is a
        /// success with no write and no event, not the `market has no index price yet` refusal.
        ///
        /// ⚠️ v44 (V2b): callable by the configured oracle address ONLY, on a halted market too,
        /// with `updateIndexPrice`'s two refusals (`not authorised: oracle not set`, `not
        /// authorised: caller is not oracle`), checked before the market is read.
        ///
        /// ⚠️ v46 (C, F): as `updateIndexPrice` — an accepted push on a market that is not HALTED
        /// refreshes the mark's window (the floored block time), and the push may end with a
        /// `SweepBacklog` row.
        function updateIndexPriceFromBook(uint64 marketId) external;

        /// Query the latest oracle index price and its timestamp for a market. `lastTimestamp` is
        /// the INDEX's (floored) window — a push on a HALTED market advances it while the mark
        /// stays frozen ("Emergency stop"), so it is not the mark's age (`getPriceStaleness`).
        function getIndexPrice(uint64 marketId) external view returns (uint64 indexPrice, uint64 lastTimestamp);

        /// ⚠️ ABI CHANGE (v46, C): NEW. The stale-price guard's verdict for a market at the
        /// current block. `markTimestamp` is the WINDOW of the market's mark: the floored
        /// `priceUpdateInterval` window of the last accepted push that computed it (0 = never
        /// pushed; `addMarket`'s `initialMarkPrice` is not a price). `maxAge` is
        /// `STALE_PRICE_INTERVALS × priceUpdateInterval` (5 × 15 s = 75 s on devnet). `stale` is
        /// `markTimestamp == 0`, or `block.timestamp − markTimestamp > maxAge` (0 when the window
        /// is ahead of the block — an oracle stamp may lead it by up to 60 s). Measured from the
        /// floored window, so at 15 s the guard trips 60–75 s after the push itself.
        ///
        /// While a market is stale a non-reduce-only order on it is refused, and cannot be moved
        /// with `modifyOrder` (`placeOrder: market price is stale; only reduce-only orders are
        /// accepted`, batch reason 38), `removePositionMargin` there is refused, and leverage there
        /// cannot be raised; and an account holding a CROSSED position or book orders on it cannot
        /// place a non-reduce-only order on ANY market (reason 40) nor move money out of its perp
        /// wallet — see `placeOrder`. It is not a trading status: it ends with the next accepted
        /// push.
        ///
        /// A HALTED market reports its frozen mark's age, so a long halt reads stale here even
        /// though the account-wide checks exempt a halted market; a resumed market is stale until
        /// its first push. `getPriceStaleness: unknown market` for a market that does not exist.
        function getPriceStaleness(uint64 marketId)
            external view
            returns (bool stale, uint64 markTimestamp, uint64 maxAge);

        /// Query the index-price mode for a market: whether the last accepted update came from
        /// the book, the sub-unit-resolution accumulator behind `getIndexPrice`, and the
        /// handover ramp (`rampFrom` is 0 when no ramp is in flight).
        function getIndexMode(uint64 marketId) external view returns (bool fromBook, uint128 indexScaled, uint64 rampFrom, uint64 rampStartTs, uint8 basisMode);

        /// Query the current funding state for a market.
        /// interestRate is in getMarket.
        ///
        /// `nextFundingTime` 0 means no epoch is running: funding is off, or no oracle push has
        /// been accepted since it was switched on (SIDE-1, see `updateMarket`) — or since the
        /// market resumed from a halt, whose first push forfeited the epoch ("Emergency stop").
        /// `fundingRate` is the last SETTLED rate: kept while funding is off or the market is
        /// halted, zeroed when funding is switched on.
        ///
        /// ⚠️ RETURN NAMES CHANGED (metadata only — the selector is unchanged, return names are not
        /// hashed, so a name-bound decoder sees a field vanish rather than a wrong value):
        /// `lastFundingRate` → `fundingRate` and `nextFundingTs` → `nextFundingTime`.
        ///
        /// This is §7.1.2 enforcement, not cosmetics. The market's funding rate was spelled two
        /// ways across the ABI — `fundingRate` on `FundingSettled` and `FundingRateComputed`,
        /// `lastFundingRate` only here — which is the exact failure mode (one quantity, several
        /// names) that §7.1.2 exists to prevent, and the majority spelling also matches the
        /// published `@markPrice` stream's documented "Funding rate". `nextFundingTime` likewise
        /// matches the published "Next funding time". Each quantity now has ONE spelling across
        /// events, selectors and the docs.
        ///
        /// SUFFIX NOTE: `nextFundingTime` sits next to `MarkPriceUpdated.priceWindowTs`, which keeps
        /// `Ts`, and that difference is deliberate — see that event's `priceWindowTs` entry. `Time`
        /// marks a wall-clock instant a consumer publishes; `Ts` marks an internal timestamp-derived
        /// key that must NOT be published as a time. Different quantities, so different names is
        /// correct; §7.1.2 is one name per QUANTITY, not one suffix per type.
        function getFundingState(uint64 marketId) external view returns (int64 fundingRate, uint64 fundingInterval, uint64 nextFundingTime);

        // ── API key management (ed25519 signed orders) ────────────────────
        /// Register an ed25519 public key in slot `keyId` for the caller.
        /// expiry: Unix-second timestamp after which the key is rejected. 0 = never expires.
        /// Overwrites the slot if already occupied.
        /// NOTE: keyId 255 is reserved for the official frontend UI.
        /// ⚠️ v46 (D): refuses a key that would be expired on arrival,
        /// `registerApiKey: expiry must be 0 or in the future` (`expiry != 0 && expiry <= block
        /// timestamp`). The key gets the LEGACY permission set (`API_KEY_PERMISSIONS_LEGACY` =
        /// TRANSFER, every market; `getApiKeyPermissions` → `(true, 0x01, [])`): everything a v46
        /// key can be granted, but NOT a permission a later round adds (that round decides, and
        /// the default is not granted). Emits `ApiKeyRegistered` only — no `ApiKeyPermissionsSet`
        /// follows it. ⚠️ Re-registering a slot that holds a RESTRICTED key through this selector
        /// WIDENS it to the legacy set: rotate scoped keys with `registerApiKeyWithPermissions`.
        function registerApiKey(uint8 keyId, bytes32 pubkey, uint64 expiry) external;
        /// Remove the key in slot `keyId` for the caller (by signature, a key removes ITSELF:
        /// `revokeApiKeySigned`).
        function revokeApiKey(uint8 keyId) external;
        /// ⚠️ ABI CHANGE (v46, A2): NEW. The API key in slot `keyId` of `account` revokes ITSELF,
        /// authenticated by its own ed25519 signature — so whoever holds a leaked key can kill it
        /// without native gas, and a frontend can "log out" its session key. Same effect and event
        /// as `revokeApiKey` (`ApiKeyRevoked(account, keyId)`).
        /// Message: "perpdex_v1_key_revoke"(21) || chainId(8) || account(20) || timestamp(8)
        ///          || recvWindow(8) || keyId(1)
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        /// SELF ONLY: the key revoked is the key that signed, and there is no target argument. A
        /// key cannot revoke another key of its account (a leaked key could otherwise lock the
        /// owner out of the others); other keys go through the wallet's `revokeApiKey`, or each
        /// key's own signature. An EXPIRED key cannot revoke itself (it signs nothing: refused
        /// `revokeApiKeySigned: api key has expired`, nothing written) — the wallet removes it.
        /// Every signature of the key not yet submitted is dead once this lands: it is refused at
        /// the key check (`<sel>: no api key registered for account`), before anything is written.
        /// ⚠️ Re-registering the SAME public key in the slot within ~65 s re-arms those unsubmitted
        /// signatures (true of `revokeApiKey` too): after a leak, rotate to a NEW key.
        /// Spent by submission, as on `placeOrderSigned` (no refusal can follow the checks: the key
        /// was just loaded). ONE SIGNATURE PER PAYLOAD PER SECOND: no client id; a resubmission is
        /// refused at the key check once the first has landed. EOA-direct only; refused through
        /// `asSubAccount` (a sub's key revokes itself with `account` = the sub). No trading status
        /// or switch refuses it, and no key permission (v46 D): a restricted key revokes itself.
        function revokeApiKeySigned(
            address account,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;
        /// Query one key slot for a user. Returns zero pubkey and zero expiry when not set.
        function getApiKey(address user, uint8 keyId) external view returns (bytes32 pubkey, uint64 expiry);
        /// Query all registered key slots for a user.
        function getApiKeys(address user) external view returns (uint8[] keyIds, bytes32[] pubkeys, uint64[] expiries);
        /// ⚠️ ABI CHANGE (v46, D): NEW. `registerApiKey` with a permission scope: register the
        /// ed25519 `pubkey` in slot `keyId` for the caller (overwriting the slot, as
        /// `registerApiKey` does), with
        /// * `permissions`, a GRANT mask: bit 0 = `API_KEY_PERM_TRANSFER`, the two signed
        ///   transfers (`transferToPerpSigned` / `transferFromPerpSigned`). Any other bit is
        ///   refused (`unknown permission bits`), so a later round can add one. Adding or removing
        ///   position margin has no bit: it is trading, scoped by the whitelist;
        /// * `marketIds`, a market WHITELIST: at most `MAX_API_KEY_MARKETS` (30), no duplicate,
        ///   each a listed market, in any order (stored ascending). EMPTY = every market, including
        ///   markets listed later; a non-empty list is closed (a market listed later is not in it).
        /// The whitelist binds every signed call that touches a market: orders (`placeOrderSigned`,
        /// `batchPlaceOrdersSigned` items, `modifyOrdersSigned` new orders), cancels (the TARGET
        /// order's market: `cancelOrderSigned`, `batchCancelOrdersSigned` items,
        /// `modifyOrdersSigned` cancels), `modifyOrderSigned` (v47; the target order's market too),
        /// `placeAlgoOrderSigned`, `cancelAlgoOrderSigned` (its `marketId` argument),
        /// `cancelAllOrdersSigned`, `setLeverageSigned`, `setMarginTypeSigned`,
        /// `addPositionMarginSigned`, `removePositionMarginSigned`.
        /// `revokeApiKeySigned` is never restricted, and nothing restricts the wallet's own direct
        /// calls. Every refusal comes AFTER the signature is spent (a re-registration can widen
        /// the slot, so a refused signature must not stay replayable): `placeOrder: api key not
        /// permitted for this market` (batch place reason 39), `cancelOrder: api key not permitted
        /// for this market` (batch cancel reason 5; a target that is unknown, another account's or
        /// an untriggered conditional keeps its own text), `modifyOrder: api key not permitted for
        /// this market` for `modifyOrderSigned`, `<sel>: api key not permitted for this market` for
        /// the others, and `<sel>: api key lacks the transfer permission` for the two transfers. A
        /// key re-registered with fewer markets cannot cancel the orders and conditionals it left
        /// in the dropped ones, and those conditionals still fire: the wallet cancels them.
        /// Checks, all before any write, in this order: the `marketIds` length against the
        /// calldata BEFORE decoding (a length word the calldata cannot hold, or a non-canonical
        /// offset: `registerApiKeyWithPermissions: invalid calldata`; a well-formed length over 30:
        /// `… too many markets (max 30)`), the calldata, `… pubkey cannot be zero`, `… expiry must
        /// be 0 or in the future`, `… unknown permission bits`, `… too many markets (max 30)`,
        /// `… duplicate marketId`, `… unknown market`.
        /// Emits `ApiKeyRegistered(user, keyId, pubkey, expiry)` and, at the NEXT log index,
        /// `ApiKeyPermissionsSet(user, keyId, permissions, marketIds)`. Allowed through
        /// `asSubAccount` (a master scopes its sub's key; the key signs with `account` = the sub).
        /// A key registered here as `(0x01, [])` is the legacy set, indistinguishable from a
        /// `registerApiKey` key.
        function registerApiKeyWithPermissions(
            uint8 keyId,
            bytes32 pubkey,
            uint64 expiry,
            uint8 permissions,
            uint64[] calldata marketIds
        ) external;
        /// ⚠️ ABI CHANGE (v46, D): NEW. The permission scope of slot `keyId` of `user`:
        /// `registered` false (and `(0, [])`) for an empty slot; a `registerApiKey` key reads
        /// `(true, 0x01, [])`, the same as a `registerApiKeyWithPermissions` key with TRANSFER and
        /// no whitelist — the two are equivalent. `marketIds` ascending; empty = every market.
        /// `getApiKey` / `getApiKeys` are unchanged.
        function getApiKeyPermissions(address user, uint8 keyId)
            external view returns (bool registered, uint8 permissions, uint64[] marketIds);

        // ── Signed order submission ───────────────────────────────────────
        /// Place an order for `account`, authenticated by ed25519 signature.
        /// Message: "perpdex_v1_order"(16) || chainId(8) || account(20) || marketId(8) || side(1)
        ///          || price(8) || quantity(8) || orderType(1) || tif(1) || clientOrderId(16)
        ///          || timestamp(8) || recvWindow(8) || keyId(1) || flags(1)
        /// ⚠️ EVERY signed message begins `prefix || chainId(8 BE)`. The chain id BINDS the
        /// signature to this deployment: without it a payload valid here is byte-identically valid
        /// on testnet, on mainnet and on both sides of any fork, and the replay guard does not help
        /// because its seen-signature set is per-chain — burning a signature on one chain leaves it
        /// live on the others. This is EIP-155 / EIP-712's `chainId`, with the prefix playing
        /// `name` + `version`. The contract address is deliberately NOT bound: there is one PerpDEX
        /// precompile address and it is identical on every deployment, so it would separate nothing.
        ///
        /// ⚠️ `flags` IS part of the signed message. It must be: a signature that did not cover it
        /// could be resubmitted with the bit flipped, turning a reduce-only order into one that can
        /// open, or the reverse.
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        /// keyId: which API key slot to verify against.
        /// orderId = keccak256(signature) — replay protection via the seen-signature set.
        /// A signature is single-use and is spent by SUBMISSION, not by success: once this call has
        /// passed the key, recvWindow, expiry, signature and duplicate checks, resubmitting the
        /// same signature reverts with "duplicate signature" EVEN IF this call was then rejected.
        /// To retry, sign again with a LATER second's timestamp.
        ///
        /// ⚠️ ONE SIGNATURE PER PAYLOAD PER SECOND — the replay rule of EVERY signed selector,
        /// stated here once:
        /// * Spent by submission. Every submission that passes the key, recvWindow, expiry,
        ///   signature and duplicate checks spends its signature, whatever happens next — filled,
        ///   rested, cancelled or refused — on every signed selector alike. A refusal BY those
        ///   checks, or by the calldata checks ahead of them (bad calldata, no key, outside
        ///   recvWindow, an expired key, a bad signature, a duplicate), spends nothing.
        /// * The guard is keyed on the signature BYTES (`keccak256(signature)`), and `timestamp` is
        ///   whole Unix SECONDS. With a deterministic (RFC 8032) ed25519 signer one key over one
        ///   message is always the same 64 bytes, so the same request signed twice within one
        ///   second IS the same signature, and every submission after the first reverts
        ///   "duplicate signature (already submitted)". 0G seals several blocks a second, so a
        ///   client can see an outcome and act again inside that second — a re-quote after a fill,
        ///   a retry after a refusal — and re-signing the same payload there reproduces the spent
        ///   signature.
        /// * Two identical ORDERS in one second need different client ids: `clientOrderId` here
        ///   and per item of `batchPlaceOrdersSigned`, `clientAlgoId` on `placeAlgoOrderSigned`.
        ///   The id is signed, so the signature — and every id derived from it — changes.
        /// * A message with NO client id (the transfers, `setLeverageSigned`,
        ///   `setMarginTypeSigned`, the cancels, `modifyOrderSigned`): wait for the next second, or
        ///   change any signed field. Every field of every signed message is covered, `recvWindow`
        ///   included, so that too gives a new signature (a value above 60 still acts as 60).
        /// * A NON-deterministic (randomized-nonce) signer produces a new signature at every
        ///   signing, so the guard does not dedupe a re-signed retry: both execute. It is a replay
        ///   guard, not an idempotency key — a client that wants an idempotent retry re-sends the
        ///   SAME signed bytes and never re-signs.
        /// v46 (D): a key whose whitelist (`registerApiKeyWithPermissions`) excludes `marketId`
        /// is refused first after the burn, `placeOrder: api key not permitted for this
        /// market` (the batch items' reason 39). Keys from `registerApiKey` cover every market.
        /// v46 (C): the stale-price refusals of `placeOrder` apply, after the burn.
        function placeOrderSigned(
            address account,
            uint64 marketId,
            uint8 side,
            uint64 price,
            uint64 quantity,
            uint8 orderType,
            uint8 tif,
            bytes16 clientOrderId,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            uint8 flags,
            bytes calldata signature
        ) external returns (bytes32 orderId);

        /// ⚠️ ABI CHANGE (v47): NEW. `placeOrderWithTpsl` for `account`, authenticated by ed25519
        /// signature.
        /// Message: "perpdex_v1_tpsl_order"(21) || chainId(8) || account(20) || marketId(8)
        ///          || side(1) || price(8) || quantity(8) || orderType(1) || tif(1)
        ///          || clientOrderId(16) || tpTriggerPrice(8) || slTriggerPrice(8)
        ///          || timestamp(8) || recvWindow(8) || keyId(1) || flags(1)
        /// Everything else is `placeOrderSigned`'s: orderId = keccak256(signature), one signature
        /// per payload per second, spent by SUBMISSION, and the order of the checks — the calldata,
        /// the key, recvWindow, the expiry, the signature, the duplicate, then the burn, then the
        /// key's market scope (`placeOrder: api key not permitted for this market`), then every
        /// refusal of `placeOrderWithTpsl` with that selector's texts, the triggers included.
        /// Both triggers are signed: a relayer can neither change nor drop them.
        function placeOrderWithTpslSigned(
            address account,
            uint64 marketId,
            uint8 side,
            uint64 price,
            uint64 quantity,
            uint8 orderType,
            uint8 tif,
            bytes16 clientOrderId,
            uint64 tpTriggerPrice,
            uint64 slTriggerPrice,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            uint8 flags,
            bytes calldata signature
        ) external returns (bytes32 orderId);

        /// Cancel an order for `account`, authenticated by ed25519 signature.
        /// Message: "perpdex_v1_cancel"(17) || chainId(8) || account(20) || orderId(32) || marketId(8)
        ///          || timestamp(8) || recvWindow(8) || keyId(1)
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        /// keyId: which API key slot to verify against.
        /// marketId is part of the signed message for ABI compatibility but ignored by the cancel logic.
        /// A signature is single-use and spent by SUBMISSION, as on `placeOrderSigned`:
        /// resubmitting it reverts with "duplicate signature" even if the cancel was refused.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`): a
        /// cancel has no client id, so the same cancel signed twice within one second is the same
        /// signature, and the second reverts "duplicate signature" — never "order not found". Wait
        /// for the next second, or change `recvWindow`, to sign it again.
        /// v46 (D): a key whose whitelist excludes the TARGET order's market is refused after the
        /// burn, `cancelOrder: api key not permitted for this market` (the batch items' reason
        /// 5) — after `order not found`, `not owner` and an untriggered conditional's refusal,
        /// which keep their texts.
        function cancelOrderSigned(
            address account,
            bytes32 orderId,
            uint64 marketId,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;

        /// Cancel up to MAX_BATCH_CANCEL (256) orders for `account`, authenticated by ONE
        /// ed25519 signature covering the whole batch.
        ///
        /// Message: "perpdex_v1_batch_cancel"(23) || chainId(8) || account(20) || keyId(1) || timestamp(8)
        ///          || recvWindow(8) || N(4, big-endian) || N x orderId(32)
        /// N is inside the digest, so the batch's size, content and order cannot be tampered with.
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        ///
        /// Replay protection, as on every signed selector: the signature is burned in the
        /// seen-signature set after verification, unconditionally — including a batch in which
        /// every item was rejected, and a batch whose post-write item failure reverted the whole
        /// transaction (the burn is sticky: it survives the revert). Resubmitting the same
        /// signature reverts the whole call.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`):
        /// the same id list signed twice within one second is the same signature, and the second
        /// reverts "duplicate signature". Another list (another id, or the same ids in another
        /// order) or another `recvWindow` is another signature; otherwise wait for the next second.
        ///
        /// Returns the same index-aligned 34-byte-per-item `statuses` blob as batchCancelOrders,
        /// under the same per-item / whole-transaction contract.
        /// v46 (D): an item whose target's market is outside the key's whitelist is a tag-0
        /// record, reason 5 (`cancelOrder: api key not permitted for this market`); the other
        /// items proceed.
        function batchCancelOrdersSigned(
            address account,
            uint8 keyId,
            uint64 timestamp,
            uint64 recvWindow,
            bytes32[] orderIds,
            bytes calldata signature
        ) external returns (bytes statuses);

        /// ⚠️ ABI CHANGE (v44, V5a): NEW. `cancelAllOrders` for `account`, authenticated by
        /// ed25519 signature — the API-key path (Binance's `DELETE allOpenOrders`). Same effect,
        /// events and return.
        /// Message: "perpdex_v1_mass_cancel"(22) || chainId(8) || account(20) || marketId(8)
        ///          || timestamp(8) || recvWindow(8) || keyId(1)
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        /// keyId: which API key slot to verify against.
        /// A signature is single-use and spent by SUBMISSION, as on `placeOrderSigned`: the checks
        /// before the burn are the key, the window, the key's expiry, the signature and the
        /// duplicate probe; an unknown market is refused AFTER it
        /// (`cancelAllOrdersSigned: unknown market`), and an account with nothing to cancel gets
        /// `(0, 0)` with the signature spent.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`): a
        /// cancel-all has no client id, so the same one signed twice within one second is the same
        /// signature, and the second reverts "duplicate signature". Change `recvWindow` to sign
        /// another within that second.
        /// ⚠️ It cancels what the account holds WHEN IT RUNS — orders placed after it was signed
        /// included. A relay delayed by up to the window (60 s, plus the 5 s clock allowance)
        /// therefore also cancels those: sign with a short `recvWindow`.
        /// EOA-direct only, like every signed selector; refused through `asSubAccount` (a sub's own
        /// API key signs for the sub).
        /// v46 (D): a key whose whitelist excludes `marketId` is refused first after the burn,
        /// `cancelAllOrdersSigned: api key not permitted for this market`.
        function cancelAllOrdersSigned(
            address account,
            uint64 marketId,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external returns (uint32 cancelledOrders, uint32 cancelledAlgoOrders);

        /// Place up to MAX_BATCH_PLACE (64) orders for `account`, authenticated by ONE ed25519
        /// signature covering the whole batch.
        ///
        /// Message: "perpdex_v1_batch_order"(22) || chainId(8) || account(20) || keyId(1) || timestamp(8)
        ///          || recvWindow(8) || N(4, big-endian)
        ///          || N x [ marketId(8) || side(1) || price(8) || quantity(8) || orderType(1)
        ///                   || tif(1) || clientOrderId(16) || flags(1) ]   // 44 bytes per item
        /// N is inside the digest, so the batch's size, content and order cannot be tampered with.
        /// timestamp: Unix seconds. recvWindow: max age in seconds (capped at 60).
        ///
        /// orderId derivation differs from the direct path — it does NOT touch the per-user nonce:
        ///   orderId[k] = keccak256(signature || uint32(k) big-endian)
        /// i.e. index-distinct and bound to this one signature. (The single-order `placeOrderSigned`
        /// uses the raw keccak256(signature), which would collide across the N items of a batch.)
        ///
        /// Replay protection, as on every signed selector: the signature is burned in the
        /// seen-signature set right after verification, unconditionally — including a batch in
        /// which every item was rejected, which matters here because a batch returns Ok on partial
        /// acceptance; and the burn survives a whole-transaction revert too (sticky), so a batch
        /// whose post-write item failure reverted cannot be replayed either. Resubmitting reverts
        /// the whole call.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`):
        /// the same batch signed twice within one second is the same signature, and the second
        /// reverts "duplicate signature". To send identical orders again within that second,
        /// change an item's `clientOrderId` (every item is in the digest, and every orderId
        /// changes with the signature).
        ///
        /// Returns the same index-aligned 34-byte-per-item `statuses` blob as batchPlaceOrders,
        /// under the same per-item / whole-transaction contract.
        /// v46 (D): an item on a market outside the key's whitelist is a tag-0 record, reason 39
        /// (`placeOrder: api key not permitted for this market`); the other items proceed.
        function batchPlaceOrdersSigned(
            address account,
            uint8 keyId,
            uint64 timestamp,
            uint64 recvWindow,
            PlaceItem[] orders,
            bytes calldata signature
        ) external returns (bytes statuses);

        /// ⚠️ ABI CHANGE (v46, B): NEW. `modifyOrders` for `account`, authenticated by ONE ed25519
        /// signature covering the whole call: the same two lists, modes, order of operations,
        /// per-item rules, records, events, limits and gas.
        ///
        /// Message: "perpdex_v1_modify"(17) || chainId(8) || account(20) || keyId(1)
        ///          || timestamp(8) || recvWindow(8) || mode(1) || Nc(4, big-endian)
        ///          || Nc x orderId(32) || Np(4, big-endian)
        ///          || Np x [ marketId(8) || side(1) || price(8) || quantity(8) || orderType(1)
        ///                    || tif(1) || clientOrderId(16) || flags(1) ]
        /// = 71 + 32·Nc + 44·Np bytes; each new order is `batchPlaceOrdersSigned`'s 44-byte item.
        /// Both counts are inside the digest, so the size, the content, the order and the boundary
        /// between the two lists cannot be tampered with, and `mode` is signed, so a relayer cannot
        /// turn STOP_ON_FAILURE into ALLOW_FAILURE. timestamp: Unix seconds. recvWindow: max age in
        /// seconds (capped at 60).
        ///
        /// orderId derivation is `batchPlaceOrdersSigned`'s — the per-user nonce is not touched:
        ///   orderId[k] = keccak256(signature || uint32(k) big-endian), `k` its index in
        ///   `newOrders`.
        ///
        /// The calldata checks (lengths, caps, `mode`: `modifyOrdersSigned: invalid mode`,
        /// `…: empty batch`, `…: too many cancels (max 256)`, `…: too many orders (max 64)`) come
        /// BEFORE the key and spend nothing. Then, as on every signed selector, the signature is
        /// spent by SUBMISSION once it has passed the key, recvWindow, expiry, signature and
        /// duplicate checks: every refusal after that — a STOP_ON_FAILURE refusal
        /// (`modifyOrdersSigned: cancel item {k}: …` / `… order item {k}: …`, nothing cancelled or
        /// placed) included — leaves it burned, and so does a whole revert by an item fault (the
        /// burn is sticky). ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on
        /// `placeOrderSigned`): change a new order's `clientOrderId`, or `recvWindow`, to send the
        /// same modify again within one second. A relay delayed by up to the window places the
        /// signer's prices late, as `batchPlaceOrdersSigned` does: sign with a short `recvWindow`,
        /// and use STOP_ON_FAILURE when a re-quote must not land after a fill.
        /// EOA-direct only, like every signed selector; refused through `asSubAccount` (a sub's own
        /// API key signs with `account` = the sub).
        /// v46 (D): the key's whitelist binds both lists — a cancel target's market and a new
        /// order's: under STOP_ON_FAILURE the call reverts after the burn, `modifyOrdersSigned:
        /// cancel item {k}: cancelOrder: api key not permitted for this market` / `… order item
        /// {k}: placeOrder: …`; under ALLOW_FAILURE the item is a tag-0 record, reason 5 / 39.
        function modifyOrdersSigned(
            address account,
            uint8 keyId,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 mode,
            bytes32[] cancelOrderIds,
            PlaceItem[] newOrders,
            bytes calldata signature
        ) external returns (bytes cancelStatuses, bytes placeStatuses);

        /// ⚠️ ABI CHANGE (v47): NEW. `modifyOrder` for `account`, authenticated by ed25519 signature.
        /// Message: "perpdex_v1_single_modify"(24) || chainId(8) || account(20) || orderId(32)
        ///          || price(8) || totalQuantity(8) || tpslMode(1) || tpTriggerPrice(8)
        ///          || slTriggerPrice(8) || timestamp(8) || recvWindow(8) || keyId(1)
        /// = 134 bytes, integers big-endian. timestamp: Unix seconds. recvWindow: max age in seconds
        /// (capped at 60).
        /// The refusals that need only the arguments (`modifyOrder: totalQuantity must be > 0`,
        /// `… invalid tpslMode`, `… a trigger price needs its tpslMode bit`) come BEFORE the key and
        /// spend nothing. Then, as on every signed selector, the signature is spent by SUBMISSION
        /// once it has passed the key, recvWindow, expiry, signature and duplicate checks, and every
        /// refusal of `modifyOrder` from `order not found` on leaves it spent. The key's market scope
        /// is checked right after the target: `modifyOrder: api key not permitted for this market`.
        /// ONE SIGNATURE PER PAYLOAD PER SECOND (the replay rule, stated on `placeOrderSigned`). A
        /// fill between signing and execution is no problem: `totalQuantity` is the total, so the
        /// order never fills more than was signed for.
        /// EOA-direct only, like every signed selector; refused through `asSubAccount` (a sub's own
        /// API key signs with `account` = the sub).
        function modifyOrderSigned(
            address account,
            bytes32 orderId,
            uint64 price,
            uint64 totalQuantity,
            uint8 tpslMode,
            uint64 tpTriggerPrice,
            uint64 slTriggerPrice,
            uint64 timestamp,
            uint64 recvWindow,
            uint8 keyId,
            bytes calldata signature
        ) external;

        // ── Events ───────────────────────────────────────────────────────
        event AdminInitialized(address indexed admin);
        // Emitted by `acceptAdmin` (two-step admin): `newAdmin` took the role from `previousAdmin`.
        event AdminTransferred(address indexed previousAdmin, address indexed newAdmin);
        event ApiKeyRegistered(address indexed user, uint8 keyId, bytes32 pubkey, uint64 expiry);
        event ApiKeyRevoked(address indexed user, uint8 keyId);
        // ⚠️ ABI CHANGE (v46, D): NEW. Emitted by `registerApiKeyWithPermissions` only, at the log
        // index right AFTER its `ApiKeyRegistered`: the slot's permission mask and its whitelist
        // as stored (ascending; empty = every market). INDEXER RULE: an `ApiKeyRegistered` whose
        // next log (index + 1) is not an `ApiKeyPermissionsSet` for the same `(user, keyId)`
        // registered a legacy key — permissions 0x01, every market.
        event ApiKeyPermissionsSet(
            address indexed user,
            uint8 keyId,
            uint8 permissions,
            uint64[] marketIds
        );

        // Feeds: /income (TRANSFER type), balance history. Emitted by `vaultDeposit`: `user` is
        // the CREDITED account (with the vault's `depositFor` it is not the payer — the payer is
        // only in the vault's own `Deposited` event).
        event Deposit(address indexed user, uint256 amount);
        // Feeds: /income (TRANSFER type), balance history. Emitted by `vaultWithdraw`: `user` is
        // the debited account (the recipient of the tokens is in the vault's `Withdrawn` event).
        event Withdraw(address indexed user, uint256 amount);

        // Feeds: custody vault changes. `initVault` emits `VaultChanged(0, vault)`;
        // `executeVaultChange` emits `VaultChanged(oldVault, newVault)`.
        event VaultChanged(address indexed previousVault, address indexed newVault);
        // Feeds: the vault-change timelock (alert on every one). `proposeVaultChange`: the change
        // from `currentVault` to `newVault` may execute from `executableAt` through `expiresAt`.
        event VaultChangeProposed(address indexed currentVault, address indexed newVault, uint64 executableAt, uint64 expiresAt);
        // A pending change to `newVault` is gone without executing: `cancelVaultChange`, a new
        // proposal replacing it, or `setWithdrawalsPaused(true)` — `by` is that call's caller. Each
        // proposal ends in at most one `VaultChangeCancelled` or `VaultChanged` (one that expired
        // untouched ends in neither until it is replaced or cancelled).
        event VaultChangeCancelled(address indexed newVault, address indexed by);
        // Feeds: the two-step admin transfer. `transferAdmin`: `currentAdmin` nominated
        // `pendingAdmin` (zero = the nomination is cancelled). `AdminTransferred` follows only when
        // the nominee calls `acceptAdmin`, at the latest at this event's block time + 604_800 s
        // (v44: the nomination's `expiresAt`, inclusive; the event itself is unchanged).
        event AdminTransferStarted(address indexed currentAdmin, address indexed pendingAdmin);

        // Feeds: internal wallet movement history
        event TransferToPerp(address indexed user, uint64 amount);
        event TransferFromPerp(address indexed user, uint64 amount);
        // Feeds: sub-account directory. `name` exists ONLY here (it is not stored on-chain).
        event SubAccountCreated(address indexed master, address indexed subAccount, uint8 index, string name);
        // Feeds: inter-account transfer history. Wallets: 0 = SPOT, 1 = PERP. Followed (at the end
        // of the call) by one `AccountBalanceChanged(reason = 8)` per account touched.
        event InternalTransfer(address indexed from, address indexed to, uint8 fromWallet, uint8 toWallet, uint64 amount);
        /// Account BALANCE after-image — our `ACCOUNT_UPDATE`'s `B[]` leg, and nothing else.
        ///
        /// # The payload is exactly what the trigger can guarantee
        ///
        /// This event used to carry ELEVEN fields: the whole account-level margin roll-up
        /// (`totalMarginBalance`, `totalUnrealizedProfit`, `totalInitialMargin`,
        /// `totalPositionInitialMargin`, `totalOpenOrderInitialMargin`, `totalMaintMargin`,
        /// `availableBalance`). Seven of those are gone, because they are things Binance publishes on
        /// **REST `/fapi/v2/account`**, not on the user stream. Binance's measured `ACCOUNT_UPDATE`
        /// payload (R14, mainnet, 2026-08-21, `misc/evidence/binance-run14-user-stream.json`) carries
        /// per-asset balances `B[{a, wb, cw, bc}]` and per-position `P[...]` — **no account-level
        /// margin totals at all.**
        ///
        /// Keeping them here was not merely un-Binance-like, it was INCONSISTENT. We adopted
        /// Binance's TRIGGER (a placement or a cancel publishes nothing — measured, and enforced by
        /// `storage::mark_account_snapshot_dirty`) while keeping the wider payload, and a placement
        /// DOES move `totalOpenOrderInitialMargin` and therefore `availableBalance`. So the event
        /// shipped fields whose freshness its own trigger did not guarantee. Narrowing the payload
        /// fixes that from the payload side: **every field below can only change at a write that
        /// marks the user**, so a stream consumer's copy of these four is never stale.
        ///
        /// `getAccount(address)` is the sole source of the seven that left — and they are LIVE
        /// quantities (they move with the mark while the user does nothing), so a stream could not
        /// have kept them fresh under any trigger short of one that fires on every price update.
        ///
        ///   usdcBalance              spot / withdrawal-layer USDC. NOT part of any total below.
        ///   totalWalletBalance       Binance `wb` — GROSS perp wallet = cross + Σ isolatedWallet.
        ///   totalCrossWalletBalance  Binance `cw` — the STORED `perp_wallet_balance`, verbatim.
        ///
        /// ## All three are STORED SCALARS, so emitting this costs ONE load
        ///
        /// `wb` is not walked. `Σ isolatedWallet` is the incrementally maintained
        /// `UserAccount::total_position_margin` (moved only by `storage::save_position`, from a delta it
        /// gets out of a position read it was already paying for), so `wb = cw + that` is one addition
        /// on the same account blob `usdcBalance` and `cw` come off. The emit path used to walk the
        /// per-user market index and load a position blob per member market — up to 17 reads per
        /// published snapshot, on the fill path. `getAccount` still walks (it loads every position
        /// anyway) and the two are compared in debug builds on every snapshot, so the stored aggregate
        /// cannot drift silently.
        ///
        /// ## `usdcBalance` is a deliberate EXTENSION, not a Binance field
        ///
        /// Binance's futures user stream carries no spot balance at all — the futures wallet is the
        /// only asset it reports. We keep `usdcBalance` anyway because `vaultDeposit` / `vaultWithdraw` /
        /// `transferToPerp` / `transferFromPerp` move it and every one of them is a trigger site
        /// (they all write the account), so publishing it costs one field on a snapshot that is
        /// already being emitted and saves the consumer a poll it would otherwise have to make on
        /// exactly the events it cares most about. It is an addition to the Binance shape, and a
        /// consumer porting from Binance should expect it rather than look for it in the docs.
        ///
        /// ## `bc` is deliberately ABSENT
        ///
        /// Binance's `B[].bc` is the *balance change excluding PnL and commission* — a DELTA, not a
        /// level. Publishing it would require a per-account baseline held across the transaction:
        /// precisely the `BTreeMap`-of-pre-images + repeated `PublicAccountBalance` construction that
        /// was deleted for cost (see `storage::mark_account_snapshot_dirty`, "Derived from WHICH
        /// WRITE, never from comparing values"). A stream consumer that wants a delta can diff two
        /// consecutive snapshots for the same user, which is strictly more information than `bc`
        /// (`bc` excludes PnL and fees; the diff of two levels includes everything).
        ///
        /// ## Positions are NOT here, and do not need to be
        ///
        /// `PositionChanged` is our `P[]` analogue, and it is assembled into this push by
        /// **ADJACENCY** rather than by ABI fusion. Three rules, and they are a contract:
        ///
        /// 1. every `AccountBalanceChanged` is exactly ONE `ACCOUNT_UPDATE` push;
        /// 2. it is followed by **0..N `PositionChanged` rows**, which are that push's `a.P[]`;
        /// 3. those rows are **CONTIGUOUS**, immediately after this event, and terminated by the
        ///    first non-`PositionChanged` event.
        ///
        /// So an indexer holds the header first and appends rows until the run ends — no correlation
        /// key, no buffering, no second encoding of the same facts in an array here. Two corollaries
        /// follow and are enforced in `debug_assertions` builds by the guard in `crate::events` (which
        /// sits on the emit path itself, so it covers every path, not the ones a test remembered):
        ///
        /// * every `PositionChanged` in a group carries THIS event's `user`;
        /// * there are no ORPHAN `PositionChanged` rows — every one sits inside some group.
        ///
        /// A **0-position group is legitimate**: a deposit, a withdrawal, a transfer, the fee
        /// recipient's cut, and the settled end-state row after a multi-leg liquidation all move a
        /// wallet without moving a position. `a.P[]` is simply empty.
        ///
        /// ⚠️ Rule 3 is why the header comes BEFORE its rows and not after. It used to come after
        /// ("a snapshot closes the rows that caused it"), which reads the same to a human and is
        /// unassemblable by adjacency: the rows would have to be buffered against a header that might
        /// never arrive, and a trailing row from another user would be silently mis-attributed.
        ///
        /// ⚠️ `perpWalletBalance` (`uint64`, floored at 0) is GONE and has been for two revisions. It
        /// is `totalCrossWalletBalance`: the same quantity, SIGNED and UNCLAMPED, and named the
        /// way `getAccount` / `getAccountMargin` name it. The floor was a real blind spot rather than a
        /// cosmetic one — a negative cross wallet IS reachable (a maker close fee the M1-capped
        /// opening margin could not absorb; see `types::UserAccount::perp_wallet_balance` and
        /// `trading::tests::a_maker_close_fee_is_the_only_remaining_way_to_a_negative_wallet`), so an
        /// operator watching only the event stream could not see a deficit accumulate. Nothing on this
        /// event is clamped.
        ///
        /// ⚠️ ABI CHANGE (overflow → tx fails, never halt; T1): `totalWalletBalance` and
        /// `totalCrossWalletBalance` are `int128` (were `int64`), so topic0 moved. The stored wallet
        /// and `Σ pos.margin` are `i128` and the header is their TOTAL sum, so building this event
        /// can never fail — it is published from post-write paths (a maker mid-match, a funding
        /// settle, an ADL fill, the end-of-call drain), where a failing header used to be an `Err`
        /// after writes, and on the liquidation sweep a node halt. The data word is the same 32
        /// bytes for every value that fits `int64`.
        ///
        /// GRANULARITY: **one per ECONOMIC EVENT**, not one per transaction. Three rules, and a party
        /// falls under exactly one of them per event:
        ///
        /// * a **MAKER** whose resting order is filled: **one per FILL.** A maker order is consumed at
        ///   most once per taker sweep, so this is also one per maker order. The row is emitted inside
        ///   the match, immediately after that fill's `Trade` and immediately BEFORE that fill's
        ///   `PositionChanged` (the `Trade` is outside the group). A maker REBATE is already in this
        ///   row: it is credited to the cross wallet (`totalCrossWalletBalance`, and so
        ///   `totalWalletBalance`), never to the position's margin, so it shows in the header and not
        ///   in the `PositionChanged` row.
        /// * a **TAKER**: **one per ORDER**, after the order has settled (so a batch of K crossing
        ///   items publishes K rows for the initiator, one per item). This INCLUDES the taker leg of
        ///   a liquidation close, which used to be suppressed: a liquidation is legitimately several
        ///   pushes (the close, the clearance fee, each ADL fill), not one settled end-state, and
        ///   suppressing the close's header orphaned the close's position row.
        /// * **funding**, **add/removePositionMargin**, the **liquidation residual close**, and each
        ///   **ADL** fill: **one per economic event**, inline, immediately before that event's own
        ///   position row. A funding settle followed by a margin add is two pushes; one ADL fill is
        ///   two pushes (one for the liquidated user, one for the counterparty). The one exception
        ///   is the funding settle of a CROSSED position (cross P2): its payment lands in the cross
        ///   wallet and nothing on the position changes, so its group has NO position row — a
        ///   0-position `FUNDING_FEE` group right after its `FundingSettled` (Binance's B-only
        ///   push, F32).
        /// * **everything else** — vaultDeposit / vaultWithdraw / transferToPerp / transferFromPerp,
        ///   `setLeverage`, the fee recipient, and the settled end state after a multi-leg
        ///   liquidation — **one per user per transaction**, drained at the end of the call in
        ///   ascending address order, always as a 0-position group. The fee recipient's row
        ///   reflects its NET intake: taker fees and maker commissions less the maker rebates
        ///   they funded.
        ///
        /// A **SELF-TRADE emits BOTH** legs for the same address: the maker-leg row at the fill and
        /// the taker-leg row at the end of the order. The maker leg is deliberately not suppressed —
        /// that would make a maker's own notification conditional on who the counterparty turned out
        /// to be. Only a FOK taker can still self-trade: self-trade prevention cancels or stops
        /// every GTC / IOC / market taker at its own order, and a user whose only part in a match
        /// is such a CANCELLED order (or a K9-cancelled one) gets no `ORDER`-reason row — no money
        /// moved. A funding payment realised when the walk first touches that user still publishes
        /// its own `FundingSettled` group, including its `FUNDING_FEE` row.
        ///
        /// ⚠️ **Consumers must take the LAST row per user**, exactly as they already must for
        /// `PositionChanged`. A user can legitimately appear several times in one transaction, and a
        /// maker row for a user may PRECEDE a later taker row for that same user. Every row is a true
        /// after-image at its own moment; the last is the settled state.
        ///
        /// What this replaced, and why: the unit used to be the transaction, which is the TAKER's
        /// unit. Coalescing a maker's fills into it made a maker's notification cadence a function of
        /// an unrelated party's batching — a 64-item batch filling maker M on items 3, 17 and 40 gave M
        /// one row, at the end of a transaction M never participated in, for three separate economic
        /// events of M's own.
        ///
        /// No row is a half-updated account. It no longer follows from "emitted last" and is instead
        /// established per emit point: the taker's is taken after her margin/fee debit has landed, and
        /// a maker's is the state the match is about to persist for that fill (derived from the match
        /// working copy, whose convergence on the store is asserted in debug builds).
        ///
        /// ⚠️ TRIGGER: a user is included only if the transaction moved that user's WALLET or a
        /// POSITION's stored state. A pure placement and a pure cancel publish NOTHING — and, unlike
        /// before, that is now a complete statement about this payload rather than a caveat on it:
        /// neither of them can move any of the three balances above. The `Σ ooIM` term they DO move
        /// lives on `getAccount` only. Full citation on `storage::mark_account_snapshot_dirty`, which
        /// is where the filter lives; the agreement between this payload and that trigger is pinned by
        /// `trading::tests::account_snapshot_events::placement_and_cancel_cannot_move_any_published_field`.
        ///
        /// ## `reason` — Binance's `a.m`, and WHY it is indexed
        ///
        /// `reason` is `AccountUpdateReason` (perp-core `types::account`): 0 = `ORDER`,
        /// 1 = `FUNDING_FEE`, 2 = `DEPOSIT`, 3 = `WITHDRAW`, 4 = `MARGIN_TRANSFER` (an isolated
        /// position's margin against the wallet — `add`/`removePositionMargin`), 5 =
        /// `ASSET_TRANSFER` (`transferToPerp` / `transferFromPerp`, wallet ↔ wallet), 6 =
        /// `ADJUSTMENT` (protocol-forced, no order: the liquidation residual closed at mark, both
        /// ADL legs, the post-close dust write-off), 7 = `INSURANCE_CLEAR` (the move settles against
        /// the insurance fund: the liquidation clearance fee, `depositInsuranceFund` /
        /// `executeInsuranceFundWithdrawal`,
        /// and — ⚠️ ABI CHANGE (cross P3), owner decision Q8 — the clearance of a negative wallet
        /// at the end of the call that closed the account's last position, WHATEVER the call (a
        /// user close, a maker fill, a fired stop, a liquidation): a 0-position row at the
        /// cleared 0, after the row that published the deficit),
        /// 8 = `INTERNAL_TRANSFER` (ours — no exact Binance `a.m` equivalent: `internalTransfer`,
        /// value moved between two accounts; the sender's and the receiver's rows both carry it),
        /// 9 = `MARGIN_TYPE_CHANGE` (Binance's code for a margin-type switch — DEFINED but carried
        /// by no row: `setMarginType` moves no balance and publishes only `MarginTypeChanged`).
        /// **255 = `Multiple`**, also ours and not Binance's: the end-of-call drain publishes one
        /// row per user, so two DIFFERENT causes can fold into it, and rather than pick one label and
        /// lie about the other the row says "several". Switch on this field with a default branch.
        ///
        /// Without it the header says only *that* an account moved, and a consumer had to infer the
        /// cause from what surrounds the group — "was there a `Trade` just before it, a
        /// `FundingSettled`, nothing at all". That inference breaks the first time a stream position
        /// changes, and this ABI's history is largely stream positions changing.
        ///
        /// It is **indexed**, spending the third of four topic slots (`user` stays topic[1], so
        /// nothing that reads the subject positionally moves). The reason is that a `reason` in the
        /// data half is only filterable client-side, after the log has already been shipped: an
        /// indexer that wants funding rows only, or an operator watching for `INSURANCE_CLEAR`, can
        /// now express that as an `eth_getLogs` topic filter. It costs nothing here — this
        /// precompile's gas is FLAT PER SELECTOR and never per event or per topic (see the
        /// `SELECTORS` table in `crate::call`), and logs are not part of the perp block commitment.
        event AccountBalanceChanged(
            address indexed user,
            uint8   indexed reason,
            uint256 usdcBalance,
            int128  totalWalletBalance,
            int128  totalCrossWalletBalance
        );
        /// `setUserFeeRates`, one per account written (a master, then its subs): rates in ppm,
        /// `makerFeePpm` signed (negative = a maker rebate rate).
        event UserFeeRatesUpdated(address indexed user, int64 makerFeePpm, uint64 takerFeePpm);
        /// `setMaxMakerRebate`: the new bound `R`, in ppm.
        event MaxMakerRebateUpdated(uint64 maxMakerRebatePpm);
        /// `setMarketFeeRates`: the market's new default rates in ppm, and the caller (the admin or
        /// the market manager). Emitted on every success, the rates unchanged included.
        event MarketFeeRatesUpdated(uint64 indexed marketId, uint64 makerFeePpm, uint64 takerFeePpm, address indexed by);
        /// ⚠️ ABI CHANGE (v44, V4): NEW. `setMarketMinNotional`: the market's new minimum order
        /// notional in quote units (`0` = none), and the caller (the admin or the market manager).
        /// Emitted on every success, the value unchanged included. `addMarket`'s 10 USDC default
        /// is announced by no event: read it with `getMarketMinNotional`.
        event MarketMinNotionalUpdated(uint64 indexed marketId, uint64 minNotional, address indexed by);
        /// `setFeeRecipient`: the STORED recipient before and after — zero means "none set, the
        /// fees follow the admin", so the effective recipient is `newRecipient` when non-zero, else
        /// the CURRENT admin (an indexer tracks `AdminTransferred` for the latter; `acceptAdmin`
        /// emits no `FeeRecipientUpdated`). Emitted on every call, the value unchanged included.
        event FeeRecipientUpdated(address indexed previousRecipient, address indexed newRecipient);
        /// `setWithdrawalLimit`: the limit before and after (`type(uint128).max` = no limit).
        /// Emitted on every success, the value unchanged included.
        event WithdrawalLimitUpdated(uint128 previousLimit, uint128 newLimit);

        // Emitted once per accepted placeOrder / placeOrderSigned call, before any matching.
        // Fires only when validation passes; a reverted tx emits nothing. Once per order id: an order
        // that `modifyOrder` moves (v47) has `OrderModified` instead, and `price` and `quantity` here
        // are then no longer its current ones.
        // Feeds: /allOrders (initial record), /openOrders (pending state)
        /// flags: the accepted modifier bitfield (bit 0 = reduceOnly, bits 3:2 = STP mode — `00`
        ///   is EXPIRE_MAKER, the default), echoed so the flags are recoverable from the EVENT
        ///   STREAM (the `@order` stream's `V`). The mode is echoed for FOK and PostOnly too,
        ///   though STP never applies to them, and a liquidation close's STP bits carry no meaning
        ///   at all.
        ///   Without it the only off-chain route is decoding `placeOrder` calldata and re-deriving
        ///   order ids per batch item, which is not something an indexer can do. `uint8` rather
        ///   than `bool` so a later bit costs no ABI round.
        event OrderPlaced(address indexed user, uint64 indexed marketId, bytes32 indexed orderId, uint8 side, uint64 price, uint64 quantity, uint8 orderType, uint8 tif, bytes16 clientOrderId, uint8 flags);

        /// ⚠️ ABI CHANGE (v47): NEW. The order left its place in the book under new terms
        /// (`modifyOrder(+Signed)`). `quantity` is its new total, `filledQuantity` what it had filled
        /// before this call. Same order, same id: side, tif, flags and client id are those of its
        /// `OrderPlaced`.
        /// Remove its book entry here. What follows in this call is what follows a placement, with
        /// this order as the taker: `Trade` rows, then `OrderRested` for what rests (a new entry, at
        /// the back of its level), or `OrderExpired`, or nothing more if it filled completely. So
        /// `filledQuantity`, plus the `Trade`s of this order from here on, is what it has filled.
        /// Not emitted when only the TP/SL change, nor when the new total ends the order
        /// (`OrderCancelled` reason 0). The user stream's frame is `x = AMENDMENT`.
        event OrderModified(address indexed user, uint64 indexed marketId, bytes32 indexed orderId, uint64 price, uint64 quantity, uint64 filledQuantity);

        // ── Conditional (algo) orders ───────────────────────────────────────────────────────────
        //
        // A conditional order has its OWN placed/cancelled events because, until it triggers, it is
        // not an order in the book sense — it has no price level, no queue position and no
        // open-order requirement, so emitting `OrderPlaced` for it would put something in an
        // indexer's order book that is not there.
        //
        // At trigger it becomes an ordinary order and from that point the ordinary events describe
        // it: `AlgoOrderTriggered` is the hand-off, immediately followed by the `OrderPlaced` /
        // `Trade` / `OrderRested` the ordinary placement path emits.

        /// A conditional order was accepted. `algoId` is its id in BOTH namespaces: after trigger
        /// the ordinary events carry the same value as `orderId`, so a consumer can stitch the two
        /// halves of its life together without a mapping table.
        ///
        /// `flags` is the byte as SENT (bit 0 reduceOnly, bit 1 closePosition, bits 3:2 STP mode).
        /// Each STP mode has one encoding, so its bits 3:2 equal those of the fired order's
        /// `OrderPlaced.flags` — the mode the trigger inherits.
        ///
        /// For TRAILING_STOP_MARKET (`orderType` 4): `triggerPrice` is the effective activation
        /// price — the stored mark when it was sent as 0, in which case `AlgoOrderActivated`
        /// follows in the same transaction — and `price` the callback rate in bps.
        event AlgoOrderPlaced(address indexed user, uint64 indexed marketId, bytes32 indexed algoId, uint8 side, uint8 orderType, uint64 triggerPrice, uint64 price, uint64 quantity, uint8 tif, bytes16 clientAlgoId, uint8 flags);

        /// The trigger fired. `markPrice` is the mark that fired it — NOT `triggerPrice`, so the
        /// gap between the two (how far the mark jumped past the trigger in one update) is visible
        /// on the wire rather than something a consumer has to infer. For a trailing stop
        /// `triggerPrice` is the stop that fired (tick-rounded, as `getAlgoOrder.currentStop`), not
        /// the activation price it was placed with.
        event AlgoOrderTriggered(address indexed user, uint64 indexed marketId, bytes32 indexed algoId, uint64 triggerPrice, uint64 markPrice);

        /// A TRAILING_STOP_MARKET order activated — Binance's `ALGO_UPDATE` `ia` turning true.
        /// From here it trails the best mark since this tick, starting at `markPrice` (the mark of
        /// the tick that activated it, which after a gap can be well past the activation price),
        /// and `stopPrice` is its first stop (tick-rounded). Emitted ONCE per order: in the
        /// placement transaction when it was placed with activation price 0, else in the
        /// oracle push (or `drainDeferredWork`) that reached the activation price.
        ///
        /// There is no event when the stop moves — that would be one log per order per tick in a
        /// trend. It needs none: `best = max(markPrice, every later MarkPriceUpdated.markPrice)`
        /// (min for a BUY) and the stop formula in `placeAlgoOrder` reproduce it exactly, and
        /// `getAlgoOrder` reports both.
        event AlgoOrderActivated(address indexed user, uint64 indexed marketId, bytes32 indexed algoId, uint64 markPrice, uint64 stopPrice);

        /// A conditional order was removed. `reason` shares the `CancelReason` space with
        /// `OrderCancelled` so one decoder covers both. Usually an UNTRIGGERED one (0 = its owner
        /// cancelled it — `cancelAlgoOrder(+Signed)`, or v44's `cancelAllOrders(+Signed)` —, …).
        /// 11 (`PositionClosed`) — a position-bound order (closePosition, a trailing stop, or a leg
        /// of an entry's TP/SL) whose position went flat or flipped: Binance's `GTE_GTC` `EXPIRED`.
        /// v47: the match that ends the position cancels it, with no `AlgoOrderTriggered`, also
        /// inside another user's transaction. There is nothing to do. A match looks at a bounded
        /// number of conditional orders for this. One it did not reach is dead, and ends with 11
        /// later unless something else cancels it first: with a later match that ends the account's
        /// position there, in the same way; after its `AlgoOrderTriggered`, as below; or, for a
        /// trailing stop still WAITING for its activation price, when that price is reached (it
        /// never triggered nor activated, so no `AlgoOrderTriggered` either).
        /// Four reasons can follow a FIRED trigger (`AlgoOrderTriggered`
        /// immediately precedes them) and then mean the trigger is spent with nothing placed (no
        /// `OrderPlaced`):
        ///   * 6 (`ReduceOnlyWouldOpen`) — nothing was left to reduce at trigger time;
        ///   * 10 (`TriggerRejected`) — the matcher refused the ordinary order it became: an
        ///     unfillable FOK, a crossing PostOnly, a refused rest. Binance's `ALGO_UPDATE`
        ///     `REJECTED` ("denied by the matching engine");
        ///   * 11 (`PositionClosed`) — the position it was bound to had ended before (even if a new
        ///     one is open now);
        ///   * 12 (`TriggerFaulted`, T4) — the ordinary order it became FAILED AFTER IT HAD STARTED
        ///     WRITING: an engine fault (a bug or an overflow), not a market refusal. Every write of
        ///     that placement was rolled back (no `OrderPlaced` / `Trade` of it survives); a
        ///     `SweepItemSkipped` (kind 2) with the reason text follows. Never produced in normal
        ///     operation — page an operator.
        /// 13 (`MarketCancel`, v44) — the admin or the guardian cleared the HALTED market with
        /// `cancelMarketOrders` (an untriggered conditional of any kind; the call's
        /// `MarketOrdersCancelled` follows its cancels).
        /// 14 (`OcoSiblingFilled`, v47) — the other leg of the same entry's TP/SL closed all of the
        /// quantity the two protected, and the position holds other quantity (else it is 11). There
        /// is nothing to do.
        /// Order in the stream: what a match cancels because it moved a position (11 here, a
        /// reduce-only eviction on `OrderCancelled`) comes before the `PositionChanged` of its
        /// TAKER, but after that of a maker.
        event AlgoOrderCancelled(address indexed user, uint64 indexed marketId, bytes32 indexed algoId, uint8 reason);

        // ── TP/SL attached to an entry (v47) ────────────────────────────────────────────────────

        /// ⚠️ ABI CHANGE (v47): NEW. The order carries TP/SL: logged directly after its `OrderPlaced`
        /// (`placeOrderWithTpsl(+Signed)`), and again whenever `modifyOrder(+Signed)` changes them,
        /// with the resulting pair. The latest one holds. A trigger price of 0 means that one is
        /// absent, and its id is then 0 too. The ids are those the legs will have IF they are created
        /// (always the same for an order): no such conditional order exists until
        /// `OrderTpslResolved` with outcome 0.
        event OrderTpslAttached(address indexed user, uint64 indexed marketId, bytes32 indexed orderId, uint64 tpTriggerPrice, uint64 slTriggerPrice, bytes32 tpAlgoId, bytes32 slAlgoId);

        /// ⚠️ ABI CHANGE (v47): NEW. The entry has ended, or its owner took its TP/SL off (4), and
        /// this became of them. An order whose latest TP/SL event is an `OrderTpslAttached` always
        /// gets exactly one, in the call that ends the entry — for a resting one often another
        /// user's, an oracle push or a liquidation — or that removes them.
        /// `outcome` (`TpslOutcome`, perp-core `types::order`):
        ///   0 `Armed` — the legs exist: one `AlgoOrderPlaced` per trigger follows, the take-profit
        ///     first, each for `quantity`;
        ///   1 `NotFilled` — nothing of the entry had filled;
        ///   2 `NothingOpen` — it filled, but these TP/SL have nothing to protect: its fills closed
        ///     an opposite position, the position they opened has ended, or they came before the
        ///     order carried any TP/SL (`modifyOrder` can add them later, and again after both were
        ///     removed). ⚠️ In the last case that position can be OPEN, and nothing of this order
        ///     protects it: use `placeAlgoOrder`;
        ///   3 `Cleared` — it was removed by `cancelAllOrders(+Signed)`, the cancel-all of a
        ///     liquidation or of ADL, or `cancelMarketOrders`, which remove the conditional orders
        ///     too, whatever had filled. Read it here, not from the cancel reason: an entry of an
        ///     account in liquidation that a taker meets in the book is cancelled with the same
        ///     reason 3 and resolves as 0, 1 or 2;
        ///   4 `Removed` — `modifyOrder(+Signed)` removed both triggers, or the last one. The entry
        ///     goes on without them (an `OrderTpslAttached` may follow in a later call), unless the
        ///     same call ends it.
        /// `quantity` is 0 for 1 to 4.
        /// Position, for 0 to 3: after the entry's `OrderCancelled` or `OrderExpired`. An entry
        /// that filled in full has no such event: a taker's row comes after its own
        /// `PositionChanged`, a maker's at the end of the match, in the order the match met them.
        event OrderTpslResolved(address indexed user, uint64 indexed marketId, bytes32 indexed orderId, uint64 quantity, uint8 outcome);

        /// ⚠️ ABI CHANGE (v47): NEW. The other leg of the same TP/SL fired and closed part of what
        /// the two protect: `algoId` is now for `quantity`, its new remaining quantity. It stays
        /// armed at its trigger. `quantity` is the leg's own: after a manual reduction it can be more
        /// than the open position. The fired leg may itself be re-armed for the same quantity, with
        /// no event of its own (`placeAlgoOrder`); read `getAlgoOrder`.
        event AlgoOrderReduced(address indexed user, uint64 indexed marketId, bytes32 indexed algoId, uint64 quantity);

        // Emitted when a limit order rests in the book (after any immediate fills).
        // quantity = the resting quantity (original qty minus any fills that happened first).
        // v47: once more, for the same id, each time `modifyOrder` moves the order and something
        // rests: after that call's `OrderModified`, with the new price, everything not filled yet as
        // the quantity, an `assumingPrice` of that moment, and `clientOrderId` 0, which the engine
        // does not store (the order keeps the one of its `OrderPlaced`).
        // Feeds: /openOrders (confirm resting), /allOrders (status=NEW/PARTIALLY_FILLED),
        //        and the `@order` websocket stream's `b`/`a` (see `assumingPrice`).
        //
        // `assumingPrice` — this order's FROZEN Assuming Price, the margin basis its resting
        // notional is charged at. `quantity × assumingPrice` (floored to quote units by
        // `calc_value`) IS this order's contribution to the user's `bidNotional` / `askNotional`,
        // i.e. the `@order` stream's `b` / `a` fields, and Σ over the user's resting orders on a
        // side equals `getPositionRisk`'s aggregate for that side exactly.
        //
        // IT IS EMITTED BECAUSE IT IS NOT DERIVABLE ANYWHERE ELSE. For a SELL it is
        // `max(⌈lastTraded × 1.0015⌉, markPrice, limit)` evaluated AT THE INSTANT OF PLACEMENT and
        // then frozen for as long as the order rests (R12). An indexer without this field would
        // have to reimplement that rule AND snapshot it at the right moment against a mark and a
        // last-traded price it only sees through other logs. The EVALUATION TIMING of exactly this
        // rule caused a live state leak on val0 (there used to be a second resolution of `T` with
        // `save_last_traded_price` between the two — see THE FREEZE in `trading::rest_in_book`), so
        // it is precisely the kind of rule that must have ONE evaluation, on chain, published.
        //
        // EMITTED UNCONDITIONALLY, on both sides, even though a BUY's Assuming Price is always its
        // own `price` (no markup on the buy side — MEASURED, R11). Suppressing it for buys, or
        // documenting it as "sells only", would make a consumer remember an asymmetry to compute
        // `b` the same way it computes `a`. One rule, `quantity × assumingPrice`, serves both.
        //
        // It is a MARGIN BASIS AND NOTHING ELSE: the book level, the insert position, the fill
        // price and the fee all key on `price`. `assumingPrice >= price` for a sell and
        // `== price` for a buy, so it must NOT be shown to a user as the order's price.
        //
        // `flags` — the same bitfield as `OrderPlaced.flags` (bit 0 reduceOnly, bits 3:2 the STP
        // mode the order was placed with). A resting order's own mode is never read by the
        // matcher — only a taker's is — so this is an echo for the `@order` stream's `V`, not a
        // statement of how the order will be treated.
        event OrderRested(address indexed user, uint64 indexed marketId, bytes32 indexed orderId, uint8 side, uint64 price, uint64 quantity, uint8 tif, bytes16 clientOrderId, uint64 assumingPrice, uint8 flags);
        // Feeds: /openOrders (remove), /allOrders (status=CANCELED, updateTime)
        //
        // `reason` is `CancelReason` (perp-core `types::order`): 0 = the owner asked (cancelOrder /
        // cancelOrderSigned / batchCancelOrders / cancelAllOrders(+Signed), the last two v44, or,
        // v47, a `modifyOrder(+Signed)` to a total not above what had filled),
        // 1 = taker margin cover mid-match, 2 = maker fill
        // rejected as opening-into-insolvency (an ISOLATED open below maintenance or past its tier,
        // or — cross P3 — a CROSSED open on a wallet with no cash: at or below zero after the
        // fill's own close leg), 3 = the owner was liquidated, 4 = the order was
        // stranded out of band at the touch and the mark update expired it, 5/6/7 = reduce-only
        // eviction (position shrank / would open / overtaken by a normal order), 8 = the owner was
        // an ADL counterparty, 9 = self-trade prevention (a same-address GTC / IOC / market taker
        // whose mode is EXPIRE_MAKER or EXPIRE_BOTH met this order; its WHOLE remaining quantity is
        // cancelled — the stream's `X = EXPIRED_IN_MATCH`), 10 = a triggered conditional order was
        // rejected by the matcher, 11 = a position-bound conditional's (closePosition, trailing
        // stop or, v47, a TP/SL leg) position closed or flipped after placement (10 and 11 on
        // `AlgoOrderCancelled` only), 13 = the admin or the guardian cleared the HALTED market with
        // `cancelMarketOrders` (v44; on both events), 14 = the other leg of a TP/SL pair closed
        // what the two protected (v47; on `AlgoOrderCancelled` only).
        //
        // Without it this event was byte-identical for a user cancel and a protocol kill (three
        // indexed fields, no data) and — under delete-on-terminal — `getOrder` answers "not found"
        // for both, so an MM could not tell "my cancel landed" from "my order was taken away".
        // `reason != 0` is the whole test for "I did not ask for this"; treat it as a signal to
        // re-read `getAccount`, since a protocol cancel shrinks Bid/Ask (and therefore raises
        // availableBalance) with no AccountBalanceChanged of its own — see the note on
        // `storage::mark_account_snapshot_dirty`.
        event OrderCancelled(address indexed user, bytes32 indexed orderId, uint64 indexed marketId, uint8 reason);

        // Feeds: /allOrders (status=EXPIRED, or EXPIRED_IN_MATCH for reason 9, updateTime), and the
        //        `@order` stream's terminal frame for an expiry.
        //
        // THE TERMINAL EVENT OF A TAKER REMAINDER THAT WILL NEVER REST: an IOC / market order that
        // did not fully fill, or any order whose walk self-trade prevention STOPPED (a GTC
        // included; v47: also one `modifyOrder` moved, after it filled something in that call).
        // Before it, such an order ended with NO terminal event at all:
        // `cancel_unfilled_remainder` set `OrderStatus::Expired` in memory, delete-on-terminal then
        // removed the record so `getOrder` answered "not found", and the stream read
        // `OrderPlaced → Trade × N → (nothing)`.
        //
        // `filledQuantity` — how much of the order executed, `quantity − expiredQuantity` (for a moved
        //                    order everything since it was placed, and the total of its
        //                    `OrderModified`). It lets a
        //                    consumer reconcile the stream's cumulative `z` against a number the
        //                    engine computed rather than one summed from `Trade` logs it hopes it
        //                    received all of.
        // `expiredQuantity` — the remainder that was discarded. Always > 0: a fully filled order has
        //                    no remainder and is not an expiry (see below).
        // `reason` — WHY it expired (`ExpiryReason`, perp-core `types::order`):
        //              0 = the time-in-force: the walk ran out of liquidity, hit the limit price or
        //                  the fill-time band, or reached the 64-order maker-touch cap (Q1; see
        //                  `placeOrder`). Also an EXPIRE_MAKER walk that cancelled its owner's
        //                  orders and THEN ran out of book — STP did not stop it.
        //              9 = self-trade prevention: the walk was stopped at the taker's own resting
        //                  order (EXPIRE_TAKER / EXPIRE_BOTH). The same number as the
        //                  `OrderCancelled` reason for the maker leg, so one decoder reads both
        //                  legs.
        //            Without it an EXPIRE_TAKER expiry is unexplained on chain: the resting order
        //            it stopped at is untouched and emits nothing.
        //
        // ── WHY A SEPARATE EVENT AND NOT `OrderCancelled` ───────────────────────────────────────
        //
        // ⚠️ DO NOT MERGE THIS INTO `OrderCancelled`, with or without a new `CancelReason`. The
        // invariant that EVERY `OrderCancelled` names an order that ACTUALLY RESTED is load-bearing:
        // a downstream projector keys its open-order map on `OrderRested` and broke with "cancelled
        // order not found" the last time an expiry was reported as a cancel. An IOC remainder never
        // rested — there is no book entry, no `OrderRested`, nothing for a projector to remove — so
        // it cannot go on that event. That invariant now has a runtime guard (`events.rs`,
        // `rested_guard`), so re-merging them will fail tests rather than reach a projector; the
        // same guard checks the converse (an `OrderExpired` names an order placed in that call that
        // never rested, or moved in that call and not resting again since).
        //
        // ── WHY EMIT IT AT ALL, GIVEN IT IS DERIVABLE ───────────────────────────────────────────
        //
        // For a TIF expiry it IS derivable: a consumer knows `tif`/`orderType` from `OrderPlaced`
        // and can reason "an IOC never rests, so any unfilled remainder is dead". (An STP expiry is
        // not derivable at all — see `reason`.) It is emitted anyway for three reasons.
        //
        // 1. THAT DERIVATION IS ENGINE POLICY, NOT ARITHMETIC. It hardcodes *which TIFs rest* into
        //    every consumer. Add a TIF that rests conditionally and every one of them is silently
        //    wrong — no error, just orders that never close. (STP is exactly such a rule: a GTC
        //    stopped by it does not rest.)
        // 2. ABSENCE IS A FRAGILE SIGNAL TO SCOPE. "No `OrderRested` followed this `OrderPlaced`"
        //    requires knowing where the following-window ENDS. Inside a 64-item batch one
        //    transaction carries dozens of interleaved order lifecycles; getting that window wrong
        //    is invisible until it is wrong.
        // 3. BINANCE EMITS IT EXPLICITLY, so without it the backend must SYNTHESISE the frame — and
        //    thereby decide, off chain, the moment an order died. Measured (internal R15, mainnet):
        //    the last fill still reports `PARTIALLY_FILLED`, and the terminal state arrives as a
        //    separate, FILL-LESS frame with `l = 0` and `z` unchanged. The terminal frame is a
        //    genuinely distinct event, not an annotation on the last fill — which is why this is an
        //    event of its own and why it is emitted AFTER the last `Trade`.
        //
        // ── THE EXACT FIRING SET ────────────────────────────────────────────────────────────────
        //
        // Emitted iff the taker order's final status is `OrderStatus::Expired`, which
        // `cancel_unfilled_remainder` is the ONLY producer of, and only when `remaining > 0`. Its
        // call sites are exactly three paths:
        //
        // * `execute_limit_order`'s `TimeInForce::Ioc` branch — a partial fill, or no fill at all
        //   (reason 0, or 9 when STP stopped the walk).
        // * `execute_market_order` — same, plus the case where the price band stops the walk.
        // * `execute_limit_order`'s `TimeInForce::Gtc` branch, ONLY when self-trade prevention
        //   stopped the walk (EXPIRE_TAKER / EXPIRE_BOTH) — reason 9 — or when the maker-touch cap
        //   stopped the walk of a FIRED conditional's GTC child — reason 0 (its conditional is
        //   re-armed, see `placeAlgoOrder`). Either way the remainder does not rest. A GTC that is
        //   SUBMITTED, or that `modifyOrder` moves (v47), never gets here on the cap: it is refused
        //   whole.
        //
        // NOT emitted for:
        // * FOK — `ensure_fok_filled` returns `Err` on any remainder, so the whole order reverts and
        //   there is no partially-filled FOK to report a remainder for. (STP never applies to FOK.)
        // * GTC / PostOnly otherwise — a remainder RESTS (`OrderRested`), and if the rest is
        //   refused `raise_rest_refusal` reverts the whole order. Neither reaches an expiry. (A
        //   submitted or moved GTC over the touch cap is refused whole too.)
        // * An order that `modifyOrder` moves (v47) when self-trade prevention stops it with nothing
        //   filled in that call: the call is refused and the order stays where it was.
        // * A FULLY FILLED order of any kind — no remainder, and its terminal state is already
        //   unambiguous from `z == q`.
        // * A resting order killed by the protocol (out-of-band sweep, liquidation, maker-cover,
        //   self-trade prevention's maker leg) — that IS a cancel of something that rested, and
        //   stays on `OrderCancelled` with its `reason`.
        event OrderExpired(address indexed user, uint64 indexed marketId, bytes32 indexed orderId, uint64 filledQuantity, uint64 expiredQuantity, uint8 reason);

        // Feeds: /trades, /historicalTrades, /aggTrades, /klines, /ticker/24hr, /myTrades, and the
        //        `@order` stream's per-fill `o.rp`.
        // tradeId: global sequential counter for fromId pagination and firstId/lastId in 24hr ticker
        //
        // ── takerFee / makerFee — this fill's fees, in USDC micro-units (6-decimal) ─────────────
        //
        // takerFee (uint64): this fill's SHARE of the ONE taker fee the order pays. The taker is
        //   charged once, on the order's summed notional, `F = floor(Σ n_i · t / 1e6)` (rates in
        //   ppm); fill k's share is `floor(C_k·t/1e6) − floor(C_{k−1}·t/1e6)` with `C_k` the
        //   running notional, so `Σ takerFee` over an order's fills is EXACTLY `F` — no N−1
        //   rounding gap. 0 throughout a liquidation close (its taker fee is waived) and for a
        //   0-fee taker.
        //
        // makerFee (int64, SIGNED):
        //   * `> 0` — the commission a maker at a non-negative rate PAID for this fill;
        //   * `< 0` — the REBATE a maker at a negative rate was CREDITED, post-cap:
        //       `−makerFee = min(floor(n · |rate| / 1e6), takerFee)`
        //     i.e. paid in full unless this fill's taker share is smaller. A 0-fee taker or a
        //     liquidation close therefore pays its makers no rebate (makerFee 0), while a
        //     positive-rate maker in the same match still pays.
        //   The rate is the one the resting order SNAPSHOTTED when it started resting, not its
        //   owner's current rate.
        //
        // FEE-RECIPIENT IDENTITY. Per match, the fee recipient's wallet credit and the rise in
        // `getMarketFeeTotal` are both `Σ (takerFee + makerFee)` over the match's fills — never
        // negative, since each rebate is at most its own fill's takerFee. The fee recipient is
        // never debited for a rebate.
        //
        // ⚠️ makerFee was `uint64` until the rebate; widening it changed the event SIGNATURE and so
        // `Trade`'s topic0. A decoder still filtering on the old signature does not fail — it
        // silently receives no trades.
        //
        // ── takerRealizedPnl / makerRealizedPnl — the `@order` stream's `o.rp` ──────────────────
        //
        // Gross close PnL FOR THIS ONE FILL, for each side, in USDC micro-units; signed. EXCLUDES
        // released margin, fees and funding — the same quantity, with the same exclusions, that
        // `PositionChanged.realizedPnl` carries, only apportioned to the individual fill instead of
        // to the position update. Zero when that side's leg of the fill opened or increased rather
        // than reduced: on a FLIP only the closing leg earns `rp`, matching measured Binance
        // (internal R15).
        //
        // WHY THIS PAIR LIVES HERE. `Trade` is already the canonical "one fill" record, already
        // names both parties, and already carries a per-side scalar pair (`takerFee`/`makerFee`);
        // a second such pair needs no new concept. It is a genuine information gap and NOT
        // derivable downstream: `rp` depends on the position's average entry basis at the instant
        // of the fill, which no other log exposes per fill. `PositionChanged.realizedPnl` gives
        // the maker's (one position update per fill) but the taker's is aggregated over the WHOLE
        // order — so a backend could not split a multi-fill taker order without reimplementing
        // engine arithmetic, and reimplementing it is exactly what re-opens the ±1 phantom
        // mint/burn class (see `settlement::finalize_core`'s apportionment note).
        //
        // Measured Binance behaviour (internal R15, mainnet, 10 fills): `rp` is apportioned PER
        // FILL, not accumulated onto the last one, and `ACCOUNT_UPDATE.a.P[].cr` is exactly the
        // rolling sum of it (10/10 exact). So a consumer sums these to get `cr`.
        //
        // ⚠️ THESE ARE PER-EVENT DELTAS, NOT LEVELS. Sum them; never take the last.
        //
        // The per-fill taker values are apportioned from the SAME aggregate the state mutation
        // used, by telescoping differences, so `Σ takerRealizedPnl` over an order's fills is
        // EXACTLY the `PositionChanged.realizedPnl` emitted for that order — bit for bit, with no
        // rounding residual. `makerRealizedPnl` is not apportioned at all: the maker settles once
        // per fill, so it is that fill's own value verbatim, and equals the `realizedPnl` on the
        // maker's `PositionChanged` for the same fill.
        event Trade(uint64 indexed marketId, uint64 tradeId, bytes32 takerOrderId, bytes32 makerOrderId, address taker, address maker, uint64 price, uint64 quantity, uint8 takerSide, uint64 takerFee, int64 makerFee, int64 takerRealizedPnl, int64 makerRealizedPnl);

        /// Feeds: /positionRisk (history), /income (REALIZED_PNL), and — since the `@position`
        /// WebSocket stream was removed — the whole of `ACCOUNT_UPDATE.a.P[]`.
        ///
        /// ## This event IS `a.P[]`, and is deliberately SELF-CONTAINED
        ///
        /// The user stream no longer has a position channel: positions ride inside the account
        /// update. So an indexer builds a `P[]` entry from ONE of these and nothing else — it must
        /// not have to join a mark-price feed to fill a field. Mapping, in `P[]` field order:
        ///
        /// ```text
        ///   s    symbol            marketId
        ///   pa   position amount   amount            (signed; positive = long)
        ///   ep   entry price       entryPrice
        ///   bep  breakeven price   breakevenPrice    ⚠️ PLACEHOLDER, always 0 — see below
        ///   cr   cumulative rPnL   cumulativeRealizedPnl  POPULATED. A LEVEL, not a delta.
        ///   up   unrealised PnL    unrealizedProfit
        ///   mt   margin type       marginType        0 = "cross", 1 = "isolated" — IN FORCE (below)
        ///   iw   isolated wallet   margin
        ///   ps   position side     constant "BOTH"     — one-way mode only
        ///   ma   margin asset      constant "USDC"     — single-collateral venue
        /// ```
        ///
        /// More than one of these can fire for the same `(user, marketId)` in one transaction (one
        /// per fill, plus one for the funding settle that precedes them — an ISOLATED position's
        /// only: a CROSSED position's funding settle publishes no position row). That is not new
        /// and needs no special handling: take the LAST one per `(user, marketId)` — every field is
        /// a LEVEL (an after-image), never a delta, except `realizedPnl` / `closedQuantity`, which
        /// are per-event and must be summed if you want a transaction total.
        ///
        /// ⚠️ `realizedPnl` and `cumulativeRealizedPnl` are the SAME quantity at two different
        /// altitudes and must not be confused: the former is this event's own delta, the latter the
        /// lifetime total INCLUDING it. Summing the latter, or taking the last of the former, are
        /// both wrong.
        ///
        /// ## Field semantics
        ///
        ///   amount, vQuoteBalance, margin, leverage
        ///                     the stored position, verbatim, AFTER this change.
        ///   realizedPnl       gross close PnL FOR THIS EVENT; excludes released margin, fees and
        ///                     funding. Zero on a non-closing update.
        ///   closedQuantity    zero for non-closing position updates.
        ///   entryPrice        `-vQuoteBalance / amount`, in the market's `priceDecimals`
        ///                     fixed-point units — the same scale every other `price` field on this
        ///                     ABI uses, NOT quote micro-units. **`0` when the position is flat**,
        ///                     as `P[].ep` requires. Because `vQuoteBalance` accumulates
        ///                     `-calc_value(fillPrice, qty)` per fill, this is the size-weighted
        ///                     AVERAGE entry over everything still open — after a partial close it
        ///                     is NOT the last fill price. Derived by `math::calc_entry_price`,
        ///                     the algebraic inverse of the `calc_value` the fills used.
        ///   marginType        the margin type IN FORCE for this `(user, marketId)`, `0` = CROSSED,
        ///                     `1` = ISOLATED — the same effective value `AccountPosition.marginType`
        ///                     and `getSymbolConfig` report: `0` for a market whose owner never
        ///                     chose (Binance's default, since the cross flip — P3).
        ///                     ⚠️ ABI CHANGE (cross P1): APPENDED as the last field, so the event
        ///                     SIGNATURE — and topic0 — changed. An indexer filtering on the old
        ///                     topic0 sees no `PositionChanged` at all; regenerate the binding.
        ///   unrealizedProfit  Binance's `positionAmt × (markPrice − entryPrice)` at the market's
        ///                     CURRENT mark, computed as `signedNotional + vQuoteBalance` so the
        ///                     only rounding in it is the truncation already inside
        ///                     `signedNotional`. This is the SAME quantity, under the same
        ///                     lowercase-`r` spelling, that an `AccountPosition` row carries — there is one
        ///                     definition of it in the engine
        ///                     (`margin::view::position_margin_info`) and this field reuses it
        ///                     rather than re-deriving from `entryPrice`, which would round twice.
        ///
        /// ## `cumulativeRealizedPnl` (`P[].cr`) — POPULATED, and the reason it is worth having
        ///
        /// The LIFETIME realised PnL for this `(user, marketId)`: the running total of the very
        /// `realizedPnl` this event reports per closing leg, INCLUDING this event's own. It is a
        /// LEVEL — take the last one, never sum them.
        ///
        /// Measured Binance behaviour (internal R15, mainnet): `cr` is exactly the rolling sum of
        /// the per-fill `rp`, 10/10 with no residual. Ours is that sum computed ON CHAIN, held as
        /// `PerpPosition::cumulative_realized_pnl` and incremented at the one place a closing
        /// leg's PnL is produced — so a consumer keeps the last value instead of accumulating a
        /// stream it must never miss an event of. Excludes released margin, trading fees and
        /// funding, exactly as `realizedPnl` does; an OPENING leg contributes 0, so a flip accrues
        /// only its closing half.
        ///
        /// It is deliberately NOT reset when the position goes flat, and that is the whole point:
        /// closing, reopening and closing again reports the total across both rounds. This is also
        /// why it could not be derived — nothing in `(amount, vQuoteBalance, margin)` retains a
        /// closed round's PnL.
        ///
        /// ⚠️ **A MARKET THE USER HAS LEFT IS NOT ENUMERABLE ON CHAIN.** The value survives the
        /// close, but the market does not stay in the user's index: a flat position with no resting
        /// orders LEAVES it, so that market is absent from `getAccount().positions[]` (pinned by
        /// `a_market_the_user_is_not_in_is_absent_from_positions_but_readable_singly`). Keeping such
        /// markets indexed would make the index unbounded against `MAX_USER_MARKETS = 16`, so this
        /// is accepted, not a bug. Consequences, exactly:
        ///
        /// * `cr` for a specific market remains readable AFTER the close, indefinitely, via
        ///   `getPositionRisk(user, marketId)` — the position blob is never deleted;
        /// * but the SET of markets in which a user has trading history is not obtainable from this
        ///   contract. A consumer that wants that set must keep its own, from these events.
        ///
        /// ⚠️ ABI CHANGE (overflow → tx fails, never halt; T1): `int128` (was `int64`), so topic0
        /// moved. The stored total is `i128` and accumulated EXACTLY at the close. As an `int64` it
        /// was a `checked_add` that ran after the close's other writes, on the liquidation sweep
        /// among other paths, where a refusal was a node halt. The data word is the same 32 bytes
        /// for every value that fits `int64`.
        ///
        /// ## ⚠️ `breakevenPrice` IS STILL A PLACEHOLDER. ALWAYS EXACTLY 0.
        ///
        /// **Do not chart it, diff it, or treat 0 as a price.** It is not "0 because nothing
        /// happened" — it is 0 because the state behind it DOES NOT EXIST. It is carried so the
        /// `P[]` payload shape is stable and populating it later is not a breaking change,
        /// following exactly the precedent the public docs already set for `ACCOUNT_UPDATE.a.m`
        /// ("The field exists so the payload shape is stable, but it is not populated yet — do not
        /// `switch` on it without a default branch"). Read it as "unavailable", never as "zero".
        ///
        /// What it needs before it can be populated: `breakevenPrice` (`P[].bep`, "entry adjusted
        /// for fees paid") needs **cumulative fees paid against the open position**. That is
        /// absent — the trading fee is charged out of the margin the fill funds and out of the
        /// wallet, and no running per-position total is kept anywhere. `entryPrice` alone cannot
        /// yield it. An indexer that wants the number today must accumulate it itself from
        /// `Trade.takerFee` / `Trade.makerFee`. When it IS populated the test asserting it zero
        /// must be updated in the same change — see
        /// `the_breakeven_price_placeholder_is_zero`.
        event PositionChanged(address indexed user, uint64 indexed marketId, int64 amount, int64 vQuoteBalance, int64 margin, uint64 leverage, int64 realizedPnl, uint64 closedQuantity, uint64 entryPrice, int64 unrealizedProfit, int128 cumulativeRealizedPnl, uint64 breakevenPrice, uint8 marginType);
        // Feeds: isolated margin adjustment history. delta > 0 means add margin; delta < 0 means remove margin.
        event PositionMarginAdjusted(address indexed user, uint64 indexed marketId, int64 delta, int64 margin);
        // Feeds: useful for debugging / audit; no direct REST endpoint
        event LeverageChanged(address indexed user, uint64 indexed marketId, uint64 leverage);
        /// `setMarginType` / `setMarginTypeSigned` succeeded: `marginType` (`0` = CROSSED,
        /// `1` = ISOLATED) is now the user's type in `marketId`. Binance's
        /// `ACCOUNT_UPDATE` with `m = MARGIN_TYPE_CHANGE` (`AccountUpdateReason` code 9) — but
        /// this venue publishes it as THIS log alone, with no `AccountBalanceChanged`: a switch
        /// is only allowed flat and order-free, so no balance moves. An indexer synthesising
        /// Binance's push from it uses reason code 9 and a flat `P[]` row.
        event MarginTypeChanged(address indexed user, uint64 indexed marketId, uint8 marginType);

        // Feeds: /income (LIQUIDATION_FEE for liquidator)
        // One per liquidation PASS over a (user, market): `amount` the signed position that pass
        // started from, `reward` the clearance fee that pass charged, credited to the insurance
        // fund (O17: a share of the value left after the close — see `addMarket`'s
        // `liquidationFeeRateBps`; a bankrupt close pays 0 or a share of the bankruptcy price's
        // rounding dust, NOT 0 by rule; a CROSSED pass that only partly restored the account, or
        // an intermediate leg of one closed out, typically pays 0), `marginType` the position's
        // type in force (0 = CROSSED — one row per market an account-level cross episode closed;
        // 1 = ISOLATED). A position can take more than one pass — its close stopped on the
        // 128-maker cap or the ADL budget (see `liquidate`) — and then has one row per pass, each
        // charged only on what it closed (never twice for the same contracts — though a CROSSED
        // close split over passes pays no more, and usually less, than one pass would; an account
        // partly liquidated and later closed out pays more than half of its first remainder in
        // total, the price of a stateless rule); only the first row's `amount` is the size it had
        // when liquidation began.
        // ⚠️ ABI CHANGE (cross P3): `marginType` APPENDED, so the event signature and topic0 moved.
        // An indexer filtering on the old topic0 sees NO liquidations at all, and gets no error.
        // Regenerate the binding.
        event Liquidation(address indexed user, uint64 indexed marketId, address liquidator, int64 amount, uint64 reward, uint64 markPrice, uint8 marginType);
        // Feeds: cross liquidation episodes (cross P3, R6). `CrossLiquidationStarted` when an
        // account's cross margin balance falls below its cross maintenance margin
        // (`crossMarginBalance < totalCrossMaintMargin`, the values at detection) and the account
        // enters liquidation mode (Binance `-2023`: only reduce-only / closePosition orders until it
        // ends); `triggerMarketId` is the market whose tick (or manual `liquidate`) caught it.
        // `CrossLiquidationEnded` when the flag is cleared: the account is back at or above cross
        // maintenance (a partial liquidation stopped there, Q6) or holds no cross position any more;
        // `marketId` is the market being processed when it ended, the two balances the values that
        // ended it. Between the two, every closed market emits its own `Liquidation` (marginType 0).
        // An episode may span several transactions (a per-tick step budget); a `Started` with no
        // `Ended` yet means the account is still flagged. `crossMarginBalance` is exact (`int128`:
        // it is derived from the `i128` wallet); so is `totalCrossMaintMargin` (`uint128`), a sum
        // of at most 16 legs' maintenance margins.
        // ⚠️ ABI CHANGE (cross P3): both events are NEW (two new topic0s).
        // ⚠️ ABI CHANGE (overflow → tx fails, never halt; T1): `crossMarginBalance` is `int128`
        // (was `int64`, saturated at its bounds), so BOTH topic0s moved again. The data word is
        // the same 32 bytes for every value that fits `int64`.
        // ⚠️ ABI CHANGE (T2): `totalCrossMaintMargin` is `uint128`, exact (was `uint64`,
        // saturated at its bound), so BOTH topic0s moved again:
        //   CrossLiquidationStarted 0x1bbb9c68… → 0x7a6d6fc6043650e79e1cd8277572401323a7ccd963df32d84dd05aae09e45dee
        //   CrossLiquidationEnded   0x17ab699f… → 0x372e816c8223268f1189d03ef2b9538ee484dd769668671eb210e6f08febe9b6
        // The data word is the same 32 bytes for every value that fits `uint64`.
        //
        // An episode's close of one market is an `OrderPlaced` of the liquidated user with
        // `orderType` 0 (LIMIT), `tif` 1 (IOC) and `price` = its MM-share bankruptcy price clamped
        // into the market's band — a computed price that need not lie on the tick grid — followed
        // by its `Trade`s, then any `Adl` rows for the rest; an ISOLATED liquidation's close stays
        // `orderType` 1 (MARKET) with `price` 0. Either way the order never rests and leaves no
        // record (`getOrder` does not find it).
        event CrossLiquidationStarted(address indexed user, uint64 indexed triggerMarketId, int128 crossMarginBalance, uint128 totalCrossMaintMargin);
        event CrossLiquidationEnded(address indexed user, uint64 indexed marketId, int128 crossMarginBalance, uint128 totalCrossMaintMargin);

        /// An engine fault (a bug or an arithmetic overflow, never a market refusal) made a SYSTEM
        /// loop skip one item; every write of that item was rolled back. Never emitted in normal
        /// operation: page an operator. (T4, owner decisions 2026-11-25: one faulted item never
        /// fails a system transaction — an oracle tick, `updateIndexPrices`,
        /// `updateIndexPriceFromBook` or `drainDeferredWork`; the tick, its prices and every other
        /// item stand.)
        ///
        /// `kind` (`perp_engine::sweep_skip::SkipKind`):
        ///   * 0 — an ISOLATED liquidation candidate of the liquidation sweep (`user`'s position in
        ///     `marketId`);
        ///   * 1 — a CROSSED liquidation candidate: `user`'s ACCOUNT, whose episode `marketId`'s
        ///     sweep started (no `Liquidation`, `CrossLiquidationStarted`, `Adl`, `OrderCancelled`
        ///     or `Trade` row of the attempt exists);
        ///   * 2 — a trigger fire: right after its `AlgoOrderTriggered` and
        ///     `AlgoOrderCancelled(reason 12)`, which spent the trigger — this row carries the text;
        ///   * 3 — an out-of-band expiry: the resting order STAYS resting and is retried next pass
        ///     (`user` is zero when the order's own record could not be read: it names the owner).
        ///     At most 4 per side of the book per pass; they spend none of the 64-order expiry
        ///     budget and are never deferred work.
        ///
        /// `itemId`: zero for a liquidation candidate, the `algoId` for a trigger fire, the
        /// `orderId` for an expiry. `marketId` is the market whose sweep ran.
        ///
        /// `quarantined` is true only for a liquidation candidate whose attempt faulted after its
        /// own checkpoint opened: the candidate is then QUARANTINED — kind 0 its ISOLATED position,
        /// kind 1 its ACCOUNT — and no sweep, `liquidate()` or ADL ranking touches it until what it
        /// protects closes (the position, or the account's last CROSSED position), which ends the
        /// quarantine. Until then it is REDUCE-ONLY: the account (kind 1) or the position (kind 0)
        /// accepts only reduce-only and closePosition orders, like `-2023`. A release fixes the
        /// fault; then the admin's `rearmLiquidation(user, marketId, kind)` (v46, `kind` as in this
        /// row) clears the quarantine and the next sweep judges the candidate under the normal
        /// rules (`getLiquidationQuarantine` confirms one). At most 4 quarantining rows per SWEEP:
        /// past them the sweep stops trying candidates (the rest are retried by the next one). An
        /// oracle tick runs one sweep, `updateIndexPrices` one per market, and each
        /// `drainDeferredWork` one, so drains in the same block, while `deferredWork` is set for
        /// other work, add up to 4 each.
        /// A liquidation candidate that faulted BEFORE its checkpoint — its own record, or a shared
        /// one its check reads, does not decode — is skipped with `quarantined = false` and is
        /// reported again on every pass (at most 4 such rows per sweep).
        ///
        /// `reason` is the engine error's text, cut at 256 bytes on a UTF-8 boundary. It is
        /// consensus data like every log.
        event SweepItemSkipped(address indexed user, uint64 indexed marketId, bytes32 indexed itemId, uint8 kind, bool quarantined, string reason);
        /// ⚠️ ABI CHANGE (v47): NEW. `updateIndexPrices` skipped one stage of `marketId`: whatever
        /// that stage had written or logged for it was rolled back, and the rest of the call
        /// stands.
        ///
        /// `stage`:
        ///   * 0 — the price: nothing was recorded for this market and none of its sweeps runs in
        ///     this call;
        ///   * 1 — the stops: its price stands. None of its stops ran, its trailing stops' best
        ///     marks did not follow the new mark, and it gets no liquidation sweep in this call; its
        ///     `deferredWork` flag is left as it was. `liquidate` stays available;
        ///   * 2 — the liquidations: its price and its stops stand. Its liquidation sweep was
        ///     rolled back, the update of `deferredWork` included. So stops that stage 1 left over
        ///     on a cap may not be marked for a drain, and then wait for the market's next push.
        ///
        /// A fault in a stored structure comes back at every push until a release fixes it. At
        /// stage 1 or 2 the market's price stays fresh all the same, so unlike a market whose
        /// single pushes revert it does not become reduce-only: it takes new positions while the
        /// skipped sweeps do not run. Set it reduce-only or halt it (`setMarketStatus`).
        ///
        /// Stage 0 with one of `updateIndexPrice`'s own refusals of the item (`updateIndexPrice:
        /// indexPrice must be > 0`, `updateIndexPrice: unknown market`, `updateIndexPrice:
        /// indexPrice exceeds market maximum`) is the feed's mistake. Any other row is an engine
        /// fault, never emitted in normal operation: page an operator. An item one of the sweeps
        /// skips by itself is a `SweepItemSkipped` as in a single push, and its stage stands.
        ///
        /// `reason` is cut at 256 bytes on a UTF-8 boundary. It is consensus data like every log.
        event IndexPriceStepSkipped(uint64 indexed marketId, uint8 stage, string reason);
        // ⚠️ ABI CHANGE (v46, E): NEW. Emitted by `rearmLiquidation`: the admin `by` cleared the
        // quarantine `kind` (as in `SweepItemSkipped`: 0 the ISOLATED position of `(user,
        // marketId)`, 1 the account's cross quarantine, `marketId` echoed). Nothing else happened
        // in the call: the next sweep judges the candidate.
        event LiquidationRearmed(
            address indexed user,
            uint64 indexed marketId,
            uint8 kind,
            address indexed by
        );
        // ⚠️ ABI CHANGE (v46, F): NEW. What an oracle push (`updateIndexPrice`,
        // `updateIndexPriceFromBook`) or a `drainDeferredWork` (after its sweep) left undone on
        // `marketId` — the handler's last log; end-of-call `AccountBalanceChanged` snapshots, if
        // any, follow it. `updateIndexPrices` (v47) logs one per market with something to report,
        // right after that market's liquidation sweep:
        //   * `moreRemaining` — the market's new `deferredWork` bit (the drain's return);
        //   * `deferredLegs` — `SWEEP_LEG_*` bits: which sweep leg stopped on a per-call budget
        //     (1 band expiry, 2 fixed triggers, 4 trailing fires, 8 trailing activations, 16
        //     liquidations, incl. the ADL budget and the distinct-maker cap). 2 or 4 is also set
        //     when that leg re-armed an order it fired, for the rest of its quantity (the 64-touch
        //     cap, a `maxQuantity` tranche). A later fire of the call may have ended the position
        //     and cancelled that order since; the next drain then finds nothing. 32
        //     (`SWEEP_LEG_STALE_MARK`) is set when a stale mark left something unexamined: outside
        //     a push, an ISOLATED position whose mark is older than 3 intervals, or a stale leg a
        //     cross episode of this sweep skipped. It is not a deferral and leaves `moreRemaining`
        //     alone;
        //   * `uncheckedPositions` — the market's positions the liquidation sweep never reached
        //     (it stopped on its budget, or on the 4-fault cap): an UPPER bound on the backlog,
        //     not a count of positions below maintenance;
        //   * `liquidationSteps` — the steps it spent of `50 − placingFires`;
        //   * `placingFires` / `noopFires` — the trigger fires that placed an order (≤ 30) / that
        //     placed nothing (≤ 64).
        // Emitted only when `moreRemaining`, when the call found `deferredWork` set (the closing
        // row), when `uncheckedPositions > 0` (a fault-cap stop sets no deferral) or when
        // `deferredLegs != 0` — never in normal operation, never when no sweep runs (a halted
        // market, the drain's fast path).
        // The row tells the bit after the market's OWN sweep. In `updateIndexPrices` a later
        // market's sweep can still set it (a cross episode that stops in this market), and no
        // second row follows: after `moreRemaining = false` a drain may find work all the same.
        event SweepBacklog(
            uint64 indexed marketId,
            bool moreRemaining,
            uint8 deferredLegs,
            uint32 uncheckedPositions,
            uint16 liquidationSteps,
            uint16 placingFires,
            uint16 noopFires
        );

        // Auto-deleveraging: one per forced trade closing a liquidated position's book-unfillable
        // residual (`liquidatedUser`) against an opposite-side holder (`adlUser`) at `price`: the
        // MARK for a solvent residual — an isolated position with equity left, a cross account
        // with `crossMarginBalance ≥ 0`, or a cross account any of whose cross legs is unpriced
        // (stale or mark 0) — else the bankruptcy price: the isolated position's own, or (cross
        // P3) the account's MM-share bankruptcy price clamped into the market's band. Every ADL
        // price, ISOLATED or CROSSED, is held at the market's `maxPrice` (owner decisions
        // 2026-11-19), so `price <= maxPrice` always. An ISOLATED long whose own price is above it
        // fills at `maxPrice`, and what that leaves it short is bad debt for the insurance fund
        // (`InsuranceFundChanged` / `InsuranceFundDepleted`), not the winner's to pay. A CROSSED
        // residual is held there only at a stored mark above a just-lowered `maxPrice` (its
        // bankruptcy price is in the band already): a long's shortfall stays in its cross wallet
        // like any cross deficit, the insurance fund clearing what is left once the account holds
        // no position (`AccountBalanceChanged` reason 7). When one pass ADLs only part of such a
        // CROSSED long, the next pass prices that deficit into the rest like any cross deficit:
        // at its bankruptcy price clamped into the band — `maxPrice` again while the window
        // lasts, above the mark (up to the band's edge) after a raise, which the rest's winners
        // pay. When one pass ADLs only part
        // of an isolated long held at `maxPrice` (the per-update ADL budget, or no holder left),
        // each filled slice's gap is first drawn from the rest's own margin, as on every isolated
        // close, so the rest's bankruptcy price rises (up to its entry): at the next pass it fills
        // at `maxPrice` again, unless `maxPrice` was raised in between — then at that higher
        // bankruptcy price, which its winners pay (a known issue, accepted by the owner
        // 2026-11-19). `qty` = deleveraged size.
        event Adl(address indexed liquidatedUser, address indexed adlUser, uint64 indexed marketId, uint64 qty, uint64 price);

        // Feeds: market metadata bootstrap for indexer
        // `liquidationFeeRateBps`: a share of the value left after the close (⚠️ MEANING CHANGED,
        // O17 — see `addMarket`).
        event MarketAdded(uint64 indexed marketId, uint32 baseDecimals, uint32 priceDecimals, uint64 tickSize, uint64 stepSize, uint64 minQuantity, uint64 maxQuantity, uint64 maxPrice, uint64 priceUpdateInterval, uint64 fundingInterval, int64 interestRate, uint32 liquidationFeeRateBps, uint64 initialMarkPrice, uint32 priceBandBps);
        // Feeds: market risk-table updates for indexer / risk UI.
        // Index-aligned parallel arrays as `setMarginTiers` took them (`maintMarginRatesPpm` 0 =
        // derived) and the last bracket's `notionalCap` as stored (0 = unbounded); the full
        // replacement table, not a delta. Effective rates, `cum` and caps: `getMarginTiers`.
        // ⚠️ ABI CHANGE (cross P0): `maintMarginRatesPpm` and then `notionalCap` APPENDED, so the
        // event SIGNATURE changed and so did topic0 (`0x3cb88826…` → `0x3a842567…`). An indexer
        // filtering on the old topic0 sees no tier updates at all, and gets NO error. Regenerate
        // the binding.
        event MarginTiersUpdated(uint64 indexed marketId, uint64[] lowerBounds, uint32[] maxLeverages, uint32[] maintMarginRatesPpm, uint64 notionalCap);
        // Feeds: market metadata updates for indexer
        // `liquidationFeeRateBps`: a share of the value left after the close (⚠️ MEANING CHANGED,
        // O17 — see `addMarket`).
        // ⚠️ ABI CHANGE (emergency stop): `bool active` removed, so the TOPIC0 MOVED. A market's
        // trading status changes through `MarketStatusChanged`, never here.
        event MarketUpdated(uint64 indexed marketId, uint64 tickSize, uint64 stepSize, uint64 minQuantity, uint64 maxQuantity, uint64 maxPrice, uint64 priceUpdateInterval, uint64 fundingInterval, int64 interestRate, uint32 liquidationFeeRateBps, uint32 priceBandBps);
        // Feeds: /premiumIndex (mark + index price history), /fundingRate (markPrice field),
        //        and the `@markPrice` websocket stream — this is its ONLY streaming source, and
        //        EVERY instance of it is uniformly valid: there is no seeding/creation special case
        //        in which some fields are meaningless (see the `addMarket` note at the bottom).
        //
        // ── This event ate `IndexPriceUpdated`. ──────────────────────────────────────────────
        // There used to be two events for one thing: `IndexPriceUpdated` (index, mark, price1,
        // price2, ts) fired immediately before `MarkPriceUpdated` (mark, updater) in the SAME
        // `updateIndexPrice` call. `IndexPriceUpdated.markPrice` and `MarkPriceUpdated.price` were
        // the same quantity under two names in two logs — a §7.1.2 collision that also forced every
        // consumer to de-duplicate. `IndexPriceUpdated` is deleted; this event carries its payload.
        //
        // NAME KEPT DELIBERATELY. The payload is entirely new, which is normally the "same name,
        // different meaning" pattern §7.1.2 exists to prevent — but the merge REMOVES a name
        // collision rather than creating one (the mark now has exactly one event and one field name
        // in the streaming path), and the field-list change moves `topic0`, so a stale consumer
        // matches nothing instead of mis-decoding. Renaming would have given a quantity that already
        // had a good name a second one, which is the actual §7.1.2 failure mode.
        //
        // FIELD NAMES: one spelling per quantity across events, selectors and the published stream
        // docs. `fundingRate`/`nextFundingTime` are the majority ABI spelling (`FundingSettled`,
        // `FundingRateComputed`) AND the documented stream names, and `getFundingState`'s returns
        // were RENAMED to them in this change so the split is gone — see that selector. `indexPrice`
        // as `getIndexPrice`, `markPrice` as every other event carrying a mark.
        //
        // * `markPrice`       — the tick-snapped median result. `getMarkPrice(marketId)` after this
        //                       call returns this exact value.
        //                       ⚠️ EXCEPT on a HALTED market ("Emergency stop"): the push records
        //                       the index only, and this is the FROZEN mark — the one stored when
        //                       the halt began, unchanged, and NOT the median of `price1`, `price2`
        //                       and the contract price. `getMarkPrice` still returns it. The first
        //                       push after the market resumes publishes a median again.
        // * `indexPrice`      — the oracle input for this update (on a HALTED market's
        //                       `updateIndexPriceFromBook`, the stored index re-published). Never
        //                       0: `updateIndexPrice` rejects 0, `updateIndexPrices` skips the
        //                       item, and `updateIndexPriceFromBook` refuses (halted: skips,
        //                       silently) a market with no index yet.
        // * `fundingRate`     — the PREDICTED rate: what the CURRENT epoch would settle at if it
        //                       ended now, `calc_funding_rate(average premium index so far,
        //                       interestRate)` in FUNDING_RATE_ONE (1e6) units. Recomputed on every
        //                       push, so it MOVES continuously as the epoch fills. This is the
        //                       `@markPrice` stream's `r`.
        //                       ⚠️ It is NOT `getFundingState().fundingRate` and NOT the most recent
        //                       `FundingRateComputed.fundingRate` — those are the rate already
        //                       SETTLED at the previous boundary, and they DIVERGE from this field
        //                       (on the very first push nothing has settled, yet a prediction
        //                       exists). It used to carry `last_funding_rate`; that was a BUG, not
        //                       a different convention, and it was fixed under the same name for
        //                       that reason.
        //                       ⚠️ The fix is INVISIBLE to consumers: `topic0` comes from TYPES, so
        //                       nothing decodes differently and even `abi_diff_interface.js`
        //                       reports IDENTICAL. Anything that fed this into a settled-funding
        //                       history keeps working and silently starts recording predictions.
        //                       The SETTLED rate is still published by `FundingRateComputed` at
        //                       each boundary — now its ONLY source, and where a funding-history
        //                       consumer belongs.
        //                       Early in an epoch the average is over few samples, so the
        //                       prediction is noisy by construction and tightens as the epoch
        //                       fills. At a boundary the accumulator has just been reset, so this
        //                       is the prediction for the NEW epoch off its first sample. Falls
        //                       back to the last settled rate on a market with funding disabled
        //                       (`fundingInterval == 0`), where no accumulator exists: the rate
        //                       settled before funding was switched off, kept — with an
        //                       `estimatedSettlePrice` off it — until it is switched on again,
        //                       which zeroes it (SIDE-1, `updateMarket`). Such a market charges no
        //                       funding whatever this field says. A HALTED market ("Emergency
        //                       stop") runs no epoch either, so it publishes the last SETTLED rate
        //                       the same way (with `estimatedSettlePrice` off the frozen mark).
        // * `estimatedSettlePrice`
        //                     — the `@markPrice` stream's `P`: `mark / (1 + fundingRate)`, the mark
        //                       with one funding period's predicted premium discounted out
        //                       (`math::calc_estimated_settle_price`).
        //                       ⚠️ The FORMULA IS OURS. `P` is documented as "only useful in the
        //                       last hour before settlement", which is a DELIVERY-contract field,
        //                       and a perpetual has no settlement; the evidence base holds no
        //                       captured `markPrice` payload to say what a venue puts there for a
        //                       perp. Do not cite it as Binance behaviour.
        //                       It is a function of `markPrice` and `fundingRate`, both in THIS
        //                       event, so a consumer can verify ours or compute its own.
        // * `nextFundingTime` — `FundingState.next_funding_ts` AFTER this call, i.e.
        //                       `getFundingState().nextFundingTime`: 0 while funding is off (SIDE-1:
        //                       switching it off clears the clock) and on every push to a HALTED
        //                       market (its first one forfeits the running epoch), and a multiple
        //                       of `priceUpdateInterval` except for the epoch running when
        //                       `updateMarket` changed the interval.
        // * `price1`/`price2` — the two intermediate components of the median, diagnostic only.
        //                       `price2` is `index + MA30s(mid − index)`, i.e. a moving average of
        //                       the BASIS, NOT of the mark. It is therefore **not** the `@markPrice`
        //                       stream's `ap` field; do not wire it there. On either basis mode the
        //                       basis is clamped to ±300 bps of `indexPrice` (v44 for the window
        //                       form), so `|price2 − indexPrice| ≤ ⌊indexPrice · 3%⌋`, on a halted
        //                       market too.
        //                       On a HALTED market both are still computed as above — read-only,
        //                       the median simply not taken: `price1` is the index itself (no
        //                       funding epoch runs), and an EWMA basis (`setBasisMode` 1) is
        //                       stepped for `price2` without being stored.
        // * `priceWindowTs`   — ⚠️ **NOT A DELIVERY TIME.** The oracle-supplied timestamp FLOORED to
        //                       `priceUpdateInterval`; it identifies WHICH price window this update
        //                       belongs to and is the value stored in `IndexPriceState.timestamp`
        //                       (so it is the same quantity `getIndexPrice` returns as
        //                       `lastTimestamp` — that selector's older name is left alone here).
        //                       The `@markPrice` stream's `E` is BLOCK TIME, which a consumer
        //                       already has from the receipt. Do not wire this to `E`.
        //                       THE `Ts` SUFFIX IS LOAD-BEARING: `Time` in this ABI marks a
        //                       wall-clock instant meant to be published (`nextFundingTime`), `Ts` a
        //                       window key that must not be. Naming this `...Time` would invite
        //                       exactly the `E` mis-wiring the paragraph above forbids.
        // * `updater`         — the oracle address that made the call (v44: the oracle is the
        //                       only caller of every push selector; before, it could be the
        //                       admin).
        //
        // NOT CARRIED, deliberately: the stream's `ap` (see `price2` above), `P` (estimated settle
        // price — meaningless for a perpetual) and `E` (block time). Nothing here is a placeholder
        // standing in for them.
        //
        // ⚠️ `addMarket` DOES NOT EMIT THIS, deliberately, and reinstating it is a regression
        // (`risk::tests::add_market_emits_no_price_event`). At market creation there is no index
        // price, no median components and no funding epoch, so five of the nine fields would be 0 —
        // true zeros, but that is not the point: it would make this event's fields only
        // CONDITIONALLY meaningful, and a backend that treats every instance uniformly would
        // publish `i = 0, r = 0, T = 0` once per market and get no error. The initial mark is
        // published by `MarketAdded.initialMarkPrice` instead, which a consumer must read anyway
        // for symbol/decimals/tick. Mark price therefore has two sources — one seeding, one
        // streaming — in exchange for every `MarkPriceUpdated` being valid with no hot-path special
        // case. That is the better trade.
        event MarkPriceUpdated(uint64 indexed marketId, uint64 markPrice, uint64 indexPrice, int64 fundingRate, uint64 estimatedSettlePrice, uint64 nextFundingTime, uint64 price1, uint64 price2, uint64 priceWindowTs, address updater);

        // Feeds: /fundingRate (history), /income (FUNDING_FEE)
        //
        // ⚠️ The old "defined but not yet emitted" note here was STALE. `funding::apply_funding_settlement`
        // emits this on every non-zero settlement, and funding is LAZY: it fires at the first
        // operation that touches the position after a funding epoch boundary (a fill, a margin
        // add/remove, a liquidation), never on a schedule of its own.
        //
        // `amount` is the FULL signed payment (positive = the position received): the exact
        // amount rounded toward −∞ (`math::calc_funding_payment`, review Q5) — a payer pays it
        // rounded UP, a receiver receives it rounded DOWN, a whole-unit amount is exact. So funding
        // never mints: over a fully settled epoch Σ `amount` ≤ 0, short of zero by less than one
        // unit per non-exact settlement — dust that stays in USDC custody, attributed to no one.
        // A receiver owed less than one unit gets 0 and no event. Where it lands
        // depends on the position's margin type IN FORCE (cross P2):
        // * ISOLATED — it is EXACTLY the change in `P[].iw`: the whole payment lands on the
        //   position's margin, which a charge may drive NEGATIVE (a debt that lowers equity and is
        //   netted at close). The `AccountBalanceChanged` + `PositionChanged` group emitted right
        //   after it, valued at the same `markPrice`, carries the new `iw` as an after-image.
        // * CROSSED — it is EXACTLY the change in the cross wallet, `totalCrossWalletBalance`
        //   (which a charge may drive negative). The group emitted right after it is an
        //   `AccountBalanceChanged(FUNDING_FEE)` with ZERO position rows — Binance's B-only
        //   `FUNDING_FEE` push for a cross position (F32): nothing on the position changed, and a
        //   cross row's `iw` is always 0. Do not apply `amount` to `P[].iw` for a cross position.
        // There is no insurance-fund leg in either case, EXCEPT for an ISOLATED position whose silo
        // the payment would take outside [−(2^63 − 1), 2^63 − 1] (T2), settled by a LIQUIDATION call
        // (`liquidate()`, the liquidation sweep) or by a TAKER order whose fills reduce the
        // position without flipping it (a user close, a `closePosition` tranche, a reduce-only
        // order, a fired stop — the owner's way out, quarantined or not, in as many steps as
        // `maxQuantity` and the book require):
        // * below −(2^63 − 1): the silo lands at −(2^63 − 1), and the excess is bad debt, absorbed
        //   in the `InsuranceFundChanged` (delta < 0) / `InsuranceFundDepleted` rows emitted
        //   BETWEEN this event and its `AccountBalanceChanged(FUNDING_FEE)` header (the position is
        //   bankrupt at every price; its closes book the rest of the shortfall as usual, and the
        //   two sum to the unfloored silo's shortfall when it closes before further funding);
        // * above 2^63 − 1: the silo lands at 2^63 − 1, and the excess is credited to the cross
        //   wallet that header shows (it becomes free collateral);
        // so `iw_after = clamp(iw_before + amount, −(2^63 − 1), 2^63 − 1)` there.
        // `addPositionMargin` and `removePositionMargin` need only the silo they LEAVE to fit:
        // their funding group then has no `PositionChanged` (see there). On every other path (an
        // order whose fills open, increase or flip the position) an ISOLATED settle that would
        // leave that range reverts the call — or, settled in passing on another user's call, the
        // holder is passed over (a maker cancelled `MakerInsolvent`, even one whose fill would
        // reduce it; an ADL winner skipped); a CROSSED one always lands (the cross wallet is
        // int128).
        //
        // ⚠️ ABI CHANGE (overflow → tx fails, never halt; T2): `amount` is `int128` (was `int64`),
        // so the TOPIC0 MOVED (0x1df83c4e… → 0xddf9cb42…); the data word is identical for every
        // in-range value. It is the FULL payment, never narrowed: a payment past int64 used to be
        // refused, which left the position unsettleable (and an isolated one unliquidatable).
        //
        // `fundingRate` is the market's last SETTLED rate at the moment of the touch
        // (`getFundingState().fundingRate`), not the rate of the epochs `amount` pays — a touch
        // can settle several. After funding is switched off and on again it reads 0 on a settle of
        // funding accrued before the OFF, with a non-zero `amount` (SIDE-1: switching funding on
        // zeroes the settled rate, see `updateMarket`).
        event FundingSettled(uint64 indexed marketId, address indexed user, int64 fundingRate, int128 amount, uint64 markPrice);

        // Feeds: insurance fund balance history
        // delta > 0 = deposit or liquidation clearance fee credited (a negative fund is filled
        // first); delta < 0 = an executed withdrawal (`executeInsuranceFundWithdrawal`, the first
        // row of that call), or a deficit absorbed IN FULL, the fund going below zero by what it
        // could not cover (bad debt — an ADL fallback-tier winner's included, a CROSSED one's since the P3 review, and
        // an ISOLATED ADL loser's gap when its price is held at `maxPrice` (see `Adl`) — or,
        // cross P3, a negative wallet cleared once its account holds no position).
        // ⚠️ ABI CHANGE (cross P3): the clearance makes a NEGATIVE delta (and, with a fund it takes
        // below zero, `InsuranceFundDepleted`) appear on ORDINARY calls — a user's own close, a maker fill, a
        // fired stop, any call that closes an account's last position below zero — not only on
        // liquidations; each comes with the account's `AccountBalanceChanged` reason 7.
        // An absorption of more than 2^63 (the bad debt of an ISOLATED close whose credit is past
        // int64) is published as TWO rows, `delta = type(int64).min` and then the rest, each with
        // the balance after it — sum the deltas, never assume one row per absorption.
        // T2: a LIQUIDATION's funding settle is a source too, and so is a TAKER's whose fills
        // reduce the position — the debt an ISOLATED silo cannot hold below −(2^63 − 1), absorbed
        // between `FundingSettled` and its group header (see `FundingSettled`); past uint64 it
        // comes in uint64 pieces, each with its own rows.
        // Every absorption is published IN FULL, whatever the fund held — a fund already at or
        // below zero included (it used to publish nothing there): the fund takes the whole deficit
        // and goes below zero by what it could not cover (O15). `newBalance` may be negative.
        // ⚠️ ABI CHANGE (signed insurance fund, spec §11): `newBalance` is `int128` (was
        // `uint128`), so topic0 moved (0x97a40c1d… → 0xfd87ccdf…); `delta` stays `int64`. The
        // data words are unchanged for every balance `≥ 0`. (T1 had widened it from `uint64`.)
        event InsuranceFundChanged(int64 delta, int128 newBalance);
        // Emitted when an absorption takes the insurance fund below zero, or deeper below it — an
        // ALERT source (it names the market the shortfall came from).
        // ⚠️ MEANING CHANGED (signed insurance fund, spec Q22; signature and topic0 unchanged):
        // `badDebt` is the part of this absorption the fund's POSITIVE balance before it did not
        // cover — `d − min(d, max(0, before))` — and it is NOT socialised any more: the fund
        // already went negative by it, in the `InsuranceFundChanged` row(s) just before this one.
        // A consumer must not add it to conservation a second time. For a negative-wallet clearance
        // `marketId` is the market whose close left the account flat. ⚠️ ABI CHANGE (cross P3): see
        // `InsuranceFundChanged` — it can appear on an ordinary call. An ADL whose shortfalls
        // together pass uint64 absorbs them in pieces of at most uint64 max, each with its own
        // `InsuranceFundChanged` / `InsuranceFundDepleted` rows; so does a liquidation's funding
        // floor (T2, see `FundingSettled`), right after the `FundingSettled` it belongs to.
        event InsuranceFundDepleted(uint64 indexed marketId, uint64 badDebt);
        // Feeds: the insurance-fund withdrawal timelock (alert on every one).
        // `proposeInsuranceFundWithdrawal`: `amount` may be executed from `executableAt` through
        // `expiresAt`.
        event InsuranceFundWithdrawalProposed(uint64 amount, uint64 executableAt, uint64 expiresAt);
        // A pending withdrawal of `amount` is gone without executing:
        // `cancelInsuranceFundWithdrawal`, or a new proposal replacing it — `by` is that call's
        // caller. Each proposal ends in at most one `InsuranceFundWithdrawalCancelled` or
        // `InsuranceFundWithdrawalExecuted` (one that expired untouched ends in neither until it is
        // replaced or cancelled).
        event InsuranceFundWithdrawalCancelled(uint64 amount, address indexed by);
        // `executeInsuranceFundWithdrawal`: `amount` left the fund for `admin`'s perp wallet. It
        // follows that call's `InsuranceFundChanged(−amount, …)` row and precedes the admin's
        // `AccountBalanceChanged` (reason 7).
        event InsuranceFundWithdrawalExecuted(address indexed admin, uint64 amount);

        // Feeds: role address changes
        event MarketManagerUpdated(address indexed previousManager, address indexed newManager);
        event OracleAddressUpdated(address indexed previousOracle, address indexed newOracle);
        // Emitted by EVERY `setGuardianAddress`, the address unchanged included (like the two
        // above); `newGuardian` zero means no guardian.
        event GuardianUpdated(address indexed previousGuardian, address indexed newGuardian);

        // Feeds: the emergency switches (see "Emergency stop"). Emitted only on a CHANGE — setting
        // the value already stored emits nothing. `by` is the caller that flipped the switch: the
        // admin, the guardian or (`MarketStatusChanged` only) the market manager. Status codes:
        // 0 normal, 1 reduce-only, 2 halted.
        // `MarketStatusChanged`: the market's OWN status moved `previousStatus` → `newStatus`. The
        // status in force is the stricter of it and the global one, so this need not change it —
        // read `getTradingStatus`.
        event MarketStatusChanged(uint64 indexed marketId, uint8 previousStatus, uint8 newStatus, address indexed by);
        // `GlobalStatusChanged`: the global status moved, for every market at once (each keeps
        // its own status; the stricter of the two is in force).
        event GlobalStatusChanged(uint8 previousStatus, uint8 newStatus, address indexed by);
        // `WithdrawalsPausedChanged`: `paused` is the NEW value (`vaultWithdraw` refused while true).
        event WithdrawalsPausedChanged(bool paused, address indexed by);
        /// ⚠️ ABI CHANGE (v44, V5b): NEW. One `cancelMarketOrders` call that cancelled at least one
        /// order: how many book orders (`OrderCancelled`) and conditional orders
        /// (`AlgoOrderCancelled`) it cancelled — each with reason 13, all logged before this —
        /// whether the market is now `done` (holds no order; the call then also reset its
        /// price2 basis), and `by`, the admin or the guardian. A successful call that emits NONE
        /// cancelled nothing and left the market done (see `cancelMarketOrders`).
        event MarketOrdersCancelled(uint64 indexed marketId, uint32 cancelledOrders, uint32 cancelledAlgoOrders, bool done, address indexed by);

        // (`IndexPriceUpdated` used to live here. It was merged into `MarkPriceUpdated` above —
        //  index price, mark price, price1, price2 and the floored window timestamp are all fields
        //  of that one event now. Do not re-add a second price event.)

        // Feeds: /fundingRate — emitted at end of each epoch when a new rate is computed on-chain.
        // avgPremiumIndex: linearly-weighted average PI in FUNDING_RATE_ONE (1e6) units, each sample
        //   taken at most 2^70 (T2, `math::PI_CAP`). The rate is EXACT: the cap is rate-preserving
        //   (one capped sample keeps the epoch's average above 1_374_195, where the rate saturates at
        //   +7_500 whatever the exact value — the proof is on `PI_CAP`), so only this published
        //   average is the average of the CAPPED samples. A premium index past int64 used to revert
        //   the oracle tick; it no longer can.
        //   ⚠️ ABI CHANGE (overflow → tx fails, never halt; T2): `int128` (was `int64`), so the
        //   TOPIC0 MOVED (0x6ea2c39d… → 0x2ee628ce…). The data word is identical for every in-range
        //   value.
        // fundingRate: final rate after Binance formula + clamp.
        // sampleCount: the epoch's premium SLOTS — its accepted pushes and the slots forward-filled
        //   between them and before the boundary (see `updateIndexPrice`); the k-th weighs k. Not a
        //   count of `updateIndexPrice` calls.
        event FundingRateComputed(uint64 indexed marketId, int64 fundingRate, int128 avgPremiumIndex, uint64 sampleCount, uint64 timestamp);
    }
}

// Trading-status codes (emergency stop): a market's own status (`getMarket.status`,
// `setMarketStatus`), the global status (`setGlobalStatus`) and the effective one
// (`getTradingStatus`). Plain `u8`s on purpose — this file must compile with nothing but
// `alloy_sol_types::sol` (the backend includes it verbatim by `#[path]`). The engine's own
// definitions (`perp_core::types::TradingStatus`) are pinned equal to these by a test.

/// Trading status 0: normal.
pub const TRADING_STATUS_NORMAL: u8 = 0;
/// Trading status 1: reduce-only.
pub const TRADING_STATUS_REDUCE_ONLY: u8 = 1;
/// Trading status 2: halted.
pub const TRADING_STATUS_HALTED: u8 = 2;

// `modifyOrders(+Signed)`'s `mode` (v46 B), plain `u8`s for the same reason.

/// Modify mode 0: any gone cancel target or any statically invalid new order reverts the call,
/// and nothing is cancelled or placed.
pub const MODIFY_MODE_STOP_ON_FAILURE: u8 = 0;
/// Modify mode 1: a gone cancel target is a tag-0 record, and the new orders run anyway.
pub const MODIFY_MODE_ALLOW_FAILURE: u8 = 1;

// `modifyOrder(+Signed)`'s `tpslMode` bits (v47), plain `u8`s for the same reason.

/// Modify TP/SL bit 0: replace the take-profit by `tpTriggerPrice` (0 removes it).
pub const MODIFY_TPSL_SET_TP: u8 = 1;
/// Modify TP/SL bit 1: replace the stop-loss by `slTriggerPrice` (0 removes it).
pub const MODIFY_TPSL_SET_SL: u8 = 2;

// The stale-price guard (v46 C), a plain value for the same reason.

/// A market's price is STALE when the block is more than this many `priceUpdateInterval`s past
/// its mark's window (`getPriceStaleness`), or its oracle never pushed.
pub const STALE_PRICE_INTERVALS: u64 = 5;

// API-key permissions (v46 D), plain values for the same reason.

/// `registerApiKeyWithPermissions`' `permissions` bit 0: the key may sign `transferToPerpSigned`
/// and `transferFromPerpSigned`.
pub const API_KEY_PERM_TRANSFER: u8 = 1;
/// The permission set `registerApiKey` stores: the v46 set, TRANSFER. A permission bit a later
/// round adds is not granted to it unless that round says so.
pub const API_KEY_PERMISSIONS_LEGACY: u8 = 0x01;
/// The longest market whitelist `registerApiKeyWithPermissions` accepts.
pub const MAX_API_KEY_MARKETS: usize = 30;

// `SweepBacklog.deferredLegs` bits (v46 F), plain values for the same reason.

/// Bit 0: the out-of-band expiry stopped on its budget.
pub const SWEEP_LEG_BAND_EXPIRY: u8 = 1;
/// Bit 1: the fixed stop-loss / take-profit fires stopped on a trigger counter, or re-armed an
/// order for the rest of its quantity (which a later fire of the call may have cancelled since).
pub const SWEEP_LEG_TRIGGERS: u8 = 2;
/// Bit 2: the trailing-stop fires stopped on a trigger counter, or re-armed one, as for bit 1.
pub const SWEEP_LEG_TRAILING_FIRES: u8 = 4;
/// Bit 3: the trailing-stop activations stopped on their cap.
pub const SWEEP_LEG_TRAILING_ACTIVATIONS: u8 = 8;
/// Bit 4: the liquidations stopped on the step budget, the ADL budget or the distinct-maker cap.
pub const SWEEP_LEG_LIQUIDATIONS: u8 = 16;
/// Bit 5: a stale mark left something unexamined — an isolated position on this market outside a
/// push, or a stale leg a cross episode of this sweep skipped. Not a deferral.
pub const SWEEP_LEG_STALE_MARK: u8 = 32;
