//! `PyO3` seam over the `degenbot-arbitrage` core crate.
//!
//! The settlement-arbitrage strategy is the per-block profitability pipeline — it takes a
//! batch of solved arbitrage candidates, runs each through the in-process
//! evm2 sim (the engine's `Evm2BlockSimHandle` EVM driven by the strategy's
//! `simulate_path_on_evm`), classifies the outcome
//! (gas-profitable / unprofitable / revert), computes gross/net profit and
//! prices each survivor through the DEPLOYMENT's fee sizing — the market-aware
//! age-decay `compute_priority_fee` for a deployment that selected
//! `FeeSizing::MarketAware` (the built-in `CmdExecutorBinding` opts its own
//! deployment in), the adapter's own Assess otherwise (a foreign deployment's
//! default is the fixed `PRIORITY_FEE_FLOOR_WEI`, which reads no market data at
//! all) — and hands the winners to the submission seam. It is a pyo3-free
//! core leaf (ADR-019 D4/D7, decision R —
//! the strategy stays in Rust; ADR-019 retired the legacy `eth_simulateV1`
//! RPC executor — the in-process evm2 path is the sole executor).
//!
//! ## Layering (ADR-005 / ADR-019 D7)
//!
//! - **Engine** (`degenbot-simulation`): the in-process evm2 EVM handle
//!   (`Evm2BlockSimHandle`, layered DB, overrides, AL collector, warm cache).
//!   Zero pyo3.
//! - **Strategy** (`degenbot-arbitrage`): the settlement-arbitrage bundle —
//!   `dispatch_profitable_results`, `SimResult`, `SimulateContext`,
//!   `DispatchCandidate`, `DispatchOutcome`, `FailBuckets`,
//!   `compute_priority_fee`, the adapter-driven `simulate_path_on_evm`. Zero
//!   pyo3.
//!   The Python driver is a thin cockpit over this — NOT a co-implementation
//!   (AGENTS.md).
//! - **`PyO3` wrapper** (this module): `#[pyclass]`/`#[pyfunction]` only —
//!   arg-extract → GIL release (`py.detach`) → strategy call → result wrap.
//!   No business logic. Mirrors the `submission/` subtree's discipline exactly.
//! - **Python companion** (`examples/eth_settlement_arbitrage_v2_v3_v4_rust.py`):
//!   the cockpit's session consumer ([`session::PySessionConsumer`]) drives the
//!   [`batch::PyBatchExecutor`] over the engine's ordered stream, and the
//!   cockpit renders the `[sim]` summary from the drained Batch outcome
//!   records.
//!
//! The seam's output is the submission seam's input shape: the batch executor
//! joins each surviving `SimResult` → `PySubmitCandidate` at result-wrap time,
//! so the cockpit chains simulate → submit with no field reshuffling.
//!
//! ## Surface
//!
//! The declarative submodule below exports the simulation pyclasses and
//! pyfunctions; [`PySimulateContext`] is the session-static config bag the
//! cockpit constructs once per session.

use pyo3::prelude::*;

pub mod batch;
pub mod context;
pub mod deployment;
pub mod dispatch;
pub mod identity;
pub mod in_process_probe;
mod inline_hook;
pub mod probe;
pub mod render;
pub mod session;

pub use context::PySimulateContext;

/// The `degenbot._ffi.simulation` Python submodule (declarative
/// `#[pymodule]`), carrying the simulation pyclass + the
/// dispatch/probe pyfunctions. The parent module registers the
/// submodule itself and its `sys.modules` entry.
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod simulation {
    #[pymodule_export]
    use super::PySimulateContext;

    #[pymodule_export]
    use super::batch::{
        build_batch_executor_py, executor_policy_py, ExecutorPolicyValues, PyAssemblyVerdict,
        PyBatchExecutor, PyBatchOutcome, PyBatchOutcomeSet, PyFailureDetail, PyFailureKind,
        PySimReceipt, PySimulateVerdict, PySubmitVerdict, PyZeroCapitalDeficit,
    };

    #[pymodule_export]
    use super::probe::{
        build_probe_executor_py, quote_execution_probe_py, PyExecutionProbeRequest,
        PyProbeEncodedCall, PyProbeExecutor, PyProbeReport,
    };

    #[pymodule_export]
    use super::deployment::{builtin_deployment_id, PySimulationDeployment};

    #[pymodule_export]
    use super::identity::PyCandidateId;

    #[pymodule_export]
    use super::dispatch::{merge_payload_results_py, PyPayloadOutcome, PyPayloadVerdict};

    #[pymodule_export]
    use super::session::{PyConsumerErrorKind, PySessionConsumer, SessionConsumerError};

    #[pymodule_export]
    use super::in_process_probe::{
        simulate_in_process_revert_probe, simulate_in_process_success_probe,
    };
}
