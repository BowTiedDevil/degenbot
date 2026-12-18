//! `PyO3` seam for the pool coordinator and verification surface.
//!
//! This module exposes `run_pool_update` (the shared coordinator's one-shot
//! and continuous-follow policies) and `verify_liquidity_map`, the read-only
//! on-chain-truth spot check. Both route through the pure-Rust updater core;
//! this seam adds only argument adaptation, the GIL release, and report-dict
//! serialization.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, B256};
use pyo3::prelude::*;
use pyo3::types::PyDict;

use degenbot_pool_updater::run::RunError;
use degenbot_pool_updater::{
    production_plan, run_chain_sync, ChainSyncOutcome, ChainSyncPolicy, ChainSyncReport, RunStop,
    DEFAULT_FOLLOW_POLL_MS,
};

/// The pool identity a verify call is keyed by, resolved from the `family`
/// argument plus the raw argument strings.
#[derive(Debug)]
enum VerifyIdentity {
    /// A V3 pool contract, plus the checksummed key its committed row is
    /// stored under.
    V3 {
        /// The pool contract.
        pool_address: Address,
        /// The committed `pools` row key.
        db_key: String,
    },
    /// A V4 pool: its `PoolManager` singleton, its `PoolId`, plus the caller's
    /// `pool_id` text. The committed `pool_hash` column stores that text
    /// verbatim, so re-formatting the parsed value would miss row spellings
    /// the lookup accepts.
    V4 {
        /// The V4 `PoolManager` singleton.
        pool_manager: Address,
        /// The V4 pool identity.
        pool_id: B256,
        /// The committed `pool_hash` row key.
        db_key: String,
    },
}

/// Resolve a verify call's identity, refusing a key that names no pool before
/// any DB open or provider build.
fn parse_verify_identity(
    family: &str,
    address_or_manager: &str,
    pool_id: Option<&str>,
) -> PyResult<VerifyIdentity> {
    use pyo3::exceptions::PyValueError;

    match family {
        "v3" => {
            if pool_id.is_some() {
                return Err(PyValueError::new_err(
                    "pool_id names a V4 pool; pass None with family \"v3\"",
                ));
            }
            let pool_address: Address = address_or_manager
                .parse()
                .map_err(|e| PyValueError::new_err(format!("bad pool_address: {e}")))?;
            Ok(VerifyIdentity::V3 {
                pool_address,
                db_key: pool_address.to_checksum(None),
            })
        }
        "v4" => {
            let pool_id_hex = pool_id.ok_or_else(|| {
                PyValueError::new_err("pool_id is required with family \"v4\" (bytes32 hex)")
            })?;
            let pool_manager: Address = address_or_manager
                .parse()
                .map_err(|e| PyValueError::new_err(format!("bad pool_manager_address: {e}")))?;
            // `B256::from_str` already tolerates exactly ONE `0x` prefix, so a
            // manual strip in front of it accepted the malformed `0x0x…` — a pool
            // identity the caller never spelled, keyed into a live verify read.
            let pool_id = B256::from_str(pool_id_hex)
                .map_err(|e| PyValueError::new_err(format!("bad pool_id: {e}")))?;
            Ok(VerifyIdentity::V4 {
                pool_manager,
                pool_id,
                db_key: pool_id_hex.to_string(),
            })
        }
        other => Err(PyValueError::new_err(format!(
            "unknown family {other:?}; expected \"v3\" or \"v4\""
        ))),
    }
}

