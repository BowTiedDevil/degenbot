//! INV-T2 probe: the settlement warmup fabricates the executor's WETH capital.
//!
//! One question: a PRODUCTION (deployed-executor) simulation declares a
//! settlement warmup and no capital plan, and `apply_simulation_overrides`
//! raises that warmup's `weth_balanceOf(executor)` slot to
//! `eth_amount(EXECUTOR_FUND_ETH)` — 10 ETH — over whatever the chain holds
//! there. Does a frame that spends that capital then succeed in sim where the
//! chain refuses it?
//!
//! # The two legs
//!
//! 1. [`the_settlement_warmup_writes_ten_eth_over_a_chain_word_below_it`] —
//!    the seam alone, over an in-memory chain: the write lands, the chain word
//!    it replaced is below 10 ETH, and the same chain with `settlement: None`
//!    keeps its word. This is a CHARACTERIZATION of the shipped behavior, so it
//!    is expected to go red when the root defect is fixed (the root fix is
//!    SP-4 scope; this task is probe-only).
//! 2. `deployed_executor_weth_frame_agrees_with_chain_only_without_the_settlement_warmup`
//!    (`#[ignore]`d, live-RPC) — the same seam over the node's own state at a
//!    pinned anchor, replaying a WETH9 frame AS the deployed executor and
//!    holding its verdict against the node's `eth_call` of the same calldata at
//!    the same anchor.
//!
//! # Running the live leg
//!
//! ```sh
//! TEST_ETHEREUM_HEAD_NODE_URIS=<archive mainnet endpoint> cargo nextest run \
//!   -p degenbot-simulation -E 'test(deployed_executor_weth_frame)' \
//!   --run-ignored only --nocapture
//! ```
//!
//! `DEGENBOT_RPC_CHAINID_1` overrides the declared head list, as in the sibling
//! live probes.

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "a probe fails loudly and prints its evidence: every read must answer, and the live leg's table is the report"
)]

use alloy::consensus::transaction::Recovered;
use alloy::consensus::TxEip1559;
use alloy::primitives::{address, keccak256, Address, Bytes, TxKind, B256, U256};

use ::evm2::bytecode::Bytecode;
use ::evm2::env::BlockEnvExt;
use ::evm2::ethereum::{ethereum_tx_registry, RecoveredTxEnvelope, TxEnvelope};
use ::evm2::evm::{AccountInfo, CacheDB, Database, Db, DynDatabase, InMemoryDB};
use ::evm2::{BaseEvmTypes, Evm, EvmFeatures, ExecutionConfig, Precompiles, Version};

use degenbot_core::hex_utils::{decode_hex, parse_hex_quantity};
use degenbot_executor::compute_simulation_warmup_slots;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::sim::evm2::alloy_async_db::AlloyAsyncDb;
use degenbot_simulation::sim::evm2::blocking_async_db::BlockingAsyncDb;
use degenbot_simulation::sim::evm2::handle::EVM2_PRODUCTION_SPEC;
use degenbot_simulation::sim::evm2::session::{Evm2CaptureMode, Evm2SimSession, Evm2SimStep};
use degenbot_simulation::sim::evm2::state_override::apply_simulation_overrides;
use degenbot_simulation::sim::state_override::{
    SettlementWarmup, SimulationOverrideParams, EXECUTOR_FUND_ETH,
};
use degenbot_simulation::sim::{ReadAnchor, RunVerdict};
use degenbot_simulation::{CapitalLayouts, ProbeCapital};

/// The reference production executor: a DEPLOYED contract (code on chain), the
/// deployed arm every settlement warmup keys on.
const EXECUTOR: Address = address!("543C7eF4F2368a9411c94A055e7236E6Dc6f99D5");
/// Canonical mainnet WETH9 — the balance word the settlement warmup writes.
const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
/// The canonical mainnet Uniswap V4 PoolManager the built-in deployment names.
const POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");
/// An ordinary EOA: the simulated sender of the read-only reads (the production
/// session's `owner`), which funds gas and holds no contract capital.
const OWNER: Address = address!("00000000000000000000000000000000000000A0");
/// The account the second frame pays WETH to.
const RECIPIENT: Address = address!("00000000000000000000000000000000000000B0");

