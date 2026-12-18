//! `BatchExecutor` — the `PyO3` seam over the core batch executor
//! (`degenbot-batch-executor`, ADR-032 naming: the pyclasses carry the core
//! names, no `Py` prefix).
//!
//! The driver (the settlement cockpit) constructs ONE executor per session
//! with resolved policy values — the in-flight cap as a plain count, the
//! thin-margin floor, the relay posture (the `SubmissionTarget` + the
//! broadcast fan-out), the dry-run/inject guards — and the session consumer
//! (`crate::simulation::session`) drives it: the consumer derives each batch's
//! work, enqueues it, and owns the loud-abort rule and the teardown. The driver
//! drains the Batch outcome records via `next_outcome` (the display fold lives
//! in the driver). There is no enqueue door on this seam: a caller that could
//! enqueue a batch could own consumption again.
//!
//! NO Python closures on the hot path: the two
//! production leaves are the core's own `EngineLeaves`, and the path resolver
//! is the engine stage surface itself (GIL-free), so no cell of the pipeline
//! re-enters Python.
//!
//! Path resolution: the core's `PathResolver` is the engine's stage projection
//! ([`EngineResolver`]), read GIL-free by the assembly stage — a payload row's
//! resolve miss is the assembly's loud-abort arm (a payload row is engine-born),
//! and a RAW-row miss is the typed `SkipResolveMiss` skip.
//!
//! # GIL discipline (ADR-005)
//!
//! Construction is GIL-held (arg extraction). The leaves release the GIL for
//! the whole sim/submit pipeline (the core's future body never touches Python);
//! `next_outcome` releases it across the drain await.
//!
//! The `use_v4_batch` encode axis defaults `false` — no driver config key
//! declares it yet.

use std::sync::Arc;

use crate::bot::engine::PyArbEngine;
use crate::prelude::*;
use crate::rpc::async_provider::PyAsyncAlloyProvider;
use crate::simulation::deployment::{registry_error_to_py, PySimulationDeployment};
use crate::simulation::identity::{candidate_id_to_dict, PyCandidateId};
use crate::simulation::render::{path_info_to_py_dict, sim_failure_to_dict};
use crate::submission::dispatcher::PyDispatcher;
use crate::submission::signer::PyTxSigner;
use crate::submission::submit::{settlement_lane_error, skip_reason_to_py, PyReceiptProbe};
use degenbot_batch_executor::record::{
    FailureDetail, FailureKind, SimReceipt, SimulateVerdict, SubmitVerdict,
};
use degenbot_batch_executor::{
    BatchExecutor, BatchOutcome, BatchOutcomeSet, ExecutorConfig, ExecutorRuntime, PathResolver,
};
use degenbot_bot::arb_engine::EngineStages;
use degenbot_execution::PathInfo;
use degenbot_submission::{PathSuppression, SubmissionTarget};
use pyo3::types::{PyDict, PyList};

/// The session's apply-time BAL relevance: the union of every REGISTERED path's
/// addresses and the settlement deployment's identities.
///
/// The two halves live on different owners and meet here, which is why the
/// adapter is the shell's: the paths come from the engine's path registry
/// ([`EngineStages::session_relevance`] hands up one coherent `(revision, paths)`
/// pair) and the settlement identities come from the deployment composition
/// ([`PySimulateContext::binding`], the same built-in deployment the batch
/// executor runs). The BAL pipeline derives the address set from them once per
/// registry revision — never per head — so this adapter projects and nothing
/// more.
///
/// The DERIVATION is `degenbot-simulation`'s single statement of which addresses
/// a path names (`path_relevance_addresses`); a second derivation here would be
/// a second answer to the same question.
struct SessionRelevanceAdapter {
    stages: Arc<EngineStages>,
    facts: degenbot_simulation::sim::prefetch::PrefetchFacts,
}

impl degenbot_simulation::sim::evm2::bal_heads::HeadRelevanceSource for SessionRelevanceAdapter {
    fn session_relevance(&self) -> degenbot_simulation::sim::evm2::bal_heads::SessionRelevance {
        let inputs = self.stages.session_relevance();
        degenbot_simulation::sim::evm2::bal_heads::SessionRelevance {
            revision: inputs.revision,
            paths: inputs.paths,
            facts: self.facts,
        }
    }
}

