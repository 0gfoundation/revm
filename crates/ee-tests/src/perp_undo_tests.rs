//! End to end: the PerpDEX undo through the REAL revm handler.
//!
//! A `PerpPrecompiles` provider routes `0x…1003` to the stateful precompile
//! (`revm::precompile::stateful_precompiles::run_stateful_precompile`) and maps its result the
//! way the node's provider does: a reverted output is a `Revert`, a `Fatal` is the provider's
//! `Err(String)` (the handler then discards the transaction), any other error a precompile
//! failure. Every transaction goes through `transact_one`, so the perp undo is exercised exactly
//! where it binds on chain: the call's frame checkpoint, the shell's own savepoint, the
//! handler's `discard_tx`, and the sticky signed-call burn.
//!
//! Money enters through a stand-in custody vault ([`VAULT`], [`vault_code`]): a contract that
//! forwards its calldata to `0x…1003` with CALL, so `vaultDeposit` / `vaultWithdraw` reach the
//! engine from a contract frame, as the real PerpDexVault's do (it moves no token: the engine
//! holds none, and the real vault's token legs are `perp_vault_tests`' business).
//!
//! The faults come from the engine's test-only failpoint (`perp_engine::fault`, enabled by this
//! crate's dev-dependency on `perp-engine/fault-inject`): the `k`-th perp write of a transaction
//! fails, for every `k` that transaction reaches.

use alloy_sol_types::{SolCall, SolError};
use ed25519_dalek::{Signer, SigningKey};
use perp_engine::{
    fault::{self, FaultKind},
    interface::IPerpDex::{
        addMarketCall, initAdminCall, initVaultCall, placeOrderCall, placeOrderSignedCall,
        registerApiKeyCall, setOracleAddressCall, transferToPerpCall, updateIndexPriceCall,
        vaultDepositCall,
    },
    storage::keys::{is_replay_guard_key, position_key},
    PERP_DEX_ADDRESS,
};
use revm::{
    context::{BlockEnv, CfgEnv, Context, ContextTr, Evm, Journal, JournalTr, TxEnv},
    context_interface::{
        result::{EVMError, ExecutionResult},
        Cfg, LocalContextTr,
    },
    database::InMemoryDB,
    database_interface::{DBErrorMarker, Database},
    handler::{instructions::EthInstructions, EthFrame, EthPrecompiles, PrecompileProvider},
    interpreter::{
        interpreter::EthInterpreter, CallInput, Gas, InputsImpl, InstructionResult,
        InterpreterResult,
    },
    precompile::{stateful_precompiles::run_stateful_precompile, PrecompileError},
    primitives::{address, hardfork::SpecId, Address, FixedBytes, TxKind, B256, U256},
    state::{AccountInfo, Bytecode},
    ExecuteEvm, MainBuilder, MainContext,
};

pub(crate) const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
pub(crate) const ALICE: Address = address!("1111111111111111111111111111111111111111");
pub(crate) const BOB: Address = address!("2222222222222222222222222222222222222222");
const COINBASE: Address = address!("c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0");
/// A beneficiary nothing has loaded yet: the DB is asked for it only at the reward.
const FRESH_COINBASE: Address = address!("c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1");
pub(crate) const MARKET_ID: u64 = 1;
pub(crate) const PRICE: u64 = 50_000;
pub(crate) const NOW: u64 = 1_700_000_000;
pub(crate) const TX_GAS: u64 = 5_000_000;
pub(crate) const USD: u64 = 1_000_000;
/// The stand-in custody vault ([`vault_code`]), set by the admin's `initVault` in [`world`].
pub(crate) const VAULT: Address = address!("5afe00000000000000000000000000000000c0de");