/// `withdraw(uint256)` — WETH9 requires `balanceOf[msg.sender] >= wad`.
const WITHDRAW_SELECTOR: [u8; 4] = [0x2e, 0x1a, 0x7d, 0x4d];
/// `transfer(address,uint256)` — WETH9 answers `false` below the balance.
const TRANSFER_SELECTOR: [u8; 4] = [0xa9, 0x05, 0x9c, 0xbb];
/// `balanceOf(address)`.
const BALANCE_OF_SELECTOR: [u8; 4] = [0x70, 0xa8, 0x82, 0x31];

/// The runtime the fixture chain holds at the executor: deliberately not the
/// declared runtime, so a cleared account that lost its code hash cannot pass by
/// accident.
const DEPLOYED_RUNTIME: [u8; 4] = [0x60, 0x2a, 0x60, 0x00];

const EXECUTOR_NONCE: u64 = 7;

/// The seam's own operational amount: `EXECUTOR_FUND_ETH` whole ETH.
fn ten_eth() -> U256 {
    U256::from(EXECUTOR_FUND_ETH) * U256::from(10u128.pow(18))
}

/// `n` whole ETH in wei.
fn eth(n: u64) -> U256 {
    U256::from(n) * U256::from(10u128.pow(18))
}

/// The settlement warmup the built-in deployment declares: keyed on the
/// EXECUTOR in both deployment arms (see `CmdExecutorBinding::build_deployment`).
fn executor_warmup() -> SettlementWarmup {
    SettlementWarmup {
        weth_address: WETH,
        pool_manager_address: Some(POOL_MANAGER),
        slots: compute_simulation_warmup_slots(EXECUTOR, WETH),
    }
}

/// The override params a PRODUCTION session composes: the chain's code at the
/// executor (no declared override), the settlement warmup, and the no-write
/// capital posture (`ProbeCapital::Production` carries no capital write at all).
fn production_params(settlement: Option<SettlementWarmup>) -> SimulationOverrideParams {
    SimulationOverrideParams {
        owner: OWNER,
        code: None,
        settlement,
        capital: ProbeCapital::Production
            .override_plan(EXECUTOR, &[], &CapitalLayouts::verified())
            .expect("production names no path and declares no write"),
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Leg 1: the seam alone, over an in-memory chain
// ─────────────────────────────────────────────────────────────────────────

/// The chain word the fixture holds: 5 ETH of WETH at the executor. Below the
/// seam's 10 ETH, so the write is a FABRICATION rather than a top-up.
const CHAIN_WORD_ETH: u64 = 5;

/// A chain on which the executor is deployed and holds [`CHAIN_WORD_ETH`] of
/// WETH — the deployed arm's own state.
fn chain() -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &EXECUTOR,
        AccountInfo::default()
            .with_nonce(EXECUTOR_NONCE)
            .with_code(Bytecode::new_raw(Bytes::from_static(&DEPLOYED_RUNTIME))),
    );
    db.insert_account_storage(
        &WETH,
        &executor_warmup().slots.weth_balance,
        &eth(CHAIN_WORD_ETH),
    );
    db
}

/// The executor's WETH9 balance word as the EVM reads it — the cache's word when
/// the overrides wrote one, the chain's otherwise.
fn weth_word(db: &mut CacheDB<InMemoryDB>) -> U256 {
    <CacheDB<InMemoryDB> as Database>::get_storage(db, &WETH, &executor_warmup().slots.weth_balance)
        .expect("the WETH9 balance word reads")
}

