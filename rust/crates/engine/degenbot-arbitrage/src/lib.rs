//! The settlement-arbitrage searcher strategy — one example strategy over the
//! `degenbot-simulation` engine.
//!
//! ADR-019 D4/D7 (decision R — Rust-canonical): the strategy stays in Rust
//! (not re-derived in Python — AGENTS.md's "driver shell, not a
//! co-implementation"). This crate owns the settlement-arbitrage bot's strategy logic:
//!
//! - the built-in `cmd_executor` deployment binding ([`cmd_executor`]): its
//!   Encode (command stream + packed config) and its receipt assessment (the
//!   contract reports `ExecutionReceipt { gross_profit, bribe_paid }`) — the
//!   built-in side of the ADR-098 seam,
//! - `compute_priority_fee` (TARGET_PROFIT_RATIO / age-decay) — the operator's
//!   fee sizing, applied once above the seam for a deployment that opts into
//!   [`FeeSizing::MarketAware`] (an adapter-owned deployment keeps its own Fee),
//! - the sim value types (`SimResult`, `SimulatePath`, `FailBuckets`, the
//!   int128 guard) + the composition boundary ([`deployment::SimulateContext`]:
//!   block facts beside the injected [`deployment::SimulationDeployment`]),
//! - `dispatch_profitable_results` (the in-process fan-out) + its thin-margin /
//!   suppression / categorization policy, and `dispatch_across_deployments`
//!   (the explicit all-target fan-out over an ordered
//!   [`deployment::DeploymentRegistry`]),
//! - the PRE-ADMITTED entry: [`AdmittedCandidate`] transports a candidate the
//!   shared early projection produced, and
//!   [`dispatch_admitted_across_deployments`] finalizes it authoritatively at
//!   simulation time. The two entries share one target selection, one
//!   deployment partition, one lane order, one policy implementation, and one
//!   simulation body; they differ in which half of the policy runs in front of
//!   the simulation (see [`dispatch`]'s "two entries, one simulation body").
//! - the EARLY projection: [`project_early_admission`] is the caller-owned half
//!   of that same policy — the non-stamping suppression read, divergence,
//!   fee-on-transfer, thin margin, the caller's input-order cap, and the
//!   PRE-SELECTION staleness gate — which reports every drop beside the
//!   candidate it dropped and returns the survivors already wrapped, so a
//!   batch's assembly emits its records off this crate's stages instead of its
//!   own copies. It is the ONLY public way to obtain an [`AdmittedCandidate`]:
//!   "transported" means early-projected and pre-selection-staleness-gated,
//!   never guaranteed admitted at finalization.
//! - the IDENTITY contract ([`identity`]): one [`CandidateId`] is one row. Every
//!   entry that turns caller rows into execution refuses a repeated identity
//!   before it stamps a ledger, records a tally, composes an encoding, or
//!   simulates ([`DispatchRefusal::DuplicateCandidateId`]).
//!
//! [`CandidateId`]: degenbot_execution::CandidateId
//!
//! The engine (evm2 executor, `Evm2BlockSimHandle`, `apply_simulation_overrides`,
//! AL Inspector, `WarmCodeCache`) stays thin + generic in
//! `degenbot-simulation`; this strategy builds the handle via
//! `Evm2BlockSimHandle::build` and hands a session's `run_sequence` verb its calls.
//! Other searcher strategies (sandwich, JIT-L, liquidation)
//! would be sibling crates over the same engine.
//!
//! # Migrating a caller onto the identity contract
//!
//! The three dispatch entries now REFUSE a candidate set that carries one
//! [`CandidateId`] twice, and the raw leaf returns a `Result` so a refusal has
//! somewhere to go:
//!
//! - `dispatch_profitable_results(...) -> DispatchOutcome` becomes
//!   `-> Result<DispatchOutcome, DispatchRefusal>`. The per-candidate failure
//!   tolerance is unchanged (a revert, a no-profit, or an RPC failure is still
//!   an outcome record, never an `Err`); the one `Err` is the input refusal.
//! - `DeploymentFanOutError` is now [`DispatchRefusal`] — the same type serves
//!   the registry entries and the leaves — with its existing
//!   `UnregisteredDeployment` variant plus `DuplicateCandidateId { candidate_id,
//!   occurrences }`.
//! - `dispatch_across_deployments` and `dispatch_admitted_across_deployments`
//!   refuse duplicates BEFORE the target-selection walk, so no adapter composes
//!   an encoding for a set that would be refused. Their `Err` type is the same
//!   [`DispatchRefusal`].
//!
//! A caller that produced duplicate rows now gets the id and the row count back
//! instead of two simulated rows joined through an identity-keyed map (one
//! result silently overwriting the other) and two submit rows. Fix the emitter:
//! the solver emits one result per solved path and an inline sim emits one
//! payload row per candidate.
//!
//! # Migrating a caller onto the early projection
//!
//! [`EarlyAdmissionPolicy`] now carries the engine's state owner
//! (`bot_state: Option<&StateLock<BotState>>`), and the projection runs the
//! PRE-SELECTION staleness gate inside itself — after the caller's input-order
//! cap, before it returns survivors. Two consequences for a direct Rust caller:
//!
//! - pass `Some(owner)` to keep the gate (or `None` to skip it, the same `None`
//!   finalization skips); a caller that ran `candidate_is_stale` itself beside a
//!   projection deletes that copy;
//! - obtain [`AdmittedCandidate`]s only from [`project_early_admission`]: the
//!   unchecked constructor is crate-private, so a caller can no longer wrap an
//!   arbitrary row in the transport and re-implement the projection's stages.
//!
//! A `degenbot-batch-executor` consumer that builds
//! `assembly::AssemblyInputs` gains the same `bot_state` field (`None` keeps the
//! old shape) and drops any staleness pass of its own: the batch maps a
//! projection's `EarlyDropReason::Stale` to its record-invisible outcome.
//!
//! # Migrating a direct Rust caller onto [`FanOutInputs`]
//!
//! Both registry entries took roughly ten positional arguments; each now takes
//! one NAMED configuration and its own candidates (see [`fanout`] for the
//! construction snippet and the raw/pre-admitted contrast):
//!
//! - `dispatch_across_deployments(candidates, block, registry, selection,
//!   suppression, current_block, min_profit_margin_bps, divergence, fot_registry,
//!   bot_state, warm_cache)` becomes
//!   `dispatch_across_deployments(candidates, inputs.with_thin_margin(min_profit_margin_bps))`;
//! - `dispatch_admitted_across_deployments(admitted, block, registry, selection,
//!   suppression, current_block, divergence, fot_registry, bot_state,
//!   warm_cache)` becomes `dispatch_admitted_across_deployments(admitted, inputs)`.
//!
//! `inputs` is a [`FanOutInputs`] literal naming every shared input: the ordered
//! registry, the simulated [`SimulationBlock`], the block this fan-out runs at,
//! the [`TargetSelection`] policy, the three policy registries, the engine's
//! `BotState` owner, and the warm cache. The candidates stay outside it (the two
//! entries take different row types), and so does the raw entry's thin-margin
//! floor: it rides [`RawFanOutInputs`], which
//! [`dispatch_admitted_across_deployments`] cannot accept.
//!
//! Nothing about admission, the caps, the lane order, or the side effects
//! changes. The raw entry still applies the whole policy inside its leaf,
//! stamping the suppression ledger there; the pre-admitted entry still
//! re-reads every policy registry before simulation and reports
//! `thin_dropped == 0`.
//!
//! # Standalone-Rust consumer
//!
//! `cargo add degenbot-arbitrage` reaches the settlement-arbitrage strategy with
//! zero `pyo3` dependency (ADR-005 standalone-core). The Python driver
//! (`examples/eth_settlement_arbitrage_v2_v3_v4_rust.py`) is a thin cockpit over a PyO3
//! wrapper around `dispatch_profitable_results` — it does NOT re-derive the
//! settlement's profit measurement.