/// `degenbot._ffi.pool.verify_liquidity_map(database_path, rpc_url, chain_id,
/// family, address_or_manager, pool_id, block_number) -> list[dict]`
///
/// Standalone on-chain-truth verification of one pool's COMMITTED liquidity
/// map (read-only — no SQL writes, no event apply). Opens the DB, fetches the
/// pool's `liquidity_positions` rows, builds the in-memory map, + compares
/// EVERY tick + (derived) bitmap word against chain state at `block_number`:
/// `IUniswapV3Pool.ticks(int24)` / `tickBitmap(int16)` batched through
/// Multicall3 for `family="v3"`, the singleton
/// `PoolManager.extsload(bytes32[])` for `family="v4"`. Returns the divergence
/// list (empty when the DB matches the chain at `block_number`).
///
/// This is the post-run spot check: the coordinator verifies canonical
/// head/pin coordinates on commit, not the liquidity-map gate; this function
/// compares the already-committed map with chain truth.
///
/// The GIL is released across the whole call (`py.detach`); the live
/// `AlloyProvider` is built through [`crate::provider_seam`] and the call
/// runs on the ambient tokio runtime — a missing runtime is a typed error,
/// never a per-call runtime build
/// ([`crate::provider_seam::require_ambient_runtime`]; mirrors the aave
/// verify seam).
///
/// # Args
///
/// - `database_path` — the readable `DegenbotDb` path holding the committed map.
/// - `rpc_url` — the HTTP RPC endpoint.
/// - `chain_id` — the chain the pool's committed rows belong to.
/// - `family` — `"v3"` (a pool contract) or `"v4"` (the `PoolManager`
///   singleton).
/// - `address_or_manager` — the V3 pool address, or the V4 `PoolManager`
///   address.
/// - `pool_id` — the V4 `PoolId` (bytes32 hex, `0x…`); `None` for `"v3"`.
/// - `block_number` — the block the on-chain reads pin.
///
/// # Raises
///
/// `ValueError` for a key that names no pool (unknown family, malformed
/// address or `pool_id`, a `pool_id` on a V3 call, none on a V4 call), for a
/// DB or RPC failure, and when no ambient tokio runtime exists.
#[pyfunction]
#[pyo3(signature = (database_path, rpc_url, chain_id, family, address_or_manager, pool_id, block_number))]
#[expect(clippy::too_many_arguments)]
fn verify_liquidity_map(
    py: Python<'_>,
    database_path: &str,
    rpc_url: &str,
    chain_id: i64,
    family: &str,
    address_or_manager: &str,
    pool_id: Option<&str>,
    block_number: u64,
) -> PyResult<Vec<Py<PyDict>>> {
    use degenbot_db::{DbError, PoolUpdaterDb};
    use degenbot_pool_updater::verify_liquidity_map_on_chain;
    use degenbot_rpc::liquidity_verifier::LiquidityMapTarget;

    let path = PathBuf::from(database_path);
    let identity = parse_verify_identity(family, address_or_manager, pool_id)?;

    let divergences = py
        .detach(move || {
            // The verify seams' runtime policy, spelled once in the seam
            // module: resolve the ambient runtime BEFORE any DB work, and
            // refuse a missing one with a typed error instead of building +
            // dropping a per-call multi-thread runtime (its default worker
            // count is the raw core count — the dead tokio-rt-worker churn
            // source in the live process).
            crate::provider_seam::require_ambient_runtime()?;
            // The diagnostic handle and its ONE read transaction: the pool's
            // committed state and its full map are one snapshot, and the
            // transaction is rolled back before the provider is built.
            let (database, _schema_state) = PoolUpdaterDb::open_read_only(&path)?;
            let (computed, target) = match &identity {
                VerifyIdentity::V3 {
                    pool_address,
                    db_key,
                } => (
                    database
                        .verification(|tx| tx.v3_verification_state(chain_id, db_key))?
                        .ok_or_else(|| {
                            RunError::Db(DbError::Decode(format!(
                                "v3 pool {db_key} not found on chain {chain_id}"
                            )))
                        })?
                        .into_update(),
                    LiquidityMapTarget::V3(*pool_address),
                ),
                VerifyIdentity::V4 {
                    pool_manager,
                    pool_id,
                    db_key,
                } => (
                    database
                        .for_v4_manager_verification(*pool_manager, true)
                        .verification(|tx| tx.v4_verification_state(db_key, chain_id))?
                        .ok_or_else(|| {
                            RunError::Db(DbError::Decode(format!(
                                "v4 pool {db_key} not found on chain {chain_id}"
                            )))
                        })?
                        .into_update(),
                    LiquidityMapTarget::V4 {
                        pool_manager: *pool_manager,
                        pool_id: *pool_id,
                    },
                ),
            };
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(RunError::from)?;
            crate::provider_seam::drive(verify_liquidity_map_on_chain(
                &provider,
                target,
                &computed,
                block_number,
            ))
        })
        .map_err(|err| run_err_to_py(&err))?;

    Ok(divergences_to_dicts(py, &divergences))
}