/// CHARACTERIZATION of the shipped seam: a production settlement declaration
/// overwrites the chain's executor WETH balance with 10 ETH, in the deployed
/// arm, before any frame runs; `settlement: None` is the only arm that leaves
/// the chain's own word.
///
/// Expected to go RED when the root defect is fixed (SP-4). It is deliberately
/// not `#[ignore]`d: the shipped behavior must be stated by an executed test,
/// so the fix cannot land silently.
#[test]
fn the_settlement_warmup_writes_ten_eth_over_a_chain_word_below_it() {
    let mut db = CacheDB::new(chain());
    assert_eq!(
        weth_word(&mut db),
        eth(CHAIN_WORD_ETH),
        "the fixture chain holds the executor's own WETH balance"
    );

    apply_simulation_overrides(&mut db, &production_params(Some(executor_warmup())));

    let fabricated = weth_word(&mut db);
    assert_eq!(
        fabricated,
        ten_eth(),
        "the settlement warmup raises the executor's WETH9 balanceOf word to its \
         operational 10 ETH over the chain's {CHAIN_WORD_ETH} ETH"
    );
    assert_ne!(
        fabricated,
        eth(CHAIN_WORD_ETH),
        "the applied word is the seam's, not the chain's"
    );

    // The deployed arm still executes the chain's code: only the balance word
    // was fabricated.
    let info = <CacheDB<InMemoryDB> as Database>::get_account(&mut db, &EXECUTOR)
        .expect("the deployed executor's account reads")
        .expect("the deployed executor exists on the chain");
    assert_eq!(
        info.code_hash,
        keccak256(DEPLOYED_RUNTIME),
        "the deployed arm executes the code the chain holds"
    );
    assert_eq!(info.nonce, EXECUTOR_NONCE, "the chain's nonce survives");

    // Isolation: with no settlement declaration the seam writes no balance word
    // at all, so the chain's own value is what the frame would read.
    let mut isolated = CacheDB::new(chain());
    apply_simulation_overrides(&mut isolated, &production_params(None));
    assert_eq!(
        weth_word(&mut isolated),
        eth(CHAIN_WORD_ETH),
        "settlement: None leaves the chain's executor WETH balance untouched"
    );
}

// ─────────────────────────────────────────────────────────────────────────
// Leg 2: the live frame, over the node's own state
// ─────────────────────────────────────────────────────────────────────────

/// The endpoint: the declared head harness list, as every sibling live probe
/// reads it.
fn rpc_url() -> String {
    std::env::var("DEGENBOT_RPC_CHAINID_1")
        .or_else(|_| {
            std::env::var("TEST_ETHEREUM_HEAD_NODE_URIS").map(|uris| {
                uris.split(',')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            })
        })
        .expect(
            "set DEGENBOT_RPC_CHAINID_1 (or TEST_ETHEREUM_HEAD_NODE_URIS) to a \
             mainnet endpoint",
        )
}

/// One frame's evidence: the executor's WETH9 balance word as the cache read it
/// from the chain, the word the seam left behind, and how the frame settled.
struct FrameEvidence {
    word_from_chain: U256,
    word_in_sim: U256,
    verdict: RunVerdict,
    output: Bytes,
}

/// The block env a read-only frame runs under.
///
/// The frame's gas is not this probe's subject and the deployed executor holds
/// no native ETH, so the frame executes fee-free — exactly what the node's
/// `eth_call` does, and the one thing the overrides do not fabricate here.
fn call_shaped_env(number: u64, timestamp: u64) -> BlockEnvExt {
    BlockEnvExt {
        basefee: U256::ZERO,
        number: U256::from(number),
        timestamp: U256::from(timestamp),
        ..Default::default()
    }
}

/// An `eth_call`-shaped evm2 EVM: the production spec, with the nonce check and
/// EIP-3607's sender-is-an-EOA rule removed.
///
/// The node applies neither to `eth_call` — a read-only call may name a contract
/// as its sender — and the settlement contract IS a contract. The state
/// overrides under test are applied before any frame runs, so the sender policy
/// cannot influence them.
fn build_call_shaped_evm<'a>(
    db: impl DynDatabase + 'a,
    number: u64,
    timestamp: u64,
) -> Evm<'a, BaseEvmTypes> {
    let mut version = Version::new(EVM2_PRODUCTION_SPEC);
    version.features.remove(EvmFeatures::NONCE_CHECK);
    version.features.remove(EvmFeatures::EIP3607);
    Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(EVM2_PRODUCTION_SPEC, version),
        EVM2_PRODUCTION_SPEC,
        call_shaped_env(number, timestamp),
        ethereum_tx_registry(EVM2_PRODUCTION_SPEC),
        db,
        Precompiles::base(EVM2_PRODUCTION_SPEC),
    )
}

