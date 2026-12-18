//! The production `InlineSimulator` implementation — the degenbot-python
//! closure over the session sim config.
//!
//! The engine's `degenbot_bot` seam stays strategy-agnostic (ADR-019 D7):
//! this crate installs the concrete simulator. One per-path sim drives the
//! SAME core the FFI fan-out drives — `Evm2BlockSimHandle` (the layered DB:
//! `AlloyAsyncDb` → `BlockingAsyncDb` → `BotStateDb` → `WarmCodeCache` →
//! `CacheDB`, the state overrides applied once) → `simulate_path_on_evm` —
//! so the two arms' verdicts are comparable by construction. The deliberate
//! differences:
//!
//! - ZERO FFI: the sim is driven in-process from the solve worker, never
//!   through a Python call.
//! - The per-path handle build remains per candidate.
//! - `block_priority_fees` is `None` (the dispatcher's fee ring is
//!   Python-owned): the priority fee falls to the core's self-targeting
//!   formula without the percentile clamp, which dominates the clamp on
//!   mainnet.
//!
//! Runtime caveat:
//! `BlockingAsyncDb::new` captures `Handle::try_current()` at build time,
//! and its DB calls escalate to `block_in_place` on a multi-threaded worker.
//! The fleet worker seats are `std` threads — NO ambient runtime (the fleet
//! wedge test pins this structurally) — so the sim body spawns onto this hook's
//! DEDICATED multi-thread runtime and the SYNC sim drive runs on that runtime's
//! BLOCKING pool (`tokio::task::spawn_blocking`): a blocking-pool thread still
//! carries the runtime handle (the build-time capture succeeds), and the sync DB
//! bridge's `block_on` bridging (`block_in_place` under a multi-thread handle)
//! collapses to a plain call there — a DB wait never converts a runtime worker,
//! and the runtime never spawns replacement workers mid-block. The worker only
//! awaits the blocking section; the plain caller thread blocks on the join.
//! Out-of-band work (affect-cache misses, escalations) rides the injected
//! `EscalationPort` — never an ambient `Handle`.

use degenbot_core::op_info;
use std::sync::Arc;

use alloy::primitives::{Bytes, U256};
use degenbot_arbitrage::{
    simulate_path_on_evm_in_span, FailBuckets, SimResult, SimulateContext, SimulatePath,
    SimulationBlock, SimulationDeployment, SolveStep, CAPITAL_PLAN_REFUSED_BUCKET,
};
use degenbot_bot::arb_engine::{
    AccessListRow, CapturedSwapRow, CapturedSwapScalars, CapturedSwapState, HookedLeg,
    HookedLegAnchor, HookedLegAnswer, HookedLegQuote, HookedLegReQuote, InlineRevertingFrame,
    InlineSimFailure, InlineSimRefusal, InlineSimRequest, InlineSimulator, InlineSwapFamily,
    LegQuoteRequest, SimulatedPathResult,
};
use degenbot_execution::CandidateId;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::sim::capture::SwapFamily;
use degenbot_simulation::WarmCodeCacheInner;
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::{BotState, SimAnchorState};
use parking_lot::RwLock;
use std::future::Future;

/// The session-static sim config + the shared state arc-set the closure
/// closes over. Built once (at `install_inline_simulator` time) and shared
/// by every per-path worker call for the engine's lifetime.
pub(crate) struct InlineSimHook {
    /// The `sim_bounded` provider: the simulation call policy
    /// (`SIM_CALL_TIMEOUT` 5s x `SIM_MAX_ATTEMPTS` 2), a liveness bound that
    /// keeps a stalled endpoint under one block while admitting a healthy
    /// multi-second read.
    provider: Arc<AlloyProvider>,
    /// The injected execution deployment this hook simulates through.
    deployment: Arc<SimulationDeployment>,
    /// The shared core (the sim anchor's snapshot source) — the SAME short
    /// read discipline as the FFI path (snapshot under a short read,
    /// drop the guard BEFORE any provider I/O).
    bot_state: Arc<StateLock<BotState>>,
    warm_cache: Arc<RwLock<WarmCodeCacheInner>>,
    /// The dedicated multi-thread sim runtime (see the module doc's runtime
    /// caveat). Built once, shared for the hook's lifetime.
    sim_runtime: Arc<tokio::runtime::Runtime>,
    /// Per-anchor storage memo shared by every payload sim at the same read
    /// anchor (recreated when the anchor moves). Collapses the
    /// ~20-cold-storage-RPC-per-sim into ~per-pool-unique per cycle.
    storage_memo: std::sync::Mutex<Option<Arc<degenbot_simulation::StorageMemo>>>,
    /// Paths whose LAST sim failed - their next sim re-verifies
    /// with the divergence probe armed (engine-vs-RPC comparison on the same
    /// storage reads). Cleared after one armed sim (verify once per failure).
    reverify_armed: std::sync::Mutex<std::collections::HashSet<u64>>,
    /// The random spot-check arm counter; 0 = the env spot-check
    /// is off.
    spotcheck_n: std::sync::atomic::AtomicU64,
}

impl InlineSimHook {
    /// The escalation port bound to the hook's sim runtime:
    /// handed to `install_default_escalation_port` at hook install — the
    /// default impl's capability lane IS the inline-sim runtime; the
    /// cold-miss budget ceiling is the runtime's drive capacity.
    pub(crate) fn escalation_port(
        &self,
    ) -> std::sync::Arc<dyn degenbot_workers::lane::EscalationPort> {
        std::sync::Arc::new(SimRuntimeEscalationPort::new(Arc::clone(&self.sim_runtime)))
    }
}

/// Whether a failed sim could mean corrupt pool state, arming the path's
/// next sim with the divergence probe. A revert (non-empty revert data) or
/// an excepting sim task is state-suspect. An economic failure — the path
/// executed and merely paid less than hoped — proves the state was right,
/// and an orchestration failure (`rpc-failed`, `encode-failed`, the
/// balance-decode branch) is local; neither carries revert data, so neither
/// arms. With no failure record at all, the task outcome alone decides.
fn should_reverify(task_excepted: bool, revert_data: Option<&[u8]>) -> bool {
    task_excepted || revert_data.is_some_and(|data| !data.is_empty())
}

/// The engine's primitive mirror of a captured swap, one row per decoded
/// `Swap` event. The single conversion for both payload arms: a SUCCESSFUL
/// sim's capture (the survivor's record) and a FAILED sim's capture (the
/// failure dump) must arrive in the identical shape, or the classifier reads
/// two different `captured_swaps` formats.
/// The engine's failure record restated in the payload's primitive mirror — one
/// field per field, so nothing the engine attributed is dropped at the payload
/// boundary (the attribution and the typed deficit included).
fn inline_failure_from_sim(f: &degenbot_arbitrage::SimFailure) -> InlineSimFailure {
    InlineSimFailure {
        fail_index: f.fail_index,
        revert_data: f.revert_data.to_vec(),
        bucket: f.bucket.clone(),
        // The attribution, the typed deficit, and the three capture diagnostics
        // ride the payload: a failure record downstream reports them instead of
        // their absence (each `None` says the capture produced none of it).
        reverting_frame: f.reverting_frame.as_ref().map(inline_reverting_frame),
        zero_capital: f.zero_capital,
        log_hook_firings: f.log_hook_firings,
        reverted_swaps: f
            .reverted_swaps
            .as_ref()
            .map(|swaps| captured_swap_rows(swaps)),
        call_trace: f.call_trace.clone(),
    }
}

fn inline_reverting_frame(frame: &degenbot_arbitrage::RevertingFrame) -> InlineRevertingFrame {
    InlineRevertingFrame {
        depth: frame.depth,
        target: frame.target,
        selector: frame.selector,
        pool_id: frame.pool_id,
        revert_data: frame.revert_data.to_vec(),
        label: frame.label.clone(),
        outcome_kind: frame.outcome_kind,
        gas_used: frame.gas_used,
    }
}