/// Runtime code of the stand-in vault: forwards its whole calldata to `0x…1003` with CALL and all
/// the gas, then returns the callee's return data — or reverts with its revert data. `account` is
/// whatever the caller encodes: unlike the real vault this one trusts its caller, which is all a
/// test of the ENGINE's side needs (the engine sees `msg.sender` = the vault either way).
pub(crate) fn vault_code() -> revm::primitives::Bytes {
    let code: [u8; 29] = [
        0x36, 0x5f, 0x5f, 0x37, // CALLDATACOPY(0, 0, CALLDATASIZE)
        0x5f, 0x5f, 0x36, 0x5f, 0x5f, // retSize 0, retOffset 0, argsSize, argsOffset 0, value 0
        0x61, 0x10, 0x03, 0x5a, 0xf1, // PUSH2 0x1003, GAS, CALL
        0x3d, 0x5f, 0x5f, 0x3e, // RETURNDATACOPY(0, 0, RETURNDATASIZE)
        0x61, 0x00, 0x19, 0x57, // JUMPI to 0x19 on success
        0x3d, 0x5f, 0xfd, // REVERT(0, RETURNDATASIZE)
        0x5b, 0x3d, 0x5f, 0xf3, // JUMPDEST; RETURN(0, RETURNDATASIZE)
    ];
    code.to_vec().into()
}

/// `vaultDeposit(account, dollars)` calldata — what the vault forwards to `0x…1003`.
pub(crate) fn vault_deposit(account: Address, dollars: u64) -> Vec<u8> {
    vaultDepositCall { account, amount: U256::from(dollars * USD) }.abi_encode()
}

// ── The provider ────────────────────────────────────────────────────────────────────────────

/// Mainnet precompiles plus the PerpDEX stateful precompile at `0x…1003`.
#[derive(Debug, Clone, Default)]
pub(crate) struct PerpPrecompiles {
    inner: EthPrecompiles,
}

impl<CTX: ContextTr> PrecompileProvider<CTX> for PerpPrecompiles {
    type Output = InterpreterResult;

    fn set_spec(&mut self, spec: <CTX::Cfg as Cfg>::Spec) -> bool {
        <EthPrecompiles as PrecompileProvider<CTX>>::set_spec(&mut self.inner, spec)
    }

    fn run(
        &mut self,
        context: &mut CTX,
        address: &Address,
        inputs: &InputsImpl,
        is_static: bool,
        gas_limit: u64,
    ) -> Result<Option<InterpreterResult>, String> {
        if *address != PERP_DEX_ADDRESS {
            return self.inner.run(context, address, inputs, is_static, gas_limit);
        }
        let input = match &inputs.input {
            CallInput::SharedBuffer(range) => context
                .local()
                .shared_memory_buffer_slice(range.clone())
                .map(|s| s.to_vec())
                .unwrap_or_default(),
            CallInput::Bytes(b) => b.to_vec(),
        };
        let mut result = InterpreterResult {
            result: InstructionResult::Return,
            gas: Gas::new(gas_limit),
            output: Default::default(),
        };
        match run_stateful_precompile(
            *address,
            &input,
            gas_limit,
            inputs.caller_address,
            inputs.call_value,
            is_static,
            context,
        ) {
            Ok(out) => {
                if !result.gas.record_cost(out.gas_used) {
                    result.result = InstructionResult::PrecompileOOG;
                } else {
                    result.result = if out.reverted {
                        InstructionResult::Revert
                    } else {
                        InstructionResult::Return
                    };
                    result.output = out.bytes;
                }
            }
            // A halt-class error: the handler discards the whole transaction.
            Err(PrecompileError::Fatal(e)) => return Err(e),
            Err(e) => {
                result.result = if e.is_oog() {
                    InstructionResult::PrecompileOOG
                } else {
                    InstructionResult::PrecompileError
                };
            }
        }
        Ok(Some(result))
    }

    fn warm_addresses(&self) -> Box<impl Iterator<Item = Address>> {
        let mut all: Vec<Address> =
            <EthPrecompiles as PrecompileProvider<CTX>>::warm_addresses(&self.inner).collect();
        all.push(PERP_DEX_ADDRESS);
        Box::new(all.into_iter())
    }

    fn contains(&self, address: &Address) -> bool {
        *address == PERP_DEX_ADDRESS
            || <EthPrecompiles as PrecompileProvider<CTX>>::contains(&self.inner, address)
    }
}

// ── A database that can fail one account read or one perp-store read ───────────────────────

/// The injected database error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unavailable {
    /// `basic(address)` failed.
    Account(Address),
    /// `perp_storage(key)` (the committed off-trie perp store's cold read) failed.
    Perp(B256),
}

impl core::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Unavailable::Account(a) => write!(f, "account {a} unavailable"),
            Unavailable::Perp(k) => write!(f, "perp key {k} unavailable"),
        }
    }
}

impl core::error::Error for Unavailable {}
impl DBErrorMarker for Unavailable {}