/// The core's `PathResolver` over the engine's stage surface.
///
/// The projection is the engine registry's own ([`EngineStages::path_info_for`]):
/// there is no Python-side path map to fill, so a resolve is GIL-free and the
/// assembler can read it from any worker. A projection BUILD error reads as a
/// resolve miss here — a raw row folds it as the typed skip, and a payload row
/// (which must resolve) is the assembly's loud-abort arm either way.
pub(crate) struct EngineResolver(Arc<EngineStages>);

impl EngineResolver {
    pub(crate) fn new(stages: Arc<EngineStages>) -> Self {
        Self(stages)
    }
}

impl PathResolver for EngineResolver {
    fn resolve(&self, path_id: u64) -> Option<PathInfo> {
        self.0.path_info_for(path_id).and_then(Result::ok)
    }
}

/// The renderer-read projection of a profitable sim result (the core's
/// `SimReceipt`).
#[pyclass(
    name = "SimReceipt",
    module = "degenbot._ffi.simulation",
    from_py_object
)]
#[derive(Clone)]
pub struct PySimReceipt {
    inner: SimReceipt,
}

#[pymethods]
impl PySimReceipt {
    /// Gross on-chain profit (wei).
    #[getter]
    fn gross_profit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        alloy_py::u256_to_py(py, &self.inner.gross_profit)
    }

    /// Net profit = gross − gas cost (wei).
    #[getter]
    fn net_profit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        alloy_py::u256_to_py(py, &self.inner.net_profit)
    }

    /// The simulate's raw `gasUsed` (UN-inflated; the 1.5× margin applies at
    /// submit time).
    #[getter]
    fn gas_used(&self) -> u64 {
        self.inner.gas_used
    }

    /// The priority fee the result was priced with: the deployment's own
    /// `FeePolicy` fee - the fixed floor by default, the strategy-computed
    /// market fee when the deployment selects `FeeSizing::MarketAware`.
    #[getter]
    fn priority_fee(&self) -> u128 {
        self.inner.priority_fee
    }
}

/// The per-candidate failure detail (the core's `FailureDetail`). The render
/// dicts the `[sim-fail]`/`[sim-diag]` renderers consume decode through
/// `record()` — the ONE serializer shape a failure record crosses as.
#[pyclass(
    name = "FailureDetail",
    module = "degenbot._ffi.simulation",
    from_py_object
)]
#[derive(Clone)]
pub struct PyFailureDetail {
    inner: FailureDetail,
}

#[pymethods]
impl PyFailureDetail {
    /// The candidate that failed (path + the deployment that simulated it).
    #[getter]
    fn candidate_id(&self) -> PyCandidateId {
        PyCandidateId::wrap(self.inner.candidate_id)
    }

    /// The failure-bucket label — the Rust
    /// `degenbot::decoders::revert::classify_revert` output or the
    /// orchestration-only tag.
    #[getter]
    fn bucket(&self) -> &str {
        &self.inner.bucket
    }

    /// The typed **capital-policy deficit** this refusal carries
    /// (`ZeroCapitalDeficit(asset, required, available)`), or `None` for every
    /// ordinary failure.
    ///
    /// This is the refusal's DATA half: the `bucket` says which kind of answer
    /// this is (`insolvent-zero-capital` vs `encode-failed` — a grammar gap — vs
    /// a simulation verdict), and this object says what the stream could not
    /// fund. The probe report, the operator wire, and the matrix rows all read
    /// it here rather than parsing the rendered record.
    #[getter]
    fn zero_capital(&self) -> Option<PyZeroCapitalDeficit> {
        self.inner.zero_capital.map(PyZeroCapitalDeficit::wrap)
    }

    /// The full render record — the `[sim-fail]`/`[sim-diag]` dict shape.
    fn record<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        sim_failure_to_dict(py, &self.inner)
    }
}

/// A **typed zero-capital deficit** — the capital-policy refusal a stream's
/// ledger evaluation answers with when the executor's declared entry capital
/// cannot fund it.
///
/// The three fields are the whole answer, so a consumer reports *what is
/// missing* instead of parsing a message: `asset` is the currency the stream
/// could not fund (checksummed, the same spelling every operator/diagnostic
/// surface uses), `required` is the amount the failing step demanded, and
/// `available` is the path-generated credit on hand at that point. It rides
/// [`PyFailureDetail::zero_capital`], `None` for every ordinary failure (a
/// revert, `no-profit`, an `encode-failed` grammar gap, an orchestration skip),
/// so the two refused-stream kinds stay distinguishable by data.
#[pyclass(name = "ZeroCapitalDeficit", module = "degenbot._ffi.simulation")]
#[derive(Clone, Copy)]
pub struct PyZeroCapitalDeficit {
    inner: degenbot_execution::ZeroCapitalDeficit,
}

