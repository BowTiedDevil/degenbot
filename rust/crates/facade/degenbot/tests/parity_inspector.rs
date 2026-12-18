#![expect(clippy::expect_used, clippy::panic)]
//! Tier-2 behavioral dual-driver parity — evm2 inspector (ADR-005 standalone
//! claim, the behavioral tier).
//!
//! The Tier-1 `reachability.rs` test proves `simulate_in_process_with_db` +
//! `Evm2SimInspector` are *resolvable* from a standalone Rust consumer. This
//! Tier-2 test proves the inspector's revert attribution is *lossless* across
//! the FFI: the **same** canonical fixture (the `0xcafebabe` REVERT stub over
//! a 2-hop V2 path against `CacheDB<EmptyDB>`), driven through the **Rust
//! consumer** path (`simulate_in_process_with_db` directly), produces the
//! **same** reverting-frame + captured-swaps + bucket output recorded in the
//! shared fixture JSON — and the same failure RECORD SHAPE: all twelve failure
//! keys and all eight reverting-frame keys, compared key by key.
//!
//! The matching Python side lives at
//! `tests/standalone_parity/test_inspector_dual_driver.py` — it drives the
//! **same** fixture through the Python consumer path (the
//! `simulate_in_process_revert_probe` PyO3 binding). Both consumers hit the
//! same `simulate_in_process_with_db` + `Evm2SimInspector` core; the recorded
//! constant is the shared oracle. If the PyO3 arg-extraction → core-call →
//! result-wrap seam ever drops a field, changes an address format, or
//! mis-renders the revert bytes, the two tests diverge from the fixture.
//!
//! ## Oracle (weaker — recorded constant, no closed form)
//!
//! Unlike the V2/V3/V4 calc parity pairs (which derive `amount_out` from a
//! closed-form `getAmountOut`), the inspector runs a full evm2 EVM — there is
//! no closed-form derivation of the reverting-frame output. The expected
//! output is a **recorded constant** captured from the
//! `simulate_in_process_with_db_revert_with_data_attributes_reverting_frame`
//! Rust smoke test (the byte-exact EVM run). The parity contract is: both
//! drivers produce that same recorded constant. A non-circular re-derivation
//! (for example, asserting the revert_data equals the bytecode's `0xcafebabe`
//! literal + the label is `classify_revert` on that selector) is noted inline
//! as a sanity check, but the byte-exact fixture comparison is the real gate.
//!
//! V4 slice is deferred (gated on the transient V4 pool seeder).

#![expect(clippy::doc_markdown)]

use std::collections::HashMap;
use std::sync::Arc;

use ::evm2::evm::InMemoryDB;
use alloy::network::Ethereum;
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::client::ClientBuilder;
use alloy::transports::mock::{Asserter, MockTransport};
use degenbot::arbitrage::{
    simulate_in_process_with_db, CmdExecutorBinding, FailBuckets, SimulateContext, SimulatePath,
    SimulationBlock, SolveStep,
};
use degenbot::cmd_executor::composers::EncodeOptions;
use degenbot::execution::{HopInfo, PathInfo, V2HopInfo};
use degenbot::simulation::apply_simulation_overrides;
use degenbot_rpc::provider::AlloyProvider;
use serde::Deserialize;

// ---- the hardcoded smoke fixture (mirrors the Rust smoke test + the PyO3
//      `simulate_in_process_revert_probe` binding — the shared contract) ----
const SMOKE_OWNER: alloy::primitives::Address =
    alloy::primitives::address!("9c56a29c7231974c269e24f9fb3c29203039089e");
const SMOKE_EXECUTOR: alloy::primitives::Address =
    alloy::primitives::address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const SMOKE_WETH: alloy::primitives::Address =
    alloy::primitives::address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
const SMOKE_PM: alloy::primitives::Address =
    alloy::primitives::address!("000000000004444c5dc75cb358380d2e3de08a90");
const SMOKE_TOKEN1: alloy::primitives::Address =
    alloy::primitives::address!("1111111111111111111111111111111111111111");
const SMOKE_POOL_B: alloy::primitives::Address =
    alloy::primitives::address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
const SMOKE_POOL_C: alloy::primitives::Address =
    alloy::primitives::address!("cccccccccccccccccccccccccccccccccccccccc");

const SMOKE_OPTIMAL_INPUT: u128 = 1_000_000_000_000_000_000;
const SMOKE_HOP_OUT_0: u128 = 1_100_000_000_000_000_000;
const SMOKE_HOP_OUT_1: u128 = 1_210_000_000_000_000_000;
const SMOKE_SOLVE_BLOCK: u64 = 100;
const SMOKE_BASE_FEE_NEXT: u128 = 1_000_000_000;
const SMOKE_CURRENT_BLOCK: u64 = 100;
const SMOKE_BLOCK_TIMESTAMP: u64 = 0;