/// The operator spelling of a chain-level outcome.
fn chain_outcome_text(outcome: &ChainSyncOutcome) -> &'static str {
    match outcome {
        ChainSyncOutcome::Complete => "complete",
        ChainSyncOutcome::Cancelled => "cancelled",
        ChainSyncOutcome::NoActiveExchanges => "no_active_exchanges",
        ChainSyncOutcome::StepBudget { .. } => "step_budget",
        ChainSyncOutcome::DiscoveryIncomplete { .. } => "discovery_incomplete",
    }
}

/// The operator spelling of one exchange's coordinator stop.
fn run_stop_text(stop: &RunStop) -> &'static str {
    match stop {
        RunStop::Complete => "complete",
        RunStop::Cancelled => "cancelled",
        RunStop::StepBudget { .. } => "step_budget",
        RunStop::DiscoveryIncomplete { .. } => "discovery_incomplete",
    }
}

/// Serialize the shared `ChainSyncReport` to the Python report dict.
fn chain_sync_report_to_dict(
    py: Python<'_>,
    chain_id: i64,
    report: &ChainSyncReport,
) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("chain_id", chain_id)?;
    dict.set_item(
        "policy",
        if report.policy.is_follow() {
            "follow"
        } else {
            "one_shot"
        },
    )?;
    dict.set_item("follow", report.policy.is_follow())?;
    dict.set_item("poll_interval_ms", report.policy.poll_interval_ms())?;
    dict.set_item("target", report.target)?;
    dict.set_item("total", report.total)?;
    dict.set_item("incomplete", report.incomplete_count())?;
    dict.set_item("pending", report.pending)?;
    dict.set_item("missing_cursor", report.missing_cursor)?;
    dict.set_item("snapshotting", report.snapshotting)?;
    dict.set_item("catching_up", report.catching_up)?;
    dict.set_item("ready", report.ready)?;
    dict.set_item("resnapshot_required", report.resnapshot_required)?;
    dict.set_item("min_synced_through", report.min_synced_through)?;
    dict.set_item("fresh_pin", report.fresh_pin)?;
    dict.set_item("aborted_batches", report.aborted_batches)?;
    dict.set_item("resnapshot_marks", report.resnapshot_marks)?;
    dict.set_item("outcome", chain_outcome_text(&report.outcome))?;
    dict.set_item("complete", report.is_complete())?;
    match &report.outcome {
        ChainSyncOutcome::StepBudget { steps } => dict.set_item("steps", steps)?,
        ChainSyncOutcome::DiscoveryIncomplete {
            candidates,
            covered_history,
            range_unavailable,
        } => {
            dict.set_item("discovery_candidates", candidates)?;
            dict.set_item("covered_history", covered_history)?;
            dict.set_item("range_unavailable", range_unavailable)?;
        }
        _ => {}
    }

    let batches = report
        .batches
        .iter()
        .map(|batch| {
            let entry = PyDict::new(py);
            entry.set_item("exchange", &batch.exchange)?;
            entry.set_item("pin", batch.pin)?;
            entry.set_item("subjects", batch.subjects)?;
            entry.set_item("elapsed_ms", batch.elapsed_ms)?;
            Ok(entry.unbind())
        })
        .collect::<PyResult<Vec<_>>>()?;
    dict.set_item("batches", batches)?;

    let exchanges = report
        .exchanges
        .iter()
        .map(|exchange| {
            let entry = PyDict::new(py);
            entry.set_item("name", &exchange.name)?;
            entry.set_item("stop", run_stop_text(&exchange.stop))?;
            entry.set_item("pending", exchange.pending)?;
            entry.set_item("missing_cursor", exchange.missing_cursor)?;
            entry.set_item("incomplete", exchange.incomplete)?;
            entry.set_item("coverage", exchange.coverage)?;
            match exchange.scan_frontier {
                Some(frontier) => {
                    let frontier_dict = PyDict::new(py);
                    frontier_dict.set_item("block", frontier.coordinate().block_number())?;
                    frontier_dict
                        .set_item("hash", frontier.coordinate().block_hash().to_string())?;
                    frontier_dict.set_item("origin", frontier.origin().as_str())?;
                    entry.set_item("scan_frontier", frontier_dict)?;
                }
                None => entry.set_item("scan_frontier", py.None())?,
            }
            match exchange.last_head {
                Some(head) => {
                    entry.set_item("last_head", head.block_number())?;
                }
                None => entry.set_item("last_head", py.None())?,
            }
            Ok(entry.unbind())
        })
        .collect::<PyResult<Vec<_>>>()?;
    dict.set_item("exchanges", exchanges)?;
    Ok(dict.unbind())
}