fn captured_swap_rows(swaps: &[degenbot_arbitrage::CapturedSwap]) -> Vec<CapturedSwapRow> {
    swaps
        .iter()
        .map(|s| CapturedSwapRow {
            emitter: s.emitter,
            family: match s.family {
                SwapFamily::V2 => InlineSwapFamily::V2,
                SwapFamily::V3 => InlineSwapFamily::V3,
                SwapFamily::V4 => InlineSwapFamily::V4,
            },
            amount0: s.amount0,
            amount1: s.amount1,
            state: match s.state {
                degenbot_simulation::PostSwapState::AmountsOnly => CapturedSwapState::AmountsOnly,
                degenbot_simulation::PostSwapState::Concentrated(scalars) => {
                    CapturedSwapState::Concentrated(CapturedSwapScalars {
                        sqrt_price_x96: scalars.sqrt_price_x96,
                        liquidity: scalars.liquidity,
                        tick: scalars.tick,
                    })
                }
            },
        })
        .collect()
}

/// The candidate identity of one inline-sim request.
///
/// The engine request is path-keyed (the engine knows no deployment); the inline
/// simulator IS the session's built-in deployment, so the candidate's identity
/// is that deployment's (ADR-098 D4).
fn candidate_id(req: &InlineSimRequest) -> CandidateId {
    CandidateId::new(
        req.path_id,
        degenbot_batch_executor::ExecutorConfig::BUILTIN_DEPLOYMENT_ID,
    )
}

fn outputs_vec(req: &InlineSimRequest) -> Vec<u128> {
    req.hop_outputs
        .iter()
        .map(|v| u128::try_from(*v).unwrap_or(u128::MAX))
        .collect()
}

impl InlineSimHook {
    /// Assemble the hook from the installed `PyO3` context (see
    /// `PyArbEngine::install_inline_simulator`).
    pub(crate) fn new(
        provider: Arc<AlloyProvider>,
        deployment: Arc<SimulationDeployment>,
        bot_state: Arc<StateLock<BotState>>,
        warm_cache: Arc<RwLock<WarmCodeCacheInner>>,
    ) -> Self {
        Self {
            provider,
            deployment,
            bot_state,
            warm_cache,
            storage_memo: std::sync::Mutex::new(None),
            reverify_armed: std::sync::Mutex::new(std::collections::HashSet::new()),
            spotcheck_n: std::sync::atomic::AtomicU64::new(0),
            sim_runtime: Arc::new(build_inline_sim_runtime()),
        }
    }

    /// The per-anchor storage memo for `anchor` — the SAME memo the anchor's
    /// inline sims and its finalist re-quotes read through, minted once per
    /// anchor and retired when the anchor (number or hash) moves.
    ///
    /// One owner, two consumers, one anchor: the memo holds only values the RPC
    /// fallback itself fetched at `anchor`, so both consumers read exactly the
    /// node's answer, so the re-quote and the anchor's inline sims cannot
    /// disagree (ADR-090: one anchor, one memo). The memo's own anchor is the
    /// key, so a caller cannot pair a retired memo with the moved reads
    /// silently.
    fn memo_for_anchor(
        &self,
        anchor: degenbot_simulation::sim::ReadAnchor,
    ) -> Arc<degenbot_simulation::StorageMemo> {
        // A poisoned memo lock is recoverable: the memo is anchor-scoped
        // and purely advisory (the fallback path re-fetches on a miss).
        let mut guard = match self.storage_memo.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(existing) = guard.as_ref() {
            if existing.anchor() == anchor {
                return Arc::clone(existing);
            }
            // Visibility: the retiring anchor's memo tally - the hit
            // share is the RPC-trip compression the memo buys. The
            // degenbot::diag target stays off the Python log cap (console
            // + OTel only).
            let (hits, misses) = existing.stats();
            if hits + misses > 0 {
                op_info!(
                    domain = sim,
                    block_number = existing.anchor().number(),
                    memo.hits = hits,
                    memo.misses = misses,
                    "storage memo stats (block retired)"
                );
            }
        }
        let memo = Arc::new(degenbot_simulation::StorageMemo::new(anchor));
        *guard = Some(Arc::clone(&memo));
        memo
    }

    /// The EIP-1559 `next_base_fee` — the worker-side twin of the driver's
    /// pre-sim computation, evaluated in integers per the EIP-1559 formula.
    fn next_base_fee(req: &InlineSimRequest) -> u128 {
        if req.parent_base_fee == 0 {
            return 0; // pre-EIP-1559 / unknown parent
        }
        let parent_base_fee = u128::from(req.parent_base_fee);
        let last_gas_target = (req.parent_gas_limit / 2).max(1);
        if req.parent_gas_used == last_gas_target {
            return parent_base_fee;
        }
        if req.parent_gas_used > last_gas_target {
            let gas_used_delta = req.parent_gas_used - last_gas_target;
            let base_fee_delta =
                (parent_base_fee * u128::from(gas_used_delta) / u128::from(last_gas_target) / 8)
                    .max(1);
            parent_base_fee + base_fee_delta
        } else {
            let gas_used_delta = last_gas_target - req.parent_gas_used;
            let base_fee_delta =
                parent_base_fee * u128::from(gas_used_delta) / u128::from(last_gas_target) / 8;
            parent_base_fee.saturating_sub(base_fee_delta)
        }
    }

    /// Convert a core `SimResult` into the primitive payload.
    fn payload_from_sim(path_id: u64, sim: &SimResult) -> SimulatedPathResult {
        SimulatedPathResult {
            path_id,
            gross_profit: sim.gross_profit,
            net_profit: sim.net_profit,
            gas_used: sim.gas_used,
            priority_fee: sim.priority_fee,
            base_fee_next: sim.base_fee_next,
            execute_calldata: sim.execute_calldata.to_vec(),
            access_list: sim.access_list.as_ref().map(|lst| {
                lst.0
                    .iter()
                    .map(|row| AccessListRow {
                        address: row.address,
                        storage_keys: row
                            .storage_keys
                            .iter()
                            .map(|k| U256::from_be_bytes(k.0))
                            .collect(),
                    })
                    .collect()
            }),
            captured_swaps: captured_swap_rows(&sim.captured_swaps),
            hop_count: sim.hop_count,
            failure: None,
        }
    }
}

// The spawned sim task must re-enter the calling span context. tokio::spawn
// clones tokio task context but NOT the tracing span context, so any span
// created inside the task without this re-entry becomes an independent
// Jaeger trace root — enough of them dominate the roots (~635/60s, ~30%
// of them two-span orphans) that the ~100k-trace in-memory Jaeger ring
// shrinks to ~45 minutes.
/// Spawn `fut` on a runtime, re-entering `parent` so traced work inside the
/// task joins the caller's trace. Awaitable from any thread (plain thread or
/// runtime worker); the caller's current span is captured by value.
pub(crate) async fn spawn_sim_task<T, Fut>(
    parent: tracing::Span,
    fut: Fut,
) -> Result<T, tokio::task::JoinError>
where
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    tokio::spawn(async move {
        // Re-enter the caller's span: the tracing thread-local on a fresh
        // runtime worker is empty, so without this the first span
        // created inside the task becomes an independent trace root that
        // never joins the block's solve trace. `parent.enter()` installs the
        // caller's tracing+OTel context for the task body (guard held till
        // the future completes; harmless if `parent` is a no-op root).
        let _guard = parent.enter();
        fut.await
    })
    .await
}

/// The DEFAULT escalation port impl — the inline-sim runtime IS the port's own
/// capability lane (pyo3 is fine here; the trait lives pyo3-free in
/// degenbot-workers; the FFI boundary rule is
/// `docs/architecture/worker-fleet.md` §8) and escalated work
/// NEVER occupies the submitting seat (CPU cannot starve I/O). The
/// cold-miss budget ceiling is the runtime's drive capacity (worker count)
/// and is visible at [`EscalationPort::counters`]. A refused escalation is a
/// typed synchronous error, and the caller's span context re-enters the
/// spawned task.
pub(crate) struct SimRuntimeEscalationPort {
    runtime: Arc<tokio::runtime::Runtime>,
    gate: Arc<degenbot_workers::lane::EscalationGate>,
}

/// Signals a test observer once an escalation's permit has retired (or its
/// task panicked); always present, a no-op without an observer.
struct EscalationCompletion {
    done: Option<std::sync::mpsc::Sender<()>>,
}

impl Drop for EscalationCompletion {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            let _ = done.send(());
        }
    }
}