/// [`InMemoryDB`] whose `basic(fail)` and `perp_storage(fail_perp)` error.
#[derive(Debug, Clone, Default)]
pub(crate) struct FlakyDb {
    pub(crate) inner: InMemoryDB,
    fail: Option<Address>,
    fail_perp: Option<B256>,
}

impl Database for FlakyDb {
    type Error = Unavailable;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Unavailable> {
        if self.fail == Some(address) {
            return Err(Unavailable::Account(address));
        }
        Ok(self.inner.basic(address).expect("infallible"))
    }
    fn perp_storage(&mut self, key: B256) -> Result<Vec<u8>, Unavailable> {
        if self.fail_perp == Some(key) {
            return Err(Unavailable::Perp(key));
        }
        Ok(self.inner.perp_storage(key).expect("infallible"))
    }
    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Unavailable> {
        Ok(self.inner.code_by_hash(code_hash).expect("infallible"))
    }
    fn storage(&mut self, address: Address, index: U256) -> Result<U256, Unavailable> {
        Ok(self.inner.storage(address, index).expect("infallible"))
    }
    fn block_hash(&mut self, number: u64) -> Result<B256, Unavailable> {
        Ok(self.inner.block_hash(number).expect("infallible"))
    }
}

pub(crate) type Ctx = Context<BlockEnv, TxEnv, CfgEnv, FlakyDb, Journal<FlakyDb>, ()>;
pub(crate) type PerpEvm = Evm<Ctx, (), EthInstructions<EthInterpreter, Ctx>, PerpPrecompiles, EthFrame>;

// ── The chain ───────────────────────────────────────────────────────────────────────────────

fn chain() -> PerpEvm {
    let mut db = FlakyDb::default();
    let vault = AccountInfo::default().with_code(Bytecode::new_raw(vault_code()));
    db.inner.insert_account_info(VAULT, vault);
    Context::mainnet()
        .with_db(db)
        .modify_cfg_chained(|c| {
            c.spec = SpecId::CANCUN;
            c.disable_nonce_check = true;
        })
        .modify_block_chained(|b| {
            b.beneficiary = COINBASE;
            b.basefee = 0;
            b.gas_limit = 30_000_000;
            b.timestamp = U256::from(NOW);
        })
        .build_mainnet()
        .with_precompiles(PerpPrecompiles::default())
}

/// One transaction from `from` to `0x…1003`.
pub(crate) fn send(
    evm: &mut PerpEvm,
    from: Address,
    input: &[u8],
) -> Result<ExecutionResult, EVMError<Unavailable>> {
    send_to(evm, from, PERP_DEX_ADDRESS, input)
}

/// One transaction from `from` to `to` (`0x…1003`, or the vault, which forwards to it).
pub(crate) fn send_to(
    evm: &mut PerpEvm,
    from: Address,
    to: Address,
    input: &[u8],
) -> Result<ExecutionResult, EVMError<Unavailable>> {
    evm.transact_one(
        TxEnv::builder()
            .caller(from)
            .kind(TxKind::Call(to))
            .data(input.to_vec().into())
            .gas_limit(TX_GAS)
            .gas_price(0)
            .build_fill(),
    )
}

/// The stand-in vault forwards `input` to `0x…1003` in a transaction `from` sends; must succeed.
#[track_caller]
pub(crate) fn via_vault(evm: &mut PerpEvm, from: Address, input: &[u8]) -> ExecutionResult {
    let r = send_to(evm, from, VAULT, input).expect("not a hard failure");
    assert!(r.is_success(), "via the vault, from {from}: {r:?}");
    r
}

#[track_caller]
pub(crate) fn ok(evm: &mut PerpEvm, from: Address, input: &[u8]) -> ExecutionResult {
    let r = send(evm, from, input).expect("not a hard failure");
    assert!(r.is_success(), "{from}: {r:?}");
    r
}

pub(crate) fn revert_reason(r: &ExecutionResult) -> String {
    match r {
        ExecutionResult::Revert { output, .. } => alloy_sol_types::Revert::abi_decode(output)
            .map(|r| r.reason)
            .unwrap_or_else(|_| format!("{output}")),
        other => panic!("not a revert: {other:?}"),
    }
}

