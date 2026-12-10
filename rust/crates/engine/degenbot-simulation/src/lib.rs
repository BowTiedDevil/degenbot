//! The simulation engine — the in-process evm2 EVM handle + its DB stack.
//!
//! ADR-019 D4/D7 (decision R — strategy/engine separation): this crate owns
//! the **engine** (`Evm2BlockSimHandle`, the settle verb `Evm2SimSession::run`,
//! the layered DB, `apply_simulation_overrides`, `CollectedSlots`,
//! `WarmCodeCache`). The **strategy** — the settlement balance bundle,
//! `compute_priority_fee`, `SimResult`, `dispatch_profitable_results`, the
//! simulation composition boundary (`SimulateContext` / `SimulationBlock` /
//! `SimulationDeployment`), `SimulatePath`, `FailBuckets`, the built-in
//! `cmd_executor` binding + its calldata builders — lives in the
//! `degenbot-arbitrage` crate, which drives the engine through
//! [`Evm2BlockSimHandle::session`] and the adapter-driven production leaf
//! ([`simulate_transaction`]).
//!
//! # Standalone-Rust consumer
//!
//! `cargo add degenbot-simulation` reaches the in-process engine surface with
//! zero `pyo3` dependency (ADR-005 standalone-core).

// Solidity/EVM identifiers (balanceOf, stateDiff, ERC6909, WETH9, PoolManager,
// …) are ubiquitous in this crate's docs; allow the pedantic doc-markdown lint
// to match the peer core crates.
#![expect(clippy::doc_markdown)]

/// The canonical EIP-7928 block-access-list types (`alloy-eip7928`) this engine
/// decodes with, re-exported so a consumer or fixture names the SAME codec
/// family instead of pinning a second copy of it.
pub use alloy_eip7928;

/// The in-process evm2 engine + its DB stack (the EVM handle, overrides,
/// AL collector, warm cache). The settlement-arbitrage strategy relocated to
/// `degenbot-arbitrage` (ADR-019 D4/D7, decision R).
///
/// [`sim::production`] is the adapter-driven production simulation leaf
/// (ADR-098 D3): one adapter transaction beside its declared probe reads → the
/// engine's execution → a typed observation → the adapter's own assessment.
pub mod sim;

/// The executor grammar harness: deploy the real `cmd_executor` +
/// synthesized pools into a fresh evm2 `CacheDB`, run a path's
/// [`encode_cmd_stream`](degenbot_executor::composers::encode_cmd_stream)
/// payload through `execute()`, and report whether it executes + which pools
/// it touched. The missing third correctness tool — byte parity can't prove
/// runtime behavior, and live sim needs a captured mainnet path. See
/// [`harness`](crate::harness) for the API.
///
/// Behind the non-default `test-harness` feature: the lab has no production
/// consumer, so a shipped crate root is the engine + fixture driver + capture
/// surface only.
#[cfg(feature = "test-harness")]
pub mod harness;

/// Contract-agnostic in-process evm2 **fixture driver** — deploy a pinned
/// contract artifact, run staged calls, seed storage slots, drive a call,
/// classify the verdict (Revert vs Halt), and read back output + logs. The
/// shared spine of the tier-3 on-chain oracles and any per-contract (user)
/// investigation harness. See [`oracle`] for the API.
pub mod oracle;

/// The golden-capture generator seam (the capture program, ADR-068 approach
/// C): a node-free JSON-RPC chain over the fixture EVM whose served answers
/// are real frame-execution products, wrapped by the recorder's canonical
/// writer to manufacture cassettes without a node. See [`capture`] for the
/// API.
pub mod capture;

/// degenbot's own path-fixture **investigation toolkit** — the superset capture
/// schema, the chain-sourced state capture, the pool reconstruction helpers, the
/// per-hop pool oracle checks, and the real-PoolManager V4 oracle driver behind
/// [`crate::oracle`]. Consumed through the `degenbot::investigation` facade
/// re-export and by the `capture_path_fixture` tool. See [`investigation`] for
/// the API.
pub mod investigation;

/// Product-owned development support for the simulation probes and their
/// behavior pins: the scripted and modeled chain fixtures, the recorded corpus
/// readers, the read oracle, the session driver, the delta-parity comparison,
/// the head legs, the real-coverage accounting, the wall ledger and its report,
/// the relevance pairing, and the candidate-scaling model. `#[doc(hidden)]`:
/// fixture surface with no stability promise, consumed by this crate's
/// integration tests and the engine-lab probes.
///
/// Behind the non-default `probe-support` feature: no shipped caller exists, so
/// a default build compiles none of it and a dependent that needs the fixtures
/// names the feature.
#[cfg(feature = "probe-support")]
#[doc(hidden)]
pub mod probe_support;

pub use oracle::{
    call_bytes, decode_error_string, deploy, load_foundry_creation_bytecode, native_balance_of,
    new_fixture_evm, parse_foundry_creation_bytecode, read_address, seed_slots, selector,
    set_code_size_limits, set_disable_nonce_check, set_native_balance, transact, FixtureEvm,
    TxSpec, Verdict,
};
// Re-export the engine surface at the crate root for ergonomic access + for
// the strategy crate (`degenbot-arbitrage`) + the PyO3 wrapper. The
// strategy value types (`SimResult`, `SimulateContext`, `FailBuckets`, …)
// now live in `degenbot-arbitrage`.
pub use sim::capture::{
    CallFrame, CallTrace, CapturedSwap, FrameOutcome, PostSwapScalars, PostSwapState, SwapFamily,
};
pub use sim::evm2::bot_state_db::BotStateDb;
pub use sim::evm2::frame_replay::{Evm2CountingFrameDb, Evm2ReplayOutcome, Evm2ScratchEvm};
pub use sim::evm2::handle::{Evm2BlockSimHandle, Evm2ProductionBlockDb, Evm2ScratchDb};
pub use sim::evm2::state_override::apply_simulation_overrides;
pub use sim::evm2::storage_view::StorageView;
pub use sim::evm2::v4_black_box::{
    decode_quote_return, leg_state_slots, quote_calldata, quote_exact_in, resolve_pool_manager,
    V4BlackBoxQuote, V4BlackBoxQuoter, V4Leg, V4QuoteError, V4QuoterConfig,
};
pub use sim::evm2::warm_code_cache::{WarmCodeCache, WarmCodeCacheInner};
pub use sim::{
    divergence_probe, simulate_opportunity, simulate_transaction, BaseFeeSource, CapitalAsset,
    CapitalLayouts, CapitalOverride, CapitalOverridePlan, CapitalPath, CapitalPlanError,
    CapitalTarget, ClaimLayout, DeclaredCode, Erc20Layout, FrameRpcCounter, HotSlotStore,
    ProbeCapital, ProductionSimContext, ProductionSimError, ProductionSimulation, ReplayFrameError,
    ReplayableTx, RunVerdict, ScratchBlock, SequenceReplayError, SettlementWarmup,
    SimulationCapture, SimulationOverrideParams, StepReading, StorageMemo, StorageMemoCache,
    PROBE_CALL_GAS_LIMIT,
};