impl PyZeroCapitalDeficit {
    pub(crate) const fn wrap(inner: degenbot_execution::ZeroCapitalDeficit) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyZeroCapitalDeficit {
    /// The currency the stream could not fund (native is the zero address),
    /// checksummed.
    #[getter]
    fn asset(&self) -> String {
        crate::address_utils::address_to_checksum_string(&self.inner.asset)
    }

    /// The amount the failing step demanded.
    #[getter]
    const fn required(&self) -> u128 {
        self.inner.required
    }

    /// The path-generated credit available at that point.
    #[getter]
    const fn available(&self) -> u128 {
        self.inner.available
    }

    /// The record dict this deficit crosses the renderer/diagnostic boundary as
    /// (the same three fields, never a prose sentence).
    fn record<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        zero_capital_to_dict(py, self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "ZeroCapitalDeficit(asset={}, required={}, available={})",
            crate::address_utils::address_to_checksum_string(&self.inner.asset),
            self.inner.required,
            self.inner.available
        )
    }
}

/// The deficit's dict shape (asset / required / available).
pub(crate) fn zero_capital_to_dict(
    py: Python<'_>,
    deficit: degenbot_execution::ZeroCapitalDeficit,
) -> PyResult<Bound<'_, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item(
        "asset",
        crate::address_utils::address_to_checksum_string(&deficit.asset),
    )?;
    dict.set_item("required", deficit.required)?;
    dict.set_item("available", deficit.available)?;
    Ok(dict)
}

/// Stage 1 — the assembly verdict (the core's typed skip taxonomy).
#[pyclass(name = "AssemblyVerdict", module = "degenbot._ffi.simulation")]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum PyAssemblyVerdict {
    Assembled,
    SkipEmptyHops,
    SkipResolveMiss,
    SkipPayloadServed,
    SkipSuppressed,
    SkipThinMargin,
    SkipDivergentPool,
    SkipFeeOnTransfer,
    SkipOverCap,
    SkipStale,
}

impl PyAssemblyVerdict {
    fn wrap(verdict: degenbot_batch_executor::record::AssemblyVerdict) -> Self {
        match verdict {
            degenbot_batch_executor::record::AssemblyVerdict::Assembled => Self::Assembled,
            degenbot_batch_executor::record::AssemblyVerdict::SkipEmptyHops => Self::SkipEmptyHops,
            degenbot_batch_executor::record::AssemblyVerdict::SkipResolveMiss => {
                Self::SkipResolveMiss
            }
            degenbot_batch_executor::record::AssemblyVerdict::SkipPayloadServed => {
                Self::SkipPayloadServed
            }
            degenbot_batch_executor::record::AssemblyVerdict::SkipSuppressed => {
                Self::SkipSuppressed
            }
            degenbot_batch_executor::record::AssemblyVerdict::SkipThinMargin => {
                Self::SkipThinMargin
            }
            degenbot_batch_executor::record::AssemblyVerdict::SkipDivergentPool => {
                Self::SkipDivergentPool
            }
            degenbot_batch_executor::record::AssemblyVerdict::SkipFeeOnTransfer => {
                Self::SkipFeeOnTransfer
            }
            degenbot_batch_executor::record::AssemblyVerdict::SkipOverCap => Self::SkipOverCap,
            degenbot_batch_executor::record::AssemblyVerdict::SkipStale => Self::SkipStale,
        }
    }
}

/// Stage 2 — the per-candidate simulation outcome (the core's typed enum).
// The `Failed` variant carries the far-larger `SimFailure` projection — the
// boxed core shape unboxed into the Python view.
#[expect(clippy::large_enum_variant)]
#[pyclass(name = "SimulateVerdict", module = "degenbot._ffi.simulation")]
#[derive(Clone)]
pub enum PySimulateVerdict {
    /// The sim committed and net profit reached the floor.
    Profitable {
        /// The renderer-read receipt.
        receipt: PySimReceipt,
    },
    /// Onchain-valid but below the net threshold.
    GasUnprofitable {
        /// The same receipt value the core sorts on.
        receipt: PySimReceipt,
    },
    /// A per-candidate failure record (the `[sim-fail]` input).
    Failed {
        /// The failure detail (`record()` decodes the render dict).
        detail: PyFailureDetail,
    },
    /// An unrecoverable per-path exception (counted, not propagated).
    Exception(),
}

