//! `PyO3` seam for the `degenbot-pool-updater` chunk loop.
//!
//! Thin `#[pyfunction]` wrapper over
//! [`degenbot_pool_updater::run::run_pool_update`].
//! Arg extraction → GIL release (`py.detach`) → core call → result wrap.
//! No business logic (three-layer architecture, ADR-005). The "Rust is the
//! engine; Python is the cockpit" framing: Python threads the args + a
//! cancel handle; Rust owns the loop, the RPC fetches, the decode, the DB
//! writes, + the per-chunk transaction, and emits its own throttled operator
//! progress lines.
//!
//! # GIL discipline
//!
//! `py.detach(|| core::run_pool_update(...))` releases the GIL across the
//! WHOLE run (long RPC polls hold NO GIL); the core
//! never re-acquires it. A Python-side `KeyboardInterrupt` won't
//! pre-empt mid-chunk (the GIL is released); the signal handler calls
//! [`CancelHandle::cancel`] (the cooperative flag the loop polls between
//! chunks — see [`degenbot_pool_updater::run::run_pool_update`]'s shared-
//! runtime constraint + the interrupt contract).
//!
//! # Owned-runtime constraint
//!
//! [`degenbot_pool_updater::run::run_pool_update`] owns its
//! `tokio::runtime::Runtime`. Calling it from within an existing tokio
//! runtime panics ("Cannot start a runtime from within a runtime"). The
//! CLI driver runs `run_pool_update` from a worker thread with NO ambient
//! tokio runtime (the standard degenbot CLI doesn't embed one) — the
//! constraint holds. If a future async-Python driver embeds tokio, wrap the
//! call in `tokio::task::spawn_blocking`.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use pyo3::prelude::*;
use pyo3::types::PyDict;

use degenbot_core::errors::ProviderError;
use degenbot_pool_updater::run::{
    self, ChunkProgress, NoProgress, ProgressSink, RunError, RunTerminal, UpdateReport,
    V4ReplayOptions, V4ReplayRunOutcome,
};
use degenbot_pool_updater::{DiscoveredPoolSets, RegistryError};

/// Build the `UpdateReport` return `dict`.
///
/// Shape: `{"status": str, "chain_id": int, "from_block": int, "to_block": int,
/// "committed_through": int, "chunks_committed": int,
/// "total_pools_written": int, "total_liquidity_applies": int}`.
///
/// `status` is `RunTerminal::as_str` — completed, cancelled, or stopped. A
/// cancelled run returns its dict with the progress it committed: a
/// cooperative cancel is a terminal outcome, so the driver reads `status`
/// instead of catching an exception.
fn update_report_to_dict(py: Python<'_>, r: &UpdateReport) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("status", r.terminal.as_str())?;
    dict.set_item("chain_id", r.chain_id)?;
    dict.set_item("from_block", r.from_block)?;
    dict.set_item("to_block", r.to_block)?;
    dict.set_item("committed_through", r.committed_through)?;
    dict.set_item("chunks_committed", r.chunks_committed)?;
    dict.set_item("total_pools_written", r.total_pools_written)?;
    dict.set_item("total_liquidity_applies", r.total_liquidity_applies)?;
    Ok(dict.unbind())
}

/// Validate the v4-replay pass-through combination without ever rendering
/// the archive endpoint.
fn validate_v4_replay_args(
    v4_replay: bool,
    v4_archive_node: Option<&str>,
    registry_manifest: Option<&str>,
    v4_replay_scan_limit: Option<usize>,
) -> Result<(), String> {
    if v4_archive_node.is_some() && !v4_replay {
        return Err("v4_archive_node requires v4_replay".to_string());
    }
    if v4_replay_scan_limit.is_some() && !v4_replay {
        return Err("v4_replay_scan_limit requires v4_replay".to_string());
    }
    if v4_replay_scan_limit == Some(0) {
        return Err("v4_replay_scan_limit must be at least 1".to_string());
    }
    if v4_replay {
        match v4_archive_node {
            Some(url) if !url.trim().is_empty() => {}
            _ => return Err("v4_replay requires v4_archive_node".to_string()),
        }
        if registry_manifest.is_none() {
            return Err("v4_replay requires registry_manifest".to_string());
        }
    }
    Ok(())
}