/// A process SIGINT listener installed around a Python continuous-follow run.
///
/// A Python signal handler cannot run while `py.detach` holds the call in Rust,
/// so without this bridge Ctrl+C during a follow appears stuck until the next
/// Python bytecode (never, for a continuous run). The listener is a task on the
/// process-wide shared runtime — no dedicated thread or runtime is spawned —
/// and sets the shared cancel flag on every SIGINT. Dropping the bridge aborts
/// the task so one run never leaks a signal watcher into the next.
struct SigintCancelBridge {
    listener: Option<tokio::task::AbortHandle>,
}

impl SigintCancelBridge {
    #[cfg(unix)]
    fn install(cancel: Arc<AtomicBool>) -> Result<Self, String> {
        use tokio::signal::unix::{signal, SignalKind};

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let task = degenbot_core::runtime::get_runtime().spawn(async move {
            let mut interrupt = match signal(SignalKind::interrupt()) {
                Ok(interrupt) => interrupt,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            while interrupt.recv().await.is_some() {
                cancel.store(true, Ordering::Release);
            }
        });
        let bridge = Self {
            listener: Some(task.abort_handle()),
        };
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(bridge),
            Ok(Err(error)) => Err(format!("could not register SIGINT cancel bridge: {error}")),
            Err(error) => Err(format!("SIGINT cancel bridge failed to start: {error}")),
        }
    }

    #[cfg(not(unix))]
    fn install(_cancel: Arc<AtomicBool>) -> Result<Self, String> {
        Ok(Self { listener: None })
    }
}

impl Drop for SigintCancelBridge {
    fn drop(&mut self) {
        if let Some(listener) = self.listener.take() {
            listener.abort();
        }
    }
}