/// One fee-free envelope from `sender` to `to`.
fn frame(sender: Address, to: Address, data: &[u8]) -> RecoveredTxEnvelope {
    Recovered::new_unchecked(
        TxEnvelope::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 500_000,
            max_fee_per_gas: 0,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(to),
            value: U256::ZERO,
            input: Bytes::copy_from_slice(data),
            ..Default::default()
        }),
        sender,
    )
}

fn selector_data(selector: [u8; 4], word: U256) -> Bytes {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&selector);
    data.extend_from_slice(&word.to_be_bytes::<32>());
    Bytes::from(data)
}

fn transfer_data(recipient: Address, amount: U256) -> Bytes {
    let mut data = Vec::with_capacity(68);
    data.extend_from_slice(&TRANSFER_SELECTOR);
    data.extend_from_slice(&U256::from_be_bytes(recipient.into_word().into()).to_be_bytes::<32>());
    data.extend_from_slice(&amount.to_be_bytes::<32>());
    Bytes::from(data)
}

/// The `balanceOf(account)` read.
fn balance_of_data(account: Address) -> Bytes {
    selector_data(
        BALANCE_OF_SELECTOR,
        U256::from_be_bytes(account.into_word().into()),
    )
}

/// The anchor-pinned scratch over the node: the sync adapter behind `Db`, the
/// same ext layer the production stack's cold path sits in.
type LiveDb<'a> = CacheDB<Db<BlockingAsyncDb<'a>>>;

/// The executor's WETH9 balance word as the cache serves it (a node read until
/// an override replaces it).
fn live_word(db: &mut LiveDb<'_>) -> U256 {
    <LiveDb<'_> as Database>::get_storage(db, &WETH, &executor_warmup().slots.weth_balance)
        .expect("the WETH9 balance word reads at the pinned anchor")
}

/// Apply the production overrides to a fresh anchor-pinned scratch over the
/// node, then run one frame through the seam.
fn sim_frame(
    provider: &AlloyProvider,
    anchor: ReadAnchor,
    number: u64,
    timestamp: u64,
    settlement: Option<SettlementWarmup>,
    envelope: RecoveredTxEnvelope,
) -> FrameEvidence {
    let blocking = BlockingAsyncDb::new(AlloyAsyncDb::new(provider, anchor))
        .expect("the probe runs under a multi-threaded tokio runtime");
    let mut db: LiveDb<'_> = CacheDB::new(Db::new(blocking));

    let word_from_chain = live_word(&mut db);
    apply_simulation_overrides(&mut db, &production_params(settlement));
    let word_in_sim = live_word(&mut db);

    let mut evm = build_call_shaped_evm(db, number, timestamp);
    let mut session = Evm2SimSession::with_block_env(&mut evm, call_shaped_env(number, timestamp));
    let sequence = session
        .run_sequence(&[Evm2SimStep::Transact(envelope)], Evm2CaptureMode::Seam)
        .expect("the sequence settles");
    let run = &sequence.calls[0];
    FrameEvidence {
        word_from_chain,
        word_in_sim,
        verdict: run.verdict,
        output: run.output.clone(),
    }
}