/// `degenbot._ffi.pool.run_pool_update(database_path, chain_id, to_block,
/// chunk_size, rpc_url, cancel_handle) -> dict`
///
/// Drive the Rust-owned pool updater for `chain_id`, advancing every active
/// exchange's cursor to `to_block` (or to the observed finalized watermark when
/// `to_block is None`).
/// See [`degenbot_pool_updater::run::run_pool_update`] for the chunk-atomicity
/// invariants (`docs/architecture/chunk-atomicity.md`; atomicity /
/// restart-invariance / idempotent re-run) +
/// [`degenbot_pool_updater::run::apply_chunk_relations`] over the chunk's
/// [`degenbot_db::sync::PoolChunkApply`] for the transaction-semantics core.
///
/// The GIL is released across the WHOLE run (`py.detach`) and the core
/// emits its own throttled operator progress lines — no per-chunk
/// GIL re-acquisition. A Python-side `KeyboardInterrupt` won't pre-empt
/// mid-chunk; the SIGINT handler calls `cancel_handle.cancel()` (the
/// cooperative flag the loop polls between chunks — the interrupt contract
/// (`docs/architecture/chunk-atomicity.md`):
/// SIGINT between chunks → honored immediately; SIGINT mid-chunk → the chunk
/// completes atomically first).
///
/// # Args
///
/// - `database_path` — the writeable `DegenbotDb` path (must already be
///   migrated to the Rust-owned schema; the chunk loop does NOT migrate).
/// - `chain_id` — the chain to advance.
/// - `to_block` — `int` to advance to exactly that block; `None` for the
///   observed finalized watermark, never the bare chain tip.
/// - `chunk_size` — blocks per chunk (the batch the chunk's single
///   transaction covers).
/// - `max_block_range` — the widest block range a single `eth_getLogs`
///   request may span (the `MAX_BLOCKS_PER_REQUEST` clamp, independent of
///   `chunk_size`); the Python updater's per-request clamp.
/// - `rpc_url` — the HTTP RPC endpoint.
/// - `cancel_handle` — a [`CancelHandle`] constructed up front; a
///   `signal.SIGINT` handler calls `.cancel()` on it to stop the run at the
///   next chunk boundary.
///
/// # Returns
///
/// A `dict` `{status, chain_id, from_block, to_block, committed_through,
/// chunks_committed, total_pools_written, total_liquidity_applies}`.
///
/// status is completed when the run reached to_block, cancelled only
/// when the cancel flag was set at a chunk boundary, and stopped when a
/// v4-replay bootstrap stopped at its batch limit or left pools
/// unprocessed (no marker written) — mirroring the CLI core's
/// administrative-stop verdict, never completed. A
/// cancelled run RETURNS its dict carrying the committed progress
/// (`committed_through` is the last durable chunk end, `0` when nothing
/// committed) — cancellation is a terminal outcome, not an error.
///
/// # Raises
///
/// `ValueError` on a target/finality/coordination refusal or a DB or RPC
/// failure (the in-flight chunk is rolled back before returning; committed
/// chunks stay durable). Everything above the observed finalized watermark is
/// follow-phase work rather than a refusal, so no target is ineligible.
///
/// # Runtime nesting
///
/// Must NOT be called from within an existing `tokio` runtime (the core owns
/// its runtime; nesting panics). The CLI driver runs this from a worker
/// thread with no ambient runtime. See the module docs.

#[pyfunction]
#[pyo3(signature = (
    database_path,
    chain_id,
    to_block,
    chunk_size,
    rpc_url,
    cancel_handle,
    *,
    verify_all_interval = None,
    verify_all_at_completion = false,
    max_block_range = 10000,
    registry_manifest = None,
    v4_replay = false,
    v4_archive_node = None,
    v4_replay_scan_limit = None,
))]
#[expect(clippy::too_many_arguments)]
fn run_pool_update(
    py: Python<'_>,
    database_path: &str,
    chain_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    rpc_url: &str,
    cancel_handle: &CancelHandle,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
    max_block_range: u64,
    registry_manifest: Option<&str>,
    v4_replay: bool,
    v4_archive_node: Option<&str>,
    v4_replay_scan_limit: Option<usize>,
) -> PyResult<Py<PyDict>> {
    validate_v4_replay_args(
        v4_replay,
        v4_archive_node,
        registry_manifest,
        v4_replay_scan_limit,
    )
    .map_err(|message| pyo3::exceptions::PyValueError::new_err(message))?;
    let path = PathBuf::from(database_path);
    let cancel = cancel_handle.flag.clone();
    let registry_path = registry_manifest.map(PathBuf::from);
    let archive_node = v4_archive_node.map(str::to_owned);

    // GIL released across the WHOLE run — including the live transport's
    // build, which runs on the runtime the seam edge owns. The core only
    // injects the built provider, and the seam never re-enters Python.
    let report = py
        .detach(move || {
            let registry = match registry_path.as_deref() {
                Some(path) => match DiscoveredPoolSets::load_manifest_with_cancel(path, &cancel) {
                    Ok(registry) => registry,
                    Err(RegistryError::Cancelled) => DiscoveredPoolSets::default(),
                    Err(error) => {
                        return Err(RunError::Provider(ProviderError::InvalidParams {
                            message: format!("pool registry manifest {}: {error}", path.display()),
                        }));
                    }
                },
                None => DiscoveredPoolSets::default(),
            };
            // The thin live-provider wrapper (ADR-068 D5): the shell builds
            // the live transport from `rpc_url` and the core only injects it.
            let provider = crate::provider_seam::drive(crate::provider_seam::live_provider(
                rpc_url,
                crate::provider_seam::UPDATER_MAX_RETRIES,
            ))
            .map_err(RunError::from)?;
            if v4_replay {
                let archive_url = archive_node.unwrap_or_default();
                let archive_provider =
                    crate::provider_seam::drive(crate::provider_seam::live_provider(
                        &archive_url,
                        crate::provider_seam::UPDATER_MAX_RETRIES,
                    ))
                    .map_err(|_| {
                        RunError::Provider(ProviderError::InvalidParams {
                            message: "could not build the v4 archive node provider".to_string(),
                        })
                    })?;
                return run_pool_update_with_v4_replay_injected(
                    &path,
                    chain_id,
                    to_block,
                    chunk_size,
                    max_block_range,
                    provider,
                    archive_provider,
                    v4_replay_scan_limit,
                    cancel,
                    verify_all_interval,
                    verify_all_at_completion,
                    &registry,
                );
            }
            run_pool_update_injected_with_registry(
                &path,
                chain_id,
                to_block,
                chunk_size,
                max_block_range,
                provider,
                cancel,
                verify_all_interval,
                verify_all_at_completion,
                &registry,
            )
        })
        .map_err(|err| run_err_to_py(&err))?;

    update_report_to_dict(py, &report)
}