/// `degenbot._ffi.pool.run_pool_update(database_path, chain_id, to_block,
/// rpc_url, cancel_handle, *, follow=False, poll_interval_ms=250) -> dict`
///
/// Drive the shared Rust pool coordinator for every active exchange on
/// `chain_id`. One-shot mode drives toward the `to_block` target ceiling
/// (`None` drives until no incomplete pool remains) and returns only a complete or
/// cancelled report; an incomplete run raises `ValueError`. `follow=True`
/// follows every active exchange until `cancel_handle.cancel()` or SIGINT and
/// returns the durable partial report with `outcome == "cancelled"`; `follow`
/// and `to_block` are mutually exclusive. Retired legacy width and
/// verification kwargs are not accepted.
///
/// On Unix the binding installs a SIGINT-to-cancel bridge for the duration of a
/// follow run (a Python signal handler cannot execute while the GIL is detached
/// inside the Rust loop). Ctrl+C therefore stops the next safe boundary instead
/// of appearing stuck. Python's own SIGINT handler still runs when control
/// returns to Python; the default raises `KeyboardInterrupt` after the run
/// stops, while a handler that returns normally (for example one calling
/// `cancel_handle.cancel()`) lets the cancelled report dict be returned.
///
/// The report dict carries the derived per-pool state counts (`incomplete`,
/// `pending`, `missing_cursor`, `snapshotting`, `catching_up`, `ready`,
/// `resnapshot_required`), target, coverage floor, committed batches,
/// per-exchange terminal state, scan frontier, and last head — no exchange-wide
/// liquidity stamp. A cooperative cancel returns a
/// report rather than raising; only a real coordinator/transport failure or an
/// incomplete one-shot raises `ValueError`.
///
/// The GIL is released across the whole run (`py.detach`). The provider build
/// and coordinator drive go through `provider_seam::drive`'s bridge: an ambient
/// multi-threaded runtime is driven in place through `block_in_place`, and an
/// off-runtime thread drives the process-wide shared runtime. A current-thread
/// runtime is refused by the bridge.
#[pyfunction]
#[pyo3(signature = (
    database_path,
    chain_id,
    to_block,
    rpc_url,
    cancel_handle,
    *,
    follow=false,
    poll_interval_ms=DEFAULT_FOLLOW_POLL_MS
))]
#[expect(clippy::too_many_arguments)]
fn run_pool_update(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    to_block: Option<u64>,
    rpc_url: &str,
    cancel_handle: &CancelHandle,
    follow: bool,
    poll_interval_ms: u64,
) -> PyResult<Py<PyDict>> {
    if follow && to_block.is_some() {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "follow=True and to_block are mutually exclusive: follow has no target ceiling",
        ));
    }
    if poll_interval_ms == 0 {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "poll_interval_ms must be at least 1",
        ));
    }
    let path = PathBuf::from(database_path);
    let cancel = std::sync::Arc::clone(&cancel_handle.flag);
    let policy = if follow {
        ChainSyncPolicy::Follow {
            poll_interval: Duration::from_millis(poll_interval_ms),
        }
    } else {
        ChainSyncPolicy::OneShot { ceiling: to_block }
    };
    let plan = production_plan().map_err(pyo3::exceptions::PyValueError::new_err)?;
    let signal_bridge = if follow {
        Some(
            SigintCancelBridge::install(Arc::clone(&cancel))
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    } else {
        None
    };

    let report = py
        .detach(move || -> Result<ChainSyncReport, String> {
            let _signal_bridge = signal_bridge;
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(|error| error.to_string())?;
            let (database, _state) = degenbot_db::PoolUpdaterDb::open(&path)
                .map_err(|error| error.to_string())?;
            let report = run_chain_sync(
                &database,
                provider,
                chain_id,
                policy,
                cancel.as_ref(),
                plan,
            )
            .map_err(|error| error.to_string())?;
            match report.outcome {
                ChainSyncOutcome::Cancelled => Ok(report),
                _ if report.is_complete() => Ok(report),
                _ => Err(format!(
                    "the update did not reach its target — {}; {} pool(s) incomplete, minimum                      synced-through coverage {}",
                    chain_outcome_text(&report.outcome),
                    report.incomplete_count(),
                    report
                        .min_synced_through
                        .map_or_else(|| String::from("unknown"), |block| block.to_string())
                )),
            }
        })
        .map_err(pyo3::exceptions::PyValueError::new_err)?;

    chain_sync_report_to_dict(py, chain_id, &report)
}