impl SimRuntimeEscalationPort {
    /// Build the port over the sim runtime; the cold-miss budget is the
    /// runtime's worker count (its drive capacity). The cap is WORKER-PARITY
    /// BY DESIGN (each escalation busies a runtime worker, as blocking sims
    /// do) — should escalations become
    /// io-await-heavy enough to sit purely on I/O resources, re-derive this
    /// cap and document the NEW model here; do not let the number drift by
    /// accident.
    pub(crate) fn new(runtime: Arc<tokio::runtime::Runtime>) -> Self {
        let budget = runtime.metrics().num_workers();
        Self {
            runtime,
            gate: degenbot_workers::lane::EscalationGate::new(budget.max(1)),
        }
    }

    fn spawn_escalation(
        &self,
        work: degenbot_workers::lane::EscalationWork,
        done: Option<std::sync::mpsc::Sender<()>>,
    ) -> Result<(), degenbot_workers::lane::EscalationError> {
        // Fail-fast: the cold-miss budget is the escalation capacity
        // ceiling — a refusal is typed and synchronous, never a hang.
        let permit = self.gate.begin()?;
        // Span re-entry: the escalation RE-ENTERS the caller's span —
        // Jaeger continuity survives the port (no orphan roots).
        let parent = tracing::Span::current();
        // FinishOnDrop moves INTO the task: completion, panic and cancel
        // all reclaim the in-flight slot identically (no budget leak), and
        // only work that RUNS TO COMPLETION tallies into `completed`. The
        // completion signal is declared before the permit so unwind drops the
        // permit first and the observer sees the reclamation.
        self.runtime.spawn(async move {
            let completion = EscalationCompletion { done };
            let permit = permit;
            let _guard = parent.enter();
            work.await;
            permit.retire();
            drop(completion);
        });
        Ok(())
    }

    #[cfg(test)]
    fn escalate_with_completion(
        &self,
        work: degenbot_workers::lane::EscalationWork,
    ) -> Result<std::sync::mpsc::Receiver<()>, degenbot_workers::lane::EscalationError> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.spawn_escalation(work, Some(tx))?;
        Ok(rx)
    }
}

impl degenbot_workers::lane::EscalationPort for SimRuntimeEscalationPort {
    fn escalate(
        &self,
        work: degenbot_workers::lane::EscalationWork,
    ) -> Result<(), degenbot_workers::lane::EscalationError> {
        self.spawn_escalation(work, None)
    }

    fn counters(&self) -> degenbot_workers::lane::EscalationCountersSnapshot {
        self.gate.counters()
    }
}

/// Join a sim-task future from a worker seat: the dedicated sim runtime is
/// driven directly. Every caller is a fleet worker seat — plain OS thread, NO
/// ambient runtime, pinned structurally by the fleet wedge test in the
/// engine's fleet-executed solve arms — and sim escalations drive on the
/// injected `EscalationPort`, never an ambient `Handle`. A caller that DOES hold an ambient runtime fails loudly
/// (`block_on` inside a runtime panics) instead of silently
/// `block_in_place`-driving on a CPU seat.
fn join_sim_task<F>(sim_runtime: &tokio::runtime::Runtime, fut: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    sim_runtime.block_on(fut)
}