/// The pool-updater seam's provider-injected entry (ADR-068 D5): drive the
/// core chunk loop with an ALREADY-BUILT provider.
///
/// [`run_pool_update`] is the operator's `rpc_url` adapter — it builds the
/// live transport through [`crate::provider_seam`] and lands here. A
/// `CassetteReplayTransport`-backed provider lands here too, which is what
/// makes the committed capture corpus reachable from this seam at all.
///
/// The core emits its own throttled operator progress lines, so the seam
/// keeps a silent sink for the core's programmatic `ProgressSink`.
#[cfg(test)]
#[expect(clippy::too_many_arguments)]
fn run_pool_update_injected(
    database_path: &Path,
    chain_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    provider: degenbot_rpc::provider::AlloyProvider,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
) -> Result<UpdateReport, RunError> {
    run_pool_update_injected_with_registry(
        database_path,
        chain_id,
        to_block,
        chunk_size,
        max_block_range,
        provider,
        cancel,
        verify_all_interval,
        verify_all_at_completion,
        &DiscoveredPoolSets::default(),
    )
}

#[expect(clippy::too_many_arguments)]
fn run_pool_update_injected_with_registry(
    database_path: &Path,
    chain_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    provider: degenbot_rpc::provider::AlloyProvider,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
    registry: &DiscoveredPoolSets,
) -> Result<UpdateReport, RunError> {
    let (handle, _state) =
        degenbot_db::PoolUpdaterDb::open(database_path).map_err(RunError::from)?;
    run::run_pool_update_with_registry(
        &handle,
        chain_id,
        to_block,
        chunk_size,
        max_block_range,
        provider,
        cancel,
        Arc::new(NoProgress),
        verify_all_interval,
        verify_all_at_completion,
        registry,
    )
}

/// The replay bootstrap stop's terminal, mirroring the CLI core: only a
/// complete bootstrap is completed, only an actual operator cancel is
/// cancelled, and a batch limit or unprocessed remainder (no marker
/// written) is stopped — never completed.
fn replay_bootstrap_terminal(stop: degenbot_pool_updater::BootstrapStop) -> RunTerminal {
    match stop {
        degenbot_pool_updater::BootstrapStop::Complete => RunTerminal::Completed,
        degenbot_pool_updater::BootstrapStop::BatchLimit
        | degenbot_pool_updater::BootstrapStop::Unprocessed => RunTerminal::Stopped,
        degenbot_pool_updater::BootstrapStop::Cancelled => RunTerminal::Cancelled,
    }
}

/// Periodic, endpoint-free progress for a v4-replay run, mirroring the CLI
/// core's replay sink: scan-range commits and bootstrap-batch commits both
/// arrive here as committed chunks (bridged in `run.rs`), and verification
/// arrives as cumulative pool/delta/bitmap-sample counts. Counters tally
/// committed work only; a throttled info line (first event, every twentieth,
/// and the final chunk) emits chain, blocks, and counts — never an endpoint.
#[derive(Default)]
struct ReplayProgressSink {
    events: AtomicUsize,
    committed_chunks: AtomicUsize,
    committed_through: AtomicU64,
    pools_written: AtomicUsize,
    liquidity_applies: AtomicUsize,
    verification_events: AtomicUsize,
    last_pools_verified: AtomicUsize,
    last_deltas_visited: AtomicU64,
    last_bitmap_samples_completed: AtomicUsize,
    last_bitmap_samples_total: AtomicUsize,
}