#[pymethods]
impl PySimulateVerdict {
    /// The stable machine label — the display fold's discriminator.
    const fn kind(&self) -> &'static str {
        match self {
            Self::Profitable { .. } => "profitable",
            Self::GasUnprofitable { .. } => "gas-unprofitable",
            Self::Failed { .. } => "failed",
            Self::Exception() => "exception",
        }
    }
}

/// The typed submit-failure taxonomy (the core's `FailureKind`).
#[pyclass(
    name = "FailureKind",
    module = "degenbot._ffi.simulation",
    from_py_object
)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum PyFailureKind {
    Revert,
    NoProfit,
    Int128Overflow,
    EncodeFailed,
    RpcFailed,
    Stale,
    Other,
}

impl PyFailureKind {
    fn wrap(kind: FailureKind) -> Self {
        match kind {
            FailureKind::Revert => Self::Revert,
            FailureKind::NoProfit => Self::NoProfit,
            FailureKind::Int128Overflow => Self::Int128Overflow,
            FailureKind::EncodeFailed => Self::EncodeFailed,
            FailureKind::RpcFailed => Self::RpcFailed,
            FailureKind::Stale => Self::Stale,
            FailureKind::Other => Self::Other,
        }
    }
}

/// Stage 3 — the submit receipt or typed failure (the core's typed enum; raw
/// submit-lane records the Python renderers consume ride
/// `BatchOutcomeSet.submit_records`).
#[pyclass(name = "SubmitVerdict", module = "degenbot._ffi.simulation")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PySubmitVerdict {
    /// The tx was broadcast.
    Submitted(),
    /// The candidate reached the submit lane and did not broadcast.
    Failed {
        /// The typed failure taxonomy member.
        kind: PyFailureKind,
    },
}

impl PySubmitVerdict {
    fn wrap(verdict: SubmitVerdict) -> Self {
        match verdict {
            SubmitVerdict::Submitted => Self::Submitted(),
            SubmitVerdict::Failed(kind) => Self::Failed {
                kind: PyFailureKind::wrap(kind),
            },
        }
    }
}

/// The typed result of one candidate's ordered pass through the pipeline
/// (the core's `BatchOutcome`).
#[pyclass(name = "BatchOutcome", module = "degenbot._ffi.simulation")]
#[derive(Clone)]
pub struct PyBatchOutcome {
    inner: BatchOutcome,
}

impl PyBatchOutcome {
    /// Wrap one core record: the probe report reuses the record vocabulary the
    /// renderers already read, so both surfaces render from ONE projection.
    pub(crate) const fn wrap(inner: BatchOutcome) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyBatchOutcome {
    /// The candidate identity — the solver path bound to the deployment that
    /// executed it.
    #[getter]
    fn candidate_id(&self) -> PyCandidateId {
        PyCandidateId::wrap(self.inner.candidate_id)
    }

    /// The block the batch was consumed at (the liveness heartbeat).
    #[getter]
    fn block(&self) -> u64 {
        self.inner.block
    }

    /// The stage-1 assembly verdict.
    #[getter]
    fn assembly(&self) -> PyAssemblyVerdict {
        PyAssemblyVerdict::wrap(self.inner.assembly)
    }

    /// The stage-1 verdict's stable machine label (`"skip-empty-hops"`, …) —
    /// the core record's own spelling, so a reader never re-derives it here.
    #[getter]
    fn assembly_label(&self) -> &'static str {
        self.inner.assembly.label()
    }

    /// The stage-2 simulate verdict (`None` when the row never reached the
    /// sim stage).
    #[getter]
    fn simulate(&self) -> Option<PySimulateVerdict> {
        self.inner.simulate.as_ref().map(|s| match s {
            SimulateVerdict::Profitable(r) => PySimulateVerdict::Profitable {
                receipt: PySimReceipt { inner: r.clone() },
            },
            SimulateVerdict::GasUnprofitable(r) => PySimulateVerdict::GasUnprofitable {
                receipt: PySimReceipt { inner: r.clone() },
            },
            SimulateVerdict::Failed(d) => PySimulateVerdict::Failed {
                detail: PyFailureDetail {
                    inner: (**d).clone(),
                },
            },
            SimulateVerdict::Exception => PySimulateVerdict::Exception(),
        })
    }

