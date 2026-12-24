//! End to end: the REAL custody vault over the REAL engine, through the REAL revm handler
//! (`docs/perpdex-vault-custody-spec.md` §8, "ee-tests").
//!
//! `PerpDexVault` and two test tokens — `MockUSDC` (6 decimals, free mint) and `BlacklistToken`
//! (MockUSDC plus a blacklist anyone may set, to make a vault's outgoing transfer fail on purpose)
//! — are the forge build of the vault repository (`/data/perpdex-vault`): `src/PerpDexVault.sol`,
//! `test/mocks/MockUSDC.sol`, `test/mocks/BlacklistToken.sol` at commit `c21c951` (the
//! vault round); solc 0.8.24, evm shanghai, optimizer 200 runs, forge 1.5.1. Their creation bytecode
//! is checked in under `tests/perp_vault_artifacts/` (lowercase hex, no `0x`, no trailing
//! newline), each pinned by its SHA-256 ([`the_artifacts_are_the_pinned_forge_build`]); the vault
//! repository's CI rebuilds the same files against the same pins
//! (`script/export-ee-artifacts.sh --check`, pins in `script/ee-artifacts.sha256` — a copy is
//! `SHA256SUMS` here). The bytecode carries the solc metadata hash, so ANY edit to those sources
//! (comments included) moves it: re-export, re-pin both repositories and re-embed together.
//! Deployed with CREATE: the vault's `token` / `engine` are constructor immutables.
//!
//! The chain runs PRAGUE, as the 0G testnet and mainnet do, so an EIP-7702 delegation is live.
//! The engine, the provider and the database are `perp_undo_tests`'.

use alloy_primitives::{hex, keccak256};
use alloy_sol_types::{sol, SolCall, SolError, SolEvent};
use perp_engine::{
    fork::PerpFork,
    interface::IPerpDex::{
        executeVaultChangeCall, getAccountCall, getPendingVaultChangeCall, getVaultAddressCall,
        getWithdrawalLimitCall, initAdminCall, initVaultCall, proposeVaultChangeCall,
        setWithdrawalLimitCall, setWithdrawalsPausedCall, Deposit, VaultChangeCancelled,
        VaultChangeProposed, VaultChanged, Withdraw,
    },
    storage::{self, compute_block_commitment},
    types::PendingVaultChange,
    PERP_DEX_ADDRESS,
};
use revm::{
    context::{Context, ContextTr, JournalTr, TxEnv},
    context_interface::result::ExecutionResult,
    primitives::{address, hardfork::SpecId, Address, Bytes, TxKind, B256, U256},
    state::{AccountInfo, Bytecode},
    ExecuteEvm, MainBuilder, MainContext,
};
use sha2::{Digest, Sha256};

use crate::{
    perp_contract_caller_tests::{
        deploy, forwarder, forwarder_to, poke, OnFail, Op, Then, E_DELEGATED,
    },
    perp_undo_tests::{
        ok, print, revert_reason, send, send_to, FlakyDb, PerpEvm, PerpPrecompiles, Print, ADMIN,
        ALICE, BOB, NOW, TX_GAS, USD,
    },
};

// ── The forge artifacts ─────────────────────────────────────────────────────────────────────

const VAULT_HEX: &str = include_str!("../tests/perp_vault_artifacts/PerpDexVault.creation.hex");
const USDC_HEX: &str = include_str!("../tests/perp_vault_artifacts/MockUSDC.creation.hex");
const BLACKLIST_HEX: &str =
    include_str!("../tests/perp_vault_artifacts/BlacklistToken.creation.hex");
/// The vault repository's `script/ee-artifacts.sha256`, verbatim.
const SHA256SUMS: &str = include_str!("../tests/perp_vault_artifacts/SHA256SUMS");

/// `(file, contents, sha256(file))` — the same pins as the vault repository's.
const ARTIFACTS: [(&str, &str, &str); 3] = [
    (
        "PerpDexVault.creation.hex",
        VAULT_HEX,
        "83fb2b6171fc4db5e95150da4f35eb5db6283e6dfde5c128ebc2fed23fb3bc68",
    ),
    (
        "MockUSDC.creation.hex",
        USDC_HEX,
        "c35d3b3690ed34ef8dd0ad147a1f869dabd5f548477e92fce333847c603dabe5",
    ),
    (
        "BlacklistToken.creation.hex",
        BLACKLIST_HEX,
        "b5bbe56ac4531b262d5d56be317203fe1ded6cdb281bfa9cccecabc6f1866053",
    ),
];