impl ReplayProgressSink {
    fn committed_chunks(&self) -> usize {
        self.committed_chunks.load(Ordering::Relaxed)
    }

    fn committed_through(&self) -> u64 {
        self.committed_through.load(Ordering::Relaxed)
    }

    fn pools_written(&self) -> usize {
        self.pools_written.load(Ordering::Relaxed)
    }

    fn liquidity_applies(&self) -> usize {
        self.liquidity_applies.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn verification_events(&self) -> usize {
        self.verification_events.load(Ordering::Relaxed)
    }

    fn last_pools_verified(&self) -> usize {
        self.last_pools_verified.load(Ordering::Relaxed)
    }

    fn last_deltas_visited(&self) -> u64 {
        self.last_deltas_visited.load(Ordering::Relaxed)
    }

    fn last_bitmap_samples_completed(&self) -> usize {
        self.last_bitmap_samples_completed.load(Ordering::Relaxed)
    }

    fn last_bitmap_samples_total(&self) -> usize {
        self.last_bitmap_samples_total.load(Ordering::Relaxed)
    }
}

impl ProgressSink for ReplayProgressSink {
    fn report_chunk(&self, progress: &ChunkProgress) {
        let events = self.events.fetch_add(1, Ordering::Relaxed) + 1;
        if progress.committed {
            self.committed_chunks.fetch_add(1, Ordering::Relaxed);
            self.committed_through
                .fetch_max(progress.chunk_end, Ordering::Relaxed);
            self.pools_written
                .fetch_add(progress.pools_written, Ordering::Relaxed);
            self.liquidity_applies
                .fetch_add(progress.liquidity_apply_count, Ordering::Relaxed);
        }
        if events == 1 || events % 20 == 0 || progress.is_final {
            tracing::info!(
                chain_id = progress.chain_id,
                committed_chunks = self.committed_chunks(),
                committed_through = self.committed_through(),
                pools_written = self.pools_written(),
                liquidity_applies = self.liquidity_applies(),
                chunk_start = progress.chunk_start,
                chunk_end = progress.chunk_end,
                committed = progress.committed,
                "v4 replay progress"
            );
        }
    }