// Solidity/EVM identifiers (balanceOf, WETH9, PoolManager, ERC6909, …) are
// ubiquitous in this crate's docs; allow the pedantic doc-markdown lint.
#![expect(clippy::doc_markdown)]

/// The built-in `cmd_executor` simulation binding: Encode / Probe / Assess plus
/// the deployment's warmup math, runtime-artifact selection, and cmd config.
pub mod cmd_executor;

/// The simulation composition boundary: block-wide facts beside the injected
/// execution deployment, and the session's ordered deployment registry.
pub mod deployment;

/// Validating built-in target binding (ADR-098 D5): read a deployment's declared
/// release, resolve it in the bounded release registry, validate it against that
/// release's manifest, and bind the deployment's complete call encoding to it.
pub mod release_binding;

/// The registry fan-out: one simulation lane per registered deployment, under
/// either target-selection policy.
pub mod fanout;
pub mod fanout_trace;

/// The target-selection policy above the registry: which deployments a solved
/// path is offered to, and the ordered first-compatible walk.
pub mod selection;

/// The executor-runtime bytecode artifact: the engine's resolution precedence
/// + the validated `0x`-hex read. Every consumer that injects executor code
/// takes its bytes from here, so the pure-Rust path needs no driver shell.
pub mod executor_runtime;