/// What a failed transaction must leave untouched: the block's net perp delta (both tiers), as
/// the journal holds it between transactions. (The engine holds no token since the custody vault
/// round: there is no ERC-20 storage of its to compare.)
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Print {
    delta: Vec<(B256, Vec<u8>)>,
}

pub(crate) fn print(evm: &PerpEvm) -> Print {
    let mut ctx = evm.ctx.clone();
    let mut delta: Vec<_> =
        ctx.journal_mut().take_perp_delta().into_iter().map(|(k, e)| (k, e.bytes)).collect();
    delta.sort();
    Print { delta }
}

pub(crate) fn place(side: u8, price: u64, qty: u64, tif: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

/// Registers a fixed ed25519 key as `account`'s API key 0 and returns it.
pub(crate) fn register_key(evm: &mut PerpEvm, account: Address) -> SigningKey {
    let sk = SigningKey::from_bytes(&[7u8; 32]);
    ok(
        evm,
        account,
        &registerApiKeyCall {
            keyId: 0,
            pubkey: FixedBytes(sk.verifying_key().to_bytes()),
            expiry: 0,
        }
        .abi_encode(),
    );
    sk
}

/// A `placeOrderSigned` for `account`, signed by `sk` (key 0) at `NOW` with a 60 s window.
#[allow(clippy::too_many_arguments)]
pub(crate) fn signed_place(
    evm: &PerpEvm,
    sk: &SigningKey,
    account: Address,
    side: u8,
    price: u64,
    qty: u64,
    order_type: u8,
    tif: u8,
) -> Vec<u8> {
    let chain_id = evm.ctx.cfg().chain_id();
    let mut msg = Vec::new();
    msg.extend_from_slice(b"perpdex_v1_order");
    msg.extend_from_slice(&chain_id.to_be_bytes());
    msg.extend_from_slice(account.as_slice());
    msg.extend_from_slice(&MARKET_ID.to_be_bytes());
    msg.push(side);
    msg.extend_from_slice(&price.to_be_bytes());
    msg.extend_from_slice(&qty.to_be_bytes());
    msg.extend_from_slice(&[order_type, tif]);
    msg.extend_from_slice(&[0u8; 16]);
    msg.extend_from_slice(&NOW.to_be_bytes());
    msg.extend_from_slice(&60u64.to_be_bytes());
    msg.extend_from_slice(&[0, 0]); // keyId, flags
    assert_eq!(msg.len(), 105);
    placeOrderSignedCall {
        account,
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: order_type,
        tif,
        clientOrderId: FixedBytes::default(),
        timestamp: NOW,
        recvWindow: 60,
        keyId: 0,
        flags: 0,
        signature: sk.sign(&msg).to_bytes().to_vec().into(),
    }
    .abi_encode()
}

/// Roles, the custody vault, one market, ALICE and BOB funded on their perp wallets through the
/// vault, BOB resting an ask at `PRICE` (case 1: a successful perp transaction through the
/// handler).
pub(crate) fn world() -> PerpEvm {
    let mut evm = chain();
    ok(&mut evm, ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    ok(&mut evm, ADMIN, &initVaultCall { vault: VAULT }.abi_encode());
    ok(
        &mut evm,
        ADMIN,
        &addMarketCall {
            marketId: MARKET_ID,
            // One step is 0.1 units, $50 at `PRICE`: every order here is worth at least the 10 USDC
            // minimum order notional `addMarket` stores (v44 V4). (At 5 decimals a 1–3 step order
            // was worth a few cents and is refused now.) `maxQuantity` is cut with it, so the
            // market's position bound `maxPrice × maxQuantity` stays within `int64`.
            baseDecimals: 1,
            priceDecimals: 2,
            tickSize: 10,
            stepSize: 1,
            minQuantity: 1,
            maxQuantity: 1_000_000,
            maxPrice: 1_000_000_000,
            priceUpdateInterval: 15,
            fundingInterval: 0,
            interestRate: 0,
            liquidationFeeRateBps: 0,
            initialMarkPrice: PRICE,
            // The widest band `addMarket` accepts (v44: ±50%); every order here is at `PRICE`.
            priceBandBps: 5_000,
        }
        .abi_encode(),
    );
    // The oracle's first push (v46 C): a market whose oracle never pushed takes only reduce-only
    // orders.
    ok(&mut evm, ADMIN, &setOracleAddressCall { oracle: ADMIN }.abi_encode());
    let push = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: PRICE, timestamp: NOW };
    ok(&mut evm, ADMIN, &push.abi_encode());
    for user in [ALICE, BOB] {
        via_vault(&mut evm, user, &vault_deposit(user, 5_000));
        ok(&mut evm, user, &transferToPerpCall { amount: 4_000 * USD }.abi_encode());
    }
    let before = print(&evm);
    let r = ok(&mut evm, BOB, &place(1, PRICE, 3, 0));
    assert!(!r.logs().is_empty(), "the resting ask published its events");
    assert_ne!(print(&evm), before, "the order is in the block's perp delta");
    evm
}

/// Sweeps every perp write of `from`'s transaction `input` to `to` with `kind`, on `evm` itself:
/// each faulted transaction must leave [`Print`] exactly as it was. Ends with the un-faulted
/// transaction (the first `k` past its last write), which must succeed. Returns the writes swept.
fn sweep(evm: &mut PerpEvm, from: Address, to: Address, input: &[u8], kind: FaultKind) -> u64 {
    let pre = print(evm);
    for k in 1u64.. {
        assert!(k < 10_000, "runaway sweep");
        let (r, tripped) = {
            let _armed = fault::arm(k, kind);
            let r = send_to(evm, from, to, input);
            (r, fault::take_tripped())
        };
        assert!(!fault::armed());
        if !tripped {
            let r = r.expect("the un-faulted transaction");
            assert!(r.is_success(), "the un-faulted transaction failed: {r:?}");
            assert_ne!(print(evm), pre, "it wrote");
            return k - 1;
        }
        match (kind, r) {
            // A reject: a reverted receipt, nothing of the call left.
            (FaultKind::Reject, Ok(r)) => {
                assert!(
                    matches!(r, ExecutionResult::Revert { .. }),
                    "Reject at write {k}: {r:?}"
                );
                assert_eq!(revert_reason(&r), fault::FAULT_REASON);
            }
            // A halt: the provider's error, the transaction discarded by the handler.
            (FaultKind::Fatal, Err(EVMError::Custom(e))) => {
                assert!(e.contains(fault::FAULT_REASON), "Fatal at write {k}: {e}");
            }
            (kind, other) => panic!("{kind:?} at write {k}: unexpected {other:?}"),
        }
        assert_eq!(print(evm), pre, "{kind:?} at write {k}: the transaction left a trace");
        assert_eq!(evm.ctx.journal_ref().depth, 0, "{kind:?} at write {k}: depth");
        assert!(evm.ctx.journal_ref().logs.is_empty(), "{kind:?} at write {k}: logs");
    }
    unreachable!()
}

// ── Cases ───────────────────────────────────────────────────────────────────────────────────

/// Case 2: an injected reject after any write of a crossing placement — the receipt reverts,
/// and the block's perp delta, the logs and the depth are exactly as before.
#[test]
fn perp_undo_a_reject_after_any_write_reverts_the_receipt_and_leaves_no_trace() {
    let mut evm = world();
    let writes =
        sweep(&mut evm, ALICE, PERP_DEX_ADDRESS, &place(0, PRICE, 2, 0), FaultKind::Reject);
    assert!(writes > 5, "the crossing placement wrote only {writes} times");
}

/// Case 4: an injected `Fatal` after any write — of a vault deposit (the vault's CALL into the
/// engine from a contract frame: the internal balance) and of a crossing placement:
/// `transact_one` returns the error, the handler's `discard_tx` rolls the transaction back
/// (before T3 it asserted), nothing panics.
#[test]
fn perp_undo_a_fatal_after_any_write_is_discarded_by_the_handler() {
    let mut evm = world();
    let deposit = sweep(&mut evm, ALICE, VAULT, &vault_deposit(ALICE, 100), FaultKind::Fatal);
    assert!(deposit >= 1, "the vault deposit wrote only {deposit} times");
    let placement =
        sweep(&mut evm, ALICE, PERP_DEX_ADDRESS, &place(0, PRICE, 2, 0), FaultKind::Fatal);
    assert!(placement > 5, "the placement wrote only {placement} times");
}

/// Case 3: a GENUINE signed reject after the burn (a FOK with nothing to fill) — the receipt
/// reverts, only the replay guard's keys (`keys::is_replay_guard_key`) moved, and the same
/// signature is then a duplicate.
#[test]
fn perp_undo_a_signed_reject_keeps_only_its_sticky_burn() {
    let mut evm = world();
    let sk = register_key(&mut evm, ALICE);
    // A FOK buy under BOB's ask: nothing crosses, so it is refused — after the burn.
    let input = signed_place(&evm, &sk, ALICE, 0, PRICE - 1_000, 1, 0, 2);

    let before = print(&evm);
    // Relayed: anyone may send a signed order.
    let r = send(&mut evm, BOB, &input).unwrap();
    let reason = revert_reason(&r);
    assert!(!reason.contains("duplicate"), "{reason}");
    let after = print(&evm);
    let moved: Vec<B256> = {
        let a: std::collections::BTreeMap<_, _> = before.delta.into_iter().collect();
        let b: std::collections::BTreeMap<_, _> = after.delta.into_iter().collect();
        let mut keys: Vec<B256> = a.keys().chain(b.keys()).copied().collect();
        keys.sort();
        keys.dedup();
        keys.retain(|k| a.get(k) != b.get(k));
        keys
    };
    assert!(!moved.is_empty(), "the burn landed");
    assert!(
        moved.iter().all(is_replay_guard_key),
        "a non-replay-guard key moved under a rejected signed call: {moved:?}"
    );
    let r = send(&mut evm, BOB, &input).unwrap();
    assert!(revert_reason(&r).contains("duplicate signature"), "{r:?}");
}

/// Case 5: the perp call SUCCEEDS, then the handler fails after it — the beneficiary's account
/// cannot be read for the gas reward (post-execution). `transact_one` returns the database
/// error and `discard_tx` rolls back the perp writes the call's committed frame left.
#[test]
fn perp_undo_a_post_execution_error_discards_the_committed_perp_writes() {
    let mut evm = world();
    let pre = print(&evm);
    evm.ctx.modify_block(|b| b.beneficiary = FRESH_COINBASE);
    evm.ctx.db_mut().fail = Some(FRESH_COINBASE);
    let r = send(&mut evm, ALICE, &place(0, PRICE, 2, 0));
    assert!(
        matches!(r, Err(EVMError::Database(Unavailable::Account(a))) if a == FRESH_COINBASE),
        "{r:?}"
    );
    assert_eq!(print(&evm), pre, "the discarded transaction's perp writes are gone");
    assert_eq!(evm.ctx.journal_ref().depth, 0);

    // The same transaction once the beneficiary is readable: it lands.
    evm.ctx.db_mut().fail = None;
    ok(&mut evm, ALICE, &place(0, PRICE, 2, 0));
    assert_ne!(print(&evm), pre);
}

/// T4 P0: a storage-layer error inside the perp call — the committed perp store cannot serve a
/// cold read — is `Fatal`, never a revert. The provider maps it to its `Err`, the handler discards
/// the transaction: `transact_one` returns the error, and the block's perp delta, the logs and the
/// depth are exactly as before. As a revert it would be a receipt on this node
/// only (another node reads the key), and inside a sweep or a batch a skipped item or a `Rejected`.
#[test]
fn a_perp_storage_error_fails_the_transaction_not_the_call() {
    let mut evm = world();
    let pre = print(&evm);
    // ALICE has never touched the market's position record, so her crossing placement cold-reads
    // it from the committed store — the read the database fails.
    let key = position_key(ALICE, MARKET_ID);
    evm.ctx.db_mut().fail_perp = Some(key);
    let r = send(&mut evm, ALICE, &place(0, PRICE, 2, 0));
    match &r {
        Err(EVMError::Custom(e)) => {
            assert!(e.contains("Storage Error: "), "not the storage error: {e}");
            assert!(e.contains(&format!("{key}")), "not the failed key: {e}");
        }
        other => panic!("a storage error must fail the transaction, got {other:?}"),
    }
    assert_eq!(print(&evm), pre, "the failed transaction left a trace");
    assert_eq!(evm.ctx.journal_ref().depth, 0);
    assert!(evm.ctx.journal_ref().logs.is_empty());

    // The same transaction once the key is readable: it lands.
    evm.ctx.db_mut().fail_perp = None;
    ok(&mut evm, ALICE, &place(0, PRICE, 2, 0));
    assert_ne!(print(&evm), pre);
}
