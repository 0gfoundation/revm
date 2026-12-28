//! The hardfork baseline: a long seeded scenario whose every block is pinned by its commitment and
//! by a digest of its receipts (hardfork spec §8.1).
//!
//! The two goldens pin one short script each. A fork-capable engine makes a stronger promise: under
//! the old rules it reproduces the old binary on ANY history. This scenario approximates that with
//! thousands of mixed calls — accepted and refused, on several markets and both margin types, over
//! real block boundaries, some of them cold-decoding the committed bytes — and compares block by
//! block, so a failure names the first block that moved.
//!
//! The fixture is RECORDED, not derived: regenerate it only for an intended rule change, with
//! `PERP_BLESS=1 cargo test -p perp-engine --lib fork_baseline`.

use std::{collections::BTreeMap, fmt::Write as _, path::PathBuf};

use alloy_sol_types::{SolCall, SolError};
use context::{ContextTr, JournalTr};
use ed25519_dalek::{Signer, SigningKey};
use primitives::{address, keccak256, Address, FixedBytes, Log, B256, U256};

use super::{
    fork_table::launch_selectors,
    test_vault::{deploy_test_vault_code, vault_deposit_input, vault_withdraw_input, TEST_VAULT},
    tx_frame::{merge_and_reset, CanonDb, TxCtx},
};
use crate::{
    account::signing::{put, write_signed_header},
    fork::PerpFork,
    interface::IPerpDex::*,
    run_perp_dex_call, storage, PERP_DEX_ADDRESS,
};

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
const FEE_SINK: Address = address!("fee0000000000000000000000000000000000005");
const NEW_VAULT: Address = address!("5afe00000000000000000000000000000000beef");
const GAS: u64 = 30_000_000;
const MARKETS: [u64; 3] = [1, 2, 3];
const USERS: usize = 10;
const BLOCKS: u64 = 400;
const CALLS_PER_BLOCK: u64 = 14;
const GENESIS_TS: u64 = 1_700_000_000;
const USD: u64 = 1_000_000;
/// The block after which the clock jumps past the 72-hour timelocks.
const TIMELOCK_JUMP: u64 = 260;

/// SplitMix64: fixed here, so no dependency upgrade can move the scenario.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform enough in `0..n`.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u64) as usize]
    }
}

fn user(i: usize) -> Address {
    Address::repeat_byte(0x10 + i as u8)
}

fn key(i: usize) -> SigningKey {
    SigningKey::from_bytes(&[0x40 + i as u8; 32])
}

pub(super) struct Chain {
    ctx: TxCtx,
    decoded: Decoded,
    rng: Rng,
    now: u64,
    /// Index price per market, in cents.
    index: [u64; 3],
    /// Ids returned by placements: `(owner, market, id)`.
    orders: Vec<(Address, u64, B256)>,
    algos: Vec<(Address, u64, B256)>,
    subs: Vec<(Address, Address)>,
    /// Running encoding of the block's receipts.
    receipts: Vec<u8>,
    ok: BTreeMap<[u8; 4], u64>,
    refused: BTreeMap<[u8; 4], u64>,
    topics: BTreeMap<B256, u64>,
    /// Every key written with a non-empty value.
    written: std::collections::BTreeSet<B256>,
    /// Refusal reasons, for the coverage table.
    reasons: BTreeMap<String, u64>,
    /// The entries placed with TP/SL, the ids of their legs, and what became of both, and of the
    /// other conditionals bound to a position.
    tpsl_entries: std::collections::BTreeSet<B256>,
    tpsl_legs: std::collections::BTreeSet<B256>,
    tpsl: BTreeMap<&'static str, u64>,
}

impl Chain {
    fn new() -> Self {
        let mut ctx: TxCtx =
            context::Context::new(CanonDb::default(), primitives::hardfork::SpecId::CANCUN);
        deploy_test_vault_code(&mut ctx);
        for a in [PERP_DEX_ADDRESS, ADMIN, ORACLE, FEE_SINK].into_iter().chain((0..USERS).map(user))
        {
            JournalTr::load_account(ctx.journal_mut(), a).unwrap();
        }
        // The vault a later timelocked change names: any contract code will do.
        ctx.journal_mut().load_account(NEW_VAULT).unwrap();
        let code = state::Bytecode::new_raw(vec![0x60, 0x00, 0x80, 0xfd].into());
        ctx.journal_mut().set_code(NEW_VAULT, code);
        ctx.block.timestamp = U256::from(GENESIS_TS);
        Self {
            ctx,
            decoded: Decoded::Alternating,
            rng: Rng(0x5045_5250_4445_5846),
            now: GENESIS_TS,
            index: [10_000, 5_000, 20_000],
            orders: Vec::new(),
            algos: Vec::new(),
            subs: Vec::new(),
            receipts: Vec::new(),
            ok: BTreeMap::new(),
            refused: BTreeMap::new(),
            topics: BTreeMap::new(),
            written: Default::default(),
            reasons: BTreeMap::new(),
            tpsl_entries: Default::default(),
            tpsl_legs: Default::default(),
            tpsl: BTreeMap::new(),
        }
    }