    /// The stage-3 submit verdict (`Some` only after a gas-profitable sim
    /// reaches the submit lane).
    #[getter]
    fn submit(&self) -> Option<PySubmitVerdict> {
        self.inner.submit.map(PySubmitVerdict::wrap)
    }

    /// The combined pool-type label (`"V2-V3"`, `"V4-V2"`, … — the
    /// renderers' `path_type`).
    #[getter]
    fn path_type(&self) -> &str {
        &self.inner.path_info.path_type
    }

    /// The `[profit]`/`[sim-fail]` render dict for this record's path
    /// (`path_type` + per-hop dicts — the ONE hop/path serializer shape).
    fn path_info_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        path_info_to_py_dict(py, &PathInfo::new(self.inner.path_info.hops.clone()))
    }
}

/// One drained batch: the candidate outcome records + the RAW submit-lane
/// records the Python drain renders (the `[dispatch]` per-record lines +
/// the silent-veto smoke FSM).
#[pyclass(name = "BatchOutcomeSet", module = "degenbot._ffi.simulation")]
pub struct PyBatchOutcomeSet {
    inner: BatchOutcomeSet,
}

#[pymethods]
impl PyBatchOutcomeSet {
    /// The per-candidate outcome records, in submit order.
    #[getter]
    fn records(&self) -> Vec<PyBatchOutcome> {
        self.inner
            .records
            .iter()
            .map(|r| PyBatchOutcome { inner: r.clone() })
            .collect()
    }

    /// The submit-lane records as the FFI wire dicts (the
    /// `dispatch_and_submit` shape — `typed_submit_record` decodes them).
    #[getter]
    fn submit_records<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for record in &self.inner.submit_records {
            let dict = PyDict::new(py);
            match record {
                degenbot_submission::SubmitRecord::Submitted {
                    candidate_id,
                    tx_hash,
                    nonce,
                } => {
                    dict.set_item("kind", "submitted")?;
                    dict.set_item("candidate", candidate_id_to_dict(py, candidate_id)?)?;
                    dict.set_item("tx_hash", format!("{tx_hash:?}"))?;
                    dict.set_item("nonce", nonce)?;
                }
                degenbot_submission::SubmitRecord::Skipped {
                    candidate_id,
                    reason,
                } => {
                    dict.set_item("kind", "skipped")?;
                    dict.set_item("candidate", candidate_id_to_dict(py, candidate_id)?)?;
                    let (reason_label, detail) = skip_reason_to_py(reason);
                    dict.set_item("reason", reason_label)?;
                    if let Some(detail) = detail {
                        dict.set_item("detail", detail)?;
                    }
                }
            }
            list.append(dict)?;
        }
        Ok(list)
    }
}

/// The per-session executor over the core batch choreography.
///
/// The session consumer (`crate::simulation::session`) owns this executor's
/// whole input side; this seam carries the drain and the construction handles
/// the consumer needs (the core arc, the session dispatcher, the suppression
/// registry).
#[pyclass(name = "BatchExecutor", module = "degenbot._ffi.simulation")]
pub struct PyBatchExecutor {
    executor: Arc<BatchExecutor>,
    dispatcher: Arc<std::sync::Mutex<degenbot_submission::Dispatcher>>,
    suppression: Arc<std::sync::Mutex<PathSuppression>>,
}

impl PyBatchExecutor {
    /// The core executor arc (the consumer enqueues on it).
    pub(crate) fn executor_arc(&self) -> Arc<BatchExecutor> {
        Arc::clone(&self.executor)
    }

    /// The session's one dispatcher arc (the consumer's block clock drives it).
    pub(crate) fn dispatcher_arc(&self) -> Arc<std::sync::Mutex<degenbot_submission::Dispatcher>> {
        Arc::clone(&self.dispatcher)
    }

    /// The session's cross-block suppression registry (the consumer drops a
    /// removed path's entry there).
    pub(crate) fn suppression_arc(&self) -> Arc<std::sync::Mutex<PathSuppression>> {
        self.suppression.clone()
    }
}

#[pymethods]
impl PyBatchExecutor {
    /// Await the next batch's outcome set (`None` once the executor is shut
    /// down and drained — the drain loop's terminator).
    ///
    /// Cancelling this future loses no message: the Rust-side
    /// `BatchDrain::next` cancel-safety contract pins that the shared
    /// receiver leaves a message queued when the drain future is dropped. The
    /// session consumer quiesces the lane when its loop ends, which closes this
    /// stream: the drain terminates on its own.
    fn next_outcome<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let drain = self.executor.drain_handle();
        crate::ambient_runtime::future_into_py(py, async move {
            let mut drain = drain;
            Ok(drain
                .next()
                .await
                .map(|set| PyBatchOutcomeSet { inner: set }))
        })
    }

    /// How many batches have been enqueued.
    #[getter]
    fn enqueued(&self) -> u64 {
        self.executor.enqueued()
    }

    /// How many batches the ordered submitter has processed.
    #[getter]
    fn submitted(&self) -> u64 {
        self.executor.submitted()
    }
}