/// The inline-sim runtime names its threads: the default
/// (`tokio-runtime-worker`) is indistinguishable in thread dumps from every
/// other defaulting pool. The census declares the distinct
/// `degenbot-inline-sim-{n}` pattern; the seq closure mirrors tokio 1.53's
/// per-thread `thread_name_fn` invocation (same mechanism as
/// `degenbot_core::runtime`).
static INLINE_SIM_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn inline_sim_thread_name() -> String {
    format!(
        "degenbot-inline-sim-{}",
        INLINE_SIM_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// The private multi-thread runtime hosting the payload sims.
/// Sized by [`inline_sim_worker_count`], named distinctly, census-registered.
fn build_inline_sim_runtime() -> tokio::runtime::Runtime {
    let workers = inline_sim_worker_count();
    degenbot_core::worker_census::register(degenbot_core::worker_census::WorkerCensusEntry {
        resource: "inline_sim_runtime_workers",
        kind: "tokio multi-thread runtime (inline-sim hook — payload sims; fleet-hosted SimDriver target, ADR-042)",
        count: workers,
        thread_name: "degenbot-inline-sim-{n}",
        sizing: "leftover_worker_budget; override `solve.inline_sim_workers` (env DEGENBOT_INLINE_SIM_WORKERS), refused outside 1..=32 at the load",
        binding: "shared",
    });
    #[expect(clippy::expect_used)]
    // unreachable in production: multi-thread Builder only fails on allocator OOM or invalid config (the load refuses a worker count outside 1..=32, so this is never 0)
    tokio::runtime::Builder::new_multi_thread()
        // Workers exist for SIM PARALLELISM, NOT block_on compensation — the
        // sync sim drive runs on this runtime's BLOCKING pool
        // (`spawn_blocking`, see the sim body), so DB waits never convert a
        // worker and the blocking adds no sizing pressure on this count.
        .worker_threads(workers)
        .thread_name_fn(inline_sim_thread_name)
        .enable_all()
        .build()
        .expect("inline-sim runtime build")
}

/// The inline-sim runtime's worker count: the leftover CPU budget after the
/// solve bins by default (the payload sims are the per-path marginal cost of
/// every solve cycle), overridable via
/// the typed `solve.inline_sim_workers` key (env `DEGENBOT_INLINE_SIM_WORKERS`).
/// The load owns the range — it refuses a value outside 1..=32 and names the
/// key — so this layer sizes the runtime with exactly the count that arrived.
fn inline_sim_worker_count() -> usize {
    // Two-runtime sizing: the sim runtime follows the LEFTOVER
    // of the CPU budget after the solve bins (not raw available
    // parallelism), so sim runtime workers + solve bins never exceed
    // the quota.
    let default = degenbot_core::cpu_budget::leftover_worker_budget();
    // typed schema key `solve.inline_sim_workers`
    // (`DEGENBOT_INLINE_SIM_WORKERS`); the loader owns the env read and the
    // range, so a declared value reaches the runtime as written.
    match ::degenbot_config::holder::config().solve.inline_sim_workers {
        Some(n) => n,
        None => default,
    }
}

impl InlineSimulator for InlineSimHook {
    #[expect(clippy::too_many_lines)]
    fn simulate_path(
        &self,
        req: InlineSimRequest,
    ) -> Result<SimulatedPathResult, InlineSimRefusal> {
        // PathInfo straight off the core — engine-lock-free. The calling
        // cycle holds the engine `Mutex` for its whole duration (the busy
        // loop that owns this worker), so re-entering the engine lock from
        // the worker would self-deadlock (cycle-waits-on-bin,
        // bin-waits-on-cycle). The projection
        //    (build_path_info) needs only a short core read, same class as
        //    the worker clamp's read. Unknown/unresolvable hops degrade to `None`
        //    (the batch entry stays payload-less -> the legacy FFI path).
        let path_info = {
            let core = self
                .bot_state
                .read_at(degenbot_substrate::state_lock::LockSite::Python);
            match degenbot_substrate::path_info::build_path_info(&core, &req.hops) {
                Ok(pi) => pi,
                Err(degenbot_substrate::path_info::PathInfoBuildError::PoolNotRegistered {
                    ..
                }) => return Err(InlineSimRefusal::UnregisteredPool),
                Err(degenbot_substrate::path_info::PathInfoBuildError::UnsupportedHopType {
                    ..
                }) => return Err(InlineSimRefusal::HookRefused),
            }
        };

        // The sim anchor — short core read, dropped before any provider I/O.
        let anchor = {
            let guard = self
                .bot_state
                .read_at(degenbot_substrate::state_lock::LockSite::Python);
            SimAnchorState::snapshot(&guard)
        };

        // The sim path comes from the clamp-committed solve outputs (u128
        // steps; >u128 values are the int-overflow class anyway).
        let to_u128 = |v: &U256| u128::try_from(*v).ok();
        let Some(optimal_input) = to_u128(&req.optimal_input) else {
            return Err(InlineSimRefusal::ProjectionOverflow);
        };
        let consumed: Vec<Option<u128>> = req.consumed_inputs.iter().map(to_u128).collect();
        let outputs: Vec<Option<u128>> = req.hop_outputs.iter().map(to_u128).collect();
        if consumed.iter().any(Option::is_none) || outputs.iter().any(Option::is_none) {
            return Err(InlineSimRefusal::ProjectionOverflow);
        }
        let steps: Vec<SolveStep> = consumed
            .into_iter()
            .zip(outputs)
            .enumerate()
            .map(|(i, (consumed_input, output))| SolveStep {
                output: output.unwrap_or(0),
                consumed_input: consumed_input.unwrap_or(0),
                state_nonce: req.state_nonces.get(i).copied().unwrap_or(0),
            })
            .collect();
        let sim_path = SimulatePath {
            candidate_id: candidate_id(&req),
            optimal_input,
            steps: steps.into_boxed_slice(),
            path_info,
            solve_block: req.sim_block,
        };

        let path_id = req.path_id;
        let hop_count = req.hop_outputs.len();
        let base_fee_next = Self::next_base_fee(&req);
        let provider = Arc::clone(&self.provider);
        let warm_cache = Arc::clone(&self.warm_cache);
        // The cycle-scoped storage memo - one per sim block; sims at a
        // new block recreate it (pre-state differs across heights).
        // On-demand verification arming. A path whose last sim
        // failed re-simulates with the divergence probe armed; fresh paths
        // may sample into a spot-check at DEGENBOT_VERIFY_SPOTCHECK_PERMYRIAD
        // per-ten-thousand (default 0 = off). Armed probes cost no extra RPC
        // - the engine-vs-RPC comparison rides the same storage reads - and
        // only log on a real tracked-field mismatch.
        let reverify = self
            .reverify_armed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&req.path_id);
        let spotcheck = {
            static PERMYRIAD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
            // typed schema key `verify.verify_spotcheck_permyriad`.
            let permyriad = *PERMYRIAD.get_or_init(|| {
                ::degenbot_config::holder::config()
                    .verify
                    .verify_spotcheck_permyriad
            });
            permyriad > 0
                && self
                    .spotcheck_n
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    .is_multiple_of(10_000 / permyriad.min(10_000))
        };
        let verify_divergence = reverify || spotcheck;
        if verify_divergence {
            op_info!(
                domain = sim,
                path_id = req.path_id,
                reason = if reverify { "fail-retry" } else { "spot-check" },
                "divergence probe armed (on-demand verification)"
            );
        }
        let storage_anchor = degenbot_simulation::sim::ReadAnchor::unresolved(req.sim_block);
        let storage_memo = self.memo_for_anchor(storage_anchor);
        let deployment = Arc::clone(&self.deployment);

        // The sim body runs as a task on the dedicated runtime (see the
        // module doc for the thread/runtime matrix). The request is cloned
        // into the task (the outer conversions read the original after).
        let (result, buckets): (Result<Option<SimResult>, String>, FailBuckets) = {
            let req_task = req.clone();
            // capture the caller's span (the worker's entered
            // `degenbot.bundle.simulate`) BEFORE the runtime hop; the helper
            // re-enters it inside the spawned task so `degenbot.simulate.inline`
            // joins the block trace instead of forking an orphan root.
            // The same capture is ALSO the seam span the sim body
            // reuses (see `simulate_path_on_evm_in_span`), so exactly one
            // `degenbot.simulate.inline` span is opened.
            let sim_task_parent = tracing::Span::current();
            let seam_span = tracing::Span::current();
            let sim_future = async move {
                spawn_sim_task(sim_task_parent, async move {
                    // Span parity: the engine-side sim stays
                    // Jaeger-visible via `degenbot.simulate.inline`, nested
                    // under the spawning solve worker's span context (the
                    // span-forwarding helper carries the caller's span across
                    // the `tokio::spawn`). The `degenbot.bundle.simulate` span the
                    // worker already holds is REUSED by the seam body
                    // - one inline sim = two spans, no duplicate.
                    let req = req_task;
                    let inline_span = tracing::info_span!(
                        target: "degenbot::solver",
                        "degenbot.simulate.inline",
                        path_id = req.path_id,
                        sim_block = req.sim_block,
                        hops = req.hops.len(),
                        sim_ok = false,
                    );
                    // The sync sim drive BLOCKS on its cold-miss
                    // path — the evm2 sync DB bridge (`BlockingAsyncDb`)
                    // bridges the async provider via `block_in_place` +
                    // `handle.block_on`
                    // under this multi-thread runtime. That drive runs on
                    // the runtime's BLOCKING pool (`spawn_blocking`), NOT
                    // on the worker: on a blocking-pool thread the internal
                    // `block_in_place` setup collapses to a plain call
                    // (blocking is what that pool exists for), so a DB wait
                    // never converts a worker and the runtime never spawns
                    // mid-block replacement workers. The blocking-pool
                    // thread carries the ambient handle (the pool `enter`s
                    // its runtime), so both the build-time capture and the
                    // drive succeed there; the worker below only awaits.
                    let eval = tokio::task::spawn_blocking(move || {
                        let _sim_span = inline_span.clone().entered();
                        let ctx = SimulateContext {
                            block: SimulationBlock {
                                provider: &provider,
                                base_fee_next,
                                current_block: req.sim_block,
                                based_on: None,
                                block_timestamp: req.block_timestamp,
                                block_priority_fees: None,
                            },
                            deployment: &deployment,
                        };
                        // The capital plan for THIS path: composed before any
                        // EVM state exists, and refused here — naming the asset
                        // — when its storage layout is unverified.
                        let overrides = match ctx
                            .deployment
                            .override_params(std::slice::from_ref(&sim_path))
                        {
                            Ok(overrides) => overrides,
                            Err(error) => {
                                // A planning refusal never reached the EVM, so
                                // there is no sim verdict to report — but the
                                // conversion below turns the bucket record into
                                // the failure payload, and an EMPTY tally has no
                                // record to pop, which silently turned a refusal
                                // into "no result". The refusal gets its own
                                // non-EVM bucket so it survives the conversion.
                                let mut buckets = FailBuckets::new();
                                buckets.record(
                                    candidate_id(&req),
                                    CAPITAL_PLAN_REFUSED_BUCKET,
                                    None,
                                    Bytes::new(),
                                    optimal_input,
                                    outputs_vec(&req),
                                );
                                return (
                                    Err(format!("the probe capital plan was refused: {error}")),
                                    buckets,
                                );
                            }
                        };
                        // The request carries no resolved header identity (its block env
                        // is number-only), so the reads state that height explicitly —
                        // the ingress form, never a fabricated hash. A dispatch fan-out
                        // arrives with its solve anchor instead and pins by hash. The
                        // memo was minted for this exact anchor.
                        if let Some(mut handle) = degenbot_simulation::Evm2BlockSimHandle::build(
                            &provider,
                            base_fee_next,
                            storage_anchor,
                            req.block_timestamp,
                            &overrides,
                            &anchor,
                            &warm_cache,
                            Some(&storage_memo),
                            verify_divergence,
                            None,
                            degenbot_simulation::sim::evm2::jit::shared_runner(),
                        ) {
                            let mut buckets = FailBuckets::new();
                            // The sim body rides the CALLER-HELD
                            // `degenbot.bundle.simulate` span (captured before the
                            // runtime hop below) — the seam must not open a
                            // same-named duplicate nested under this span.
                            let mut session = handle.session();
                            let result = simulate_path_on_evm_in_span(
                                &mut session,
                                &ctx,
                                &sim_path,
                                &mut buckets,
                                &seam_span,
                            )
                            .map_err(|e| format!("{e}"));
                            inline_span.record(
                                "sim_ok",
                                result.as_ref().ok().and_then(|o| o.as_ref()).is_some(),
                            );
                            (result, buckets)
                        } else {
                            // No ambient runtime at build (a blocking-pool thread
                            // always carries the handle — see the module docs) / an
                            // override error:
                            // tally `rpc-failed` (mirrors the FFI build-failure arm).
                            let mut buckets = FailBuckets::new();
                            buckets.record(
                                candidate_id(&req),
                                "rpc-failed",
                                None,
                                Bytes::new(),
                                optimal_input,
                                outputs_vec(&req),
                            );
                            (Ok(None), buckets)
                        }
                    })
                    .await;
                    match eval {
                        Ok(eval) => eval,
                        Err(e) => {
                            // The blocking sim section PANICKED — re-raise the
                            // payload through the outer task so the join
                            // conversion below records `exception` exactly as
                            // a synchronous sim panic would (same JoinError →
                            // same bucket + Err string).
                            std::panic::resume_unwind(e.into_panic())
                        }
                    }
                })
                .await
                .unwrap_or_else(|e| {
                    // The sim task panicked — the FFI fan-out's exception class.
                    let mut buckets = FailBuckets::new();
                    buckets.record(
                        candidate_id(&req),
                        "exception",
                        None,
                        Bytes::new(),
                        optimal_input,
                        outputs_vec(&req),
                    );
                    (Err(format!("{e}")), buckets)
                })
            };
            join_sim_task(&self.sim_runtime, sim_future)
        };

        // Convert: Ok(Some) → success payload; Ok(None)/Err → failure payload
        // through the buckets (one record — single path).
        let task_excepted = result.is_err();
        if let Ok(Some(sim)) = result {
            Ok(Self::payload_from_sim(path_id, &sim))
        } else {
            {
                let mut failures = buckets.into_failures();
                // Arm the path's next sim with the divergence probe only
                // when the failure could mean corrupt pool state. An
                // economic failure (the path executed and merely paid less
                // than hoped) proves the state was right; an orchestration
                // failure is local. Neither arms. The set is flood-guarded
                // (cleared beyond 1024 arms).
                let state_suspect = should_reverify(
                    task_excepted,
                    failures.last().map(|f| f.revert_data.as_ref()),
                );
                if state_suspect {
                    let mut arm = self
                        .reverify_armed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if arm.len() >= 1024 {
                        arm.clear();
                    }
                    arm.insert(path_id);
                }
                let Some(f) = failures.pop() else {
                    return Err(InlineSimRefusal::HookRefused);
                };
                Ok(SimulatedPathResult {
                    path_id,
                    gross_profit: U256::ZERO,
                    net_profit: U256::ZERO,
                    gas_used: 0,
                    priority_fee: 0,
                    base_fee_next: 0,
                    execute_calldata: Vec::new(),
                    access_list: None,
                    // The sim's own capture rides the failure payload — the
                    // ACTUAL half of the expected-vs-actual comparison the
                    // trap exists to capture.
                    captured_swaps: captured_swap_rows(&f.captured_swaps),
                    hop_count,
                    failure: Some(inline_failure_from_sim(&f)),
                })
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────
// ADR-090 H3: the finalist re-quote tier
// ──────────────────────────────────────────────────────────────────────────

/// Price one hooked V4 leg on an anchor-pinned scratch EVM — the blocking
/// body the tier drives on the hook's own runtime.
///
/// The DB is the chain's, not `BotState`'s: the tier is handed one
/// [`LegQuoteRequest`] — the anchor and the leg — and nothing in it reaches
/// engine state. A Quoter leg only needs the anchor's own storage, and the
/// layered `CacheDB` IS the per-anchor memo — a second quote at the same anchor
/// reads no slot twice.
#[expect(clippy::too_many_lines)]
fn quote_leg_at_anchor(
    provider: &AlloyProvider,
    warm_cache: &Arc<RwLock<WarmCodeCacheInner>>,
    memo: &Arc<degenbot_simulation::StorageMemo>,
    anchor: HookedLegAnchor,
    leg: &HookedLeg,
) -> HookedLegAnswer {
    let read_anchor = degenbot_simulation::sim::ReadAnchor::unresolved(anchor.block);
    let counter = Arc::new(degenbot_simulation::sim::frame_replay::FrameRpcCounter::default());
    let Some(blocking) = degenbot_simulation::sim::evm2::blocking_async_db::BlockingAsyncDb::new(
        degenbot_simulation::sim::evm2::alloy_async_db::AlloyAsyncDb::new(provider, read_anchor),
    ) else {
        // No runtime to drive the anchor's DB on this thread: no tier answer
        // (never a pool fact).
        return HookedLegAnswer::Unavailable;
    };
    let cold = degenbot_simulation::sim::evm2::frame_replay::Evm2CountingFrameDb::new(
        blocking,
        Arc::clone(&counter),
    );
    // The anchor's own storage memo ahead of the RPC leaf (ADR-090): the
    // anchor's earlier reads — the anchor's inline sims' and previous re-quotes'
    // — serve this quote, and a miss is recorded for the next one. Values are
    // the node's answers at `read_anchor`; nothing is cached across anchors
    // (the memo retires when the anchor moves), and a mismatched pairing is
    // refused by the layer itself.
    let memoized = match degenbot_simulation::sim::evm2::memoized_storage::MemoizedStorage::new(
        cold,
        Arc::clone(memo),
        read_anchor,
    ) {
        Ok(memoized) => memoized,
        Err(error) => {
            op_info!(
                domain = sim,
                block = anchor.block,
                error = %error,
                "storage memo anchor mismatch — no exact quote"
            );
            return HookedLegAnswer::Unavailable;
        }
    };
    let warm = degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCache::with_owner(
        Arc::clone(warm_cache),
        read_anchor,
        memoized,
    );
    let mut ext = ::evm2::evm::CacheDB::new(::evm2::evm::Db::new(warm));
    // The quote frame's caller is the null account (`V4QuoterConfig::default`,
    // which this tier always builds): a constant, immutable row — nonce 0, no
    // code, no balance. Seeding it in the scratch keeps the frame's `basic`
    // call off the RPC leaf; the warm code cache deliberately never caches EOA
    // rows, so this was the one account read every re-quote still paid. A
    // quoter configured with a real caller would have to seed that row instead.
    ext.insert_account_info(
        &alloy::primitives::Address::ZERO,
        ::evm2::evm::AccountInfo::default(),
    );
    let mut scratch = degenbot_simulation::sim::evm2::frame_replay::Evm2ScratchEvm::with_counter(
        ext,
        degenbot_simulation::sim::frame_replay::ScratchBlock {
            number: anchor.block,
            timestamp: anchor.timestamp,
            base_fee_next: anchor.base_fee,
        },
        counter,
    )
    .with_jit(degenbot_simulation::sim::evm2::jit::shared_runner());
    // The learned per-hook slot sets ride the shared warm cache (ADR-090 H2):
    // a quote teaches its hook's touched set, and the anchor's prefetch joins
    // it next time. Values are never cached across anchors — the scratch is
    // the anchor.
    let mut quoter = match warm_cache.read().hook_slots() {
        Some(store) => degenbot_simulation::V4BlackBoxQuoter::default().with_hook_slots(store),
        None => degenbot_simulation::V4BlackBoxQuoter::default(),
    };
    let v4_leg = degenbot_simulation::V4Leg::canonical(leg.pool_key.clone(), leg.zero_for_one);
    match quoter.quote(&mut scratch, &v4_leg, leg.amount_in) {
        // Both halves ride out: the amount the clamp commits, and the frame's
        // gas the admission floor charges in place of the hookless V4 row. The
        // frame is the same one `docs/gas-estimation.md` fit that row on, so
        // `gas_used` (not the quoter's diagnostic `gasEstimate` word) is the
        // commensurable figure.
        Ok(quote) => {
            // F2: a pool whose charge its HOOK carries also gets a twin frame —
            // the same walk with the hook neutered — so the search tier can rank
            // this pool at what it actually charges (or exclude the direction
            // the chain refuses). One extra black-box frame per such leg, on top
            // of the re-quote ADR-090 already takes; the scratch's read cache is
            // the anchor's memo, so the twin's reads are mostly warm.
            let hook_fee = if degenbot_pools::charge_is_hook_carried(&leg.pool_key) {
                match quoter.measure_hook_fee(
                    &mut scratch,
                    &v4_leg,
                    leg.amount_in,
                    quote.amount_out,
                ) {
                    Ok(Some(measured)) => Some(degenbot_pools::HookFeeReading::Measured {
                        pips: measured.pips,
                    }),
                    // No fact: nothing to take a ratio against (a thin walk).
                    Ok(None) => None,
                    Err(err) => {
                        op_info!(
                            domain = sim,
                            block = anchor.block,
                            hooks = %leg.pool_key.hooks,
                            zero_for_one = leg.zero_for_one,
                            error = %err,
                            "hook-charge twin refused — no charge fact this anchor"
                        );
                        None
                    }
                }
            } else {
                None
            };
            HookedLegAnswer::Exact(HookedLegQuote {
                amount_out: quote.amount_out,
                gas: quote.gas_used,
                hook_fee,
            })
        }
        // A chain revert is an execution refusal: reject this candidate and
        // record the direction. Transport, frame, and availability failures
        // remain fail-soft because they say nothing about executability.
        Err(err) => {
            let refused = matches!(
                err,
                degenbot_simulation::sim::evm2::v4_black_box::V4QuoteError::Reverted { .. }
            );
            op_info!(
                domain = sim,
                block = anchor.block,
                hooks = %leg.pool_key.hooks,
                zero_for_one = leg.zero_for_one,
                error = %err,
                refused,
                "hooked leg re-quote did not produce an exact figure"
            );
            if refused {
                HookedLegAnswer::Refused
            } else {
                HookedLegAnswer::Unavailable
            }
        }
    }
}

/// Drive an awaitable leg quote to completion on the hook's OWN runtime from a
/// SYNCHRONOUS call site — whatever runtime the caller happens to sit in.
///
/// [`HookedLegReQuote`] is a sync seam: the clamp drives it from fleet worker
/// seats (plain OS threads) and from the detached-merge sidecar, and a
/// Python-driven cycle can reach it from a task on the ambient runtime. Neither
/// `Runtime::block_on` (which panics inside ANY runtime context — "cannot start
/// a runtime from within a runtime") nor `block_in_place` (multi-thread hosts
/// only) is a runtime-agnostic driver, and branching on `Handle::try_current()`
/// instead makes the CALLER's thread decide whether the leg is priced at all —
/// a leg's exactness may not depend on who asked.
///
/// This edge instead spawns the quote onto `runtime` — spawning onto a runtime
/// is legal from any thread, inside or outside another runtime — and waits for
/// its answer on a plain channel. Only the calling thread parks, which is what
/// a sync edge is; nothing is driven nested, no ambient handle is consulted,
/// and the caller's runtime flavor cannot reach the quote. `None` = the quote
/// task unwound (or the runtime shut down), so there is no answer to report.
fn drive_sim_quote<F>(runtime: &tokio::runtime::Runtime, quote: F) -> Option<HookedLegAnswer>
where
    F: Future<Output = HookedLegAnswer> + Send + 'static,
{
    let (answers, answer_rx) = std::sync::mpsc::channel();
    // The caller's span (the merge's cycle span) does not survive the runtime
    // hop on its own: tokio carries task context, never the tracing
    // thread-local — re-enter it so a quote's diagnostics join the caller's
    // trace instead of forking an orphan root.
    let parent = tracing::Span::current();
    runtime.spawn(async move {
        let _guard = parent.enter();
        let answer = quote.await;
        // The only way this send fails is the receiver already gone, and the
        // only way the receiver sees `Err` is this task unwinding before it
        // sends: one drop, one meaning.
        let _ = answers.send(answer);
    });
    answer_rx.recv().ok()
}

impl HookedLegReQuote for InlineSimHook {
    fn requote_leg(&self, request: LegQuoteRequest<'_>) -> HookedLegAnswer {
        let anchor = request.anchor();
        let provider = Arc::clone(&self.provider);
        let warm_cache = Arc::clone(&self.warm_cache);
        let memo = self.memo_for_anchor(degenbot_simulation::sim::ReadAnchor::unresolved(
            anchor.block,
        ));
        let leg = request.leg().clone();
        // The sync quote BLOCKS on the anchor-pinned DB (the evm2 sync DB
        // bridge, `BlockingAsyncDb`, bridges the async provider via
        // `block_in_place`), so it runs on the runtime's BLOCKING pool — the
        // same thread/runtime matrix `simulate_path` documents. Being polled by
        // this runtime's worker is what installs the ambient handle
        // `BlockingAsyncDb::new` captures; the quote itself reads no engine
        // state (the [`LegQuoteRequest`] it prices from carries none).
        let quote = async move {
            match tokio::task::spawn_blocking(move || {
                quote_leg_at_anchor(&provider, &warm_cache, &memo, anchor, &leg)
            })
            .await
            {
                Ok(answer) => answer,
                Err(join) => {
                    // A panicking quote frame is a local failure, not a pool
                    // fact: the leg keeps its approximation (ADR-090 fail-soft).
                    op_info!(
                        domain = sim,
                        block = anchor.block,
                        error = %join,
                        "hooked leg re-quote task failed — no exact figure"
                    );
                    HookedLegAnswer::Unavailable
                }
            }
        };
        drive_sim_quote(&self.sim_runtime, quote).unwrap_or_else(|| {
            op_info!(
                domain = sim,
                block = anchor.block,
                "hooked leg re-quote task did not answer — no exact figure"
            );
            HookedLegAnswer::Unavailable
        })
    }
}
#[cfg(test)]
#[expect(clippy::expect_used)] // census/name assertions follow the repo's loud-assert test style
mod tests {
    use std::sync::Arc;

    // The trait resolves the port methods (escalate/counters) in tests.
    use degenbot_workers::lane::EscalationPort as _;

    #[test]
    fn should_reverify_arms_only_on_state_suspect_failures() {
        use alloy::primitives::Bytes;
        // economic failure: executed, merely unprofitable — state was right
        assert!(!super::should_reverify(false, Some(&Bytes::new())));
        // no failure record and a clean task outcome: nothing to suspect
        assert!(!super::should_reverify(false, None));
        // a revert is state-suspect
        assert!(super::should_reverify(
            false,
            Some(&Bytes::from_static(&[0x08, 0xc3, 0x79, 0xa0]))
        ));
        // an excepting sim task is state-suspect even with no revert data
        assert!(super::should_reverify(true, None));
    }

    /// The engine → payload failure mapping is field-for-field: a failure the
    /// engine attributed a frame and a typed deficit to reaches the payload with
    /// them attached. Dropping either here would leave every downstream record
    /// reporting the attribution as absent, with no test able to tell the
    /// difference from a failure that had none.
    #[test]
    fn inline_failure_from_sim_copies_every_engine_field() {
        use alloy::primitives::Bytes;
        use degenbot_arbitrage::{CapturedSwap, RevertingFrame, SimFailure};
        use degenbot_execution::{CandidateId, DeploymentId, ZeroCapitalDeficit};

        let frame = RevertingFrame {
            depth: 2,
            target: degenbot_core::address_utils::parse_address(
                "0x2222222222222222222222222222222222222222",
            )
            .expect("valid fixture address"),
            selector: [0xca, 0xfe, 0xba, 0xbe],
            pool_id: None,
            revert_data: Bytes::from_static(&[0xca, 0xfe, 0xba, 0xbe]),
            label: "unknown:0xcafebabe".to_string(),
            outcome_kind: "revert",
            gas_used: 42,
        };
        let deficit = ZeroCapitalDeficit {
            asset: degenbot_core::address_utils::parse_address(
                "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
            )
            .expect("valid fixture address"),
            required: 1_000,
            available: 250,
        };
        let failure = SimFailure {
            candidate_id: CandidateId::new(7, DeploymentId::new(1)),
            bucket: "insolvent-zero-capital".to_string(),
            fail_index: Some(1),
            revert_data: Bytes::from_static(&[0xca, 0xfe, 0xba, 0xbe]),
            reverting_frame: Some(frame.clone()),
            captured_swaps: Vec::<CapturedSwap>::new(),
            log_hook_firings: Some(3),
            reverted_swaps: None,
            optimal_input: Some(1_000),
            hop_outputs: Some(vec![990]),
            call_trace: None,
            zero_capital: Some(deficit),
        };

        let payload = super::inline_failure_from_sim(&failure);

        assert_eq!(payload.fail_index, failure.fail_index);
        assert_eq!(payload.revert_data, failure.revert_data.to_vec());
        assert_eq!(payload.bucket, failure.bucket);
        // The capture diagnostics ride the mirror: the fixture STATES a hook
        // count, so a mirror that dropped it (with the reverted set and the
        // trace) would leave the failure dump reasoning from absent evidence.
        assert_eq!(
            payload.log_hook_firings,
            Some(3),
            "the capture's hook-firing count rides the payload"
        );
        assert_eq!(
            payload.reverted_swaps, None,
            "the seam capture classifies no frames, so the reverted set stays absent"
        );
        assert_eq!(
            payload.call_trace, None,
            "the seam capture keeps no trace, so the trace stays absent"
        );
        let mirrored = payload
            .reverting_frame
            .expect("the attributed frame rides the payload, never None");
        assert_eq!(mirrored.depth, frame.depth);
        assert_eq!(mirrored.target, frame.target);
        assert_eq!(mirrored.selector, frame.selector);
        assert_eq!(mirrored.pool_id, frame.pool_id);
        assert_eq!(mirrored.revert_data, frame.revert_data.to_vec());
        assert_eq!(mirrored.label, frame.label);
        assert_eq!(mirrored.outcome_kind, frame.outcome_kind);
        assert_eq!(mirrored.gas_used, frame.gas_used);
        let mirrored_deficit = payload
            .zero_capital
            .expect("the typed deficit rides the payload, never None");
        assert_eq!(mirrored_deficit, deficit);
        // The two fields this mirror does not carry (a capture's figures) are
        // the ROW's, not the failure's — nothing here fabricates them.
        assert_eq!(failure.captured_swaps.len(), 0);
    }

    /// The failure payload carries the sim's captured swap events through the
    /// ONE conversion both payload arms use: a failed sim's dump then has the
    /// ACTUAL amounts beside the request's expected ones.
    #[test]
    fn captured_swap_rows_maps_every_field_of_the_sim_capture() {
        use degenbot_arbitrage::CapturedSwap;

        let swap = CapturedSwap {
            emitter: degenbot_core::address_utils::parse_address(
                "0x1111111111111111111111111111111111111111",
            )
            .expect("valid fixture address"),
            family: super::SwapFamily::V3,
            amount0: alloy::primitives::I256::try_from(-1_000_i128).expect("fits i256"),
            amount1: alloy::primitives::I256::try_from(997_i128).expect("fits i256"),
            state: degenbot_simulation::PostSwapState::Concentrated(
                degenbot_simulation::PostSwapScalars {
                    sqrt_price_x96: super::U256::from(12_345_u64),
                    liquidity: super::U256::from(7_u64),
                    tick: -7,
                },
            ),
        };
        let rows = super::captured_swap_rows(std::slice::from_ref(&swap));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].family, super::InlineSwapFamily::V3);
        assert_eq!(rows[0].emitter, swap.emitter);
        assert_eq!(rows[0].amount0, swap.amount0);
        assert_eq!(rows[0].amount1, swap.amount1);
        assert_eq!(
            rows[0].state,
            degenbot_bot::arb_engine::CapturedSwapState::Concentrated(
                degenbot_bot::arb_engine::CapturedSwapScalars {
                    sqrt_price_x96: super::U256::from(12_345_u64),
                    liquidity: super::U256::from(7_u64),
                    tick: -7,
                },
            )
        );
        // An empty capture stays empty (the no-op shape's evidence).
        assert_eq!(
            super::captured_swap_rows(&[]),
            [] as [degenbot_bot::arb_engine::CapturedSwapRow; 0]
        );
    }

    // The override parsing matrix lives in degenbot-config's precedence
    // tests (the loader owns the env read). This pins the production
    // default only: with no override, the count follows the leftover CPU
    // budget, NOT raw available_parallelism.
    #[test]
    fn inline_sim_worker_count_defaults_to_leftover_budget() {
        let default = degenbot_core::cpu_budget::leftover_worker_budget();
        assert_eq!(super::inline_sim_worker_count(), default);
    }

    /// The DEFAULT escalation port enforces the cold-miss
    /// budget fail-fast (typed `ColdMissBudgetExceeded`, visible on the
    /// gauge surface) and retired escalations re-free capacity.
    #[test]
    fn inline_sim_escalation_port_enforces_the_cold_miss_budget_fail_fast() {
        let port =
            super::SimRuntimeEscalationPort::new(Arc::new(super::build_inline_sim_runtime()));
        // Park `budget` escalations on the lane; they hold the whole
        // capacity (the worker count).
        let (release1, parked1) = tokio::sync::oneshot::channel::<()>();
        let (release2, parked2) = tokio::sync::oneshot::channel::<()>();
        let done1 = port
            .escalate_with_completion(Box::pin(async move {
                let _ = parked1.await;
            }))
            .expect("first escalation within budget");
        let done2 = port
            .escalate_with_completion(Box::pin(async move {
                let _ = parked2.await;
            }))
            .expect("second escalation within budget");
        let refused = port
            .escalate(Box::pin(std::future::ready(())))
            .expect_err("the cold-miss budget must refuse SYNCHRONOUSLY, not hang");
        assert_eq!(
            refused,
            degenbot_workers::lane::EscalationError::ColdMissBudgetExceeded
        );
        assert_eq!(
            port.counters().budget_exceeded,
            1,
            "the refusal must be visible on the gauge surface"
        );
        release1.send(()).expect("first parked escalation releases");
        release2
            .send(())
            .expect("second parked escalation releases");
        done1.recv().expect("first parked escalation retires");
        done2.recv().expect("second parked escalation retires");
        assert_eq!(
            port.counters().in_flight,
            0,
            "the completion signal lands after the permit retires"
        );
        port.escalate(Box::pin(std::future::ready(())))
            .expect("completed escalations re-free capacity");
    }

    /// An escalated future (reth `IncCounterOnDrop`) that
    /// PANICS must NOT leak its admission slot — finish-on-drop covers
    /// completion, panic and cancel identically; a leaked slot is a budget
    /// leak into permanent hard-refusal (the raddest fail-fast failure
    /// mode). Cancel-before-completion is pinned at the same invariant (a
    /// dropped permit reclaims; a cancelled escalation is never counted
    /// completed).
    #[test]
    fn a_panicking_escalation_does_not_leak_the_in_flight_slot() {
        let port =
            super::SimRuntimeEscalationPort::new(Arc::new(super::build_inline_sim_runtime()));
        let done = port
            .escalate_with_completion(Box::pin(async {
                // The panic IS the fixture's signal (the slot must reclaim on
                // panic exactly as on completion).
                #[expect(
                    clippy::panic,
                    reason = "panicking escalated work is the reclaimed-slot contract under test"
                )]
                {
                    panic!("cold-miss escalation panics mid-work");
                }
            }))
            .expect("escalation admitted");
        done.recv()
            .expect("the panicking escalation retires after its permit drops");
        // The admission must be RECLAIMED whether the work panicked,
        // completed or was cancelled: in_flight returns to 0 with no other
        // signal, and a subsequent escalation succeeds.
        assert_eq!(
            port.counters().in_flight,
            0,
            "the panicking escalation leaked the in-flight slot"
        );
        port.escalate(Box::pin(std::future::ready(())))
            .expect("a leaked slot must NOT hard-refuse subsequent escalations");
    }

    /// The inline-sim runtime's workers must carry the
    /// DISTINCT census thread name — never the shared
    /// `tokio-runtime-worker` default that made thread dumps
    /// unattributable when both runtimes overlapped.
    #[test]
    fn inline_sim_runtime_workers_carry_the_census_thread_name() {
        let rt = super::build_inline_sim_runtime();
        let name = rt.block_on(async {
            tokio::spawn(async move { std::thread::current().name().map(str::to_owned) })
                .await
                .expect("worker spawn")
        });
        let name = name.expect("worker thread name");
        assert!(
            name.starts_with("degenbot-inline-sim-"),
            "inline-sim worker must be census-named, got {name}"
        );
        // And the self-registration agrees with the built runtime.
        let row = degenbot_core::worker_census::snapshot()
            .into_iter()
            .find(|e| e.resource == "inline_sim_runtime_workers")
            .expect("inline-sim runtime must self-register in the census");
        assert_eq!(row.count, rt.metrics().num_workers());
        assert_eq!(row.thread_name, "degenbot-inline-sim-{n}");
    }

    /// The re-quote driving edge is runtime-agnostic: THE SAME quote answers
    /// identically from a plain std thread, from a task on a current-thread
    /// runtime, and from a task on a multi-thread runtime.
    ///
    /// This is the exactness invariant: a hooked leg's price may not depend on
    /// the thread that asks for it, because the clamp is reachable from fleet
    /// worker seats, from the detached-merge sidecar, AND from a task on the
    /// driver's ambient runtime. Both in-runtime arms assert the ambient runtime
    /// really is present, so neither can pass by drifting back off-runtime.
    #[test]
    fn a_driven_leg_quote_answers_identically_on_every_caller_runtime_flavor() {
        use degenbot_bot::arb_engine::{HookedLegAnswer, HookedLegQuote};

        let sim_runtime = super::build_inline_sim_runtime();
        // Both halves of the figure the clamp and the admission floor consume,
        // plus a measured hook-carried charge: every field must survive the hop.
        let answer = HookedLegAnswer::Exact(HookedLegQuote {
            amount_out: super::U256::from(1_234_567_u64),
            gas: 184_500,
            hook_fee: Some(degenbot_pools::HookFeeReading::Measured { pips: 3_000 }),
        });
        let quote = || async move { answer };

        // 1. A plain std thread — the fleet worker seat and the merge sidecar.
        let off_runtime = super::drive_sim_quote(&sim_runtime, quote()).expect("std-thread drive");

        // 2. Inside a CURRENT-THREAD runtime: `block_on` on a second runtime
        //    panics there, and `block_in_place` does not exist at all.
        let current = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let inside_current = current
            .block_on(async {
                assert!(
                    tokio::runtime::Handle::try_current().is_ok(),
                    "the current-thread runtime must be ambient for this arm to mean anything"
                );
                super::drive_sim_quote(&sim_runtime, quote())
            })
            .expect("current-thread-runtime drive");

        // 3. Inside a MULTI-THREAD runtime — the driver's ambient runtime.
        let multi = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("multi-thread runtime");
        let inside_multi = multi
            .block_on(async {
                assert!(
                    tokio::runtime::Handle::try_current().is_ok(),
                    "the multi-thread runtime must be ambient for this arm to mean anything"
                );
                super::drive_sim_quote(&sim_runtime, quote())
            })
            .expect("multi-thread-runtime drive");

        assert_eq!(off_runtime, answer);
        assert_eq!(
            inside_current, off_runtime,
            "a current-thread caller must price the leg exactly like a std thread"
        );
        assert_eq!(
            inside_multi, off_runtime,
            "a multi-thread caller must price the leg exactly like a std thread"
        );
    }

    /// The typed answer classes cross the hop untouched: a chain REFUSAL stays
    /// `Refused` (a pool fact the search tier records) and a tier with no fact
    /// stays `Unavailable` — never the other way around, and never a
    /// caller-context-shaped `Unavailable` for a leg that can be priced.
    #[test]
    fn the_driving_edge_preserves_every_typed_answer_class() {
        use degenbot_bot::arb_engine::HookedLegAnswer;

        let sim_runtime = super::build_inline_sim_runtime();
        for answer in [HookedLegAnswer::Refused, HookedLegAnswer::Unavailable] {
            let driven = super::drive_sim_quote(&sim_runtime, async move { answer })
                .expect("typed answer crosses the runtime hop");
            assert_eq!(driven, answer);
        }
    }

    /// An unwinding quote answers NOTHING — never a hang, and never a fabricated
    /// pool fact: the caller's fail-soft branch decides the leg's stage.
    #[test]
    fn an_unwinding_quote_answers_nothing() {
        let sim_runtime = super::build_inline_sim_runtime();
        let driven = super::drive_sim_quote(&sim_runtime, async {
            // The unwind IS the fixture's signal (the edge must report no
            // answer, not hang and not invent one).
            #[expect(
                clippy::panic,
                reason = "an unwinding quote task is the no-answer contract under test"
            )]
            {
                panic!("quote body unwinds");
            }
        });
        assert!(
            driven.is_none(),
            "an unwound quote task must answer nothing, got {driven:?}"
        );
    }
}