    fn report_replay_verification(
        &self,
        progress: &degenbot_pool_updater::v4_replay_verify::V4ReplayVerifyProgress,
    ) {
        let events = self.verification_events.fetch_add(1, Ordering::Relaxed) + 1;
        self.last_pools_verified
            .store(progress.pools_verified, Ordering::Relaxed);
        self.last_deltas_visited
            .store(progress.deltas_visited, Ordering::Relaxed);
        self.last_bitmap_samples_completed
            .store(progress.bitmap_samples_completed, Ordering::Relaxed);
        self.last_bitmap_samples_total
            .store(progress.bitmap_samples_total, Ordering::Relaxed);
        if events == 1 || events % 20 == 0 {
            tracing::info!(
                pools_verified = self.last_pools_verified(),
                deltas_visited = self.last_deltas_visited(),
                bitmap_samples_completed = self.last_bitmap_samples_completed(),
                bitmap_samples_total = self.last_bitmap_samples_total(),
                "v4 replay verification progress"
            );
        }
    }
}

/// The replay pass-through behind [`run_pool_update`]'s `v4_replay` kwargs:
/// the pruned provider drives scalars/bootstrap/forward, the archive
/// provider only the scan. A cancelled scan returns the normal cancelled
/// report; a bounded incomplete scan raises the typed incomplete refusal.
#[expect(clippy::too_many_arguments)]
fn run_pool_update_with_v4_replay_injected(
    database_path: &Path,
    chain_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    provider: degenbot_rpc::provider::AlloyProvider,
    archive_provider: degenbot_rpc::provider::AlloyProvider,
    scan_limit: Option<usize>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
    registry: &DiscoveredPoolSets,
) -> Result<UpdateReport, RunError> {
    let (handle, _state) =
        degenbot_db::PoolUpdaterDb::open(database_path).map_err(RunError::from)?;
    let mut options = V4ReplayOptions::new(archive_provider);
    options.scan_range_limit = scan_limit;
    let outcome = run::run_pool_update_with_v4_replay(
        &handle,
        chain_id,
        to_block,
        chunk_size,
        max_block_range,
        provider,
        options,
        cancel,
        Arc::new(ReplayProgressSink::default()),
        verify_all_interval,
        verify_all_at_completion,
        registry,
    )
    .map_err(degenbot_pool_updater::run::V4ReplayRunError::into_run_error)?;
    match outcome {
        V4ReplayRunOutcome::Bootstrapped {
            bootstrap, forward, ..
        } => {
            let boot_pools = bootstrap.as_ref().map_or(0, |b| b.pools_committed);
            let boot_maps = bootstrap.as_ref().map_or(0, |b| b.liquidity_maps_committed);
            let boot_batches = bootstrap.as_ref().map_or(0, |b| b.batches_committed);
            Ok(match forward {
                Some(mut fwd) => {
                    fwd.chunks_committed += boot_batches;
                    fwd.total_pools_written += boot_pools;
                    fwd.total_liquidity_applies += boot_maps;
                    fwd
                }
                None => match bootstrap {
                    Some(boot) => UpdateReport {
                        chain_id,
                        from_block: boot.block.unwrap_or_default(),
                        to_block: boot.block.unwrap_or_default(),
                        terminal: replay_bootstrap_terminal(boot.outcome),
                        committed_through: boot.committed_through.unwrap_or(0),
                        chunks_committed: boot.batches_committed,
                        total_pools_written: boot.pools_committed,
                        total_liquidity_applies: boot.liquidity_maps_committed,
                    },
                    None => UpdateReport {
                        chain_id,
                        from_block: to_block.unwrap_or_default(),
                        to_block: to_block.unwrap_or_default(),
                        terminal: RunTerminal::Completed,
                        committed_through: to_block.unwrap_or_default(),
                        chunks_committed: 0,
                        total_pools_written: 0,
                        total_liquidity_applies: 0,
                    },
                },
            })
        }
        V4ReplayRunOutcome::ScanIncomplete {
            from_block,
            pin_block,
            committed_ranges,
            gaps,
            cancelled,
        } => {
            if cancelled {
                Ok(UpdateReport {
                    chain_id,
                    from_block,
                    to_block: pin_block,
                    terminal: RunTerminal::Cancelled,
                    committed_through: 0,
                    chunks_committed: committed_ranges,
                    total_pools_written: 0,
                    total_liquidity_applies: 0,
                })
            } else {
                Err(RunError::Provider(ProviderError::InvalidParams {
                    message: format!(
                        "v4 replay scan incomplete: {gaps} gap(s) remain in [{from_block}, {pin_block}] after {committed_ranges} committed range(s); no bootstrap ran - rerun to resume the sidecar"
                    ),
                }))
            }
        }
    }
}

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
/// This is the ad-hoc / spot-check sibling of the pre-commit gate every
/// `run_pool_update` chunk runs; the gate runs the SAME core verify BEFORE the
/// write commits, while this reads the already-committed state.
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

// Shared with the Aave updater seam. Re-exported here so `run_pool_update`'s
// `cancel_handle: &CancelHandle` resolves + existing `pool::CancelHandle`
// references work.
pub use crate::cancel::CancelHandle;

/// Map a [`RunError`] to a Python exception.
///
/// Every [`RunError`] is an operation failure and maps to `ValueError` (the
/// degenbot convention, mirroring [`crate::db::db_err_to_py`] where `Db`
/// variants already land). A cooperative cancel never reaches this map: the
/// run RETURNS its report with `status: "cancelled"`.
fn run_err_to_py(err: &RunError) -> PyErr {
    pyo3::exceptions::PyValueError::new_err(err.to_string())
}

/// The `degenbot._ffi.pool` Python submodule (declarative `#[pymodule]`),
/// carrying the pool-updater chunk-loop + liquidity-map verify pyfunctions.
/// The parent module registers the submodule itself and its `sys.modules`
/// entry. `CancelHandle` is registered by `crate::cancel::cancel` (shared
/// with the Aave updater seam).
#[pymodule(submodule)]
#[pyo3(module = "degenbot._ffi")]
pub mod pool {
    #[pymodule_export]
    use super::{run_pool_update, verify_liquidity_map};
}

#[cfg(all(test, feature = "auto-initialize"))]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use degenbot_pool_updater::run::RunTerminal;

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

    /// `update_report_to_dict` produces the eight-key report dict the `.pyi`
    /// contract promises (the `run_pool_update` return shape).
    #[test]
    fn v4_replay_args_validate_without_naming_the_archive_endpoint() {
        let secret = "https://archive.example.invalid/SECRET";
        assert!(validate_v4_replay_args(false, None, None, None).is_ok());
        let archive_only = validate_v4_replay_args(false, Some(secret), None, None)
            .expect_err("archive without replay refuses");
        assert!(!archive_only.contains("SECRET"), "{archive_only}");
        assert!(
            validate_v4_replay_args(true, None, Some("m.json"), None).is_err(),
            "replay without an archive node refuses"
        );
        assert!(
            validate_v4_replay_args(true, Some(secret), None, None).is_err(),
            "replay without the manifest refuses"
        );
        let zero = validate_v4_replay_args(true, Some(secret), Some("m.json"), Some(0))
            .expect_err("a zero scan limit refuses");
        assert!(!zero.contains("SECRET"), "{zero}");
        assert!(validate_v4_replay_args(true, Some(secret), Some("m.json"), Some(2)).is_ok());
    }