// The pre-simulation admission policy: the stamping suppression read, pool
// divergence, fee-on-transfer, thin margin, candidate staleness, the optional
// order-index reorder, and the cap — `dispatch_profitable_results`' one home for
// which candidates reach simulation, plus the PRE-ADMITTED finalization pass the
// pre-admitted fan-out entry runs and the EARLY projection a batch's assembly
// runs before transporting survivors. The three passes are crate-internal
// except for the transport and the early projection's vocabulary, re-exported at
// the crate root (see the re-export below), while every leaf helper keeps its
// published `dispatch` and crate-root path (deferred to the dispatch module).
mod admission;

/// The candidate vocabulary (`DispatchCandidate`, `SolveStep`) the admission
/// policy reads, the target-selection walk annotates, and the dispatch leaf
/// simulates — neutral ground between them, so neither policy half owns the
/// other's input. [`dispatch`] re-exports it at its published paths.
pub mod candidate;

/// The dispatch fan-out + categorization policy ([`dispatch_profitable_results`])
/// + the outcome types.
pub mod dispatch;

/// The dispatch identity contract — one [`degenbot_execution::CandidateId`] per
/// row — plus the [`duplicate_candidate_id`] scan every boundary that turns rows
/// into execution runs, and the [`DispatchRefusal`] they report.
pub mod identity;

/// The ordered path-id -> `PathInfo` join index shared by the dispatch leaf
/// and the batch executor.
pub mod path_info_index;
pub use path_info_index::PathInfoIndex;

/// Product-owned development support for the arbitrage dispatch probes and
/// their behavior pins: the scripted dispatch chain the dispatch suites and the
/// scaling probe drive, and the controlled same-head dispatch-scaling benchmark
/// over it. `#[doc(hidden)]`: fixture surface with no stability promise,
/// consumed by this crate's integration tests and the engine-lab probes.
///
/// Behind the non-default `probe-support` feature: the shipped strategy derives
/// candidates and dispatches them, so a default build compiles none of this and
/// links none of its fixture deps (`serde_json`, `tower`, `alloy-eip7928`). A
/// dependent that needs the fixtures names the feature.
#[cfg(feature = "probe-support")]
#[doc(hidden)]
pub mod probe_support;

/// Per-pool solver-divergence tracking (`PoolDivergence` +
/// `is_solver_calc_failure`) — a stateful per-pool memo consumed by the
/// dispatch leaf to skip paths through recently-divergent pools. Parallels `PathSuppression` (a stateful per-key
/// counter consumed by the same dispatch leaf).
pub mod pool_divergence;

/// Fee-on-transfer token suspicion attribution — the
/// `fot_suspected_token` leaf attributes a `SimFailure` to the failing hop's
/// input token when the failure's `reverting_frame.label` is `IIA` (V3) or
/// `CurrencyNotSettled` (V4), or when the captured-swap output mismatches
/// `hop_outputs[i]` (the V2 non-reverting case). Pure lookup off `HopInfo`,
/// no engine accessor required.
pub mod fot_registry;

/// The sim value types + the production simulation entry
/// (`simulate_path_on_evm`).
pub mod simulator;