// The shared fixture JSON path (relative to the crate root).
const FIXTURE_PATH: &str =
    "../../../../tests/standalone_parity/fixtures/inspector_cafebabe_revert.json";

#[derive(Debug, Deserialize)]
struct Fixture {
    fixture: FixtureInput,
    expected: ExpectedOutcome,
}

#[derive(Debug, Deserialize)]
struct FixtureInput {
    path_id: u64,
    runtime_bytecode_hex: String,
}

#[derive(Debug, Deserialize)]
struct ExpectedOutcome {
    #[serde(default)]
    #[expect(dead_code)]
    result: Option<serde_json::Value>,
    fail_buckets: HashMap<String, u64>,
    failures: Vec<ExpectedFailure>,
}

#[derive(Debug, Deserialize)]
struct ExpectedFailure {
    path_id: u64,
    bucket: String,
    fail_index: Option<u64>,
    revert_data: String,
    reverting_frame: Option<ExpectedRevertingFrame>,
    captured_swaps: Vec<serde_json::Value>,
    /// The capture diagnostics and the typed capital refusal — a key on EVERY
    /// failure record the serializer emits, `null` when the run produced none
    /// (the runner renders that `unset`). Serde accepts a MISSING `Option` key
    /// as `None`, so presence is enforced by the key-set assertion below.
    log_hook_firings: Option<u64>,
    reverted_swaps: Option<Vec<serde_json::Value>>,
    call_trace: Option<Vec<String>>,
    optimal_input: u128,
    hop_outputs: Vec<u128>,
    zero_capital: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ExpectedRevertingFrame {
    depth: usize,
    target: String,
    selector: String,
    /// The V4 pool the frame's calldata names, or `null` for a call that is not
    /// a canonical `PoolManager.swap` (this fixture's V2 path names none).
    pool_id: Option<String>,
    revert_data: String,
    label: String,
    /// `revert` | `halt` | `success-unexpected` — the frame's own outcome arm.
    outcome_kind: String,
    gas_used: u64,
}

/// The failure record's twelve keys — the shape EVERY record carries
/// (`sim_failure_to_dict` sets each on every arm), so a fixture that omits one
/// states a narrower contract rather than a shorter run. `path_id` is the
/// fixture's flattened spelling of the serializer's `candidate` (path +
/// deployment).
const FAILURE_RECORD_KEYS: [&str; 12] = [
    "path_id",
    "bucket",
    "fail_index",
    "revert_data",
    "reverting_frame",
    "captured_swaps",
    "log_hook_firings",
    "reverted_swaps",
    "call_trace",
    "optimal_input",
    "hop_outputs",
    "zero_capital",
];

/// The eight keys a present reverting frame carries.
const REVERTING_FRAME_KEYS: [&str; 8] = [
    "depth",
    "target",
    "selector",
    "revert_data",
    "pool_id",
    "label",
    "outcome_kind",
    "gas_used",
];

fn fixture_text() -> String {
    std::fs::read_to_string(FIXTURE_PATH)
        .unwrap_or_else(|e| panic!("parity_inspector: failed to read fixture {FIXTURE_PATH}: {e}"))
}

fn load_fixture() -> Fixture {
    serde_json::from_str(&fixture_text())
        .unwrap_or_else(|e| panic!("parity_inspector: failed to parse fixture JSON: {e}"))
}

fn load_fixture_value() -> serde_json::Value {
    serde_json::from_str(&fixture_text())
        .unwrap_or_else(|e| panic!("parity_inspector: failed to parse fixture JSON: {e}"))
}

/// Assert `object` carries exactly `expected`'s keys.
fn assert_key_set(
    object: &serde_json::Map<String, serde_json::Value>,
    expected: &[&str],
    what: &str,
) {
    let actual: std::collections::BTreeSet<&str> = object.keys().map(String::as_str).collect();
    let expected: std::collections::BTreeSet<&str> = expected.iter().copied().collect();
    assert_eq!(actual, expected, "{what} carries the recorded key shape");
}

fn mock_no_rpc_provider() -> AlloyProvider {
    let asserter = Asserter::new();
    let client = ClientBuilder::default().transport(MockTransport::new(asserter), true);
    let dyn_provider = ProviderBuilder::new().connect_client(client).erased();
    AlloyProvider::from_provider(Arc::new(dyn_provider) as Arc<dyn Provider<Ethereum>>)
}

fn smoke_v2_path(path_id: u64) -> SimulatePath {
    SimulatePath {
        candidate_id: degenbot::execution::CandidateId::new(
            path_id,
            degenbot::execution::DeploymentId::new(1),
        ),
        optimal_input: SMOKE_OPTIMAL_INPUT,
        steps: Box::new([
            SolveStep {
                output: SMOKE_HOP_OUT_0,
                consumed_input: SMOKE_HOP_OUT_0,
                state_nonce: 0,
            },
            SolveStep {
                output: SMOKE_HOP_OUT_1,
                consumed_input: SMOKE_HOP_OUT_1,
                state_nonce: 0,
            },
        ]),
        path_info: PathInfo::new(vec![
            HopInfo::V2(V2HopInfo {
                pool_address: SMOKE_POOL_B,
                token0_address: SMOKE_WETH,
                token1_address: SMOKE_TOKEN1,
                fee: 30,
                zfo: true,
            }),
            HopInfo::V2(V2HopInfo {
                pool_address: SMOKE_POOL_C,
                token0_address: SMOKE_TOKEN1,
                token1_address: SMOKE_WETH,
                fee: 30,
                zfo: true,
            }),
        ]),
        solve_block: SMOKE_SOLVE_BLOCK,
    }
}

/// The smoke-test fixture drives the `0xcafebabe` REVERT executor through the
/// in-process evm2 EVM + asserts the recorded reverting-frame + bucket +
/// captured-swaps output matches the shared fixture JSON.
///
/// This is the Rust half of the ADR-005 Tier-2 dual-driver parity pair for
/// the inspector. The Python half
/// (`tests/standalone_parity/test_inspector_dual_driver.py`) drives the same
/// fixture through the `simulate_in_process_revert_probe` PyO3 binding.
#[test]
#[expect(clippy::too_many_lines)]
#[expect(unused_must_use)]
fn inspector_dual_driver_parity_cafebabe_revert() {
    let fx = load_fixture();
    let provider = mock_no_rpc_provider();
    // Decode the executor runtime bytecode from the fixture hex.
    let runtime_bytecode = alloy::primitives::hex::decode(
        degenbot_core::hex_utils::strip_hex_prefix(&fx.fixture.runtime_bytecode_hex)
            .expect("fixture runtime_bytecode_hex carries at most one 0x prefix"),
    )
    .expect("fixture runtime_bytecode_hex decodes");
    let deployment = CmdExecutorBinding::new(
        SMOKE_OWNER,
        SMOKE_EXECUTOR,
        SMOKE_WETH,
        SMOKE_PM,
        EncodeOptions::default(),
    )
    .injected(
        degenbot::execution::DeploymentId::new(1),
        SMOKE_EXECUTOR,
        alloy::primitives::Bytes::from(runtime_bytecode),
    )
    .expect("the declared override names the executor");
    let ctx = SimulateContext {
        block: SimulationBlock {
            provider: &provider,
            base_fee_next: SMOKE_BASE_FEE_NEXT,
            current_block: SMOKE_CURRENT_BLOCK,
            based_on: None,
            block_timestamp: SMOKE_BLOCK_TIMESTAMP,
            block_priority_fees: None,
        },
        deployment: &deployment,
    };
    let mut cache_db = InMemoryDB::default();
    apply_simulation_overrides(
        &mut cache_db,
        // A production deployment installs no probe capital, so the plan needs
        // no path: it resolves nothing.
        &ctx.deployment
            .override_params(&[])
            .expect("production capital needs no path"),
    );
    let mut buckets = FailBuckets::new();
    let path = smoke_v2_path(fx.fixture.path_id);
    let result = simulate_in_process_with_db(&ctx, cache_db, &path, &mut buckets)
        .expect("in-process sim over CacheDB<EmptyDB> cannot RPC-fail");
    assert!(
        result.is_none(),
        "reverting execute returns None (matches fixture expected.result=null)"
    );

    // ── fail_buckets ──
    let expected = &fx.expected.fail_buckets;
    let actual: HashMap<String, u64> = buckets
        .buckets()
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    assert_eq!(
        &actual, expected,
        "fail_buckets must match the shared fixture"
    );

    // ── failures ──
    let failures = buckets.failures();
    assert_eq!(
        failures.len(),
        fx.expected.failures.len(),
        "one failure recorded (matches fixture)"
    );
    let f = &failures[0];
    let ef = &fx.expected.failures[0];

    // ── the recorded SHAPE, before its values ──
    // Serde accepts a missing `Option` field as `None`, so a dropped key would
    // narrow the field-by-field comparison below without failing it. The
    // fixture must state all twelve failure keys and all eight frame keys.
    let raw = load_fixture_value();
    let raw_failure = raw["expected"]["failures"][0]
        .as_object()
        .expect("the recorded failure is an object");
    assert_key_set(raw_failure, &FAILURE_RECORD_KEYS, "the recorded failure");
    let raw_frame = raw_failure["reverting_frame"]
        .as_object()
        .expect("the recorded reverting frame is an object");
    assert_key_set(
        raw_frame,
        &REVERTING_FRAME_KEYS,
        "the recorded reverting frame",
    );
    assert_eq!(f.candidate_id.path_id(), ef.path_id, "path_id round-trips");
    assert_eq!(f.bucket, ef.bucket, "bucket label matches");
    assert_eq!(
        f.fail_index.map(|i| i as u64),
        ef.fail_index,
        "fail_index matches"
    );
    // revert_data: fixture is "0xcafebabe", f.revert_data is raw bytes.
    let expected_revert_hex = ef.revert_data.strip_prefix("0x").unwrap_or(&ef.revert_data);
    assert_eq!(
        alloy::primitives::hex::encode(&f.revert_data),
        expected_revert_hex,
        "revert_data bytes match the fixture"
    );

    // reverting_frame — the deep attribution.
    match (&f.reverting_frame, &ef.reverting_frame) {
        (Some(rf), Some(erf)) => {
            assert_eq!(rf.depth, erf.depth, "reverting_frame.depth");
            assert_eq!(
                format!("{:#x}", rf.target),
                erf.target,
                "reverting_frame.target (EIP-55 lowercase)"
            );
            assert_eq!(
                format!("0x{}", alloy::primitives::hex::encode(rf.selector)),
                erf.selector,
                "reverting_frame.selector"
            );
            assert_eq!(
                format!("0x{}", alloy::primitives::hex::encode(&rf.revert_data)),
                erf.revert_data,
                "reverting_frame.revert_data"
            );
            assert_eq!(rf.label, erf.label, "reverting_frame.label");
            assert_eq!(
                rf.pool_id.map(|id| format!("{id:#x}")),
                erf.pool_id,
                "reverting_frame.pool_id"
            );
            assert_eq!(
                rf.outcome_kind, erf.outcome_kind,
                "reverting_frame.outcome_kind"
            );
            assert_eq!(rf.gas_used, erf.gas_used, "reverting_frame.gas_used");
            // Sanity (non-circular re-derivation): the label is
            // `classify_revert` on the revert_data — so it must contain the
            // revert_data hex (the `0xcafebabe` selector) or be "empty" for
            // a Halt with no revert data.
            let revert_hex = alloy::primitives::hex::encode(&rf.revert_data);
            assert!(
                rf.label.contains(&revert_hex) || rf.label == "empty",
                "label `{}` is classify_revert on revert_data `{}`",
                rf.label,
                revert_hex
            );
        }
        (None, None) => {}
        _ => panic!(
            "reverting_frame presence mismatch: actual={:?} expected={:?}",
            f.reverting_frame.is_some(),
            ef.reverting_frame.is_some()
        ),
    }

    // captured_swaps — empty for the cafebabe stub (no swap events before the
    // immediate revert).
    assert!(
        f.captured_swaps.is_empty(),
        "captured_swaps empty (matches fixture)"
    );
    assert_eq!(
        ef.captured_swaps,
        Vec::<serde_json::Value>::new(),
        "fixture captured_swaps is empty"
    );

    // optimal_input + hop_outputs (the solver's EXPECTED amounts — the
    // [sim-diag] classifier's basis).
    assert_eq!(
        f.optimal_input,
        Some(ef.optimal_input),
        "optimal_input matches"
    );
    assert_eq!(
        f.hop_outputs.as_deref(),
        Some(ef.hop_outputs.as_slice()),
        "hop_outputs match"
    );

    // The four remaining failure keys: the capture diagnostics
    // (`log_hook_firings` / `reverted_swaps` / `call_trace`) and the typed
    // capital refusal (`zero_capital`). ABSENCE is the recorded value for this
    // run — the cafebabe stub never reaches a swap and the production capital
    // installs no deficit — so a record that fabricated a measured `0`/`[]`
    // where the run captured nothing fails, and so does one that dropped the
    // key from the shape.
    assert_eq!(
        f.log_hook_firings.map(|n| n as u64),
        ef.log_hook_firings,
        "log_hook_firings matches (absent, never a fabricated 0)"
    );
    assert_eq!(
        f.reverted_swaps.as_ref().map(Vec::len),
        ef.reverted_swaps.as_ref().map(Vec::len),
        "reverted_swaps matches (absent vs present-but-empty)"
    );
    assert_eq!(f.call_trace, ef.call_trace, "call_trace matches");
    assert_eq!(
        f.zero_capital.is_some(),
        ef.zero_capital.is_some(),
        "zero_capital presence matches"
    );
}