    /// Counts what an event says about TP/SL and about the end of a position's conditionals, for
    /// the coverage table.
    fn note_tpsl(&mut self, caller: Address, log: &Log) {
        use crate::types::CancelReason;
        use alloy_sol_types::SolEvent;
        let what = if let Ok(e) = OrderTpslAttached::decode_log_data(&log.data) {
            self.tpsl_entries.insert(e.orderId);
            self.tpsl_legs.extend([e.tpAlgoId, e.slAlgoId]);
            "attached"
        } else if let Ok(e) = OrderTpslResolved::decode_log_data(&log.data) {
            match e.outcome {
                0 if e.user == caller => "armed in its owner's call",
                0 => "armed in another's call",
                1 => "not filled",
                2 => "nothing open",
                _ => "cleared",
            }
        } else if AlgoOrderReduced::decode_log_data(&log.data).is_ok() {
            "a leg cut"
        } else if let Ok(e) = AlgoOrderCancelled::decode_log_data(&log.data) {
            match e.reason {
                r if r == CancelReason::OcoSiblingFilled as u8 => "a sibling cancelled",
                r if r == CancelReason::PositionClosed as u8 => {
                    if self.tpsl_legs.contains(&e.algoId) {
                        "position ended"
                    } else {
                        "position ended: closePosition or trailing"
                    }
                }
                _ => return,
            }
        } else {
            return;
        };
        *self.tpsl.entry(what).or_default() += 1;
    }

    /// One transaction, framed like the handler; everything a node or a caller can observe goes
    /// into the block's receipt digest. Returns the return data of a success.
    fn call_full(
        &mut self,
        caller: Address,
        input: &[u8],
        gas: u64,
        is_static: bool,
    ) -> Option<Vec<u8>> {
        let ctx = &mut self.ctx;
        let cp = ctx.journal_mut().checkpoint();
        let res = run_perp_dex_call(input, gas, caller, U256::ZERO, is_static, ctx);
        let success = matches!(&res, Ok(o) if !o.reverted);
        if success {
            ctx.journal_mut().checkpoint_commit();
        } else {
            ctx.journal_mut().checkpoint_revert(cp);
        }
        let logs = JournalTr::take_logs(ctx.journal_mut());
        ctx.journal_mut().commit_tx();

        let r = &mut self.receipts;
        let out = match res {
            Ok(o) => {
                r.push(if o.reverted { 1 } else { 0 });
                r.extend_from_slice(&o.gas_used.to_be_bytes());
                r.extend_from_slice(&(o.bytes.len() as u64).to_be_bytes());
                r.extend_from_slice(&o.bytes);
                if o.reverted {
                    let why = alloy_sol_types::Revert::abi_decode(&o.bytes).unwrap().reason;
                    *self.reasons.entry(why).or_default() += 1;
                }
                (!o.reverted).then(|| o.bytes.to_vec())
            }
            Err(e) => {
                assert!(!matches!(e, crate::PerpError::Fatal(_)), "fatal: {e:?}");
                r.push(2);
                r.extend_from_slice(format!("{e:?}").as_bytes());
                None
            }
        };
        r.extend_from_slice(&(logs.len() as u64).to_be_bytes());
        logs.iter().for_each(|l| self.note_tpsl(caller, l));
        let r = &mut self.receipts;
        for Log { address, data } in &logs {
            r.extend_from_slice(address.as_slice());
            for t in data.topics() {
                r.extend_from_slice(t.as_slice());
            }
            r.extend_from_slice(&(data.data.len() as u64).to_be_bytes());
            r.extend_from_slice(&data.data);
            if let Some(t) = data.topics().first() {
                *self.topics.entry(*t).or_default() += 1;
            }
        }
        if let Some(sel) = input.get(..4) {
            let side = if out.is_some() { &mut self.ok } else { &mut self.refused };
            *side.entry(sel.try_into().unwrap()).or_default() += 1;
        }
        out
    }

    fn call<C: SolCall>(&mut self, caller: Address, c: &C) -> Option<Vec<u8>> {
        self.call_full(caller, &c.abi_encode(), GAS, false)
    }

    #[track_caller]
    fn must<C: SolCall>(&mut self, caller: Address, c: &C) -> Vec<u8> {
        self.call(caller, c).unwrap_or_else(|| {
            let tail = &self.receipts[self.receipts.len().saturating_sub(200)..];
            panic!("a call that must succeed was refused: {}", String::from_utf8_lossy(tail))
        })
    }

    /// The block executor's boundary: harvest, fold, merge. Where the decoded structs are dropped,
    /// the next block cold-decodes the stored BYTES.
    fn end_block(&mut self, n: u64) -> String {
        let mut delta = self.ctx.journal_mut().take_perp_delta();
        storage::finalize_block_commitment(&mut self.ctx, &delta).unwrap();
        let slot = self
            .ctx
            .journal_mut()
            .sload(PERP_DEX_ADDRESS, perp_core::keys::commitment_slot().into())
            .unwrap()
            .data;
        self.ctx.journal_mut().commit_tx();
        let keys = delta.len();
        let stored = delta.iter().filter(|(_, e)| !e.bytes.is_empty());
        self.written.extend(stored.map(|(k, _)| *k));
        for id in &self.tpsl_entries {
            // The bytes of a committed entry with TP/SL: the 17-element record.
            let row = delta.get(&B256::from(perp_core::keys::order_key(&id.0)));
            if row.is_some_and(|e| e.bytes.starts_with(&[0xdc, 0x00, 0x11])) {
                *self.tpsl.entry("stored entries").or_default() += 1;
            }
            let (tp, sl) = crate::types::attached_leg_ids(&id.0);
            for leg in [tp, sl] {
                let row = delta.get(&B256::from(perp_core::keys::order_key(&leg)));
                if row.is_some_and(|e| e.bytes.starts_with(&[0xdc, 0x00, 0x11])) {
                    *self.tpsl.entry("stored legs").or_default() += 1;
                }
            }
        }
        let drop = match self.decoded {
            Decoded::Kept => false,
            Decoded::Dropped => true,
            Decoded::Alternating => n % 2 == 0,
        };
        if drop {
            for e in delta.values_mut() {
                e.decoded = None;
            }
        }
        merge_and_reset(&mut self.ctx, delta);
        let receipts = keccak256(std::mem::take(&mut self.receipts));
        format!("{n} {} {keys} {:#x} {receipts:#x}", self.now, B256::from(slot))
    }