/// The pre-admitted candidate transport ([`AdmittedCandidate`]): a candidate a
/// caller has already early-projected, ready for the authoritative final read
/// the pre-admitted fan-out entry performs.
///
/// [`project_early_admission`] is that projection's one home AND the transport's
/// only public construction: it runs the early half of the same policy
/// (non-stamping suppression, divergence, fee-on-transfer, thin margin, the
/// caller's cap, and the PRE-SELECTION staleness gate), reports every drop with
/// the candidate and the stage that dropped it, and returns the survivors
/// already wrapped as [`AdmittedCandidate`]s — so a caller emits one record per
/// drop instead of re-implementing the predicates beside this crate's.
pub use admission::{
    project_early_admission, AdmittedCandidate, EarlyAdmissionPolicy, EarlyDrop, EarlyDropReason,
    EarlyProjection,
};
pub use candidate::{DispatchCandidate, SolveStep};
pub use cmd_executor::{
    CmdExecutorBinding, CmdExecutorSimAdapter, ExecutionReceipt, InjectionAddressMismatch,
    EXECUTION_RECEIPT_LEN,
};
/// `BlockPriorityFees` is sourced from `degenbot_rpc::fees` (the fee struct is
/// market data, owned by the RPC crate per ADR-019 D5) — re-exported here so
/// the strategy's `SimulateContext` + `compute_priority_fee` consumers reach
/// it through the surface they already use.
pub use degenbot_rpc::BlockPriorityFees;
pub use deployment::{
    DeploymentCompositionError, DeploymentRegistry, DeploymentRegistryError, FeeSizing,
    PinnedSettlementWarmup, SimulateContext, SimulationBlock, SimulationDeployment,
};
pub use dispatch::{
    candidate_is_stale, dispatch_profitable_results, filter_thin_margin_results, is_gas_profitable,
    DispatchOutcome, StaleRefusal, BPS_DENOM, MAX_SIMULATE_CONCURRENT, MIN_PROFIT_NET,
};
/// The executor-runtime artifact loader — the engine's one resolution + read
/// path for the bytecode the sim injects.
pub use executor_runtime::{
    load_executor_runtime, resolve_executor_runtime_path, ExecutorRuntime, ExecutorRuntimeError,
    EXECUTOR_RUNTIME_FILE,
};
pub use fanout::{
    dispatch_across_deployments, dispatch_admitted_across_deployments, DeploymentFanOutOutcome,
    DeploymentLane, FanOutInputs, RawFanOutInputs,
};

pub use identity::{duplicate_candidate_id, DispatchRefusal};

pub use release_binding::{
    read_metadata, BindingError, BoundCmdExecutor, BoundRuntimeError, ReleaseSource,
};

/// The release model a bound deployment resolves against: the bounded registry,
/// the per-release complete encodings, and the on-chain discovery classifiers.
pub use degenbot_executor::{discovery, receipt, release, release_registry};
pub use fot_registry::{
    fot_suspected_token, fot_suspected_token_from_reverting_frame,
    fot_suspected_token_from_swap_mismatch, hop_input_token, hop_output_token,
    FeeOnTransferRegistry, FotTokenRecord, FOT_DECAY_BLOCKS, FOT_SUSPICION_THRESHOLD_POOLS,
};
pub use pool_divergence::{
    diverging_pool_keys, hop_pool_key, is_solver_calc_failure, PoolDivergence, PoolDivergenceKey,
    POOL_DIVERGENCE_DECAY_BLOCKS,
};
pub use selection::{
    AllTargetsDeclined, PreparedEncoding, SelectedCandidates, TargetDecline, TargetSelection,
};
pub use simulator::{
    compose_transaction, compute_priority_fee, execute_gas_limit, fits_int128, market_fee_policy,
    simulate_in_process_with_db, simulate_path_on_evm, simulate_path_on_evm_in_span,
    simulate_path_on_evm_prepared, FailBuckets, NoProfitShape, RevertingFrame, SimFailure,
    SimResult, SimulatePath, AGE_DECAY_CONSTANT, CAPITAL_PLAN_REFUSED_BUCKET, EXECUTE_GAS_ENV,
    GAS_SAFETY_MARGIN, INITIAL_EXECUTE_GAS, INSOLVENT_ZERO_CAPITAL_BUCKET, INT128_MAX, INT128_MIN,
    MAX_PRIORITY_FEE_PERCENTILE, MIN_PRIORITY_FEE_PERCENTILE, TARGET_PROFIT_RATIO,
};
// The swap-event-capture inspector's decoded per-swap struct. Re-exported
// here so a consumer of the sim surface can name the captured-swap element
// type: `SimFailure.captured_swaps` (the revert path) and the survivor's
// capture both carry it, so the step-5 classifier reads decoded swap amounts
// instead of the `diagnostic.rs` onchain recompute.
pub use degenbot_simulation::sim::capture::{CapturedSwap, PostSwapScalars, PostSwapState};