// The spawned sim task must JOIN the caller's trace, not fork a new root:
// the `degenbot.simulate.inline` span created inside `spawn_sim_task` must
// carry the calling span's trace/parent.
#[cfg(all(test, feature = "otel", not(target_arch = "wasm32")))]
#[expect(clippy::expect_used)] // otel tests assert loudly per telemetry.rs otel_tests
mod spawn_span_parent_tests {
    use std::sync::Arc;

    use degenbot_bot::otel;
    use degenbot_workers::lane::EscalationPort as _;
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use tracing_subscriber::layer::SubscriberExt;

    /// Install the process-wide subscriber, or report that another test owns
    /// the slot. `set_global_default` is once-per-process and `cargo test` runs
    /// these tests in parallel (the `python_log_layer` capture test wants the
    /// same slot), so the loser must skip rather than panic.
    fn install_global_or_skip(
        subscriber: impl tracing::Subscriber + Send + Sync + 'static,
    ) -> bool {
        tracing::subscriber::set_global_default(subscriber).is_ok()
    }

    #[test]
    fn sim_task_span_parents_under_the_caller_span() {
        let exporter = InMemorySpanExporter::default();
        let (provider, tracer) = otel::provider_with_exporter(exporter.clone());
        let subscriber = tracing_subscriber::registry().with(otel::layer(tracer));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test sim runtime");

        // Cross-thread spans need the GLOBAL slot (repo convention, see the
        // block_pump header-span test: with_default is thread-local and the
        // spawned task runs on a runtime worker thread). This crate's test
        // binary installs it at most once.
        if !install_global_or_skip(subscriber) {
            // Another test in this binary holds the process-wide global
            // subscriber slot, so this test capture was never installed and
            // any assertion below would read another test buffer. Each test
            // is verified in isolation: `cargo test -p degenbot_rs --lib
            // simulation::inline_hook`.
            return;
        }

        // Scope the solve span so it ENDS before the flush (an exporter only
        // receives closed spans).
        {
            let solve = tracing::info_span!("degenbot.arb.solve", block.number = 9u64);
            let _guard = solve.enter();
            let parent = tracing::Span::current();

            // The spawned task creates a span exactly like the inline-hook sim
            // body does; it must JOIN the solve trace.
            let verdict = rt.block_on(super::spawn_sim_task(parent, async {
                let sim = tracing::info_span!("degenbot.simulate.inline", path_id = 5u64);
                let _enter = sim.enter();
                42u8
            }));
            assert_eq!(verdict.expect("join"), 42);
        }; // solve span ends here (guard drop) - before the flush

        provider.force_flush().expect("flush");
        let spans = exporter.get_finished_spans().expect("spans");
        let solve = spans
            .iter()
            .find(|sp| sp.name.as_ref() == "degenbot.arb.solve")
            .expect("caller span must be exported");
        let inline = spans
            .iter()
            .find(|sp| sp.name.as_ref() == "degenbot.simulate.inline")
            .expect("sim span must be exported");
        assert_eq!(
            inline.span_context.trace_id(),
            solve.span_context.trace_id(),
            "sim span must JOIN the caller's trace (no orphan root)"
        );
        assert_eq!(
            inline.parent_span_id,
            solve.span_context.span_id(),
            "sim span must parent under the calling span"
        );
    }