    fn advance(&mut self, secs: u64) {
        self.now += secs;
        self.ctx.block.timestamp = U256::from(self.now);
    }

    fn setup(&mut self) {
        self.must(ADMIN, &initAdminCall { admin: ADMIN });
        self.must(ADMIN, &initVaultCall { vault: TEST_VAULT });
        self.must(ADMIN, &setOracleAddressCall { oracle: ORACLE });
        self.must(ADMIN, &setFeeRecipientCall { recipient: FEE_SINK });
        for (k, m) in MARKETS.into_iter().enumerate() {
            let add = addMarketCall {
                marketId: m,
                baseDecimals: 0,
                priceDecimals: 2,
                tickSize: 1,
                stepSize: 1,
                minQuantity: 1,
                maxQuantity: 1_000_000,
                maxPrice: 100_000_000,
                priceUpdateInterval: 15,
                fundingInterval: 3_600,
                interestRate: 100,
                liquidationFeeRateBps: 5_000,
                initialMarkPrice: self.index[k],
                priceBandBps: 1_000,
            };
            self.must(ADMIN, &add);
            let tiers = setMarginTiersCall {
                marketId: m,
                lowerBounds: vec![0, 50_000 * USD],
                maxLeverages: vec![50, 20],
                maintMarginRatesPpm: vec![10_000, 25_000],
                notionalCap: 5_000_000 * USD,
            };
            self.must(ADMIN, &tiers);
            let rates = setMarketFeeRatesCall { marketId: m, makerFeePpm: 100, takerFeePpm: 400 };
            self.must(ADMIN, &rates);
            // A market is stale, so refuses new risk, until its first push.
            let first = updateIndexPriceCall {
                marketId: m,
                indexPrice: self.index[k],
                timestamp: self.now,
            };
            self.must(ORACLE, &first);
        }
        self.must(ADMIN, &setGuardianAddressCall { guardian: user(8) });
        self.must(ADMIN, &setMarketManagerAddressCall { manager: user(9) });
        self.must(ADMIN, &setBasisModeCall { marketId: MARKETS[2], mode: 1 });
        self.must(ADMIN, &setMaxMakerRebateCall { maxMakerRebatePpm: 50 });
        let rebate = setUserFeeRatesCall { user: user(0), makerFeePpm: -20, takerFeePpm: 300 };
        self.must(ADMIN, &rebate);
        self.must(ADMIN, &setWithdrawalLimitCall { limit: 5_000_000 * USD as u128 });
        self.fund(ADMIN, 40_000);
        self.must(ADMIN, &depositInsuranceFundCall { amount: 200 * USD });
        for i in 0..USERS {
            let u = user(i);
            // Two deep makers, the rest thin enough to be liquidated.
            self.fund(u, if i < 2 { 2_000_000 } else { 400 + 300 * i as u64 });
            let pk = key(i).verifying_key().to_bytes();
            self.must(u, &registerApiKeyCall { keyId: 1, pubkey: pk.into(), expiry: 0 });
            for m in MARKETS {
                if (i as u64 + m) % 2 == 0 {
                    self.must(u, &setMarginTypeCall { marketId: m, marginType: 1 });
                }
                // High leverage, so an ordinary gap liquidates.
                self.must(u, &setLeverageCall { marketId: m, leverage: 50 });
            }
        }
        for i in 2..5 {
            let ret = self.must(user(i), &createSubAccountCall { name: format!("s{i}") });
            let sub = createSubAccountCall::abi_decode_returns(&ret).unwrap();
            self.subs.push((user(i), sub));
        }
    }

    fn fund(&mut self, u: Address, dollars: u64) {
        let input = vault_deposit_input(u, dollars * USD);
        self.call_full(TEST_VAULT, &input, GAS, false).expect("deposit");
        self.must(u, &transferToPerpCall { amount: dollars * USD });
    }

    /// Moves every index and publishes it: mostly small steps, sometimes a gap that liquidates.
    fn push_prices(&mut self) {
        for k in 0..MARKETS.len() {
            let bps = match self.rng.below(100) {
                0..=79 => self.rng.below(121) as i64 - 60,
                80..=94 => self.rng.below(1_201) as i64 - 600,
                _ => self.rng.below(5_001) as i64 - 2_500,
            };
            let p = self.index[k] as i64;
            self.index[k] = (p + p * bps / 10_000).clamp(1_000, 1_000_000) as u64;
            let push = updateIndexPriceCall {
                marketId: MARKETS[k],
                indexPrice: self.index[k],
                timestamp: self.now,
            };
            self.call(ORACLE, &push);
            if self.rng.chance(20) {
                self.call(user(0), &drainDeferredWorkCall { marketId: MARKETS[k] });
            }
        }
    }

    /// A price around the index: `spread_bps` each way.
    fn price_near(&mut self, k: usize, spread_bps: u64) -> u64 {
        let p = self.index[k];
        let off = p * self.rng.below(2 * spread_bps + 1) / 10_000;
        (p + off).saturating_sub(p * spread_bps / 10_000).max(1)
    }