    #[test]
    fn replay_progress_sink_tallies_committed_chunks_and_verification() {
        fn chunk(
            chunk_end: u64,
            pools_written: usize,
            liquidity_apply_count: usize,
            committed: bool,
        ) -> ChunkProgress {
            ChunkProgress {
                chain_id: 1,
                chunk_start: 0,
                chunk_end,
                pools_written,
                liquidity_apply_count,
                committed,
                is_final: false,
                fetch_time: std::time::Duration::ZERO,
                decode_compute_time: std::time::Duration::ZERO,
                verify_time: std::time::Duration::ZERO,
                apply_time: std::time::Duration::ZERO,
                write_lock_hold_time: std::time::Duration::ZERO,
            }
        }
        let sink = ReplayProgressSink::default();
        sink.report_chunk(&chunk(150, 2, 3, true));
        sink.report_chunk(&chunk(200, 1, 4, true));
        sink.report_chunk(&chunk(999, 50, 60, false));
        assert_eq!(sink.committed_chunks(), 2, "only committed events tally");
        assert_eq!(sink.committed_through(), 200, "the committed high-water");
        assert_eq!(sink.pools_written(), 3);
        assert_eq!(sink.liquidity_applies(), 7);

        sink.report_replay_verification(
            &degenbot_pool_updater::v4_replay_verify::V4ReplayVerifyProgress {
                scalars_read: 10,
                pools_total: 20,
                pools_verified: 7,
                deltas_visited: 1_234,
                bitmap_samples_completed: 3,
                bitmap_samples_total: 20,
            },
        );
        sink.report_replay_verification(
            &degenbot_pool_updater::v4_replay_verify::V4ReplayVerifyProgress {
                scalars_read: 20,
                pools_total: 20,
                pools_verified: 20,
                deltas_visited: 5_678,
                bitmap_samples_completed: 20,
                bitmap_samples_total: 20,
            },
        );
        assert_eq!(sink.verification_events(), 2);
        assert_eq!(sink.last_pools_verified(), 20);
        assert_eq!(sink.last_deltas_visited(), 5_678);
        assert_eq!(sink.last_bitmap_samples_completed(), 20);
        assert_eq!(sink.last_bitmap_samples_total(), 20);
    }

    #[test]
    fn update_report_dict_shape() {
        Python::attach(|py| {
            let r = UpdateReport {
                chain_id: 1,
                from_block: 10,
                to_block: 99,
                terminal: RunTerminal::Completed,
                committed_through: 99,
                chunks_committed: 3,
                total_pools_written: 7,
                total_liquidity_applies: 4,
            };
            let d = update_report_to_dict(py, &r).unwrap();
            let bound = d.bind(py);
            for k in [
                "status",
                "chain_id",
                "from_block",
                "to_block",
                "committed_through",
                "chunks_committed",
                "total_pools_written",
                "total_liquidity_applies",
            ] {
                assert!(bound.contains(k).unwrap(), "missing key {k}");
            }
            assert_eq!(
                bound
                    .get_item("chunks_committed")
                    .unwrap()
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                3
            );
        });
    }

    /// A cancelled run RETURNS a dict carrying `status: "cancelled"` plus the
    /// progress it committed — never an exception, because cancellation is a
    /// terminal outcome.
    #[test]
    fn replay_bootstrap_terminal_never_renders_a_batch_stop_completed() {
        use degenbot_pool_updater::BootstrapStop;
        assert_eq!(
            replay_bootstrap_terminal(BootstrapStop::Complete),
            RunTerminal::Completed
        );
        for stop in [BootstrapStop::BatchLimit, BootstrapStop::Unprocessed] {
            let terminal = replay_bootstrap_terminal(stop);
            assert_eq!(terminal, RunTerminal::Stopped, "{stop:?} is not complete");
            assert_eq!(terminal.as_str(), "stopped");
            assert_ne!(terminal.as_str(), "completed");
            assert_ne!(terminal.as_str(), "cancelled");
        }
        assert_eq!(
            replay_bootstrap_terminal(BootstrapStop::Cancelled),
            RunTerminal::Cancelled,
            "cancelled is reserved for an actual cancellation"
        );
    }