/// Construct the session executor: the core's value-configured module over
/// the INSTALLED verdict — the policy values (the cap, the thin-margin
/// floor, the ERC6909 encode axis, the inject guards) convert from the same
/// resolved config the Python verdict projects, with every default and
/// clamp owned by that conversion. The driver injects only the runtime
/// handles the verdict cannot name. Choreography code NEVER crosses.
///
/// Args:
///     `context`: the session `SimulateContext` (provider, addresses, the
///         inject stance's runtime facts, runtime bytecode, warmup slots).
///     `dispatcher`: the session `Dispatcher` (the coordination arcs ride it:
///         suppression, divergence, `FoT`, priority-fee ring).
///     `engine`: the `ArbEngine` (the path resolver projection + the
///         `BotState`/warm-code arcs).
///     `signer`: the operator `TxSigner` (constructed ONCE; the key never
///         leaves Rust).
///     `submit_provider`: the read/broadcast provider handle.
///     `operator_nonce`: the construction-time chain-read nonce seed (the
///         lane's first stamp never re-issues a consumed nonce; the hosted
///         per-head reconcile maintains it afterwards).
///     `dry_run`: skip live submission (the driver's run-mode stance — a CLI
///         fact, not a declared key). It also decides whether construction
///         validates a signing authority: a non-submitting executor has none to
///         offer, so a foreign deployment owner is simulable.
///     `broadcast_providers`: the relay fan-out (the `RelayPosture` value's
///         endpoints); `None`/empty = the public mempool (read provider
///         only).
///     `deployments`: the session's ADDITIONAL execution deployments (foreign
///         contracts), registered after the built-in settlement deployment in
///         the order given. `None`/empty is the one-entry built-in session with
///         unchanged behavior; with entries present, which targets each solved
///         path is offered to is `target_selection`'s decision, and each
///         candidate's submit row carries its own deployment's target
///         (ADR-098 D4).
///     `target_selection`: which deployments each solved path is offered to —
///         `"first_compatible"` (the default) or `"all_targets"`
///         ([`degenbot_arbitrage::TargetSelection`]). The default walks the
///         registry in order and executes at the first deployment whose
///         composition accepts the path; a capability refusal advances to the
///         next target, and later targets are never composed. `"all_targets"`
///         is the explicit fan-out: every registered deployment is offered
///         every path. One registered deployment selects the same target either
///         way.
///
/// This constructor builds the SUBMITTING lane over the session's own capital
/// (`Production`), so it takes no capital posture: an explicit execution probe
/// is [`crate::simulation::probe::build_probe_executor_py`]'s value, which has
/// no signer, nonce lane, or broadcast arm to arm.
///
/// # Errors
///
/// `ValueError` on malformed addresses/args, an unknown `target_selection`
/// spelling, or when the composed registry is refused: a deployment reusing an
/// existing identity (including the built-in
/// [`crate::simulation::deployment::builtin_deployment_id`]) makes every
/// post-target row ambiguous, and — when `dry_run` is false — a deployment whose
/// owner is not the session signer's account could not be signed for. Both are
/// the core [`degenbot_arbitrage::DeploymentRegistry`]'s refusals, mapped here.
/// A `dry_run=True` construction validates no signing authority: it may
/// simulate a foreign owner, and that owner stays the transaction's simulated
/// `from`.
///
/// `RuntimeError` when `simulation.delta_dispatch` is ON and the startup BAL
/// capability probe refuses — the session never gets an executor, an armed
/// pipeline, or a batch. A LINEAGE failure (an unreadable head number, or a head
/// with no complete canonical lineage) names the endpoint's health and
/// canonical-header availability, because it never reached a BAL method; an
/// ACQUISITION/DECODE failure names both official methods and the remediation —
/// enable EIP-7928 BAL RPC support on the endpoint, or disable
/// `simulation.delta_dispatch`. An OFF session never probes.
#[pyfunction]
#[pyo3(signature = (
    context,
    dispatcher,
    engine,
    signer,
    submit_provider,
    operator_nonce,
    *,
    dry_run,
    broadcast_providers = None,
    deployments = None,
    target_selection = None,
))]
#[expect(
    clippy::too_many_arguments,
    reason = "the construction boundary carries every injected runtime handle"
)]
pub fn build_batch_executor_py(
    py: Python<'_>,
    context: &crate::simulation::context::PySimulateContext,
    dispatcher: &PyDispatcher,
    engine: &PyArbEngine,
    signer: &PyTxSigner,
    submit_provider: &PyAsyncAlloyProvider,
    operator_nonce: u64,
    dry_run: bool,
    broadcast_providers: Option<Vec<PyRef<'_, PyAsyncAlloyProvider>>>,
    deployments: Option<Vec<PyRef<'_, PySimulationDeployment>>>,
    target_selection: Option<&str>,
) -> PyResult<PyBatchExecutor> {
    crate::ambient_runtime::ensure_async_runtime_bound();
    let suppression = dispatcher.suppression_arc();
    // The target-selection policy is the operator's choice; an unknown spelling
    // is refused here rather than silently defaulting to a policy the caller did
    // not name.
    let target_selection = match target_selection {
        None => degenbot_arbitrage::TargetSelection::default(),
        Some(name) => degenbot_arbitrage::TargetSelection::from_name(name).ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "unknown target_selection {name:?}: expected one of {}",
                degenbot_arbitrage::TargetSelection::NAMES.join(", ")
            ))
        })?,
    };
    // The capital posture of a PRODUCTION executor is `Production` and nothing
    // else: the ordinary lane simulates the session account's real balances. The
    // probe postures belong to the probe construction
    // ([`crate::simulation::probe::build_probe_executor_py`]), which cannot build
    // a submitting lane — the two halves cannot be crossed, so no caller can ask
    // this executor for a posture its lane would then submit under.
    let probe_capital = degenbot_batch_executor::ProbeCapital::Production;
    let runtime = ExecutorRuntime {
        // `0` = no cap: the cockpit never carried a per-batch cap (the
        // fan-out's own `MAX_SIMULATE_CONCURRENT` bound always applied).
        max_candidates: 0,
        // The v4-batch axis has no declared key yet (a runtime value).
        use_v4_batch: false,
        probe_capital,
        dry_run,
        // The path resolver is the engine stage surface itself: the projection
        // is GIL-free, so no cell of the pipeline re-enters Python.
        resolver: Arc::new(EngineResolver(engine.stages_arc())),
        // The suppression registry is the dispatcher's cross-block feedback
        // arc, DISTINCT from the batch-local payload-served set each batch's
        // payload rows define.
        suppression: Arc::clone(&suppression),
        divergence: dispatcher.pool_divergence_arc(),
        fot: dispatcher.fot_registry_arc(),
        provider: submit_provider.provider_arc(),
        binding: context.binding,
        // The cockpit composes ONE execution deployment (the built-in
        // settlement one) unless the session named foreign deployments, which
        // the core registers after it in this order.
        additional_deployments: deployments
            .unwrap_or_default()
            .iter()
            .map(|deployment| deployment.deployment_arc())
            .collect(),
        target_selection,
        injected_address: context.injected_address,
        runtime_bytecode: context.runtime_bytecode.clone(),
        bot_state: Some(engine.bot_state_arc()),
        warm_cache: Some(engine.warm_code_cache_arc()),
        dispatcher: dispatcher.inner_arc(),
        signer: Arc::new(signer.signer().clone()),
        probe: Arc::new(PyReceiptProbe::new(&submit_provider.provider_arc())),
        // The settlement lane this engine's boot filed under its own lane
        // namespace, resolved for the account the signing key proves.
        nonce_lane: engine
            .settlement_lane(signer.signer().address(), operator_nonce, !dry_run)
            .map_err(|refusal| settlement_lane_error(&refusal))?,
        extra_broadcast: broadcast_providers
            .unwrap_or_default()
            .iter()
            .map(|p| p.provider_arc())
            .collect(),
        // The settlement cockpit's posture: the public-mempool fan-out (the
        // relay endpoints ride `extra_broadcast`; a bundle channel is the
        // pending-tx slot, not this strategy's).
        target: SubmissionTarget::Public,
    };
    let _ = py;
    // The policy values convert from the INSTALLED verdict — the same load
    // `resolved_config().values` projects — so the executor cannot disagree
    // with the verdict Python reads.
    // The registry composition (non-empty, distinct identities, every owner
    // signed by the session signer when this lane submits) is the core's check;
    // its refusal surfaces as the driver's `ValueError`, never as a Rust panic
    // across the FFI.
    let config = ExecutorConfig::from_verdict(crate::config::installed_bot_config(), runtime)
        .map_err(|error| registry_error_to_py(&error))?;

    // The session's apply-time relevance, installed on the pipeline the engine
    // handed the batch executor: the registered paths (behind the stage surface)
    // joined with the settlement deployment's own identities (the built-in
    // deployment's WETH9 + `PoolManager`). OFF has no pipeline, so this is a
    // no-op and the OFF session stays request-free and pipeline-free.
    //
    // Installed HERE because this is the one place both halves exist: the
    // engine's path registry and the deployment composition. It lands before the
    // executor's construction arms the pipeline, so no delivered head can apply
    // before the session knows what is relevant.
    {
        // T1-scan-exempt: construction-time wiring — no Python object is created
        // here, so no GIL can be held across this guard.
        let cache = engine.warm_code_cache_arc();
        let pipeline = cache.read().bal_head_pipeline();
        if let Some(pipeline) = pipeline {
            pipeline.install_relevance(Arc::new(SessionRelevanceAdapter {
                stages: engine.stages_arc(),
                facts: degenbot_simulation::sim::prefetch::PrefetchFacts {
                    settlement: context
                        .binding
                        .deployment(degenbot_batch_executor::ExecutorConfig::BUILTIN_DEPLOYMENT_ID)
                        .settlement(),
                },
            }));
        }
    }

    // The core constructor is `async` (with the opt-in ON it runs the startup
    // BAL capability probe, real provider I/O) and spawns the ordered submit
    // loop, which needs a runtime context. This seam is SYNCHRONOUS, so it is
    // the one place the bridge belongs: `bridged_block_on` drives the future on
    // the shared ambient runtime and owns the in-runtime hazard (the Python
    // event-loop thread is not itself in a tokio context). The probe's refusal
    // is the driver's `RuntimeError`, and the session never gets an executor, an
    // armed pipeline, or a batch.
    let executor = Arc::new(
        crate::runtime::bridged_block_on(BatchExecutor::new(config)).map_err(|error| {
            pyo3::exceptions::PyRuntimeError::new_err(format!(
                "the batch executor could not start: {error}"
            ))
        })?,
    );
    Ok(PyBatchExecutor {
        executor,
        dispatcher: dispatcher.inner_arc(),
        suppression,
    })
}