    fn quote(&mut self) {
        let maker = user(self.rng.below(2) as usize);
        let k = self.rng.below(3) as usize;
        let mut items = Vec::new();
        for side in [0u8, 1] {
            for _ in 0..4 {
                let edge = 5 + self.rng.below(150);
                let p = self.index[k];
                let price = if side == 0 { p - p * edge / 10_000 } else { p + p * edge / 10_000 };
                let quantity = (2_000 + self.rng.below(30_000)) * 100 / p;
                items.push(self.item(MARKETS[k], side, price, quantity, 0, 0, 0));
            }
        }
        if let Some(ret) = self.call(maker, &batchPlaceOrdersCall { orders: items }) {
            self.receipts.extend_from_slice(&ret);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn item(
        &mut self,
        market: u64,
        side: u8,
        price: u64,
        quantity: u64,
        order_type: u8,
        tif: u8,
        flags: u8,
    ) -> PlaceItem {
        PlaceItem {
            marketId: market,
            side,
            price,
            quantity,
            orderType: order_type,
            tif,
            clientOrderId: FixedBytes(self.rng.next().to_be_bytes().repeat(2).try_into().unwrap()),
            flags,
        }
    }

    fn order(&mut self, k: usize) -> placeOrderCall {
        let market_order = self.rng.chance(35);
        let spread = self.rng.pick(&[30u64, 150, 1_500]);
        // $20 to $20,000 of notional against wallets of roughly $1,000 to $3,000.
        let dollars = self.rng.pick(&[20u64, 500, 3_000, 8_000, 20_000]);
        placeOrderCall {
            marketId: MARKETS[k],
            side: self.rng.below(2) as u8,
            price: if market_order { 0 } else { self.price_near(k, spread) },
            quantity: (dollars * 100 / self.index[k]).max(1),
            orderType: market_order as u8,
            tif: if market_order { 1 } else { self.rng.pick(&[0, 0, 0, 1, 2, 3]) },
            clientOrderId: FixedBytes::default(),
            flags: if self.rng.chance(20) { 1 } else { self.rng.pick(&[0, 0, 4, 8]) },
        }
    }

    /// The triggers of an entry with TP/SL: usually both, close enough for some to fire within a
    /// few pushes; now and then on the wrong side.
    fn triggers(&mut self, k: usize, side: u8, price: u64) -> (u64, u64) {
        let index = self.index[k];
        let at = if price == 0 { index } else { price };
        let (low, high) = (at.min(index), at.max(index));
        let below = low - (low * (20 + self.rng.below(300)) / 10_000).max(1);
        let above = high + (high * (20 + self.rng.below(300)) / 10_000).max(1);
        let long = (side == 0) != self.rng.chance(4);
        let (tp, sl) = if long { (above, below) } else { (below, above) };
        match self.rng.below(6) {
            0 => (tp, 0),
            1 => (0, sl),
            _ => (tp, sl),
        }
    }

    fn entry(&mut self, k: usize) -> placeOrderWithTpslCall {
        let o = self.order(k);
        let (tp, sl) = self.triggers(k, o.side, o.price);
        placeOrderWithTpslCall {
            marketId: o.marketId,
            side: o.side,
            price: o.price,
            quantity: o.quantity,
            orderType: o.orderType,
            tif: o.tif,
            clientOrderId: o.clientOrderId,
            // Mostly without the reduce-only bit, which an entry with TP/SL may not carry.
            flags: if self.rng.chance(90) { o.flags & !1 } else { o.flags },
            tpTriggerPrice: tp,
            slTriggerPrice: sl,
        }
    }

    fn signed_entry(&mut self, i: usize, k: usize) -> Vec<u8> {
        let o = self.entry(k);
        let account = user(i);
        let mut msg = [0u8; 126];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_tpsl_order", 1);
        c = put(&mut msg, c, account.as_slice());
        c = put(&mut msg, c, &o.marketId.to_be_bytes());
        c = put(&mut msg, c, &[o.side]);
        c = put(&mut msg, c, &o.price.to_be_bytes());
        c = put(&mut msg, c, &o.quantity.to_be_bytes());
        c = put(&mut msg, c, &[o.orderType, o.tif]);
        c = put(&mut msg, c, o.clientOrderId.as_slice());
        c = put(&mut msg, c, &o.tpTriggerPrice.to_be_bytes());
        c = put(&mut msg, c, &o.slTriggerPrice.to_be_bytes());
        c = put(&mut msg, c, &self.now.to_be_bytes());
        c = put(&mut msg, c, &60u64.to_be_bytes());
        c = put(&mut msg, c, &[1, o.flags]);
        assert_eq!(c, msg.len());
        placeOrderWithTpslSignedCall {
            account,
            marketId: o.marketId,
            side: o.side,
            price: o.price,
            quantity: o.quantity,
            orderType: o.orderType,
            tif: o.tif,
            clientOrderId: o.clientOrderId,
            tpTriggerPrice: o.tpTriggerPrice,
            slTriggerPrice: o.slTriggerPrice,
            timestamp: self.now,
            recvWindow: 60,
            keyId: 1,
            flags: o.flags,
            signature: key(i).sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    fn signed_order(&mut self, i: usize, k: usize) -> Vec<u8> {
        let o = self.order(k);
        // Mostly valid; sometimes stale, or signed by the wrong key.
        let ts = if self.rng.chance(8) { self.now - 90 } else { self.now };
        let signer = if self.rng.chance(5) { key((i + 1) % USERS) } else { key(i) };
        let account = user(i);
        let mut msg = [0u8; 105];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_order", 1);
        c = put(&mut msg, c, account.as_slice());
        c = put(&mut msg, c, &o.marketId.to_be_bytes());
        c = put(&mut msg, c, &[o.side]);
        c = put(&mut msg, c, &o.price.to_be_bytes());
        c = put(&mut msg, c, &o.quantity.to_be_bytes());
        c = put(&mut msg, c, &[o.orderType, o.tif]);
        c = put(&mut msg, c, o.clientOrderId.as_slice());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &60u64.to_be_bytes());
        c = put(&mut msg, c, &[1, o.flags]);
        assert_eq!(c, msg.len());
        placeOrderSignedCall {
            account,
            marketId: o.marketId,
            side: o.side,
            price: o.price,
            quantity: o.quantity,
            orderType: o.orderType,
            tif: o.tif,
            clientOrderId: o.clientOrderId,
            timestamp: ts,
            recvWindow: 60,
            keyId: 1,
            flags: o.flags,
            signature: signer.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    /// One random user action. `n` is the block number.
    fn act(&mut self, n: u64) {
        let i = 2 + self.rng.below(USERS as u64 - 2) as usize;
        let u = user(i);
        let k = self.rng.below(3) as usize;
        let m = MARKETS[k];
        match self.rng.below(100) {
            0..=29 => {
                let input = if self.rng.chance(45) {
                    self.entry(k).abi_encode()
                } else {
                    self.order(k).abi_encode()
                };
                if let Some(ret) = self.call_full(u, &input, GAS, false) {
                    self.orders.push((u, m, B256::from_slice(&ret[..32])));
                }
            }
            30..=39 => {
                let input = if self.rng.chance(35) {
                    self.signed_entry(i, k)
                } else {
                    self.signed_order(i, k)
                };
                let relayer = user(self.rng.below(USERS as u64) as usize);
                if let Some(ret) = self.call_full(relayer, &input, GAS, false) {
                    self.orders.push((u, m, B256::from_slice(&ret[..32])));
                }
                if self.rng.chance(15) {
                    // A replay: always refused.
                    assert!(self.call_full(relayer, &input, GAS, false).is_none());
                }
            }
            40..=49 => self.quote(),
            50..=57 if !self.orders.is_empty() => {
                let at = self.rng.below(self.orders.len() as u64) as usize;
                let (owner, m, id) = self.orders.swap_remove(at);
                let who = if self.rng.chance(10) { u } else { owner };
                self.call(who, &cancelOrderCall { orderId: id, marketId: m });
            }
            58..=60 if self.orders.len() > 3 => {
                let ids = self.orders.split_off(self.orders.len() - 3);
                let owner = ids[0].0;
                let ids = ids.iter().map(|o| o.2).collect::<Vec<_>>();
                self.call(owner, &batchCancelOrdersCall { orderIds: ids });
            }
            61..=63 => {
                let price = self.price_near(k, 200);
                let side = self.rng_side();
                let item = self.item(m, side, price, 12, 0, 0, 0);
                let cancels = self.orders.last().map(|o| o.2).into_iter().collect();
                let mode = self.rng.below(3) as u8;
                let c = modifyOrdersCall { mode, cancelOrderIds: cancels, newOrders: vec![item] };
                self.call(u, &c);
            }
            64..=74 => self.algo(u, k),
            75..=76 if !self.algos.is_empty() => {
                let at = self.rng.below(self.algos.len() as u64) as usize;
                let (owner, m, id) = self.algos.swap_remove(at);
                self.call(owner, &cancelAlgoOrderCall { algoId: id, marketId: m });
            }
            77..=79 => {
                let leverage = self.rng.pick(&[5, 10, 20, 50, 50, 200]);
                self.call(u, &setLeverageCall { marketId: m, leverage });
            }
            80..=81 => {
                let margin_type = self.rng.below(2) as u8;
                self.call(u, &setMarginTypeCall { marketId: m, marginType: margin_type });
            }
            82..=84 => {
                let amount = (1 + self.rng.below(80)) * USD;
                if self.rng.chance(50) {
                    self.call(u, &addPositionMarginCall { marketId: m, amount });
                } else {
                    self.call(u, &removePositionMarginCall { marketId: m, amount });
                }
            }
            85..=87 => {
                let amount = (1 + self.rng.below(400)) * USD;
                self.call(u, &transferFromPerpCall { amount });
                let input = vault_withdraw_input(u, amount);
                self.call_full(TEST_VAULT, &input, GAS, false);
            }
            88..=89 => {
                let dollars = 50 + self.rng.below(300);
                self.fund(u, dollars);
            }
            90..=93 => self.sub_account(k),
            94..=95 => {
                self.call(u, &liquidateCall { user: user((i + 1) % USERS), marketId: m });
            }
            96 => {
                self.call(u, &cancelAllOrdersCall { marketId: m });
            }
            97..=98 => self.malformed(u, k),
            _ => self.admin(n, k),
        }
    }

    fn rng_side(&mut self) -> u8 {
        self.rng.below(2) as u8
    }

    fn algo(&mut self, u: Address, k: usize) {
        let order_type = self.rng.below(5) as u8;
        let limit = order_type == 0 || order_type == 2;
        let trailing = order_type == 4;
        let close_all = !limit && !trailing && self.rng.chance(40);
        let trigger = if trailing && self.rng.chance(50) { 0 } else { self.price_near(k, 400) };
        let price = if limit {
            self.price_near(k, 300)
        } else if trailing {
            10 * (1 + self.rng.below(50))
        } else {
            0
        };
        let c = placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKETS[k],
            side: self.rng_side(),
            orderType: order_type,
            triggerPrice: trigger,
            price,
            quantity: if close_all { 0 } else { 1 + self.rng.below(40) },
            tif: if limit { self.rng.below(4) as u8 } else { 0 },
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: if close_all { 2 } else { 1 },
        };
        if let Some(ret) = self.call(u, &c) {
            self.algos.push((u, MARKETS[k], B256::from_slice(&ret[..32])));
        }
    }

    fn sub_account(&mut self, k: usize) {
        let (master, sub) = self.rng.pick(&self.subs.clone());
        let inner = match self.rng.below(4) {
            0 => {
                let amount = (10 + self.rng.below(90)) * USD;
                let c = internalTransferCall { to: sub, fromWallet: 1, toWallet: 1, amount };
                self.call(master, &c);
                return;
            }
            1 => setLeverageCall { marketId: MARKETS[k], leverage: 10 }.abi_encode(),
            // Not whitelisted for a sub-account.
            2 => createSubAccountCall { name: "x".into() }.abi_encode(),
            _ if self.rng.chance(30) => self.entry(k).abi_encode(),
            _ => self.order(k).abi_encode(),
        };
        let caller = if self.rng.chance(10) { user(9) } else { master };
        self.call(caller, &asSubAccountCall { subAccount: sub, data: inner.into() });
    }

    /// Shell-level refusals: unknown selector, truncated calldata, too little gas, a write in a
    /// static call — and some views, whose output is digested like any call's.
    fn malformed(&mut self, u: Address, k: usize) {
        let place = self.order(k).abi_encode();
        match self.rng.below(6) {
            0 => {
                let sel = (self.rng.next() as u32).to_be_bytes();
                self.call_full(u, &sel, GAS, false);
            }
            1 => {
                let cut = self.rng.below(place.len() as u64) as usize;
                self.call_full(u, &place[..cut], GAS, false);
            }
            2 => {
                self.call_full(u, &place, 1_000, false);
            }
            3 => {
                self.call_full(u, &place, GAS, true);
            }
            4 => {
                self.call_full(u, &getAccountCall { user: u }.abi_encode(), GAS, true);
            }
            _ => {
                let c = getPositionCall { user: u, marketId: MARKETS[k] };
                self.call_full(u, &c.abi_encode(), GAS, true);
            }
        }
    }

    fn admin(&mut self, n: u64, k: usize) {
        let m = MARKETS[k];
        match self.rng.below(7) {
            0 => {
                self.call(ADMIN, &setMarketStatusCall { marketId: m, status: 2 });
                self.call(ADMIN, &cancelMarketOrdersCall { marketId: m });
                self.act_quietly(k);
                self.call(ADMIN, &setMarketStatusCall { marketId: m, status: 0 });
            }
            1 => {
                self.call(ADMIN, &setGlobalStatusCall { status: 1 });
                self.act_quietly(k);
                self.call(ADMIN, &setGlobalStatusCall { status: 0 });
            }
            2 => {
                self.call(ADMIN, &setWithdrawalsPausedCall { paused: n % 2 == 0 });
                self.call(ADMIN, &setWithdrawalsPausedCall { paused: false });
            }
            3 => {
                let c = setMarketMinNotionalCall { marketId: m, minNotional: (5 + n % 20) * USD };
                self.call(ADMIN, &c);
            }
            4 => {
                let who = user(4);
                let c = setUserFeeRatesCall { user: who, makerFeePpm: -10, takerFeePpm: 250 };
                self.call(ADMIN, &c);
            }
            5 => {
                self.call(ADMIN, &transferAdminCall { newAdmin: user(3) });
                // Refused: not the nominee.
                self.call(user(5), &acceptAdminCall {});
            }
            _ => {
                // Refused: not the admin.
                self.call(user(5), &setMarketStatusCall { marketId: m, status: 2 });
            }
        }
    }

    /// The call shell on EVERY selector: gas one short of the table's, the exact gas, and a static
    /// call — so the gas and static flags of the whole table are pinned, not only those the random
    /// actions reach. No arguments: a handler either refuses the calldata or takes none.
    fn sweep_shell(&mut self) {
        // Added since the fixture was recorded.
        let since: BTreeMap<_, _> = [
            (updateIndexPricesCall::SELECTOR, "updateIndexPrices"),
            (modifyOrderCall::SELECTOR, "modifyOrder"),
            (modifyOrderSignedCall::SELECTOR, "modifyOrderSigned"),
        ]
        .into();
        let map = crate::call::selectors_map();
        let mut table: Vec<_> = launch_selectors().map(|s| (s, map[&s])).collect();
        table.sort_unstable();
        for (sel, (gas, _)) in table {
            let recorded = self.receipts.len();
            self.call_full(user(7), &sel, gas - 1, false);
            self.call_full(user(7), &sel, gas, false);
            self.call_full(user(7), &sel, gas, true);
            // The refusals of a selector added since write nothing, so keeping their receipts out
            // of the digest leaves the recorded blocks comparable, byte for byte. They are checked
            // here instead.
            if let Some(name) = since.get(&sel) {
                // As `call_full` writes them: a tag, the outcome, the number of logs (none).
                let text = alloy_sol_types::Revert::from(format!("{name}: invalid calldata"));
                let text = alloy_sol_types::SolError::abi_encode(&text);
                let len = (text.len() as u64).to_be_bytes();
                let want = [
                    &b"\x02OutOfGas"[..],
                    &[0; 8],
                    &[1],
                    &gas.to_be_bytes(),
                    &len,
                    &text,
                    &[0; 8],
                    b"\x02StaticRestrictionViolation",
                    &[0; 8],
                ];
                assert_eq!(self.receipts.split_off(recorded), want.concat());
            }
        }
    }

    /// Every view, by trying each argument shape the getters use: a shape a getter does not take is
    /// refused, which is pinned too.
    fn read_all_views(&mut self) {
        let word = |w: &[u8]| -> [u8; 32] {
            let mut out = [0u8; 32];
            out[32 - w.len()..].copy_from_slice(w);
            out
        };
        let map = crate::call::selectors_map();
        let mut views: Vec<_> = launch_selectors().filter(|s| map[s].1).collect();
        views.sort_unstable();
        let subjects = (0..USERS).map(user).chain(self.subs.iter().map(|s| s.1));
        let mut shapes: Vec<Vec<[u8; 32]>> = vec![vec![]];
        for (j, a) in subjects.chain([ADMIN, FEE_SINK]).enumerate() {
            let m = word(&MARKETS[j % 3].to_be_bytes());
            let a = word(a.as_slice());
            shapes.extend([vec![a], vec![a, m], vec![a, word(&[1])]]);
        }
        for m in MARKETS {
            let m = word(&m.to_be_bytes());
            shapes.extend([vec![m], vec![m, word(&[0])], vec![m, word(&[1])], vec![m, word(&[10])]]);
        }
        let ids = self.orders.iter().rev().take(3).chain(self.algos.iter().rev().take(3));
        let ids: Vec<_> = ids.map(|(_, m, id)| (id.0, word(&m.to_be_bytes()))).collect();
        shapes.extend(ids.iter().flat_map(|(id, m)| [vec![*id], vec![*id, *m]]));
        // The two getters no shape above fits: a dynamic array, and a price that must be in range.
        for i in [0, 3, 6] {
            let c = getAccountMarginCall { user: user(i), marketIds: MARKETS.to_vec() };
            self.call_full(user(8), &c.abi_encode(), GAS, true);
        }
        for k in 0..MARKETS.len() {
            for side in [0u8, 1] {
                let price = self.price_near(k, 100);
                let c = getBookLevelCall { marketId: MARKETS[k], side, price };
                self.call_full(user(8), &c.abi_encode(), GAS, true);
            }
        }
        for sel in views {
            for words in &shapes {
                let mut input = sel.to_vec();
                words.iter().for_each(|w| input.extend_from_slice(w));
                self.call_full(user(8), &input, GAS, true);
            }
        }
    }

    /// Orders at a mark age on each side of the stale-price limit (75 s, strict). One block per age:
    /// the rule reads the block clock.
    fn probe_stale_limit(&mut self, n: u64, lines: &mut Vec<String>) {
        let k = self.rng.below(3) as usize;
        let pushed = self.now - self.now % 15;
        for age in [74, 75, 76, 89, 90, 91] {
            if pushed + age > self.now {
                self.advance(pushed + age - self.now);
            }
            for i in [2, 5, 0] {
                let price = self.index[k];
                let item = self.item(MARKETS[k], (i % 2) as u8, price, 3, 0, 0, 0);
                let c = placeOrderCall {
                    marketId: item.marketId,
                    side: item.side,
                    price,
                    quantity: item.quantity,
                    orderType: 0,
                    tif: 0,
                    clientOrderId: item.clientOrderId,
                    flags: 0,
                };
                self.call(user(i), &c);
            }
            lines.push(self.end_block(n));
        }
    }

    fn act_quietly(&mut self, k: usize) {
        let who = user(2 + self.rng.below(6) as usize);
        let o = self.order(k);
        self.call(who, &o);
    }
}

/// What the committed store serves the next block.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Decoded {
    /// The decoded structs, as a node that keeps running holds them.
    Kept,
    /// The stored bytes, as after a restart.
    Dropped,
    /// Dropped after every other block.
    Alternating,
}

/// Runs the scenario on the launch rules, whatever this binary's latest fork is.
fn run() -> (Vec<String>, Chain) {
    run_on(&[], Decoded::Alternating)
}

/// Runs the scenario under `schedule`: one line per block, `n timestamp keys commitment
/// receipts-digest`.
pub(super) fn run_on(schedule: &[(PerpFork, u64)], decoded: Decoded) -> (Vec<String>, Chain) {
    let _fork = crate::fork::testing::schedule(schedule);
    let mut c = Chain::new();
    c.decoded = decoded;
    c.setup();
    let mut lines = vec![c.end_block(0)];
    c.advance(1);
    for n in 1..=BLOCKS {
        if n == 1 || c.rng.chance(35) {
            c.push_prices();
        }
        if n == TIMELOCK_JUMP {
            // The liquidations so far have drained the fund: refill it, or nothing can leave.
            c.fund(ADMIN, 1_000_000);
            c.must(ADMIN, &depositInsuranceFundCall { amount: 1_000_000 * USD });
            c.must(ADMIN, &proposeInsuranceFundWithdrawalCall { amount: 5 * USD });
            c.must(ADMIN, &proposeVaultChangeCall { newVault: NEW_VAULT });
        }
        for _ in 0..CALLS_PER_BLOCK {
            c.act(n);
        }
        if n == TIMELOCK_JUMP + 1 {
            c.call(ADMIN, &executeInsuranceFundWithdrawalCall {});
            c.call(ADMIN, &cancelVaultChangeCall {});
        }
        if n % 100 == 50 {
            c.sweep_shell();
        }
        // The guardian leaves the exchange reduce-only over a few block boundaries.
        if n % 90 == 60 {
            c.call(user(8), &setGlobalStatusCall { status: 1 });
        } else if n % 90 == 63 {
            c.call(user(8), &setGlobalStatusCall { status: 0 });
        }
        if n % 80 == 0 {
            c.read_all_views();
        }
        lines.push(c.end_block(n));
        if n % 25 == 0 {
            c.push_prices();
            c.probe_stale_limit(n, &mut lines);
        }
        let step = match c.rng.below(100) {
            // Several blocks share a second.
            0..=19 => 0,
            20..=84 => 1 + c.rng.below(12),
            // Past the 75 s stale-price limit.
            85..=94 => 60 + c.rng.below(120),
            // Towards the next funding epoch.
            _ => 600 + c.rng.below(2_400),
        };
        c.advance(if n == TIMELOCK_JUMP { 73 * 3_600 } else { step });
    }
    (lines, c)
}

impl Chain {
    /// No call may have met an engine fault: a refusal the state should never produce, or a
    /// sweep item skipped for one.
    pub(super) fn assert_healthy(&self) {
        use alloy_sol_types::SolEvent;
        let faults: Vec<_> = self
            .reasons
            .keys()
            .filter(|r| {
                r.contains("[INVARIANT]") || r.contains("overflow") || r.contains("decode error")
            })
            .collect();
        assert!(faults.is_empty(), "engine faults: {faults:?}");
        assert_eq!(self.topics.get(&SweepItemSkipped::SIGNATURE_HASH), None, "a skipped item");
    }

    /// How often an event was emitted.
    pub(super) fn count<E: alloy_sol_types::SolEvent>(&self) -> u64 {
        self.topics.get(&E::SIGNATURE_HASH).copied().unwrap_or(0)
    }
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/tests/fixtures/fork_baseline_launch.txt")
}

fn hex_sel(s: [u8; 4]) -> String {
    primitives::hex::encode(s)
}

/// The scenario has to reach the paths it claims to pin; a silent drift into mostly-refused calls
/// would leave the pin green and worthless.
fn assert_coverage(c: &Chain) {
    use alloy_sol_types::SolEvent;
    let mut table = String::new();
    for (sel, n) in &c.ok {
        let refused = c.refused.get(sel).copied().unwrap_or(0);
        writeln!(table, "{} ok {n} refused {refused}", primitives::hex::encode(sel)).unwrap();
    }
    for (why, n) in &c.reasons {
        writeln!(table, "refused {n}: {why}").unwrap();
    }
    macro_rules! events {
        ($($e:ident >= $min:expr),* $(,)?) => {{
            let mut short = String::new();
            $({
                let n = c.topics.get(&$e::SIGNATURE_HASH).copied().unwrap_or(0);
                writeln!(table, "{} {n}", stringify!($e)).unwrap();
                if n < $min {
                    writeln!(short, "{} {n} < {}", stringify!($e), $min).unwrap();
                }
            })*
            if std::env::var("PERP_BLESS").is_ok() {
                println!("{table}");
            }
            assert!(short.is_empty(), "baseline coverage too thin:\n{short}\nall:\n{table}");
        }};
    }
    // An entry with TP/SL has no key prefix or selector of its own that would give a missing case
    // away, so each end of an entry and of a leg is asked for by name.
    for (what, at_least) in [
        ("attached", 150),
        ("stored entries", 50),
        ("stored legs", 50),
        ("armed in its owner's call", 20),
        ("armed in another's call", 20),
        ("not filled", 20),
        ("nothing open", 5),
        ("cleared", 5),
        // Rare: the makers here are deep, and a leg is cut only by a fire the book cannot fill.
        ("a leg cut", 1),
        ("a sibling cancelled", 10),
        ("position ended", 20),
        ("position ended: closePosition or trailing", 5),
    ] {
        let n = c.tpsl.get(what).copied().unwrap_or(0);
        writeln!(table, "TP/SL: {what} {n}").unwrap();
        assert!(n >= at_least, "TP/SL coverage: {what} {n} < {at_least}: {:?}", c.tpsl);
    }
    let kinds: std::collections::BTreeSet<[u8; 4]> =
        c.written.iter().map(|k| k[..4].try_into().unwrap()).collect();
    let missing: Vec<_> = perp_core::keys::STORED_PREFIXES
        .iter()
        .filter(|p| !kinds.contains(*p))
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    assert!(missing.is_empty(), "stored kinds the scenario never writes: {missing:?}");
    // `Order` has no prefix: its key is the bare id.
    let order = |id: &B256| c.written.contains(&B256::from(perp_core::keys::order_key(&id.0)));
    assert!(c.orders.iter().any(|(.., id)| order(id)) && c.algos.iter().any(|(.., id)| order(id)));
    let called = |s: &[u8; 4]| c.ok.contains_key(s) || c.refused.contains_key(s);
    assert!(launch_selectors().all(|s| called(&s)), "every selector is called");
    let views = launch_selectors().filter(|s| crate::call::selectors_map()[s].1);
    let unread: Vec<_> = views.filter(|s| !c.ok.contains_key(s)).map(hex_sel).collect();
    assert!(unread.is_empty(), "views never read successfully: {unread:?}");
    events!(
        Trade >= 300,
        OrderRested >= 300,
        OrderCancelled >= 100,
        OrderExpired >= 20,
        PositionChanged >= 300,
        Liquidation >= 10,
        CrossLiquidationStarted >= 3,
        CrossLiquidationEnded >= 3,
        Adl >= 1,
        FundingSettled >= 20,
        FundingRateComputed >= 5,
        AlgoOrderPlaced >= 20,
        AlgoOrderTriggered >= 10,
        AlgoOrderActivated >= 1,
        AlgoOrderCancelled >= 5,
        LeverageChanged >= 10,
        MarginTypeChanged >= 3,
        PositionMarginAdjusted >= 3,
        InternalTransfer >= 3,
        Withdraw >= 5,
        MarketOrdersCancelled >= 1,
        MarketStatusChanged >= 2,
        InsuranceFundChanged >= 3,
        InsuranceFundWithdrawalExecuted >= 1,
    );
}

#[test]
fn fork_baseline_is_reproduced() {
    let (lines, chain) = run();
    chain.assert_healthy();
    assert_coverage(&chain);
    let got = lines.join("\n") + "\n";
    let path = fixture();
    if std::env::var("PERP_BLESS").is_ok() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).expect("the baseline fixture");
    for (g, w) in got.lines().zip(want.lines()) {
        assert_eq!(g, w, "the first block that differs from the recorded engine");
    }
    assert_eq!(got.lines().count(), want.lines().count());
}