    #[test]
    fn cancelled_report_dict_carries_the_status_and_committed_through() {
        Python::attach(|py| {
            let r = UpdateReport {
                chain_id: 1,
                from_block: 10,
                to_block: 99,
                terminal: RunTerminal::Cancelled,
                committed_through: 40,
                chunks_committed: 2,
                total_pools_written: 5,
                total_liquidity_applies: 6,
            };
            let d = update_report_to_dict(py, &r).unwrap();
            let bound = d.bind(py);
            assert_eq!(
                bound
                    .get_item("status")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "cancelled"
            );
            assert_eq!(
                bound
                    .get_item("committed_through")
                    .unwrap()
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                40
            );
            assert_eq!(
                bound
                    .get_item("chunks_committed")
                    .unwrap()
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                2
            );
        });
    }

    /// The Uniswap V3 factory the capture was recorded against.
    const V3_FACTORY: &str = "0x1F98431c8aD98523631AE4a59f267346ea31F984";

    /// The workspace nests every crate manifest four levels under the
    /// repository root.
    fn repo_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
    }

    /// The committed replay-surface authority's entry for the pool capture: the
    /// one reviewed home of the RPC counters and applied deltas this seam pin
    /// re-asserts — shared with the replay suites and `updater_replay_bench`.
    fn surface_capture() -> degenbot_rpc::replay_surface::ReplayCapture {
        use degenbot_rpc::replay_surface::{ReplaySurface, POOL_UPDATE_CAPTURE};

        let surface = ReplaySurface::load_committed(&repo_root())
            .expect("the committed replay-surface authority must load");
        surface
            .capture(POOL_UPDATE_CAPTURE)
            .expect("the authority governs the pool capture")
            .clone()
    }

    fn cassette_path() -> std::path::PathBuf {
        repo_root().join(&surface_capture().cassette)
    }

    /// A scratch database under the process temp dir, removed on drop so a
    /// failing assertion cannot leak it.
    struct ScratchDb(std::path::PathBuf);

    impl ScratchDb {
        fn new(tag: &str) -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("the clock is after the epoch")
                .as_nanos();
            Self(std::env::temp_dir().join(format!(
                "degenbot-provider-seam-{tag}-{}-{stamp}.db",
                std::process::id()
            )))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            for suffix in ["-wal", "-shm"] {
                let sibling = std::path::PathBuf::from(format!("{}{suffix}", self.0.display()));
                let _ = std::fs::remove_file(sibling);
            }
        }
    }

    /// Seed one ACTIVE `uniswap_v3` exchange stamped at `from - 1`, so the
    /// run's fetch window is exactly the cassette's recorded span.
    fn seeded_db(path: &Path, chain_id: i64, from: u64) {
        use degenbot_db::fixture::FixtureDb;

        let (db, _schema_state) = FixtureDb::open_for_writes(path).unwrap();
        let factory: alloy::primitives::Address = V3_FACTORY.parse().unwrap();
        let exchange = db
            .upsert_exchange(chain_id, "uniswap_v3", factory, None)
            .unwrap();
        db.set_exchange_active(exchange.id, true).unwrap();
        db.set_exchange_last_update_block(chain_id, exchange.id, i64::try_from(from - 1).unwrap())
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "UPDATE exchanges SET cursor_origin = 'forward' WHERE id = ?1",
            [exchange.id],
        )
        .unwrap();
    }

    /// Read + parse the committed corpus, checking the drift gate on the way.
    fn committed_cassette() -> (Vec<u8>, degenbot_rpc::cassette::Cassette) {
        use degenbot_rpc::cassette::{verify_cassette_bytes, Cassette};

        let path = cassette_path();
        let bytes = degenbot_rpc::cassette::read_artifact(&path)
            .unwrap_or_else(|e| panic!("the committed cassette {}: {e}", path.display()));
        verify_cassette_bytes(&bytes).expect("the committed cassette passes its drift gate");
        let cassette = Cassette::from_json_bytes(&bytes).expect("a valid cassette");
        (bytes, cassette)
    }

    /// A `CassetteReplayTransport`-backed provider drives the SAME entry the
    /// operator's `rpc_url` call drives (ADR-068 D5: the provider seam is
    /// injection). No socket exists to dial, so the replayed run's real
    /// fetch → decode → apply → stamp cycle reads only the recorded ledger.
    #[test]
    fn run_pool_update_entry_accepts_a_cassette_backed_provider() {
        use degenbot_rpc::cassette_replay::CassetteReplayTransport;
        use std::sync::atomic::AtomicBool;

        let capture = surface_capture();
        let applied = capture
            .pool_applied()
            .expect("the authority states the pool capture's applied counts");
        let (_bytes, cassette) = committed_cassette();
        let chain_id = i64::try_from(cassette.chain_id).unwrap();
        let span = capture.span;
        assert_eq!(
            cassette.provenance.span.from_block, span.from_block,
            "the cassette is the capture's recorded span"
        );
        assert_eq!(cassette.provenance.span.to_block, span.to_block);

        let transport = CassetteReplayTransport::new(cassette);
        let provider = transport.as_alloy_provider();

        let scratch = ScratchDb::new("replay");
        seeded_db(scratch.path(), chain_id, span.from_block);

        let report = run_pool_update_injected(
            scratch.path(),
            chain_id,
            Some(span.to_block),
            span.to_block - span.from_block + 1,
            10_000,
            provider,
            Arc::new(AtomicBool::new(false)),
            None,
            false,
        )
        .expect("the replayed run must commit cleanly");

        assert_eq!(
            report.from_block, span.from_block,
            "the run starts at the pin"
        );
        assert_eq!(
            report.to_block, span.to_block,
            "the run advances to the pin"
        );
        assert_eq!(report.chunks_committed, 1, "the whole span is one chunk");
        assert_eq!(
            report.total_pools_written, applied.pools_written,
            "the applied pool count drifted from the replay-surface authority"
        );
        assert_eq!(
            report.total_liquidity_applies, applied.liquidity_applies,
            "the applied liquidity count drifted from the replay-surface authority"
        );

        // The python seam's entry states one bounded continuous run, so its surface
        // IS the capture's exactly: the fetch passes, the run-scoped chain binding,
        // and the one authoritative latest/finalized observation the run resolves
        // its stop against — there is no separate preview pass to add.
        let served = transport.served_snapshot();
        assert_eq!(
            served.requests, served.served,
            "every request must be a served ledger entry — a fixture gap is loud, not silent"
        );
        assert_eq!(
            served.served, capture.rpc.round_trips,
            "RPC round-trip count drifted — the seam's surface added or removed a pass"
        );
        assert!(
            served.response_bytes >= capture.rpc.response_bytes,
            "the corpus's recorded answers must all be served: {} < {}",
            served.response_bytes,
            capture.rpc.response_bytes
        );
        // Three height reads, never more: the engine's own latest/finalized pair
        // plus the anchor its baseline proves. The forward capture recorded the
        // pair alone.
        assert!(
            served
                .per_method
                .get("eth_getBlockByNumber")
                .is_some_and(|method| method.served == 3),
            "the head observation and the baseline anchor are the only height reads: {:?}",
            served.per_method
        );
    }

    /// The red half of the same seam pin: one ledger key removed in memory —
    /// the entry must refuse with the typed provider error rather than
    /// silently miss a fetch. The committed corpus file is never written, so
    /// it stays byte-identical (asserted through its keccak digest), and the
    /// refused run leaves the stamp where it started.
    #[test]
    fn run_pool_update_entry_refuses_a_cassette_ledger_gap() {
        use degenbot_db::fixture::FixtureDb;
        use degenbot_rpc::cassette_replay::CassetteReplayTransport;
        use std::sync::atomic::AtomicBool;

        let (bytes, mut cassette) = committed_cassette();
        let before = alloy::primitives::keccak256(&bytes);
        let chain_id = i64::try_from(cassette.chain_id).unwrap();
        let span = cassette.provenance.span;

        let missing = cassette
            .entries
            .keys()
            .find(|key| key.contains("eth_getLogs"))
            .expect("the corpus carries the chunk's getLogs entries")
            .clone();
        cassette.entries.remove(&missing);

        let transport = CassetteReplayTransport::new(cassette);
        let provider = transport.as_alloy_provider();

        let scratch = ScratchDb::new("ledger-gap");
        seeded_db(scratch.path(), chain_id, span.from_block);

        let err = run_pool_update_injected(
            scratch.path(),
            chain_id,
            Some(span.to_block),
            span.to_block - span.from_block + 1,
            10_000,
            provider,
            Arc::new(AtomicBool::new(false)),
            None,
            false,
        )
        .expect_err("a ledger gap must refuse the run");
        assert!(
            matches!(err, RunError::Provider(_)),
            "expected the typed provider refusal, got {err:?}"
        );

        // The corpus on disk was never touched: the mutation lived in memory.
        let after = alloy::primitives::keccak256(
            degenbot_rpc::cassette::read_artifact(cassette_path()).expect("cassette read"),
        );
        assert_eq!(after, before, "the committed cassette must not be mutated");

        // Nothing was written and the restart cursor did not move.
        let (db, _schema_state) = FixtureDb::open(scratch.path()).unwrap();
        let conn = db.lock();
        let pools: i64 = conn
            .query_row("SELECT COUNT(*) FROM pools", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pools, 0, "the refused chunk must leave no pool rows");
        let stamp: Option<i64> = conn
            .query_row(
                "SELECT MAX(last_update_block) FROM exchanges WHERE active = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stamp,
            Some(i64::try_from(span.from_block - 1).unwrap()),
            "the restart cursor must not advance past the pin"
        );
    }
}