/// Encode a [`degenbot_pool_updater::LiquidityDivergence`] list as a list of
/// dicts (empty when nothing diverges). Each dict carries `variant` + the named fields for
/// bisect-able triage (the same shape the pre-commit gate surfaces).
#[expect(clippy::unwrap_used)] // dict.set_item can't fail on these literal values
fn divergences_to_dicts(
    py: Python<'_>,
    divergences: &[degenbot_pool_updater::LiquidityDivergence],
) -> Vec<Py<PyDict>> {
    use degenbot_pool_updater::LiquidityDivergence;
    let mut out = Vec::with_capacity(divergences.len());
    for d in divergences {
        let dict = PyDict::new(py);
        match d {
            LiquidityDivergence::TickGross {
                tick,
                expected,
                actual,
            } => {
                dict.set_item("variant", "TickGross").unwrap();
                dict.set_item("tick", tick).unwrap();
                dict.set_item("expected", format!("{expected}")).unwrap();
                dict.set_item("actual", format!("{actual}")).unwrap();
            }
            LiquidityDivergence::TickNet {
                tick,
                expected,
                actual,
            } => {
                dict.set_item("variant", "TickNet").unwrap();
                dict.set_item("tick", tick).unwrap();
                dict.set_item("expected", format!("{expected}")).unwrap();
                dict.set_item("actual", format!("{actual}")).unwrap();
            }
            LiquidityDivergence::BitmapWord {
                word,
                expected,
                actual,
            } => {
                dict.set_item("variant", "BitmapWord").unwrap();
                dict.set_item("word", word).unwrap();
                dict.set_item("expected", format!("{expected}")).unwrap();
                dict.set_item("actual", format!("{actual}")).unwrap();
            }
            LiquidityDivergence::TickPresence {
                tick,
                stored,
                observed,
            } => {
                dict.set_item("variant", "TickPresence").unwrap();
                dict.set_item("tick", tick).unwrap();
                dict.set_item("stored", stored).unwrap();
                dict.set_item("observed", observed).unwrap();
            }
        }
        out.push(dict.unbind());
    }
    out
}

// Shared with the Aave updater seam. Re-exported here so the shared updater seam's
// `cancel_handle: &CancelHandle` resolves + existing `pool::CancelHandle`
// references work.
pub use crate::cancel::CancelHandle;

/// Map a [`RunError`] to a Python exception.
///
/// Every [`RunError`] is an operation failure and maps to `ValueError` (the
/// degenbot convention, mirroring [`crate::db::db_err_to_py`] where `Db`
/// variants already land).
fn run_err_to_py(err: &RunError) -> PyErr {
    pyo3::exceptions::PyValueError::new_err(err.to_string())
}

/// The `degenbot._ffi.pool` Python submodule (declarative `#[pymodule]`),
/// exposing the shared coordinator's `run_pool_update` (one-shot and
/// continuous-follow policies) and the read-only liquidity-map verification
/// function `verify_liquidity_map`. The parent
/// module registers the submodule itself and its `sys.modules` entry.
/// `CancelHandle` is registered by `crate::cancel::cancel` (shared with the
/// Aave updater seam).
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod pool {
    #[pymodule_export]
    use super::run_pool_update;
    #[pymodule_export]
    use super::verify_liquidity_map;
}