/// One pinned `eth_call`, returning the result or the node's refusal.
///
/// The result is an ABI RETURN WORD (32 fixed bytes, leading zeros included),
/// not a JSON-RPC quantity: it is decoded as bytes and read as a big-endian
/// word, which is the shape `decode_hex` sanctions.
async fn eth_call(
    provider: &AlloyProvider,
    from: Address,
    to: Address,
    data: &Bytes,
    hash: B256,
) -> Result<U256, String> {
    let params = serde_json::json!([
        {
            "from": from.to_string(),
            "to": to.to_string(),
            "data": data.to_string(),
        },
        { "blockHash": hash.to_string(), "requireCanonical": true },
    ]);
    let value = provider
        .make_request("eth_call", params)
        .await
        .map_err(|error| error.to_string())?;
    let bytes = decode_hex(value.as_str().expect("a call result is a hex string"))
        .expect("the call result decodes as bytes");
    Ok(U256::from_be_slice(&bytes))
}

/// The live acceptance: at one pinned anchor over the chain's own state, the
/// seam's fabricated 10 ETH turns a WETH9 frame the chain REFUSES into a
/// successfully simulated one, and the same frame under `settlement: None`
/// reproduces the chain's verdict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live-RPC probe: needs the declared TEST_ETHEREUM_HEAD_NODE_URIS mainnet endpoint"]
async fn deployed_executor_weth_frame_agrees_with_chain_only_without_the_settlement_warmup() {
    let provider = AlloyProvider::new(&rpc_url(), 2)
        .await
        .expect("the declared endpoint answers");
    assert_eq!(
        provider.get_chain_id().await.expect("the chain id reads"),
        1,
        "the reference executor is a mainnet deployment"
    );

    let head = provider
        .make_request("eth_getBlockByNumber", serde_json::json!(["latest", false]))
        .await
        .expect("the head header reads");
    let number = parse_hex_quantity::<u64>(
        head["number"]
            .as_str()
            .expect("the header carries a number"),
    )
    .expect("the header number parses");
    let hash = B256::from_slice(
        &decode_hex(head["hash"].as_str().expect("the header carries a hash"))
            .expect("the header hash decodes"),
    );
    let timestamp = parse_hex_quantity::<u64>(
        head["timestamp"]
            .as_str()
            .expect("the header carries a timestamp"),
    )
    .expect("the header timestamp parses");
    let anchor = ReadAnchor::identified(number, hash);

    // The deployed arm: the executor's code is the chain's, not an injection.
    let code = provider
        .make_request(
            "eth_getCode",
            serde_json::json!([
                EXECUTOR.to_string(),
                { "blockHash": hash.to_string(), "requireCanonical": true },
            ]),
        )
        .await
        .expect("the executor's code reads")
        .as_str()
        .map(str::to_string)
        .expect("a code result is a hex string");
    assert!(
        code.len() > 2,
        "the probe anchor must hold the executor DEPLOYED (code at {EXECUTOR})"
    );

    // The chain's own word, read the independent way (the node) — then again
    // through the sim's cache below, whose pin must serve the same state.
    let chain_word = eth_call(&provider, OWNER, WETH, &balance_of_data(EXECUTOR), hash)
        .await
        .expect("the chain answers balanceOf(executor)");
    assert!(
        chain_word < ten_eth(),
        "the probe anchor must hold LESS than 10 ETH of WETH at the executor: {chain_word} wei"
    );

    // The amount the chain cannot cover but the seam's 10 ETH can.
    let amount = chain_word + U256::from(1u64);
    let withdraw = selector_data(WITHDRAW_SELECTOR, amount);
    let transfer = transfer_data(RECIPIENT, amount);

    // ── the chain ──
    //
    // Both frames spend the executor's WETH from its own balance, and WETH9's
    // `transfer` delegates to `transferFrom`, whose `require(balanceOf[src] >=
    // wad)` reverts exactly as `withdraw`'s does. Neither frame can answer for a
    // balance the executor does not hold.
    let chain_withdraw = eth_call(&provider, EXECUTOR, WETH, &withdraw, hash).await;
    let chain_transfer = eth_call(&provider, EXECUTOR, WETH, &transfer, hash).await;

    // ── the sim, both settlement arms, over the same anchor ──
    let sim_withdraw_warmup = sim_frame(
        &provider,
        anchor,
        number,
        timestamp,
        Some(executor_warmup()),
        frame(EXECUTOR, WETH, &withdraw),
    );
    let sim_withdraw_isolated = sim_frame(
        &provider,
        anchor,
        number,
        timestamp,
        None,
        frame(EXECUTOR, WETH, &withdraw),
    );
    let sim_transfer_warmup = sim_frame(
        &provider,
        anchor,
        number,
        timestamp,
        Some(executor_warmup()),
        frame(EXECUTOR, WETH, &transfer),
    );
    let sim_transfer_isolated = sim_frame(
        &provider,
        anchor,
        number,
        timestamp,
        None,
        frame(EXECUTOR, WETH, &transfer),
    );

    println!(
        "\nINV-T2 probe — anchor {number} ({hash}), executor {EXECUTOR}\n\
         chain WETH9 balanceOf(executor): {chain_word} wei; withdrawn/transferred: {amount} wei\n\
         chain eth_call  withdraw: {chain_withdraw:?}\n\
         chain eth_call  transfer: {chain_transfer:?}\n\
         sim  (settlement: Some) word {}/{} withdraw {:?} output 0x{}\n\
         sim  (settlement: None) word {}/{} withdraw {:?} output 0x{}\n\
         sim  (settlement: Some) transfer {:?} output 0x{}\n\
         sim  (settlement: None) transfer {:?} output 0x{}\n",
        sim_withdraw_warmup.word_from_chain,
        sim_withdraw_warmup.word_in_sim,
        sim_withdraw_warmup.verdict,
        alloy::hex::encode(&sim_withdraw_warmup.output),
        sim_withdraw_isolated.word_from_chain,
        sim_withdraw_isolated.word_in_sim,
        sim_withdraw_isolated.verdict,
        alloy::hex::encode(&sim_withdraw_isolated.output),
        sim_transfer_warmup.verdict,
        alloy::hex::encode(&sim_transfer_warmup.output),
        sim_transfer_isolated.verdict,
        alloy::hex::encode(&sim_transfer_isolated.output),
    );

    // The cache read the chain's word before the seam ran, in both arms.
    assert_eq!(
        sim_withdraw_warmup.word_from_chain, chain_word,
        "the anchor-pinned scratch serves the node's own executor WETH balance"
    );
    assert_eq!(sim_withdraw_isolated.word_from_chain, chain_word);

    // The seam's write, and only the seam's write: the no-write production
    // capital posture does not explain it.
    assert_eq!(
        sim_withdraw_warmup.word_in_sim,
        ten_eth(),
        "a production settlement declaration fabricates exactly 10 ETH of WETH"
    );
    assert_eq!(
        sim_withdraw_isolated.word_in_sim, chain_word,
        "settlement: None leaves the chain's word"
    );

    // The chain refuses BOTH frames: the executor holds no WETH to move.
    assert!(
        chain_withdraw.is_err(),
        "the chain must REFUSE withdrawing {amount} wei the executor does not hold"
    );
    assert!(
        chain_transfer.is_err(),
        "the chain must REFUSE transferring {amount} wei the executor does not hold"
    );

    // The fabrication changes the frame's outcome.
    assert_eq!(
        sim_withdraw_warmup.verdict,
        RunVerdict::Success,
        "the sim SUCCEEDS on a withdrawal of {amount} wei the executor does not hold"
    );
    assert_eq!(
        sim_withdraw_isolated.verdict,
        RunVerdict::Reverted,
        "with the settlement declaration removed the sim reproduces the chain's refusal"
    );
    assert_eq!(
        sim_transfer_warmup.verdict,
        RunVerdict::Success,
        "the sim SUCCEEDS transferring {amount} wei the executor does not hold"
    );
    assert_eq!(
        sim_transfer_warmup.output.as_ref(),
        U256::from(1u8).to_be_bytes::<32>(),
        "WETH9.transfer reports success for the fabricated balance"
    );
    assert_eq!(
        sim_transfer_isolated.verdict,
        RunVerdict::Reverted,
        "without the settlement declaration the sim reproduces the chain's refusal"
    );
}