/// The verdict-named executor policy, as the resolution oracle reads it: the
/// SAME conversion the executor construction runs, exposed so a Python test
/// can pin every knob against the verdict's own values.
///
/// Args:
///     `values`: the typed projection (`resolved_config().values`, or a
///         hypothetical resolution's) the policy converts from.
///
/// Returns:
///     `ExecutorPolicyValues`: the converted policy (the cap with its floor,
///     the thin-margin floor, the ERC6909 axis, both inject guards).
#[pyfunction]
#[must_use]
pub fn executor_policy_py(values: &crate::config::ConfigValues) -> ExecutorPolicyValues {
    ExecutorPolicyValues {
        inner: degenbot_batch_executor::ExecutorPolicy::from(values.bot_config()),
    }
}

/// The converted executor policy (see [`executor_policy_py`]). A frozen
/// read-only view: the conversion owns every default and clamp, so there is
/// nothing for a caller to set.
#[pyclass(frozen, module = "degenbot._ffi")]
pub struct ExecutorPolicyValues {
    inner: degenbot_batch_executor::ExecutorPolicy,
}

#[pymethods]
impl ExecutorPolicyValues {
    /// The in-flight sim bound: `simulation.pipeline_concurrency`, floored
    /// at 1 by the conversion.
    #[getter]
    fn sim_concurrency(&self) -> usize {
        self.inner.sim_concurrency
    }

    /// The thin-margin floor: `dispatch.min_profit_margin_bps`.
    #[getter]
    fn min_profit_margin_bps(&self) -> u64 {
        self.inner.min_profit_margin_bps
    }

    /// The sim-injection stance: `simulation.inject_executor_code`.
    #[getter]
    fn inject_code(&self) -> bool {
        self.inner.inject_code
    }

    /// The submit-side guard: the SAME inject stance, converted once.
    #[getter]
    fn inject_code_guard(&self) -> bool {
        self.inner.inject_code_guard
    }
}