#[cfg(all(test, feature = "auto-initialize"))]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// The `PoolId` the V4 verify cases carry.
    const POOL_ID_HEX: &str = "0x0101010101010101010101010101010101010101010101010101010101010101";

    /// The V3 pool address fake the offline cases carry.
    const V3_POOL: &str = "0x0000000000000000000000000000000000000001";

    /// The V4 `PoolManager` address fake the offline cases carry.
    const V4_MANAGER: &str = "0x0000000000000000000000000000000000000002";

    /// A V4 pool id as BARE hex — what one `0x` prefix, or none, must decode to.
    const POOL_ID_BODY: &str = "4f88f7c99022eace4740c6898f59ce6a2e798a1e64ce54589720b7153eb224a7";

    /// The pool id a resolved verify identity carries.
    fn parsed_pool_id(identity: &VerifyIdentity) -> alloy::primitives::B256 {
        match identity {
            VerifyIdentity::V4 { pool_id, .. } => *pool_id,
            other @ VerifyIdentity::V3 { .. } => panic!("expected a v4 identity, got {other:?}"),
        }
    }

    /// One prefix, EXACTLY: `B256::from_str` already tolerates one, so a manual
    /// `strip_prefix("0x")` in front of it accepted the malformed `0x0x…` — a
    /// pool identity the caller never spelled, silently keyed into the verify
    /// call instead of refused.
    #[test]
    fn the_v4_pool_id_door_accepts_exactly_one_prefix() {
        let prefixed = parsed_pool_id(
            &parse_verify_identity("v4", V4_MANAGER, Some(&format!("0x{POOL_ID_BODY}")))
                .expect("one prefix decodes"),
        );
        let bare = parsed_pool_id(
            &parse_verify_identity("v4", V4_MANAGER, Some(POOL_ID_BODY))
                .expect("no prefix decodes"),
        );
        assert_eq!(bare, prefixed, "both accepted spellings name one pool");

        let err = parse_verify_identity("v4", V4_MANAGER, Some(&format!("0x0x{POOL_ID_BODY}")))
            .expect_err("a second prefix is malformed, not an id to trim");
        assert!(err.to_string().contains("bad pool_id"), "{err}");
    }

    /// With NO ambient tokio runtime, the verify seam must fail with the typed
    /// no-ambient-runtime error INSTEAD of building + dropping a per-call
    /// multi-thread runtime (its default worker count is the raw core count —
    /// the dead tokio-rt-worker churn seen in the live process). An empty
    /// in-memory DB + an unroutable RPC keep the test offline; the
    /// runtime-policy check fires before any DB work, for BOTH key shapes.
    #[test]
    fn verify_no_ambient_runtime_errors_instead_of_spawning() {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must have no ambient tokio runtime"
        );
        Python::attach(|py| {
            for (family, address_or_manager, pool_id) in
                [("v3", V3_POOL, None), ("v4", V4_MANAGER, Some(POOL_ID_HEX))]
            {
                let err = verify_liquidity_map(
                    py,
                    ":memory:",
                    "http://127.0.0.1:1",
                    1,
                    family,
                    address_or_manager,
                    pool_id,
                    1,
                )
                .unwrap_err();
                let msg = err.to_string();
                assert!(
                    msg.contains("no ambient tokio runtime"),
                    "expected the typed no-ambient-runtime error, got: {msg}"
                );
                assert!(
                    !msg.contains("database error"),
                    "must fail on runtime policy before DB work, got: {msg}"
                );
            }
        });
    }

    /// A key that names no pool is a `ValueError` raised before the DB open,
    /// the provider build, and the runtime-policy check.
    #[test]
    fn verify_refuses_a_key_that_names_no_pool() {
        use pyo3::exceptions::PyValueError;

        Python::attach(|py| {
            for (family, address_or_manager, pool_id) in [
                ("v2", V3_POOL, None),
                ("v3", V3_POOL, Some(POOL_ID_HEX)),
                ("v4", V4_MANAGER, None),
                ("v4", "not-an-address", Some(POOL_ID_HEX)),
                ("v4", V4_MANAGER, Some("0xnothex")),
            ] {
                let err = verify_liquidity_map(
                    py,
                    ":memory:",
                    "http://127.0.0.1:1",
                    1,
                    family,
                    address_or_manager,
                    pool_id,
                    1,
                )
                .unwrap_err();
                assert!(
                    err.is_instance_of::<PyValueError>(py),
                    "family {family:?} with pool_id {pool_id:?} must be refused as                      ValueError, got: {err}"
                );
            }
        });
    }
}