    /// Escalations RE-ENTER the caller's span through the port — Jaeger
    /// continuity survives the port (no orphan roots).
    #[test]
    fn escalations_reenter_the_caller_span_through_the_port() {
        let exporter = InMemorySpanExporter::default();
        let (provider, tracer) = otel::provider_with_exporter(exporter.clone());
        let subscriber = tracing_subscriber::registry().with(otel::layer(tracer));
        let port = super::SimRuntimeEscalationPort::new(Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("test escalation runtime"),
        ));
        let done: Arc<std::sync::atomic::AtomicU64> = Arc::default();

        if !install_global_or_skip(subscriber) {
            // Another test in this binary holds the process-wide global
            // subscriber slot, so this test capture was never installed and
            // any assertion below would read another test buffer. Each test
            // is verified in isolation: `cargo test -p degenbot_rs --lib
            // simulation::inline_hook`.
            return;
        }

        {
            let solve = tracing::info_span!("degenbot.arb.solve", block.number = 3u64);
            let _guard = solve.enter();
            let done = Arc::clone(&done);
            port.escalate(Box::pin(async move {
                let child = tracing::info_span!("degenbot.simulate.escalation", path_id = 7u64);
                let _enter = child.enter();
                done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }))
            .expect("escalation within budget");
        } // solve span ends before the flush

        // Wait for the escalated work to run (its span closed) then flush.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while done.load(std::sync::atomic::Ordering::Relaxed) < 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "escalated work never ran in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        provider.force_flush().expect("flush");
        let spans = exporter.get_finished_spans().expect("spans");
        let solve = spans
            .iter()
            .find(|sp| sp.name.as_ref() == "degenbot.arb.solve")
            .expect("caller span must be exported");
        let child = spans
            .iter()
            .find(|sp| sp.name.as_ref() == "degenbot.simulate.escalation")
            .expect("escalated span must be exported");
        assert_eq!(
            child.span_context.trace_id(),
            solve.span_context.trace_id(),
            "the escalated span must JOIN the caller's trace (no orphan root)"
        );
        assert_eq!(
            child.parent_span_id,
            solve.span_context.span_id(),
            "the escalated span must parent under the calling span"
        );
    }
}