sol! {
    /// `PerpDexVault`'s ABI (the vault repository's `src/PerpDexVault.sol`).
    #[derive(Debug, PartialEq, Eq)]
    interface IVault {
        function deposit(uint256 amount) external returns (uint256 credited);
        function depositFor(address account, uint256 amount) external returns (uint256 credited);
        function withdraw(uint256 amount) external;
        function withdrawTo(address to, uint256 amount) external;
        function migrate() external returns (address newVault, uint256 amount);
        function token() external view returns (address);
        function engine() external view returns (address);
        function migratedTo() external view returns (address);

        error Retired(address successor);
        error InvalidNewVault(address newVault);

        event Deposited(address indexed payer, address indexed account, uint256 amount);
        event Withdrawn(address indexed account, address indexed to, uint256 amount);
        event Migrated(address indexed newVault, address indexed caller, uint256 amount);
    }

    /// `MockUSDC` / `BlacklistToken` (OpenZeppelin v5 ERC20: `_balances` at slot 0).
    #[derive(Debug, PartialEq, Eq)]
    interface IToken {
        function mint(address to, uint256 amount) external;
        function approve(address spender, uint256 amount) external returns (bool);
        function balanceOf(address account) external view returns (uint256);
        function setBlacklisted(address account, bool on) external;

        error Blacklisted(address account);
        error ERC20InsufficientBalance(address sender, uint256 balance, uint256 needed);

        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

// ── The chain ───────────────────────────────────────────────────────────────────────────────

const COINBASE: Address = address!("c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0");
/// Deploys every contract (CREATE).
const DEPLOYER: Address = address!("d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0");
/// Sends the view calls.
const READER: Address = address!("7777777777777777777777777777777777777777");
/// Anyone: the vault change needs no particular caller (spec Q5).
const RANDO: Address = address!("4545454545454545454545454545454545454545");
/// A holder the blacklist cases send to.
const CAROL: Address = address!("3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c");
/// The vault-change delay and the window after it (spec §4: `ADMIN_DELAY_SECS`,
/// `ADMIN_DELAY_EXPIRY_SECS`), restated from the spec rather than imported.
const DELAY: u64 = 259_200;
const EXPIRY: u64 = 604_800;
/// What each user is minted.
const MINTED: u64 = 10_000;

fn usd(dollars: u64) -> U256 {
    U256::from(dollars * USD)
}

/// An empty PRAGUE chain with the PerpDEX at `0x…1003`.
fn chain() -> PerpEvm {
    Context::mainnet()
        .with_db(FlakyDb::default())
        .modify_cfg_chained(|c| {
            c.spec = SpecId::PRAGUE;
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

fn tx_env(from: Address, kind: TxKind, input: &[u8], gas_limit: u64) -> TxEnv {
    TxEnv::builder()
        .caller(from)
        .kind(kind)
        .data(input.to_vec().into())
        .gas_limit(gas_limit)
        .gas_price(0)
        .build_fill()
}

/// One transaction from `from` to `to`.
#[track_caller]
fn tx(evm: &mut PerpEvm, from: Address, to: Address, input: &[u8]) -> ExecutionResult {
    send_to(evm, from, to, input).expect("not a hard failure")
}

#[track_caller]
fn tx_ok(evm: &mut PerpEvm, from: Address, to: Address, input: &[u8]) -> ExecutionResult {
    let r = tx(evm, from, to, input);
    assert!(r.is_success(), "{from} → {to}: {r:?}");
    r
}

/// A view call (a transaction from [`READER`]), decoded.
#[track_caller]
fn read<C: SolCall>(evm: &mut PerpEvm, to: Address, call: C) -> C::Return {
    let r = tx_ok(evm, READER, to, &call.abi_encode());
    C::abi_decode_returns(r.output().expect("output")).expect("decodes")
}

/// CREATE from [`DEPLOYER`]; returns the new contract's address.
#[track_caller]
fn create(evm: &mut PerpEvm, initcode: Vec<u8>) -> Address {
    let r = evm
        .transact_one(tx_env(DEPLOYER, TxKind::Create, &initcode, TX_GAS))
        .expect("not a hard failure");
    assert!(r.is_success(), "CREATE: {r:?}");
    r.created_address().expect("a created address")
}

fn creation_code(hex_file: &str) -> Vec<u8> {
    hex::decode(hex_file).expect("the artifact is hex")
}

/// The init code of a `PerpDexVault` over `token` and the engine at `0x…1003`: the creation code
/// plus `abi.encode(token, engine)`.
fn vault_initcode(token: Address) -> Vec<u8> {
    let mut code = creation_code(VAULT_HEX);
    for arg in [token, PERP_DEX_ADDRESS] {
        code.extend_from_slice(&[0u8; 12]);
        code.extend_from_slice(arg.as_slice());
    }
    code
}

/// A `PerpDexVault` over `token` ([`vault_initcode`]), deployed with CREATE.
fn deploy_vault(evm: &mut PerpEvm, token: Address) -> Address {
    create(evm, vault_initcode(token))
}

/// A chain with the admin set and `token_hex` deployed, ALICE and BOB minted [`MINTED`] each —
/// and no vault yet.
fn bare(token_hex: &str) -> (PerpEvm, Address) {
    let mut evm = chain();
    ok(&mut evm, ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    let token = create(&mut evm, creation_code(token_hex));
    for user in [ALICE, BOB] {
        let mint = IToken::mintCall { to: user, amount: usd(MINTED) };
        tx_ok(&mut evm, user, token, &mint.abi_encode());
    }
    (evm, token)
}

/// [`bare`] plus a `PerpDexVault` over its token, set by the admin's `initVault`.
struct World {
    evm: PerpEvm,
    token: Address,
    vault: Address,
}

impl World {
    fn new(token_hex: &str) -> Self {
        let (mut evm, token) = bare(token_hex);
        let vault = deploy_vault(&mut evm, token);
        ok(&mut evm, ADMIN, &initVaultCall { vault }.abi_encode());
        World { evm, token, vault }
    }
}

// ── Calls and reads ─────────────────────────────────────────────────────────────────────────

/// A copy of `evm` (its context: the journal, the database, the block) to try something on.
fn fork(evm: &PerpEvm) -> PerpEvm {
    evm.ctx.clone().build_mainnet().with_precompiles(PerpPrecompiles::default())
}

/// `from` approves `vault` for exactly `dollars`, then `vault.deposit(dollars)` — the deposit's own
/// transaction is returned.
fn deposit(
    evm: &mut PerpEvm,
    token: Address,
    vault: Address,
    from: Address,
    dollars: u64,
) -> ExecutionResult {
    let amount = usd(dollars);
    tx_ok(evm, from, token, &IToken::approveCall { spender: vault, amount }.abi_encode());
    tx(evm, from, vault, &IVault::depositCall { amount }.abi_encode())
}

fn withdraw_to(
    evm: &mut PerpEvm,
    vault: Address,
    from: Address,
    to: Address,
    dollars: u64,
) -> ExecutionResult {
    tx(evm, from, vault, &IVault::withdrawToCall { to, amount: usd(dollars) }.abi_encode())
}

fn migrate(evm: &mut PerpEvm, vault: Address, from: Address) -> ExecutionResult {
    tx(evm, from, vault, &IVault::migrateCall {}.abi_encode())
}

fn propose(evm: &mut PerpEvm, new_vault: Address) -> ExecutionResult {
    ok(evm, ADMIN, &proposeVaultChangeCall { newVault: new_vault }.abi_encode())
}

fn pause(evm: &mut PerpEvm, paused: bool) -> ExecutionResult {
    ok(evm, ADMIN, &setWithdrawalsPausedCall { paused }.abi_encode())
}

fn warp(evm: &mut PerpEvm, to: u64) {
    evm.ctx.modify_block(|b| b.timestamp = U256::from(to));
}

fn spot(evm: &mut PerpEvm, user: Address) -> U256 {
    read(evm, PERP_DEX_ADDRESS, getAccountCall { user }).usdcBalance
}

fn current_vault(evm: &mut PerpEvm) -> Address {
    read(evm, PERP_DEX_ADDRESS, getVaultAddressCall {})
}

/// `getPendingVaultChange`: `(newVault, executableAt, expiresAt)`.
fn pending(evm: &mut PerpEvm) -> (Address, u64, u64) {
    let p = read(evm, PERP_DEX_ADDRESS, getPendingVaultChangeCall {});
    (p.newVault, p.executableAt, p.expiresAt)
}

fn balance(evm: &mut PerpEvm, token: Address, account: Address) -> U256 {
    read(evm, token, IToken::balanceOfCall { account })
}

/// The `_balances[holder]` slot of an OpenZeppelin v5 ERC20 (mapping at slot 0).
fn balance_slot(holder: Address) -> U256 {
    let mut preimage = [0u8; 64];
    preimage[12..32].copy_from_slice(holder.as_slice());
    U256::from_be_bytes(keccak256(preimage).0)
}

/// `holder`'s raw ERC-20 balance slot, as the journal holds it.
fn raw_balance(evm: &PerpEvm, token: Address, holder: Address) -> U256 {
    evm.ctx
        .journal_ref()
        .state
        .get(&token)
        .and_then(|a| a.storage.get(&balance_slot(holder)))
        .map(|s| s.present_value)
        .unwrap_or_default()
}

/// The block commitment the block's perp delta would fold to, from a zero `C_prev`.
fn commitment(evm: &PerpEvm) -> U256 {
    let mut ctx = evm.ctx.clone();
    compute_block_commitment(U256::ZERO, PerpFork::LATEST, &ctx.journal_mut().take_perp_delta())
}

/// The logs of `r` that `emitter` published as event `E`, decoded.
fn events<E: SolEvent>(r: &ExecutionResult, emitter: Address) -> Vec<E> {
    r.logs()
        .iter()
        .filter(|l| l.address == emitter && l.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|l| E::decode_log_data(&l.data).expect("decodes"))
        .collect()
}

/// `(emitter, topic0)` of every log of `r`, in order.
fn log_shape(r: &ExecutionResult) -> Vec<(Address, B256)> {
    r.logs().iter().map(|l| (l.address, l.data.topics()[0])).collect()
}

/// The custom error `r` reverted with.
#[track_caller]
fn revert_error<E: SolError>(r: &ExecutionResult) -> E {
    match r {
        ExecutionResult::Revert { output, .. } => E::abi_decode(output)
            .unwrap_or_else(|e| panic!("not {}: {output} ({e})", E::SIGNATURE)),
        other => panic!("not a revert: {other:?}"),
    }
}

/// Everything a failed vault transaction must leave as it found it: the block's perp delta and the
/// commitment it folds to, the engine's vault and pending change, ALICE's and BOB's spot balances,
/// and the token balances and retirement marks of `vaults` (with the token balances of
/// `holders`).
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    perp: Print,
    commitment: U256,
    vault: Address,
    pending: (Address, u64, u64),
    spot: [U256; 2],
    tokens: Vec<U256>,
    retired: Vec<Address>,
}

fn seen(evm: &mut PerpEvm, token: Address, vaults: &[Address], holders: &[Address]) -> Seen {
    let mut tokens = Vec::new();
    for &a in [ALICE, BOB].iter().chain(vaults).chain(holders) {
        tokens.push(balance(evm, token, a));
    }
    let retired = vaults.iter().map(|&v| read(evm, v, IVault::migratedToCall {})).collect();
    Seen {
        perp: print(evm),
        commitment: commitment(evm),
        vault: current_vault(evm),
        pending: pending(evm),
        spot: [spot(evm, ALICE), spot(evm, BOB)],
        tokens,
        retired,
    }
}

/// The smallest gas limit `from`'s transaction `input` to `to` succeeds with (a binary search on
/// copies of `evm`; `evm` itself is untouched). Above the gas USED: every CALL forwards at most
/// 63/64 of what is left (EIP-150), and a refund is paid only after the fact.
fn min_gas_limit(evm: &PerpEvm, from: Address, to: Address, input: &[u8]) -> u64 {
    let succeeds = |limit| {
        let mut copy = fork(evm);
        let r = copy.transact_one(tx_env(from, TxKind::Call(to), input, limit));
        matches!(r, Ok(r) if r.is_success())
    };
    let (mut lo, mut hi) = (21_000u64, TX_GAS);
    assert!(succeeds(hi), "fails at {hi}");
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if succeeds(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

// ── Cases ───────────────────────────────────────────────────────────────────────────────────

/// The checked-in bytecode is the vault repository's pinned forge build: each file hashes to its
/// pin, `SHA256SUMS` is the vault repository's pin file, and each file is bare lowercase hex.
#[test]
fn the_artifacts_are_the_pinned_forge_build() {
    let mut lines = Vec::new();
    for (name, contents, pin) in ARTIFACTS {
        let got = hex::encode(Sha256::digest(contents.as_bytes()));
        assert_eq!(got, pin, "{name}: the artifact differs from its pin");
        assert!(
            !contents.starts_with("0x") && !contents.ends_with('\n'),
            "{name}: not bare hex"
        );
        let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        assert!(contents.bytes().all(lower_hex), "{name}");
        assert!(!creation_code(contents).is_empty(), "{name}");
        lines.push(format!("{pin}  {name}"));
    }
    // `sha256sum` order: by file name.
    lines.sort_by(|a, b| a[66..].cmp(&b[66..]));
    assert_eq!(SHA256SUMS, lines.join("\n") + "\n", "SHA256SUMS differs from the pins");
}

/// Money in and out through the vault: the token moves with the ledger, in one transaction.
/// `deposit` pulls the payer's tokens and the engine credits the account (`Deposit` names the
/// CREDITED account; `depositFor` pays for someone else); `withdraw` / `withdrawTo` debit the
/// caller first, then pay the recipient. An overdraft is refused by the engine, and nothing moves.
#[test]
fn deposits_and_withdrawals_move_the_token_with_the_ledger() {
    let World { mut evm, token, vault } = World::new(USDC_HEX);

    let r = deposit(&mut evm, token, vault, ALICE, 1_000);
    assert!(r.is_success(), "{r:?}");
    let credited = IVault::depositCall::abi_decode_returns(r.output().unwrap()).unwrap();
    assert_eq!(credited, usd(1_000));
    let transfer = IToken::Transfer { from: ALICE, to: vault, value: usd(1_000) };
    assert_eq!(events::<IToken::Transfer>(&r, token), [transfer]);
    let engine = events::<Deposit>(&r, PERP_DEX_ADDRESS);
    assert_eq!((engine.len(), engine[0].user, engine[0].amount), (1, ALICE, usd(1_000)));
    let deposited = IVault::Deposited { payer: ALICE, account: ALICE, amount: usd(1_000) };
    assert_eq!(events::<IVault::Deposited>(&r, vault), [deposited]);
    // The token first, the engine's ledger next, the vault's own event last.
    let shape = log_shape(&r);
    assert_eq!(shape.first(), Some(&(token, IToken::Transfer::SIGNATURE_HASH)));
    assert_eq!(shape.last(), Some(&(vault, IVault::Deposited::SIGNATURE_HASH)));
    assert!(shape[1..shape.len() - 1].iter().all(|(a, _)| *a == PERP_DEX_ADDRESS), "{shape:?}");

    // BOB pays 200 into ALICE's account: the engine's `Deposit.user` is the credited account, the
    // payer only in the vault's `Deposited`.
    let amount = usd(200);
    tx_ok(&mut evm, BOB, token, &IToken::approveCall { spender: vault, amount }.abi_encode());
    let pay_for = IVault::depositForCall { account: ALICE, amount };
    let r = tx_ok(&mut evm, BOB, vault, &pay_for.abi_encode());
    assert_eq!(events::<Deposit>(&r, PERP_DEX_ADDRESS)[0].user, ALICE);
    let deposited = IVault::Deposited { payer: BOB, account: ALICE, amount };
    assert_eq!(events::<IVault::Deposited>(&r, vault), [deposited]);
    assert_eq!(spot(&mut evm, ALICE), usd(1_200));
    assert_eq!(spot(&mut evm, BOB), U256::ZERO);
    assert_eq!(balance(&mut evm, token, vault), usd(1_200));

    // Out: 300 to herself, 100 to CAROL.
    let r = withdraw_to(&mut evm, vault, ALICE, ALICE, 300);
    assert!(r.is_success(), "{r:?}");
    let engine = events::<Withdraw>(&r, PERP_DEX_ADDRESS);
    assert_eq!((engine.len(), engine[0].user, engine[0].amount), (1, ALICE, usd(300)));
    let withdrawn = IVault::Withdrawn { account: ALICE, to: ALICE, amount: usd(300) };
    assert_eq!(events::<IVault::Withdrawn>(&r, vault), [withdrawn]);
    let r = withdraw_to(&mut evm, vault, ALICE, CAROL, 100);
    let withdrawn = IVault::Withdrawn { account: ALICE, to: CAROL, amount: usd(100) };
    assert_eq!(events::<IVault::Withdrawn>(&r, vault), [withdrawn]);

    assert_eq!(spot(&mut evm, ALICE), usd(800));
    assert_eq!(balance(&mut evm, token, vault), usd(800));
    assert_eq!(balance(&mut evm, token, ALICE), usd(MINTED - 1_000 + 300));
    assert_eq!(balance(&mut evm, token, BOB), usd(MINTED - 200));
    assert_eq!(balance(&mut evm, token, CAROL), usd(100));
    // The vault's raw ERC-20 balance slot says the same as the view (and as the ledger).
    assert_eq!(raw_balance(&evm, token, vault), usd(800));

    // An overdraft: the engine refuses (its reason reaches the user through the vault), nothing
    // moves.
    let pre = seen(&mut evm, token, &[vault], &[CAROL]);
    let r = withdraw_to(&mut evm, vault, ALICE, ALICE, 801);
    assert_eq!(revert_reason(&r), "vaultWithdraw: insufficient internal balance");
    assert_eq!(seen(&mut evm, token, &[vault], &[CAROL]), pre);
}

/// The vault change end to end (spec §5): proposed, it waits 72 hours — the old vault working
/// throughout and the new one refused by the engine — then ANYONE's `migrate()` on the old vault
/// switches the engine and hands over every token it holds (stray ones included) in one
/// transaction. Afterwards the old vault is retired for good, and the money deposited through it
/// leaves through the new one. Past its 7-day window the change can no longer run.
#[test]
fn a_vault_change_waits_72_hours_then_migrate_moves_every_token() {
    let World { mut evm, token, vault: a } = World::new(USDC_HEX);
    assert!(deposit(&mut evm, token, a, ALICE, 1_000).is_success());
    assert!(deposit(&mut evm, token, a, BOB, 500).is_success());
    // Tokens sent to the vault directly: credited to no one, carried along by the migration.
    let stray = IToken::mintCall { to: a, amount: usd(7) };
    tx_ok(&mut evm, RANDO, token, &stray.abi_encode());
    let b = deploy_vault(&mut evm, token);

    // Before any proposal B is just another contract: the engine refuses its deposit, which
    // reverts whole — BOB's tokens come back.
    let r = deposit(&mut evm, token, b, BOB, 50);
    assert_eq!(revert_reason(&r), "vaultDeposit: caller is not the current vault");
    assert_eq!(balance(&mut evm, token, BOB), usd(MINTED - 500));

    let r = propose(&mut evm, b);
    let proposed = &events::<VaultChangeProposed>(&r, PERP_DEX_ADDRESS)[0];
    let eta = NOW + DELAY;
    assert_eq!(
        (proposed.currentVault, proposed.newVault, proposed.executableAt, proposed.expiresAt),
        (a, b, eta, eta + EXPIRY)
    );
    assert_eq!(pending(&mut evm), (b, eta, eta + EXPIRY));

    // The wait (O8): A works, B is still refused.
    assert!(withdraw_to(&mut evm, a, ALICE, ALICE, 100).is_success());
    let r = deposit(&mut evm, token, b, BOB, 50);
    assert_eq!(revert_reason(&r), "vaultDeposit: caller is not the current vault");

    // One second early: the engine's refusal reaches the caller through `migrate()`.
    warp(&mut evm, eta - 1);
    let pre = seen(&mut evm, token, &[a, b], &[]);
    let r = migrate(&mut evm, a, RANDO);
    assert_eq!(revert_reason(&r), "executeVaultChange: the 72-hour delay has not passed");
    assert_eq!(seen(&mut evm, token, &[a, b], &[]), pre);

    // Past the 7-day window (on a copy of the chain): expired, nothing moves.
    let mut late = fork(&evm);
    warp(&mut late, eta + EXPIRY + 1);
    let r = migrate(&mut late, a, RANDO);
    assert_eq!(revert_reason(&r), "executeVaultChange: the vault change has expired");
    assert_eq!((current_vault(&mut late), balance(&mut late, token, a)), (a, usd(1_407)));

    // At the ETA, anyone.
    warp(&mut evm, eta);
    let ledger = (spot(&mut evm, ALICE), spot(&mut evm, BOB));
    let held = usd(1_000 + 500 - 100 + 7);
    assert_eq!(balance(&mut evm, token, a), held);
    let r = migrate(&mut evm, a, RANDO);
    assert!(r.is_success(), "{r:?}");
    let ret = IVault::migrateCall::abi_decode_returns(r.output().unwrap()).unwrap();
    assert_eq!((ret.newVault, ret.amount), (b, held));
    // The engine switches first, the tokens move next, the old vault reports last.
    assert_eq!(
        log_shape(&r),
        [
            (PERP_DEX_ADDRESS, VaultChanged::SIGNATURE_HASH),
            (token, IToken::Transfer::SIGNATURE_HASH),
            (a, IVault::Migrated::SIGNATURE_HASH),
        ]
    );
    let changed = &events::<VaultChanged>(&r, PERP_DEX_ADDRESS)[0];
    assert_eq!((changed.previousVault, changed.newVault), (a, b));
    let migrated = IVault::Migrated { newVault: b, caller: RANDO, amount: held };
    assert_eq!(events::<IVault::Migrated>(&r, a), [migrated]);
    let transfer = IToken::Transfer { from: a, to: b, value: held };
    assert_eq!(events::<IToken::Transfer>(&r, token), [transfer]);

    // The ERC-20 slots, the engine's vault and pending change, the retirement mark.
    assert_eq!((raw_balance(&evm, token, a), raw_balance(&evm, token, b)), (U256::ZERO, held));
    assert_eq!((balance(&mut evm, token, a), balance(&mut evm, token, b)), (U256::ZERO, held));
    assert_eq!(current_vault(&mut evm), b);
    assert_eq!(pending(&mut evm), (Address::ZERO, 0, 0));
    assert_eq!(read(&mut evm, a, IVault::migratedToCall {}), b);
    assert_eq!(read(&mut evm, b, IVault::migratedToCall {}), Address::ZERO);
    // The ledger did not move.
    assert_eq!((spot(&mut evm, ALICE), spot(&mut evm, BOB)), ledger);

    // A is retired: deposit, withdraw and migrate all revert `Retired(B)`, before anything else.
    let retired = |r: &ExecutionResult| revert_error::<IVault::Retired>(r).successor;
    assert_eq!(retired(&deposit(&mut evm, token, a, ALICE, 1)), b);
    assert_eq!(retired(&withdraw_to(&mut evm, a, ALICE, ALICE, 1)), b);
    assert_eq!(retired(&migrate(&mut evm, a, RANDO)), b);

    // B serves: the money deposited through A leaves through B, and new money comes in.
    assert!(withdraw_to(&mut evm, b, ALICE, ALICE, 900).is_success());
    assert!(withdraw_to(&mut evm, b, BOB, BOB, 500).is_success());
    assert_eq!((spot(&mut evm, ALICE), spot(&mut evm, BOB)), (U256::ZERO, U256::ZERO));
    assert_eq!(balance(&mut evm, token, ALICE), usd(MINTED));
    assert!(deposit(&mut evm, token, b, BOB, 50).is_success());
    assert_eq!(spot(&mut evm, BOB), usd(50));
    // Left in B: the 7 stray tokens and BOB's new 50.
    assert_eq!(balance(&mut evm, token, b), usd(57));
}

/// The new vault cannot take the tokens (blacklisted by the token): `migrate()` reverts whole AFTER
/// the engine switched — the engine's vault, its pending change, the block's perp delta and its
/// commitment, the tokens and the retirement mark are exactly those of a chain that never saw the
/// attempt. The same migration then lands identically on both once the block is lifted.
#[test]
fn a_migration_the_new_vault_cannot_receive_leaves_no_trace() {
    let mut chains = [World::new(BLACKLIST_HEX), World::new(BLACKLIST_HEX)];
    let mut successors = Vec::new();
    for w in &mut chains {
        assert!(deposit(&mut w.evm, w.token, w.vault, ALICE, 1_000).is_success());
        let b = deploy_vault(&mut w.evm, w.token);
        propose(&mut w.evm, b);
        warp(&mut w.evm, NOW + DELAY);
        let block = IToken::setBlacklistedCall { account: b, on: true };
        tx_ok(&mut w.evm, RANDO, w.token, &block.abi_encode());
        successors.push(b);
    }
    let [saw, never] = &mut chains;
    let (token, a, b) = (saw.token, saw.vault, successors[0]);
    let same = (never.token, never.vault, successors[1]);
    assert_eq!(same, (token, a, b), "the same addresses on both chains");
    let pre = seen(&mut saw.evm, token, &[a, b], &[]);
    assert_eq!(seen(&mut never.evm, token, &[a, b], &[]), pre);

    let r = migrate(&mut saw.evm, a, CAROL);
    assert_eq!(revert_error::<IToken::Blacklisted>(&r).account, b, "the token's refusal");
    assert!(saw.evm.ctx.journal_ref().logs.is_empty());
    assert_eq!(saw.evm.ctx.journal_ref().depth, 0);
    assert_eq!(seen(&mut saw.evm, token, &[a, b], &[]), pre, "the attempt left a trace");
    assert_eq!(pre.vault, a);
    assert_eq!(pre.pending.0, b, "the change is still pending");

    // ...and nothing hidden: lifted, the same migration on both chains, result for result.
    let mut results = Vec::new();
    for w in [&mut *saw, &mut *never] {
        let lift = IToken::setBlacklistedCall { account: b, on: false };
        tx_ok(&mut w.evm, RANDO, token, &lift.abi_encode());
        results.push(migrate(&mut w.evm, a, RANDO));
    }
    assert!(results[0].is_success(), "{:?}", results[0]);
    assert_eq!(results[0], results[1], "the same migration on both chains");
    assert_eq!(
        seen(&mut saw.evm, token, &[a, b], &[]),
        seen(&mut never.evm, token, &[a, b], &[])
    );
}

/// The vault cannot pay a withdrawal out after the engine debited the account — the recipient is
/// blacklisted, the vault itself is (§6.8), or the vault holds less than the ledger says (lowered
/// directly: a stand-in for any shortfall) — so the token transfer reverts, and with it the whole
/// transaction: the user's internal balance, the block's perp delta and its commitment, the logs
/// and the tokens are those of a chain that never saw the attempt (spec §6.3). The engine's debit
/// ran first: the vault pays only after `vaultWithdraw` returned its magic, and the error is the
/// token's.
#[test]
fn a_withdrawal_the_vault_cannot_pay_out_undoes_the_engine_debit() {
    #[derive(Debug, Clone, Copy)]
    enum Block {
        Recipient,
        Vault,
        Short,
    }
    for case in [Block::Recipient, Block::Vault, Block::Short] {
        let mut chains = [World::new(BLACKLIST_HEX), World::new(BLACKLIST_HEX)];
        for w in &mut chains {
            assert!(deposit(&mut w.evm, w.token, w.vault, ALICE, 1_000).is_success());
            assert!(deposit(&mut w.evm, w.token, w.vault, BOB, 500).is_success());
            match case {
                Block::Recipient | Block::Vault => {
                    let who = if matches!(case, Block::Recipient) { CAROL } else { w.vault };
                    let block = IToken::setBlacklistedCall { account: who, on: true };
                    tx_ok(&mut w.evm, RANDO, w.token, &block.abi_encode());
                }
                Block::Short => set_balance(&mut w.evm, w.token, w.vault, usd(100)),
            }
        }
        let [saw, never] = &mut chains;
        let (token, vault) = (saw.token, saw.vault);
        let to = if matches!(case, Block::Recipient) { CAROL } else { ALICE };
        let pre = seen(&mut saw.evm, token, &[vault], &[CAROL]);
        assert_eq!(seen(&mut never.evm, token, &[vault], &[CAROL]), pre, "{case:?}");
        assert!(pre.spot[0] >= usd(300), "{case:?}: the engine would debit");

        let r = withdraw_to(&mut saw.evm, vault, ALICE, to, 300);
        match case {
            Block::Recipient => assert_eq!(revert_error::<IToken::Blacklisted>(&r).account, CAROL),
            Block::Vault => assert_eq!(revert_error::<IToken::Blacklisted>(&r).account, vault),
            Block::Short => {
                let e = revert_error::<IToken::ERC20InsufficientBalance>(&r);
                assert_eq!((e.sender, e.balance, e.needed), (vault, usd(100), usd(300)));
            }
        }
        assert!(saw.evm.ctx.journal_ref().logs.is_empty(), "{case:?}");
        assert_eq!(saw.evm.ctx.journal_ref().depth, 0, "{case:?}");
        assert_eq!(seen(&mut saw.evm, token, &[vault], &[CAROL]), pre, "{case:?}: a trace");

        // ...and nothing hidden: a withdrawal the vault CAN pay, on both chains, result for result.
        let mut results = Vec::new();
        for w in [&mut *saw, &mut *never] {
            if matches!(case, Block::Vault) {
                let lift = IToken::setBlacklistedCall { account: vault, on: false };
                tx_ok(&mut w.evm, RANDO, token, &lift.abi_encode());
            }
            results.push(withdraw_to(&mut w.evm, vault, ALICE, ALICE, 50));
        }
        assert!(results[0].is_success(), "{case:?}: {:?}", results[0]);
        assert_eq!(results[0], results[1], "{case:?}: the same withdrawal on both chains");
        let after = seen(&mut saw.evm, token, &[vault], &[CAROL]);
        assert_eq!(after, seen(&mut never.evm, token, &[vault], &[CAROL]), "{case:?}");
        assert_eq!(after.spot[0], usd(950), "{case:?}");
    }
}

/// Lowers `holder`'s `token` balance straight in the journal (the test's stand-in for a vault
/// that holds less than its ledger — there is no other way to get one).
fn set_balance(evm: &mut PerpEvm, token: Address, holder: Address, amount: U256) {
    let slot = evm
        .ctx
        .journal_mut()
        .state
        .get_mut(&token)
        .and_then(|a| a.storage.get_mut(&balance_slot(holder)))
        .expect("the balance slot is loaded");
    slot.original_value = amount;
    slot.present_value = amount;
}

/// The withdrawal pause (O13, Q10) end to end: it refuses `vault.withdraw` with the engine's own
/// text and lets deposits through; it refuses a vault-change proposal; and pausing CANCELS a
/// pending change, so after 72 hours there is nothing for `migrate()` to execute.
#[test]
fn the_withdrawal_pause_stops_withdrawals_and_vault_changes_not_deposits() {
    let World { mut evm, token, vault } = World::new(USDC_HEX);
    assert!(deposit(&mut evm, token, vault, ALICE, 1_000).is_success());
    let b = deploy_vault(&mut evm, token);

    pause(&mut evm, true);
    let pre = seen(&mut evm, token, &[vault], &[]);
    let r = withdraw_to(&mut evm, vault, ALICE, ALICE, 10);
    assert_eq!(revert_reason(&r), "vaultWithdraw: withdrawals are paused");
    assert_eq!(seen(&mut evm, token, &[vault], &[]), pre);
    assert!(deposit(&mut evm, token, vault, ALICE, 10).is_success(), "deposits stay open");
    let r = send(&mut evm, ADMIN, &proposeVaultChangeCall { newVault: b }.abi_encode()).unwrap();
    assert_eq!(revert_reason(&r), "proposeVaultChange: withdrawals are paused");

    pause(&mut evm, false);
    assert!(withdraw_to(&mut evm, vault, ALICE, ALICE, 10).is_success());
    propose(&mut evm, b);
    // Pausing cancels the pending change in the same call.
    let r = pause(&mut evm, true);
    let cancelled = &events::<VaultChangeCancelled>(&r, PERP_DEX_ADDRESS)[0];
    assert_eq!((cancelled.newVault, cancelled.by), (b, ADMIN));
    assert_eq!(pending(&mut evm), (Address::ZERO, 0, 0));
    warp(&mut evm, NOW + DELAY);
    pause(&mut evm, false);
    let r = migrate(&mut evm, vault, RANDO);
    assert_eq!(revert_reason(&r), "executeVaultChange: no vault change pending");
    assert_eq!(current_vault(&mut evm), vault);
    assert_eq!(balance(&mut evm, token, vault), usd(1_000));
}

/// Only a CALL from the current vault executes a matured vault change. The current vault is a
/// forwarder here, so the engine's caller check alone would pass each of the three: CALL runs it
/// (the control); CALLCODE runs it as the forwarder, and a DELEGATECALL from a contract the vault
/// CALLs would present the vault itself as the caller (the impersonation of spec §6.4) — the
/// shell refuses both, and nothing moves.
#[test]
fn only_a_call_from_the_current_vault_executes_a_vault_change() {
    const V: Address = address!("c0de00000000000000000000000000000000000a");
    const X: Address = address!("c0de00000000000000000000000000000000000b");
    let execute = &[executeVaultChangeCall {}.abi_encode()];
    for op in [Op::Call, Op::CallCode, Op::DelegateCall] {
        let (mut evm, token) = bare(USDC_HEX);
        let successor = deploy_vault(&mut evm, token);
        match op {
            Op::DelegateCall => {
                // V CALLs X, which DELEGATECALLs `0x…1003`: the engine would see V as its caller.
                let hop = forwarder_to(X, Op::Call, &[Vec::new()], OnFail::Bubble, Then::Stop);
                deploy(&mut evm, V, hop);
                deploy(&mut evm, X, forwarder(op, execute, OnFail::Bubble, Then::Stop));
            }
            _ => deploy(&mut evm, V, forwarder(op, execute, OnFail::Bubble, Then::Stop)),
        }
        ok(&mut evm, ADMIN, &initVaultCall { vault: V }.abi_encode());
        propose(&mut evm, successor);
        warp(&mut evm, NOW + DELAY);
        let pre = print(&evm);
        let r = poke(&mut evm, RANDO, V).unwrap();
        if matches!(op, Op::Call) {
            assert!(r.is_success(), "{r:?}");
            let changed = &events::<VaultChanged>(&r, PERP_DEX_ADDRESS)[0];
            assert_eq!((changed.previousVault, changed.newVault), (V, successor));
            assert_eq!(current_vault(&mut evm), successor);
        } else {
            assert_eq!(revert_reason(&r), E_DELEGATED, "{op:?}");
            assert_eq!(print(&evm), pre, "{op:?}");
            assert_eq!(current_vault(&mut evm), V, "{op:?}");
            assert_eq!(pending(&mut evm).0, successor, "{op:?}: still pending");
        }
    }
}

/// An EIP-7702 delegated EOA pointed at a REAL vault implementation passes every probe a successor
/// check could make — `token()` / `engine()` come from the implementation's immutables,
/// `migratedTo()` from the EOA's own empty storage — yet its key can move the tokens at any time.
/// The engine refuses to propose it (Q3); and should a pending change name one anyway (written
/// straight into the perp store here, bypassing the proposal), the engine refuses it again at
/// execution (Q3, defence in depth: `executeVaultChange: new vault is not a contract`, bubbled by
/// the old vault's `migrate()`) and nothing moves. The vault's own successor check (Q13,
/// `InvalidNewVault`) sits behind both; the forge suite pins it through an engine that names such a
/// successor anyway (`test/Migrate.t.sol`, `ScriptedEngine`).
#[test]
fn a_7702_delegated_successor_is_refused_at_proposal_and_at_execution() {
    const DELEGATED: Address = address!("7702000000000000000000000000000000007702");
    let World { mut evm, token, vault } = World::new(USDC_HEX);
    assert!(deposit(&mut evm, token, vault, ALICE, 1_000).is_success());
    let implementation = deploy_vault(&mut evm, token);
    let designator = Bytecode::new_eip7702(implementation);
    assert_eq!(designator.original_bytes().len(), 23);
    let eoa = AccountInfo::default().with_code(designator);
    evm.ctx.db_mut().inner.insert_account_info(DELEGATED, eoa);

    // Every probe answers like a live vault over the same token and engine.
    assert_eq!(read(&mut evm, DELEGATED, IVault::tokenCall {}), token);
    assert_eq!(read(&mut evm, DELEGATED, IVault::engineCall {}), PERP_DEX_ADDRESS);
    assert_eq!(read(&mut evm, DELEGATED, IVault::migratedToCall {}), Address::ZERO);

    // The engine reads the designator and refuses.
    let r = send(&mut evm, ADMIN, &proposeVaultChangeCall { newVault: DELEGATED }.abi_encode());
    assert_eq!(revert_reason(&r.unwrap()), "proposeVaultChange: new vault is not a contract");
    assert_eq!(pending(&mut evm), (Address::ZERO, 0, 0));

    // Bypassing it: a matured pending change to the delegated EOA, written as a committed
    // transaction would have.
    let change = PendingVaultChange { new_vault: DELEGATED, executable_at: NOW };
    storage::save_pending_vault_change(&mut evm.ctx, Some(&change)).unwrap();
    JournalTr::commit_tx(evm.ctx.journal_mut());
    assert_eq!(pending(&mut evm), (DELEGATED, NOW, NOW + EXPIRY));

    let pre = seen(&mut evm, token, &[vault], &[DELEGATED]);
    let r = migrate(&mut evm, vault, RANDO);
    assert_eq!(revert_reason(&r), "executeVaultChange: new vault is not a contract");
    assert_eq!(seen(&mut evm, token, &[vault], &[DELEGATED]), pre, "nothing moved");
    assert_eq!(pre.tokens[2], usd(1_000), "the vault still holds everything");
    assert_eq!(pre.vault, vault);
}

// ── A factory: CREATE and name the vault in one transaction ─────────────────────────────────

/// [`factory`] flag: CREATE the carried init code; the new contract is the target.
const F_CREATE: u8 = 1;
/// [`factory`] flag: call `0x…1003` with `selector ‖ abi.encode(target)`.
const F_CALL: u8 = 2;

/// Runtime code of a factory carrying `initcode`. Its calldata is
/// `abi.encode(uint256 flags, address target, bytes4 selector)` ([`factory_input`]): with
/// [`F_CREATE`] it CREATEs `initcode` (a failed CREATE reverts) and the new address becomes the
/// target; with [`F_CALL`] it then CALLs `0x…1003` with `selector ‖ abi.encode(target)` and all the
/// gas, bubbling a revert; it RETURNs the target as one word. Hand-assembled like
/// `perp_contract_caller_tests::forwarder` (PUSH0: Shanghai); the init code rides at the end of
/// the code (CODECOPY).
fn factory(initcode: &[u8]) -> Bytes {
    fn push2(code: &mut Vec<u8>, v: usize) -> usize {
        let v = u16::try_from(v).expect("fits PUSH2");
        code.push(0x61);
        code.extend_from_slice(&v.to_be_bytes());
        code.len() - 2
    }
    fn land(code: &mut Vec<u8>, patches: &[usize]) {
        let here = u16::try_from(code.len()).expect("fits PUSH2").to_be_bytes();
        for &p in patches {
            code[p..p + 2].copy_from_slice(&here);
        }
        code.push(0x5b); // JUMPDEST
    }
    let mut c = Vec::new();
    // flags = CALLDATALOAD(0); without F_CREATE → `no_create`.           stack: [flags]
    c.extend_from_slice(&[0x5f, 0x35, 0x80, 0x60, F_CREATE, 0x16, 0x15]);
    let no_create = push2(&mut c, 0);
    c.push(0x57);
    // CODECOPY(0, initcode, len); CREATE(0, 0, len).                    stack: [flags, new]
    push2(&mut c, initcode.len());
    let initcode_at = push2(&mut c, 0);
    c.extend_from_slice(&[0x5f, 0x39]);
    push2(&mut c, initcode.len());
    c.extend_from_slice(&[0x5f, 0x5f, 0xf0]);
    // new ≠ 0 → `created`; else REVERT(0, 0).
    c.push(0x80);
    let created = push2(&mut c, 0);
    c.extend_from_slice(&[0x57, 0x5f, 0x5f, 0xfd]);
    // no_create: target = CALLDATALOAD(0x20).                         stack: [flags, target]
    land(&mut c, &[no_create]);
    c.extend_from_slice(&[0x60, 0x20, 0x35]);
    land(&mut c, &[created]);
    // without F_CALL → `done`.                                         stack: [target]
    c.extend_from_slice(&[0x90, 0x60, F_CALL, 0x16, 0x15]);
    let done = push2(&mut c, 0);
    c.push(0x57);
    // mem[0..32] = CALLDATALOAD(0x40) (the selector, left-aligned); mem[4..36] = target.
    c.extend_from_slice(&[0x60, 0x40, 0x35, 0x5f, 0x52, 0x80, 0x60, 0x04, 0x52]);
    // CALL(gas, 0x…1003, 0, 0, 36, 0, 0); success → `done`, else bubble the revert.
    c.extend_from_slice(&[0x5f, 0x5f, 0x60, 0x24, 0x5f, 0x5f, 0x73]);
    c.extend_from_slice(PERP_DEX_ADDRESS.as_slice());
    c.extend_from_slice(&[0x5a, 0xf1]);
    let called = push2(&mut c, 0);
    c.extend_from_slice(&[0x57, 0x3d, 0x5f, 0x5f, 0x3e, 0x3d, 0x5f, 0xfd]);
    // done: RETURN the target as one word.
    land(&mut c, &[done, called]);
    c.extend_from_slice(&[0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    let at = u16::try_from(c.len()).expect("fits PUSH2").to_be_bytes();
    c[initcode_at..initcode_at + 2].copy_from_slice(&at);
    c.extend_from_slice(initcode);
    c.into()
}

/// [`factory`]'s calldata: `abi.encode(uint256 flags, address target, bytes4 selector)`.
fn factory_input(flags: u8, target: Address, selector: [u8; 4]) -> Vec<u8> {
    let mut input = vec![0u8; 96];
    input[31] = flags;
    input[44..64].copy_from_slice(target.as_slice());
    input[64..68].copy_from_slice(&selector);
    input
}

/// The code `addr` holds, as the journal reads it.
fn code_at(evm: &mut PerpEvm, addr: Address) -> Vec<u8> {
    JournalTr::code(evm.ctx.journal_mut(), addr).expect("readable").data.to_vec()
}

/// Q3 (EIP-6780), end to end: the engine refuses a vault CREATED in the transaction that names it.
/// Under EIP-6780 a contract created and self-destructed in one transaction is still deleted, so a
/// vault deployed, named and destroyed in one batch would be empty for the whole 72 hours and could
/// be re-created with any code (CREATE2) right before `migrate()`. Here a factory that IS the
/// engine admin deploys a real `PerpDexVault` and calls `initVault`, then (with a vault set)
/// `proposeVaultChange`, in the same transaction: each is refused (`… created in this
/// transaction`), the factory bubbles the refusal, and the whole transaction unwinds — no code at
/// the address, nothing in the perp store. The same factory and bytecode over TWO transactions
/// (CREATE, then the call) is accepted, and the code that was present between them is the code
/// `migrate()` pays.
#[test]
fn a_vault_created_in_the_transaction_that_names_it_is_refused() {
    const FACTORY: Address = address!("fac7000000000000000000000000000000000fac");
    let mut evm = chain();
    // Anyone sets the first admin: the factory.
    ok(&mut evm, RANDO, &initAdminCall { admin: FACTORY }.abi_encode());
    let token = create(&mut evm, creation_code(USDC_HEX));
    let mint = IToken::mintCall { to: ALICE, amount: usd(MINTED) };
    tx_ok(&mut evm, ALICE, token, &mint.abi_encode());
    deploy(&mut evm, FACTORY, factory(&vault_initcode(token)));
    let both = F_CREATE | F_CALL;
    let address_of = |r: &ExecutionResult| {
        let out = r.output().expect("output");
        assert_eq!(out.len(), 32);
        Address::from_slice(&out[12..])
    };
    // The address a refused CREATE would have used: the factory's nonce is unwound with it.
    let would_be = FACTORY.create(0);

    // initVault: deployed and named in ONE transaction.
    let pre = print(&evm);
    let init_sel = initVaultCall::SELECTOR;
    let r = tx(&mut evm, RANDO, FACTORY, &factory_input(both, Address::ZERO, init_sel));
    assert_eq!(revert_reason(&r), "initVault: vault created in this transaction");
    assert_eq!(print(&evm), pre, "nothing written");
    assert_eq!(current_vault(&mut evm), Address::ZERO);
    assert!(code_at(&mut evm, would_be).is_empty(), "the CREATE unwound with the refusal");

    // initVault: the same, over two transactions.
    let r = tx_ok(&mut evm, RANDO, FACTORY, &factory_input(F_CREATE, Address::ZERO, [0; 4]));
    let a = address_of(&r);
    assert_eq!(a, would_be);
    assert!(!code_at(&mut evm, a).is_empty());
    let r = tx_ok(&mut evm, RANDO, FACTORY, &factory_input(F_CALL, a, init_sel));
    let changed = &events::<VaultChanged>(&r, PERP_DEX_ADDRESS)[0];
    assert_eq!((changed.previousVault, changed.newVault), (Address::ZERO, a));
    assert_eq!(current_vault(&mut evm), a);
    assert!(deposit(&mut evm, token, a, ALICE, 1_000).is_success());

    // proposeVaultChange: deployed and proposed in ONE transaction.
    let propose_sel = proposeVaultChangeCall::SELECTOR;
    let would_be = FACTORY.create(1);
    let pre = print(&evm);
    let r = tx(&mut evm, RANDO, FACTORY, &factory_input(both, Address::ZERO, propose_sel));
    assert_eq!(revert_reason(&r), "proposeVaultChange: new vault created in this transaction");
    assert_eq!(print(&evm), pre, "nothing written");
    assert_eq!(pending(&mut evm), (Address::ZERO, 0, 0));
    assert!(code_at(&mut evm, would_be).is_empty(), "the CREATE unwound with the refusal");

    // proposeVaultChange: the same, over two transactions — and the code reviewed during the
    // window is the code that receives the tokens.
    let r = tx_ok(&mut evm, RANDO, FACTORY, &factory_input(F_CREATE, Address::ZERO, [0; 4]));
    let b = address_of(&r);
    assert_eq!(b, would_be);
    let reviewed = code_at(&mut evm, b);
    let r = tx_ok(&mut evm, RANDO, FACTORY, &factory_input(F_CALL, b, propose_sel));
    let proposed = &events::<VaultChangeProposed>(&r, PERP_DEX_ADDRESS)[0];
    assert_eq!((proposed.currentVault, proposed.newVault), (a, b));
    assert_eq!(pending(&mut evm), (b, NOW + DELAY, NOW + DELAY + EXPIRY));
    warp(&mut evm, NOW + DELAY);
    assert!(migrate(&mut evm, a, RANDO).is_success());
    assert_eq!(current_vault(&mut evm), b);
    assert_eq!(code_at(&mut evm, b), reviewed);
    assert_eq!(balance(&mut evm, token, b), usd(1_000));
    assert_eq!(spot(&mut evm, ALICE), usd(1_000));
}

/// The gas of the user-facing vault transactions, printed and pinned for the backend's limits
/// (`PERPDEX_DEPOSIT_GAS_LIMIT`, spec §3; `eth_estimateGas` is not available on chain). Each row:
/// the smallest gas LIMIT the transaction succeeds with (above the gas it consumes: every CALL
/// forwards at most 63/64 of what is left, EIP-150, and refunds are paid after the fact), and the
/// gas CHARGED with exactly that limit. ⚠️ The 0G handler charges every transaction at least 80% of
/// its gas LIMIT (`handler::post_execution::refund`, geth's rule), so a limit far above these is
/// paid for: a 300_000 limit costs 240_000 whatever the vault consumed. PRAGUE, `MockUSDC`, the
/// approval its own transaction before each deposit.
#[test]
fn the_vault_gas_is_pinned() {
    let World { mut evm, token, vault } = World::new(USDC_HEX);
    let mut rows: Vec<(&str, u64, u64)> = Vec::new();
    let mut run = |evm: &mut PerpEvm, label, from, to, input: Vec<u8>| {
        let limit = min_gas_limit(evm, from, to, &input);
        let r = evm
            .transact_one(tx_env(from, TxKind::Call(to), &input, limit))
            .expect("not a hard failure");
        assert!(r.is_success(), "{label}: {r:?}");
        rows.push((label, limit, r.gas_used()));
    };
    let deposit_input = |dollars| IVault::depositCall { amount: usd(dollars) }.abi_encode();
    let withdraw_input = |dollars| IVault::withdrawCall { amount: usd(dollars) }.abi_encode();
    let approve = |evm: &mut PerpEvm, from, dollars| {
        let call = IToken::approveCall { spender: vault, amount: usd(dollars) };
        tx_ok(evm, from, token, &call.abi_encode());
    };

    approve(&mut evm, ALICE, 1_000);
    run(&mut evm, "deposit: the vault's first", ALICE, vault, deposit_input(1_000));
    approve(&mut evm, BOB, 500);
    run(&mut evm, "deposit: a first-time depositor", BOB, vault, deposit_input(500));
    approve(&mut evm, ALICE, 100);
    run(&mut evm, "deposit: again", ALICE, vault, deposit_input(100));
    run(&mut evm, "withdraw: part", ALICE, vault, withdraw_input(300));
    run(&mut evm, "withdraw: all (spot to 0)", BOB, vault, withdraw_input(500));
    let b = deploy_vault(&mut evm, token);
    propose(&mut evm, b);
    warp(&mut evm, NOW + DELAY);
    let migrate_input = IVault::migrateCall {}.abi_encode();
    run(&mut evm, "migrate: 800 to an empty vault", RANDO, vault, migrate_input);
    assert_eq!(balance(&mut evm, token, b), usd(800));
    assert_eq!((spot(&mut evm, ALICE), spot(&mut evm, BOB)), (usd(800), U256::ZERO));

    println!("vault gas (PRAGUE, MockUSDC): label | smallest gas limit | charged at that limit");
    for (label, limit, charged) in &rows {
        println!("  {label:<34} {limit:>8} {charged:>8}");
    }
    // The deposits' charge is the 80% floor itself (the call consumes less: the limit must cover
    // the engine's 40_000 behind a 63/64 forward); a withdrawal or the migration consumes more.
    // The migration's first touch of B is warm: `executeVaultChange` reads B's code (Q3, defence
    // in depth) before the vault probes and pays it, 2_500 below a cold first access.
    let pinned: Vec<(&str, u64, u64)> = vec![
        ("deposit: the vault's first", 108_465, 86_772),
        ("deposit: a first-time depositor", 88_565, 70_852),
        ("deposit: again", 88_565, 70_852),
        ("withdraw: part", 83_666, 81_485),
        ("withdraw: all (spot to 0)", 83_666, 81_485),
        ("migrate: 800 to an empty vault", 122_357, 100_376),
    ];
    assert_eq!(rows, pinned, "the vault's gas moved: re-pin it and re-check the backend's limits");
}

/// The GLOBAL withdrawal limit end to end (`docs/perpdex-freeze-round-spec.md` D2, §7 "D2
/// ee-tests"): a withdrawal past it is refused by the engine and the vault bubbles the reason up
/// VERBATIM (the backend matches that text, F6) with nothing moved; and a vault transaction that
/// reverts AFTER the engine admitted and recorded the withdrawal — its token transfer failed —
/// takes the record back with the debit, so the window still holds only what really left. (That
/// the vault's gas did not move with the extra blob is [`the_vault_gas_is_pinned`]: the engine's
/// 40_000 is flat, Q20 — for `vaultDeposit` too, which records every deposit since §10 H1.)
#[test]
fn the_withdrawal_limit_refuses_through_the_vault_and_a_vault_revert_takes_its_record_back() {
    const LIMIT: &str = "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later";
    let World { mut evm, token, vault } = World::new(BLACKLIST_HEX);
    assert!(deposit(&mut evm, token, vault, ALICE, 1_000).is_success());
    // The limit counts the NET outflow (spec §10 H1): 26 hours on, the funding deposit has left
    // the window (its base hour included) and no longer offsets anything.
    warp(&mut evm, NOW + 26 * 3_600);
    let limit = 500 * u128::from(USD);
    ok(&mut evm, ADMIN, &setWithdrawalLimitCall { limit }.abi_encode());
    assert!(withdraw_to(&mut evm, vault, ALICE, ALICE, 300).is_success());
    let used = |evm: &mut PerpEvm| read(evm, PERP_DEX_ADDRESS, getWithdrawalLimitCall {});
    let view = used(&mut evm);
    let usd128 = |dollars: u128| dollars * u128::from(USD);
    assert_eq!((view.limit, view.usedInWindow, view.remaining), (limit, usd128(300), usd128(200)));

    // Past the limit: the engine's text, verbatim, through the vault; nothing moves.
    let pre = seen(&mut evm, token, &[vault], &[CAROL]);
    let r = withdraw_to(&mut evm, vault, ALICE, ALICE, 201);
    assert_eq!(revert_reason(&r), LIMIT);
    assert_eq!(seen(&mut evm, token, &[vault], &[CAROL]), pre);

    // Admitted and recorded by the engine, then the vault's transfer to CAROL fails: the whole
    // transaction reverts, the record with it.
    let block = IToken::setBlacklistedCall { account: CAROL, on: true };
    tx_ok(&mut evm, RANDO, token, &block.abi_encode());
    let pre = seen(&mut evm, token, &[vault], &[CAROL]);
    let r = withdraw_to(&mut evm, vault, ALICE, CAROL, 150);
    assert_eq!(revert_error::<IToken::Blacklisted>(&r).account, CAROL);
    assert_eq!(seen(&mut evm, token, &[vault], &[CAROL]), pre);
    assert_eq!(used(&mut evm).usedInWindow, usd128(300), "the record was taken back");
    // So exactly the 200 left are still there.
    assert!(withdraw_to(&mut evm, vault, ALICE, ALICE, 200).is_success());
    let r = withdraw_to(&mut evm, vault, ALICE, ALICE, 1);
    assert_eq!(revert_reason(&r), LIMIT);
    assert_eq!(spot(&mut evm, ALICE), usd(500));
}

/// The NET outflow end to end (`docs/perpdex-freeze-round-spec.md` §10 H1, decided 2026-12-09):
/// through the real vault and token, a deposit → withdraw loop consumes none of the limit — each
/// `vault.deposit` is recorded by the engine and offsets the withdrawal of the same hour — so the
/// whole limit is still there for a real withdrawal afterwards, and only then is the next refused.
/// Under the gross reading the loop filled the limit after two rounds and locked everyone out.
#[test]
fn a_deposit_withdraw_loop_through_the_vault_consumes_none_of_the_limit() {
    const LIMIT: &str = "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later";
    let World { mut evm, token, vault } = World::new(USDC_HEX);
    assert!(deposit(&mut evm, token, vault, ALICE, 1_000).is_success());
    warp(&mut evm, NOW + 26 * 3_600);
    let limit = 500 * u128::from(USD);
    ok(&mut evm, ADMIN, &setWithdrawalLimitCall { limit }.abi_encode());
    let view = |evm: &mut PerpEvm| {
        let v = read(evm, PERP_DEX_ADDRESS, getWithdrawalLimitCall {});
        (v.limit, v.usedInWindow, v.remaining)
    };
    for _ in 0..5 {
        assert!(withdraw_to(&mut evm, vault, ALICE, ALICE, 300).is_success());
        assert!(deposit(&mut evm, token, vault, ALICE, 300).is_success());
    }
    assert_eq!(view(&mut evm), (limit, 0, limit), "the loop consumed nothing");
    assert_eq!(balance(&mut evm, token, vault), usd(1_000));
    assert!(withdraw_to(&mut evm, vault, ALICE, ALICE, 500).is_success());
    assert_eq!(view(&mut evm), (limit, limit, 0));
    let r = withdraw_to(&mut evm, vault, ALICE, ALICE, 1);
    assert_eq!(revert_reason(&r), LIMIT);
    assert_eq!(spot(&mut evm, ALICE), usd(500));
}
