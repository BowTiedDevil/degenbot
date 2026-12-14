//! The `pool` command arms (ADR-051 D1).
//!
//! - `pool update` — the chunk-loop hand-off to
//!   [`run_pool_update`](degenbot_pool_updater::run_pool_update), with the
//!   `--chunk` / `--to-block` / `--verify-all` / `--verify-all-interval` flags
//!   1:1. The per-chunk on-chain-truth gate is not a flag: every chunk is
//!   verified before its persist commits. Progress stays a no-op sink on the
//!   ordinary arms here (ADR-051 D9: the bin paints it); the v4-replay arm
//!   installs a periodic endpoint-free progress sink; a cooperative cancel returns a friendly
//!   cancelled report (exit 0).
//! - `pool sync` — the same unified engine under its unbounded stopping
//!   policy: catch up to the finalized baseline, then follow the observed head
//!   one block at a time until interrupted (ADR-111 D1/D4).
//! - `pool reset` — the disaster door (ADR-111 D15): ONE exchange named
//!   explicitly by `--chain`/`--name`, purged and re-seeded in one transaction
//!   under the exclusive maintenance fence, with a `--dry-run` purge plan.
//! - `pool verify` — the read-only, ad-hoc sibling: fetch the COMMITTED
//!   liquidity map, compare against on-chain truth at `--block`, and render
//!   GREEN / the named divergence list.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::{PoolChainScope, ReadError};
use degenbot_db::sync::{RunStop, StopReason, StoppingPolicy};
use degenbot_db::{
    ComputedLiquidityUpdate, DegenbotDb, PoolExchangeReset, PoolLifecycleWriter, PoolResetError,
    PoolUpdaterDb,
};
use degenbot_pool_updater::run::{
    run_pool_update_with_v4_replay, ChunkProgress, ProgressSink, V4ReplayOptions,
    V4ReplayRunOutcome,
};
use degenbot_pool_updater::{
    run_pool_sync_with_registry, verify_liquidity_map_on_chain, BootstrapStop, DiscoveredPoolSets,
    NoProgress, PoolSyncError, PoolSyncReport, PoolSyncSpec, RunError,
};
use degenbot_rpc::liquidity_verifier::LiquidityMapTarget;

use crate::block::{resolve_block_target, BlockTag, BlockTargetRequest, ToBlockSpec};
use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::{CliError, ExchangeResumeState, PoolUpdateFailure};
use crate::prompt::{PromptPlan, Prompter};
use crate::report::{PoolReinit, PoolReport};

/// The RPC retry budget the verify arm's spot reads use.
const RPC_MAX_RETRIES: u32 = 5;

/// The pool family `--family` selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolFamily {
    /// V3 (`ticks()`/`tickBitmap()`).
    V3,
    /// V4 (`PoolManager` `extsload`).
    V4,
}

impl PoolFamily {
    /// The wire spelling (`v3` / `v4`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V3 => "v3",
            Self::V4 => "v4",
        }
    }
}

/// The `pool` command group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolCommand {
    /// Advance every active exchange's liquidity state to `to_block`.
    Update {
        /// Max blocks per chunk before committing.
        chunk_size: u64,
        /// The widest block range a single `eth_getLogs` request may
        /// span (independent of `chunk_size`).
        max_block_range: u64,
        /// A verified discovered-pool registry manifest for non-enumerable V3 factories.
        registry_manifest: Option<PathBuf>,
        /// The raw `--to-block` identifier (tag / tag:offset / integer);
        /// `None` when the operator supplied none, which selects the
        /// finalized-bounded default target.
        to_block: Option<String>,
        /// Run the pre-commit market-wide verification at the interval + completion.
        verify_all: bool,
        /// The block interval for the `--verify-all` gate.
        verify_all_interval: u64,
    },
    /// `pool update` sourcing its V4 cold bootstrap from an archive
    /// `ModifyLiquidity` replay (the same `pool update` verb; the bitmap
    /// reader remains the default for every other run). The archive node is
    /// used only for replay logs and is never logged.
    UpdateWithV4Replay {
        /// Max blocks per chunk before committing (forward continuation).
        chunk_size: u64,
        /// The widest block range a single `eth_getLogs` request may span.
        max_block_range: u64,
        /// The validated V4 registry manifest (required: it carries the
        /// replay window and pin).
        registry_manifest: Option<PathBuf>,
        /// The raw `--to-block` identifier, as on `Update`.
        to_block: Option<String>,
        /// Run the pre-commit market-wide verification at the interval + completion.
        verify_all: bool,
        /// The block interval for the `--verify-all` gate.
        verify_all_interval: u64,
        /// Archive-capable endpoint for replay logs only.
        archive_node: String,
        /// Bounded-soak request limit for the scan; `None` scans to completion.
        scan_limit: Option<usize>,
    },
    /// Follow the activated exchanges' liquidity state until interrupted.
    Sync {
        /// Max blocks per chunk before committing.
        chunk_size: u64,
        /// The widest block range a single `eth_getLogs` request may span.
        max_block_range: u64,
        /// A verified discovered-pool registry manifest for non-enumerable V3 factories.
        registry_manifest: Option<PathBuf>,
        /// Capture a checkpoint every this many followed blocks.
        checkpoint_cadence: u64,
        /// Run the pre-commit market-wide verification at the interval + completion.
        verify_all: bool,
        /// The block interval for the `--verify-all` gate.
        verify_all_interval: u64,
    },
    /// Reset ONE exchange: purge it and re-seed its cold-boot substrate.
    Reset {
        /// The chain selector (a chain slug or a numeric chain id).
        chain: String,
        /// The DEX name slug stored in the database.
        name: String,
        /// Preview the purge's per-relation counts without deleting anything.
        dry_run: bool,
    },
    /// Verify a committed pool's liquidity map against on-chain truth.
    Verify {
        rpc_url: String,
        chain_id: i64,
        /// The block number to read on-chain truth at.
        block_number: u64,
        /// V3 pool address, or V4 `PoolId` (bytes32 hex).
        pool: String,
        family: PoolFamily,
        /// (V4 only) the `PoolManager` singleton.
        pool_manager: Option<String>,
    },
}

impl PoolCommand {
    #[must_use]
    pub const fn prompt_plan(&self, _ctx: &CliContext<'_>) -> PromptPlan {
        PromptPlan::None
    }
}

/// Execute a `pool` command.
///
/// # Errors
///
/// [`CliError::InvalidBlockTag`] / [`CliError::InvalidArgument`] /
/// [`CliError::InvalidAddress`] for malformed inputs, [`CliError::Config`] for
/// an unresolved driver-domain value, and [`CliError::PoolUpdate`] for a core
/// failure.
pub(crate) fn execute(
    command: &PoolCommand,
    ctx: &CliContext<'_>,
    _prompter: &dyn Prompter,
    cancel: &CancelHandle,
) -> Result<PoolReport, CliError> {
    match command {
        PoolCommand::Update {
            chunk_size,
            max_block_range,
            registry_manifest,
            to_block,
            verify_all,
            verify_all_interval,
        } => update(
            ctx,
            cancel,
            *chunk_size,
            *max_block_range,
            registry_manifest.as_deref(),
            to_block.as_deref(),
            *verify_all,
            *verify_all_interval,
            None,
        ),
        PoolCommand::UpdateWithV4Replay {
            chunk_size,
            max_block_range,
            registry_manifest,
            to_block,
            verify_all,
            verify_all_interval,
            archive_node,
            scan_limit,
        } => {
            validate_v4_replay(archive_node, registry_manifest.as_deref(), *scan_limit)?;
            update(
                ctx,
                cancel,
                *chunk_size,
                *max_block_range,
                registry_manifest.as_deref(),
                to_block.as_deref(),
                *verify_all,
                *verify_all_interval,
                Some((archive_node, *scan_limit)),
            )
        }
        PoolCommand::Sync {
            chunk_size,
            max_block_range,
            registry_manifest,
            checkpoint_cadence,
            verify_all,
            verify_all_interval,
        } => sync(
            ctx,
            cancel,
            *chunk_size,
            *max_block_range,
            registry_manifest.as_deref(),
            *checkpoint_cadence,
            *verify_all,
            *verify_all_interval,
        ),
        PoolCommand::Reset {
            chain,
            name,
            dry_run,
        } => reset(ctx, chain, name, *dry_run),
        PoolCommand::Verify {
            rpc_url,
            chain_id,
            block_number,
            pool,
            family,
            pool_manager,
        } => verify(
            ctx,
            rpc_url,
            *chain_id,
            *block_number,
            pool,
            *family,
            pool_manager.as_deref(),
        ),
    }
}

/// `pool update`.
#[expect(clippy::too_many_arguments)]
fn update(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    chunk_size: u64,
    max_block_range: u64,
    registry_manifest: Option<&Path>,
    to_block: Option<&str>,
    verify_all: bool,
    verify_all_interval: u64,
    replay: Option<(&str, Option<usize>)>,
) -> Result<PoolReport, CliError> {
    for (flag, width) in [
        ("--chunk", chunk_size),
        ("--max-block-range", max_block_range),
    ] {
        if width == 0 {
            return Err(CliError::InvalidArgument(format!(
                "{flag} must be at least one block"
            )));
        }
    }
    // The retired chunk-loop inputs are refused before any transport is built, so
    // an operator learns a flag has no effect on the coordinator path without a
    // dial, and a verification gate can never be silently skipped. They are
    // retired for the COORDINATOR path only: the explicitly retained V4 archive
    // replay arm owns its manifest, its verification policy, and its own chunk and
    // range widths, so the gate exempts that arm or the arm becomes unreachable.
    refuse_retired_update_inputs(
        chunk_size,
        max_block_range,
        verify_all,
        registry_manifest,
        replay.is_some(),
    )?;
    let database_path = ctx.database_path()?.value;
    let chain_id = ctx.chain_id()?.value;
    let rpc_url = ctx.node_request_uri()?.value;
    // Self-serve registration: every supported exchange pair not found in the
    // DB registers inactive, so the update never depends on prior CREATEs.
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let requested = requested_stop(to_block, &rpc_url)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    // The pre-run resume snapshot, for the failure line's requested-range
    // bound: it mirrors the core's own `initial_start_block` (the minimum
    // `last_update_block + 1` across the active exchanges). Read-only, so a
    // failed diagnostic read must not fail the run — and it must not become an
    // empty cursor set either: the start block stays unknown and the failure
    // line says so.
    let cursors = read_exchange_cursors(database_path.as_path(), chain);
    let from_block = cursors
        .as_ref()
        .ok()
        .map(|rows| initial_run_start_block(rows, requested.unwrap_or_default()));
    // The thin live-provider wrapper (ADR-068 D5): the CLI owns the transport
    // construction — ONE build per run on the shared runtime — and the driver
    // only injects it. A build failure flows through the SAME
    // [`PoolUpdateFailure`] report as a mid-run failure (endpoint + chain +
    // the committed resume cursors), since it IS the run's transport dying.
    let provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => {
            let error = PoolSyncError::from(RunError::from(err));
            // The archive-replay arm keeps the ranged failure diagnostic (it owns
            // a requested range and per-exchange chunk cursors); the coordinated
            // arm states its own class and names the transport build.
            return Err(if replay.is_some() {
                pool_failure(
                    error,
                    &rpc_url,
                    chain,
                    from_block,
                    requested,
                    &database_path,
                )
            } else {
                CliError::PoolCoordinated {
                    chain_id: chain,
                    rpc_url: rpc_url.clone(),
                    message: format!(
                        "the run's transport could not be built: {error}{}",
                        crate::coordinated::read_only_state_lines(&database_path, chain)
                    ),
                }
            });
        }
        Err(cli_err) => return Err(cli_err),
    };
    if let Some((archive_node, scan_limit)) = replay {
        let registry = load_registry(registry_manifest, &cancel.flag())?;
        let (database, _schema_state) = PoolUpdaterDb::open(&database_path)?;
        return run_v4_replay_update(
            &database,
            &database_path,
            &rpc_url,
            chain,
            requested,
            from_block,
            chunk_size,
            max_block_range,
            verify_all,
            verify_all_interval,
            provider,
            archive_node,
            scan_limit,
            cancel.flag(),
            &registry,
        );
    }
    let (database, _schema_state) = PoolUpdaterDb::open(&database_path)?;
    let sync = crate::coordinated::run_coordinated_update(
        &database,
        provider,
        chain,
        &rpc_url,
        requested,
        &cancel.flag(),
    )?;
    match sync.outcome {
        // A cancel is a terminal outcome the operator asked for, not a failure:
        // the committed batches stay durable and the report says what is left.
        crate::report::CoordinatedOutcome::Cancelled => Ok(PoolReport::UpdatedCoordinated {
            chain_id: chain,
            sync,
            verified: None,
        }),
        // Every other stop that is not the two-sided completeness predicate is a
        // typed failure: rendering it as a successful report would exit success
        // on unfinished work. The message still names the derived state.
        _ if !sync.is_complete() => Err(CliError::PoolCoordinated {
            chain_id: chain,
            rpc_url: rpc_url.clone(),
            message: format!(
                "the update did not reach its target — {}; {} pool(s) pending, minimum \
                 synced-through coverage {}",
                coordinated_outcome_text(&sync),
                sync.pending(),
                sync.min_synced_through
                    .map_or_else(|| "unknown".to_string(), |block| block.to_string())
            ),
        }),
        _ => {
            let verified = database.trust_mark(chain)?;
            Ok(PoolReport::UpdatedCoordinated {
                chain_id: chain,
                sync,
                verified,
            })
        }
    }
}

/// The operator spelling of a coordinated outcome that stopped short.
fn coordinated_outcome_text(sync: &crate::report::CoordinatedSync) -> String {
    match &sync.outcome {
        crate::report::CoordinatedOutcome::Complete => "complete".to_string(),
        crate::report::CoordinatedOutcome::Cancelled => "cancelled".to_string(),
        crate::report::CoordinatedOutcome::NoActiveExchanges => "no active exchange".to_string(),
        crate::report::CoordinatedOutcome::StepBudget { steps } => {
            format!("the step budget ({steps} steps) was spent")
        }
        crate::report::CoordinatedOutcome::DiscoveryIncomplete {
            candidates,
            covered_history,
            range_unavailable,
        } => format!(
            "the discovery census is unreconciled ({candidates} factory pool(s) without a \
             committed row; creation history covered: {covered_history}; creation range \
             unavailable: {range_unavailable})"
        ),
    }
}

/// Refuse the retired chunk-loop inputs on the coordinator-driven update path.
///
/// The coordinator commits one snapshot batch at one explicit pin per family and
/// discovers through each family's factory census and creation events, so it
/// consumes none of the chunk loop's knobs. A flag that would silently do nothing
/// is refused at the boundary (ADR-087) rather than accepted and ignored, and a
/// pre-commit verification gate the run does not perform can never be skipped
/// without the operator knowing.
fn refuse_retired_update_inputs(
    chunk_size: u64,
    max_block_range: u64,
    verify_all: bool,
    registry_manifest: Option<&Path>,
    replay: bool,
) -> Result<(), CliError> {
    // The V4 archive-replay arm is a different path with its own legitimate use
    // for every input below: it requires a registry manifest and runs its own
    // pre-commit verification and scan widths. Only the coordinator path retires
    // them.
    if replay {
        return Ok(());
    }
    if verify_all {
        return Err(CliError::InvalidArgument(
            "--verify-all is not available on the coordinator-driven update path: the run \
             commits per-batch snapshots and runs no pre-commit market-wide verification; \
             verify with `pool verify` after the run, or use `pool update --v4-replay` for \
             the archive-replay arm that still verifies"
                .to_string(),
        ));
    }
    if registry_manifest.is_some() {
        return Err(CliError::InvalidArgument(
            "--registry-manifest is not consumed by the coordinator-driven update path: \
             discovery runs through each family's creation events and factory census; drop \
             the flag"
                .to_string(),
        ));
    }
    if chunk_size != crate::block::DEFAULT_CHUNK_SIZE {
        return Err(CliError::InvalidArgument(format!(
            "--chunk {chunk_size} has no effect on the coordinator-driven update path: \
             commits follow per-batch pins, not a block chunk (drop the flag to use the \
             default {})",
            crate::block::DEFAULT_CHUNK_SIZE
        )));
    }
    if max_block_range != crate::block::DEFAULT_MAX_BLOCK_RANGE {
        return Err(CliError::InvalidArgument(format!(
            "--max-block-range {max_block_range} has no effect on the coordinator-driven \
             update path: every snapshot subcall is pinned to the batch coordinate and the \
             run sizes its own log ranges (drop the flag to use the default {})",
            crate::block::DEFAULT_MAX_BLOCK_RANGE
        )));
    }
    Ok(())
}

/// Early, URL-free validation of a `--v4-replay` update: the archive node
/// and the validated V4 manifest are both required, and a bounded scan
/// limit must name at least one request. No message carries the archive
/// endpoint.
fn validate_v4_replay(
    archive_node: &str,
    registry_manifest: Option<&Path>,
    scan_limit: Option<usize>,
) -> Result<(), CliError> {
    if archive_node.trim().is_empty() {
        return Err(CliError::InvalidArgument(
            "--v4-replay requires --v4-archive-node <URL>".to_string(),
        ));
    }
    if registry_manifest.is_none() {
        return Err(CliError::InvalidArgument(
            "--v4-replay requires --registry-manifest <PATH> naming the validated V4 manifest"
                .to_string(),
        ));
    }
    if scan_limit == Some(0) {
        return Err(CliError::InvalidArgument(
            "--v4-replay-scan-limit must be at least 1".to_string(),
        ));
    }
    Ok(())
}

/// Periodic, endpoint-free progress for a v4-replay run: committed scan /
/// bootstrap / forward events accumulate chunk, pool, and liquidity-apply
/// totals plus the committed high-water block, and a throttled operator line
/// is emitted (first event, every twentieth event, and the final event).
/// Nothing here ever carries an endpoint: only chain, blocks, and counts.
#[derive(Default)]
struct ReplayProgressSink {
    events: std::sync::atomic::AtomicUsize,
    committed_chunks: std::sync::atomic::AtomicUsize,
    committed_through: AtomicU64,
    pools_written: std::sync::atomic::AtomicUsize,
    liquidity_applies: std::sync::atomic::AtomicUsize,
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
}

impl ProgressSink for ReplayProgressSink {
    fn report_replay_verification(
        &self,
        progress: &degenbot_pool_updater::v4_replay_verify::V4ReplayVerifyProgress,
    ) {
        let events = self.events.fetch_add(1, Ordering::Relaxed) + 1;
        if events == 1 || events % 20 == 0 {
            tracing::info!(
                pools_verified = progress.pools_verified,
                deltas_visited = progress.deltas_visited,
                bitmap_samples_completed = progress.bitmap_samples_completed,
                bitmap_samples_total = progress.bitmap_samples_total,
                "v4 replay verification progress"
            );
        }
    }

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
}

/// The cancelled-scan report: the sidecar's committed range count is the
/// committed work this run durable, carried in chunks_committed (no pool or
/// liquidity work ran, because no bootstrap writer was acquired).
fn cancelled_scan_report(chain_id: i64, committed_ranges: usize) -> PoolReport {
    PoolReport::UpdateCancelled {
        chain_id,
        committed_through: 0,
        chunks_committed: committed_ranges,
        total_pools_written: 0,
        total_liquidity_applies: 0,
    }
}

/// The replay arm of `pool update`: build the archive provider (used only
/// for replay logs), scan/verify/bootstrap at the registry pin through
/// [`run_pool_update_with_v4_replay`], then continue forward past the pin
/// when the request names a later target. A bounded scan that stops short
/// is an explicit incomplete refusal: no bootstrap writer ran, and the
/// same command resumes the sidecar.
#[expect(clippy::too_many_arguments)]
fn run_v4_replay_update(
    database: &PoolUpdaterDb<'_>,
    database_path: &Path,
    rpc_url: &str,
    chain: i64,
    requested: Option<u64>,
    from_block: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    verify_all: bool,
    verify_all_interval: u64,
    provider: degenbot_rpc::provider::AlloyProvider,
    archive_node: &str,
    scan_limit: Option<usize>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    registry: &DiscoveredPoolSets,
) -> Result<PoolReport, CliError> {
    let archive_provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(archive_node, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        _ => {
            return Err(CliError::InvalidArgument(
                "could not build the --v4-archive-node provider; the endpoint is not recorded in this refusal".to_string(),
            ));
        }
    };
    let mut options = V4ReplayOptions::new(archive_provider);
    options.scan_range_limit = scan_limit;
    let outcome = run_pool_update_with_v4_replay(
        database,
        chain,
        requested,
        chunk_size,
        max_block_range,
        provider,
        options,
        cancel,
        Arc::new(ReplayProgressSink::default()),
        if verify_all {
            Some(verify_all_interval)
        } else {
            None
        },
        verify_all,
        registry,
    );
    match outcome {
        Ok(V4ReplayRunOutcome::Bootstrapped {
            bootstrap, forward, ..
        }) => {
            let verified = database.trust_mark(chain)?;
            Ok(replay_pool_report(chain, requested, bootstrap, forward, verified))
        }
        Ok(V4ReplayRunOutcome::ScanIncomplete {
            committed_ranges,
            cancelled,
            ..
        }) if cancelled => Ok(cancelled_scan_report(chain, committed_ranges)),
        Ok(V4ReplayRunOutcome::ScanIncomplete {
            from_block,
            pin_block,
            committed_ranges,
            gaps,
            ..
        }) => Err(CliError::InvalidArgument(format!(
            "v4 replay scan incomplete: {gaps} gap(s) remain in [{from_block}, {pin_block}] after {committed_ranges} committed range(s); no bootstrap ran - rerun the same command to resume the sidecar"
        ))),
        Err(error) => Err(pool_failure(
            PoolSyncError::from(error.into_run_error()),
            rpc_url,
            chain,
            from_block,
            requested,
            database_path,
        )),
    }
}

/// Fold a replay bootstrap (+ optional forward continuation) into the one
/// `pool update` report shape, summing both legs' committed work.
fn replay_pool_report(
    chain: i64,
    requested: Option<u64>,
    bootstrap: Option<degenbot_pool_updater::bootstrap::PoolBootstrapReport>,
    forward: Option<degenbot_pool_updater::run::UpdateReport>,
    verified: Option<degenbot_db::VerificationPass>,
) -> PoolReport {
    let boot_pools = bootstrap.as_ref().map_or(0, |b| b.pools_committed);
    let boot_maps = bootstrap.as_ref().map_or(0, |b| b.liquidity_maps_committed);
    let boot_batches = bootstrap.as_ref().map_or(0, |b| b.batches_committed);
    let (outcome, from_block, to_block, committed_through, chunks, pools, applies) =
        if let Some(fwd) = &forward {
            (
                match fwd.terminal {
                    degenbot_pool_updater::run::RunTerminal::Completed => {
                        StopReason::TargetComplete
                    }
                    degenbot_pool_updater::run::RunTerminal::Cancelled => StopReason::Cancelled,
                    degenbot_pool_updater::run::RunTerminal::Stopped => {
                        StopReason::AdministrativeStop
                    }
                },
                fwd.from_block,
                fwd.to_block,
                (fwd.committed_through > 0).then_some(fwd.committed_through),
                fwd.chunks_committed + boot_batches,
                fwd.total_pools_written + boot_pools,
                fwd.total_liquidity_applies + boot_maps,
            )
        } else if let Some(boot) = &bootstrap {
            (
                match boot.outcome {
                    BootstrapStop::Complete => StopReason::TargetComplete,
                    BootstrapStop::Cancelled => StopReason::Cancelled,
                    BootstrapStop::BatchLimit | BootstrapStop::Unprocessed => {
                        StopReason::AdministrativeStop
                    }
                },
                boot.block.unwrap_or_default(),
                boot.block.unwrap_or_default(),
                boot.committed_through,
                boot_batches,
                boot_pools,
                boot_maps,
            )
        } else {
            let pin = requested.unwrap_or_default();
            (StopReason::TargetComplete, pin, pin, Some(pin), 0, 0, 0)
        };
    let report = PoolSyncReport {
        chain_id: chain,
        from_block,
        to_block,
        deferred_above: None,
        committed_through,
        chunks_committed: chunks,
        total_pools_written: pools,
        total_liquidity_applies: applies,
        outcome,
    };
    pool_update_report(report, RunStop::of(outcome), verified)
}

fn load_registry(
    path: Option<&Path>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<DiscoveredPoolSets, CliError> {
    let Some(path) = path else {
        return Ok(DiscoveredPoolSets::default());
    };
    match DiscoveredPoolSets::load_manifest_with_cancel(path, cancel) {
        Ok(registry) => Ok(registry),
        Err(degenbot_pool_updater::RegistryError::Cancelled) => Ok(DiscoveredPoolSets::default()),
        Err(error) => Err(CliError::InvalidArgument(format!(
            "pool registry manifest {}: {error}",
            path.display()
        ))),
    }
}

/// The block an `update` stops at. `--to-block` is absent or names a bare
/// `latest` — both are the head THIS run observes at its start, which needs no
/// read at all; every other form is exact and is resolved here, before the run,
/// so the request's own text still names the run's registry identity.
fn requested_stop(to_block: Option<&str>, rpc_url: &str) -> Result<Option<u64>, CliError> {
    match BlockTargetRequest::parse(to_block)? {
        BlockTargetRequest::Default
        | BlockTargetRequest::Explicit(ToBlockSpec::Tag(BlockTag::Latest)) => Ok(None),
        request @ BlockTargetRequest::Explicit(_) => {
            Ok(Some(resolve_block_target(request, rpc_url)?.block))
        }
    }
}

/// The operator-facing failure for a refused or failed run: the endpoint, the
/// chain, the requested range, and the post-failure resume snapshot of every
/// exchange's committed cursor (read-only — the committed chunks stay durable
/// and a rerun resumes from exactly these).
fn pool_failure(
    error: PoolSyncError,
    rpc_url: &str,
    chain_id: i64,
    from_block: Option<u64>,
    to_block: Option<u64>,
    database_path: &Path,
) -> CliError {
    CliError::PoolUpdate(Box::new(PoolUpdateFailure {
        error,
        rpc_url: rpc_url.to_string(),
        chain_id,
        from_block,
        to_block,
        resume: read_exchange_cursors(database_path, chain_id).ok(),
    }))
}

/// The operator-facing report for a finished run: a run the operator's own
/// cancel stopped renders its committed progress as a SUCCESS (exit 0 —
/// [`ExitCode::Success`](crate::ExitCode::Success)) rather than as a failure.
/// Every other stop is the completion of the run's target.
pub(crate) fn pool_update_report(
    report: PoolSyncReport,
    stop: RunStop,
    verified: Option<degenbot_db::VerificationPass>,
) -> PoolReport {
    if stop.is_cancelled() {
        return PoolReport::UpdateCancelled {
            chain_id: report.chain_id,
            committed_through: report.committed_through.unwrap_or(0),
            chunks_committed: report.chunks_committed,
            total_pools_written: report.total_pools_written,
            total_liquidity_applies: report.total_liquidity_applies,
        };
    }
    PoolReport::Updated {
        chain_id: report.chain_id,
        from_block: report.from_block,
        to_block: report.committed_through.unwrap_or(report.to_block),
        deferred_above: report.deferred_above,
        chunks_committed: report.chunks_committed,
        total_pools_written: report.total_pools_written,
        total_liquidity_applies: report.total_liquidity_applies,
        verified,
    }
}

/// The idle poll a `pool sync` follower waits between head observations: one
/// second, the cadence the Aave runner's production poll policy states.
const POOL_SYNC_POLL_MS: u64 = 1_000;

/// `pool sync`.
///
/// The same unified engine `pool update` drives, under its unbounded stopping
/// policy (ADR-111 D1): the observed head bounds each pass and the run ends only
/// on the caller's interrupt. Every width is a block count, so zero selects no
/// block at all and is refused before anything is acquired.
#[expect(clippy::too_many_arguments)]
fn sync(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    chunk_size: u64,
    max_block_range: u64,
    registry_manifest: Option<&Path>,
    checkpoint_cadence: u64,
    verify_all: bool,
    verify_all_interval: u64,
) -> Result<PoolReport, CliError> {
    for (flag, width) in [
        ("--chunk", chunk_size),
        ("--max-block-range", max_block_range),
        ("--checkpoint-cadence", checkpoint_cadence),
    ] {
        if width == 0 {
            return Err(CliError::InvalidArgument(format!(
                "{flag} must be at least one block"
            )));
        }
    }
    let database_path = ctx.database_path()?.value;
    let chain_id = ctx.chain_id()?.value;
    let rpc_url = ctx.node_request_uri()?.value;
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => {
            return Err(CliError::PoolSync {
                chain_id: chain,
                rpc_url,
                message: PoolSyncError::from(RunError::from(err)).to_string(),
                resume: read_exchange_cursors(&database_path, chain).ok(),
            })
        }
        Err(cli_err) => return Err(cli_err),
    };
    let spec = PoolSyncSpec {
        chain_id: chain,
        stopping: StoppingPolicy::sync(),
        chunk_size,
        max_block_range,
        max_chunks: None,
        verify_all_interval: if verify_all {
            Some(verify_all_interval)
        } else {
            None
        },
        verify_all_at_completion: verify_all,
        cancel: cancel.flag(),
        progress: Arc::new(NoProgress),
        provider,
        now_ms: crate::database::now_ms()?,
        poll_ms: POOL_SYNC_POLL_MS,
        checkpoint_cadence,
    };
    let registry = load_registry(registry_manifest, &cancel.flag())?;
    let (database, _schema_state) = PoolUpdaterDb::open(&database_path)?;
    match run_pool_sync_with_registry(&database, spec, &registry) {
        Ok(report) => Ok(pool_sync_report(report)),
        Err(error) => Err(sync_failure(error, &rpc_url, chain, &database_path)),
    }
}

/// The report one finished follow run renders: a cancel is its own terminal
/// outcome, not a failure, and the committed chunks stay durable. The reason the
/// run recorded is the reason the report states, so a caller's stale cancel latch
/// cannot relabel a run that ended on its own target.
fn pool_sync_report(report: PoolSyncReport) -> PoolReport {
    let PoolSyncReport {
        chain_id,
        from_block,
        to_block,
        deferred_above,
        committed_through,
        chunks_committed,
        total_pools_written,
        total_liquidity_applies,
        outcome,
    } = report;
    PoolReport::Synced {
        chain_id,
        from_block,
        to_block,
        deferred_above,
        committed_through,
        chunks_committed,
        total_pools_written,
        total_liquidity_applies,
        outcome,
    }
}

/// The console failure one follow run states: a target refusal keeps its typed
/// arm, a coordination refusal keeps its own class, and every pipeline failure
/// carries the endpoint, the chain, and the per-exchange resume state — the
/// same diagnostic `pool update` renders, without a requested range to name.
fn sync_failure(
    error: PoolSyncError,
    rpc_url: &str,
    chain_id: i64,
    database_path: &Path,
) -> CliError {
    match error {
        PoolSyncError::Target(error) => CliError::from(error),
        PoolSyncError::Sync(error) => CliError::from(error),
        other => CliError::PoolSync {
            chain_id,
            rpc_url: rpc_url.to_string(),
            message: other.to_string(),
            resume: read_exchange_cursors(database_path, chain_id).ok(),
        },
    }
}

/// `pool reset`.
///
/// The disaster door (ADR-111 D15) for a state no evidence can restore: ONE
/// exchange, named explicitly by its `(chain, name)` pair — the arm has no
/// batch form and no all-exchanges selection. The purge of that exchange's
/// pools, liquidity maps, managed pools, and continuous evidence and the
/// re-seed of the cold-boot substrate a fresh activation writes commit in ONE
/// transaction under the database's exclusive maintenance fence
/// ([`PoolLifecycleWriter`]), which reads back the facts this report renders. A
/// dry run states the per-relation counts and touches nothing.
fn reset(
    ctx: &CliContext<'_>,
    chain_selector: &str,
    name: &str,
    dry_run: bool,
) -> Result<PoolReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let resolved = crate::block::resolve_chain_selector(chain_selector)?;
    let chain = i64::try_from(resolved)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {resolved} is out of range")))?;
    let target = {
        let (database, _schema_state) = DegenbotDb::open(&database_path)?;
        let scope = PoolChainScope::chain(&database_path, chain)?;
        database
            .read_pool_chain(&scope, |session| session.exchange_by_name(name))
            .map_err(session_failure)?
    };
    let Some(target) = target else {
        return Err(CliError::UnknownExchange {
            chain_id: chain,
            name: name.to_string(),
        });
    };
    let writer = PoolLifecycleWriter::open(&database_path)?;
    let held = writer.exchange_target(target.id)?;
    if held.chain_id != chain || held.name != name {
        return Err(CliError::UnknownExchange {
            chain_id: chain,
            name: name.to_string(),
        });
    }
    if dry_run {
        let plan = writer.plan(target.id)?;
        return Ok(PoolReport::Reset {
            chain_id: chain,
            exchange_id: target.id,
            name: held.name,
            counts: plan.counts().to_vec(),
            dry_run: true,
            reinit: None,
        });
    }
    let PoolExchangeReset {
        removed,
        facts,
        clear,
    } = writer
        .reset_exchange(target.id, "degenbot pool reset", crate::database::now_ms()?)
        .map_err(reset_failure)?;
    tracing::info!(
        chain_id = chain,
        exchange_id = target.id,
        cursor = facts.last_update_block.unwrap_or_default(),
        clear = ?clear,
        "reset pool exchange and re-seeded its cold-boot substrate"
    );
    Ok(PoolReport::Reset {
        chain_id: chain,
        exchange_id: target.id,
        name: held.name,
        counts: removed,
        dry_run: false,
        reinit: Some(PoolReinit {
            exchange_activated: facts.exchange_activated,
            managers_retained: facts.managers_retained,
            cursor_origin: facts.cursor_origin,
            last_update_block: facts
                .last_update_block
                .map(|block| i64::try_from(block).unwrap_or(i64::MAX)),
            clear,
        }),
    })
}

/// The console mapping for a chain-scoped read session's refusal: the database's
/// own failure keeps its class, and any other refusal is the read surface's.
fn session_failure(error: ReadError) -> CliError {
    match error {
        ReadError::Db(error) => CliError::from(error),
        other => CliError::from(degenbot_db::DbError::Decode(other.to_string())),
    }
}

/// The console mapping for the lifecycle capability's refusal: the database's
/// own failure keeps its class, and the coordination refusal keeps the
/// substrate's typed answer.
fn reset_failure(error: PoolResetError) -> CliError {
    match error {
        PoolResetError::Database(error) => CliError::from(error),
        PoolResetError::Coordination(error) => CliError::from(error),
    }
}

/// The read-only per-exchange cursor snapshot for `chain_id` — the resume
/// state a mid-run failure leaves committed. The diagnostic handle reads it in
/// ONE read transaction, so it writes nothing; `None` cursors are the
/// never-updated exchanges.
fn read_exchange_cursors(
    database_path: &Path,
    chain_id: i64,
) -> Result<Vec<ExchangeResumeState>, degenbot_db::DbError> {
    let (database, _schema_state) = PoolUpdaterDb::open_read_only(database_path)?;
    database.exchange_resume_cursors(chain_id)
}

/// The run's intended start block, mirroring the core's own
/// `initial_start_block`: the minimum `last_update_block + 1` across the
/// active exchanges (a never-updated exchange starts at 1). An empty
/// registration set falls back to the requested target.
fn initial_run_start_block(cursors: &[ExchangeResumeState], to_block: u64) -> u64 {
    cursors
        .iter()
        .map(|row| {
            row.last_update_block
                .map_or(1, |block| u64::try_from(block).unwrap_or(0) + 1)
        })
        .min()
        .unwrap_or(to_block)
        .max(1)
}

/// `pool verify`.
fn verify(
    ctx: &CliContext<'_>,
    rpc_url: &str,
    chain_id: i64,
    block_number: u64,
    pool: &str,
    family: PoolFamily,
    pool_manager: Option<&str>,
) -> Result<PoolReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let (computed, target) = {
        let (database, _schema_state) = PoolUpdaterDb::open_read_only(&database_path)?;
        resolve_verify_target(&database, chain_id, pool, family, pool_manager)?
    };
    // The arm verifies a row stored for `chain_id` against the node, so the
    // provider is bound to that chain: an endpoint serving another chain is
    // refused before any on-chain comparison reports phantom divergences.
    let chain = u64::try_from(chain_id).map_err(|_| {
        CliError::InvalidArgument(format!("chain id {chain_id} is not a valid chain"))
    })?;
    // ONE chain-verified provider for the whole arm, on the process-wide
    // shared runtime — the pattern `run_pool_update` uses for its chunk
    // loop — NOT a fresh runtime + transport built inside `block::block_on`
    // per target family (a per-family, per-verification build with its
    // connection tasks destroyed alongside the ad-hoc runtime is the churn
    // that intermittently surfaces as alloy's
    // `TransportErrorKind::BackendGone`). The construction is lazy (the
    // node is dialed only after the committed row above is resolved), the
    // chain binding still runs exactly once (`for_chain` refuses a
    // foreign-chain endpoint before any comparison), and no retry layer is
    // added: a transport failure surfaces as the typed run failure.
    let divergences = shared_runtime_block_on(async {
        note_verify_provider_build();
        let provider =
            degenbot_rpc::provider::AlloyProvider::for_chain(rpc_url, chain, RPC_MAX_RETRIES)
                .await
                .map_err(|err| CliError::BlockResolution(err.to_string()))?;
        verify_liquidity_map_on_chain(&provider, target, &computed, block_number)
            .await
            .map_err(|err| {
                CliError::PoolUpdate(Box::new(PoolUpdateFailure {
                    error: PoolSyncError::Run(err),
                    rpc_url: rpc_url.to_string(),
                    chain_id,
                    from_block: Some(block_number),
                    to_block: Some(block_number),
                    resume: None,
                }))
            })
    })??;
    Ok(PoolReport::Verified {
        pool: pool.to_string(),
        family,
        block_number,
        divergences,
    })
}

/// Drive `fut` on the process-wide shared runtime — the `&'static`
/// `degenbot_core::runtime::get_runtime()` singleton the updater cores
/// drive — instead of building a throwaway `Builder` runtime per call.
/// Same nesting constraint as [`crate::block::block_on`]: the arm must not
/// run from inside another runtime.
///
/// # Errors
///
/// [`CliError::RuntimeNested`] when called from inside an existing runtime.
pub(crate) fn shared_runtime_block_on<F: Future>(fut: F) -> Result<F::Output, CliError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(CliError::RuntimeNested);
    }
    Ok(get_runtime().block_on(fut))
}

/// The process-lifetime count of `pool verify` transport builds (the
/// `for_chain` site above). The lifecycle contract to pin: ONE build per
/// verify run — zero when the arm fails before the node is needed, and
/// never one per target family.
static VERIFY_PROVIDER_BUILDS: AtomicU64 = AtomicU64::new(0);

fn note_verify_provider_build() {
    VERIFY_PROVIDER_BUILDS.fetch_add(1, Ordering::Relaxed);
}

/// The instrumented transport-build count — a test-visible seam so the
/// one-build-per-run contract is pinnable offline (see the crate's
/// `pool_verify_lifecycle` test).
#[doc(hidden)]
#[must_use]
pub fn verify_provider_build_count() -> u64 {
    VERIFY_PROVIDER_BUILDS.load(Ordering::Relaxed)
}

/// Reset the transport-build counter to zero, returning the previous value.
#[doc(hidden)]
#[must_use]
pub fn reset_verify_provider_build_count() -> u64 {
    VERIFY_PROVIDER_BUILDS.swap(0, Ordering::Relaxed)
}

/// Resolve the verify target and load the pool's committed state + full
/// liquidity map through ONE diagnostic read transaction.
fn resolve_verify_target(
    database: &PoolUpdaterDb<'_>,
    chain_id: i64,
    pool: &str,
    family: PoolFamily,
    pool_manager: Option<&str>,
) -> Result<(ComputedLiquidityUpdate, LiquidityMapTarget), CliError> {
    match family {
        PoolFamily::V3 => {
            let address: Address = pool
                .parse()
                .map_err(|_| CliError::InvalidAddress(pool.to_string()))?;
            let key = address.to_checksum(None);
            let computed = database
                .verification(|tx| tx.v3_verification_state(chain_id, &key))?
                .ok_or_else(|| {
                    CliError::InvalidArgument(format!(
                        "v3 pool {key} not found on chain {chain_id}"
                    ))
                })?
                .into_update();
            Ok((computed, LiquidityMapTarget::V3(address)))
        }
        PoolFamily::V4 => {
            let manager = pool_manager.ok_or_else(|| {
                CliError::InvalidArgument(
                    "--pool-manager is required for --family v4 (the PoolManager singleton)."
                        .to_string(),
                )
            })?;
            let manager: Address = manager
                .parse()
                .map_err(|_| CliError::InvalidAddress(manager.to_string()))?;
            let pool_id =
                B256::from_str(pool).map_err(|_| CliError::InvalidAddress(pool.to_string()))?;
            let computed = database
                .for_v4_manager_verification(manager, true)
                .verification(|tx| tx.v4_verification_state(pool, chain_id))?
                .ok_or_else(|| {
                    CliError::InvalidArgument(format!(
                        "v4 pool {pool} not found on chain {chain_id}"
                    ))
                })?
                .into_update();
            Ok((
                computed,
                LiquidityMapTarget::V4 {
                    pool_manager: manager,
                    pool_id,
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    //! The finished run's verdict: one projection renders it, so a caller's
    //! stale latch can never relabel a report the run itself already stated.

    use degenbot_db::sync::StopReason;

    use super::*;

    #[test]
    #[expect(clippy::expect_used)]
    fn v4_replay_validation_refuses_early_without_naming_the_archive_endpoint() {
        let secret = "https://archive.example.invalid/SECRET-TOKEN";
        let missing_archive = validate_v4_replay("", Some(Path::new("/tmp/manifest.json")), None)
            .expect_err("replay without an archive node refuses");
        assert!(missing_archive.to_string().contains("--v4-archive-node"));
        let missing_manifest = validate_v4_replay(secret, None, None)
            .expect_err("replay without the validated manifest refuses");
        let message = missing_manifest.to_string();
        assert!(message.contains("--registry-manifest"), "{message}");
        assert!(
            !message.contains("SECRET-TOKEN"),
            "the endpoint never renders: {message}"
        );
        let zero_limit = validate_v4_replay(secret, Some(Path::new("/tmp/manifest.json")), Some(0))
            .expect_err("a zero scan limit refuses");
        assert!(!zero_limit.to_string().contains("SECRET-TOKEN"));
        assert!(
            validate_v4_replay(secret, Some(Path::new("/tmp/manifest.json")), Some(3)).is_ok(),
            "a complete replay request validates"
        );
    }

    #[test]
    fn replay_progress_sink_tracks_committed_totals_and_high_water() {
        fn progress(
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
        sink.report_chunk(&progress(150, 2, 3, true));
        sink.report_chunk(&progress(200, 1, 4, true));
        sink.report_chunk(&progress(999, 50, 60, false));
        assert_eq!(sink.committed_chunks(), 2, "only committed events tally");
        assert_eq!(sink.committed_through(), 200, "the committed high-water");
        assert_eq!(sink.pools_written(), 3);
        assert_eq!(sink.liquidity_applies(), 7);
    }

    #[test]
    #[expect(clippy::panic)]
    fn cancelled_scan_report_carries_the_actual_committed_range_count() {
        let report = cancelled_scan_report(1, 37);
        let PoolReport::UpdateCancelled {
            committed_through,
            chunks_committed,
            total_pools_written,
            total_liquidity_applies,
            ..
        } = report
        else {
            panic!("expected a cancelled report, got {report:?}");
        };
        assert_eq!(
            chunks_committed, 37,
            "a cancelled scan reports its committed ranges, not zeros"
        );
        assert_eq!(committed_through, 0, "no block watermark is fabricated");
        assert_eq!(total_pools_written, 0, "no bootstrap ran");
        assert_eq!(total_liquidity_applies, 0, "no bootstrap ran");
    }

    fn sync_report(outcome: StopReason) -> PoolSyncReport {
        PoolSyncReport {
            chain_id: 1,
            from_block: 100,
            to_block: 200,
            deferred_above: None,
            committed_through: Some(200),
            chunks_committed: 2,
            total_pools_written: 4,
            total_liquidity_applies: 8,
            outcome,
        }
    }

    #[test]
    fn target_complete_is_completed_regardless_of_the_latch() {
        let synced = pool_sync_report(sync_report(StopReason::TargetComplete));
        assert!(
            matches!(
                &synced,
                PoolReport::Synced {
                    outcome: StopReason::TargetComplete,
                    ..
                }
            ),
            "the report states the reason the run recorded, whoever asked for the stop: {synced:?}"
        );
        let updated = pool_update_report(
            sync_report(StopReason::TargetComplete),
            RunStop::of(StopReason::TargetComplete),
            None,
        );
        assert!(
            matches!(&updated, PoolReport::Updated { .. }),
            "a completion is never relabelled a cancel: {updated:?}"
        );
    }

    #[test]
    fn a_cancelled_run_reports_the_reason_the_run_recorded() {
        let cancelled = StopReason::Cancelled;
        let synced = pool_sync_report(sync_report(cancelled));
        assert!(
            matches!(
                &synced,
                PoolReport::Synced {
                    outcome: StopReason::Cancelled,
                    ..
                }
            ),
            "the run's own terminal reason is the report's; the console never re-derives it: {synced:?}"
        );
        let stopped = pool_update_report(sync_report(cancelled), RunStop::of(cancelled), None);
        assert!(
            matches!(&stopped, PoolReport::UpdateCancelled { .. }),
            "the recorded cancel is the cancel arm: {stopped:?}"
        );
    }

    #[test]
    fn a_capped_update_is_the_completed_verdict_not_a_cancel() {
        let capped = StopReason::AdministrativeStop;
        assert!(
            matches!(
                pool_update_report(sync_report(capped), RunStop::of(capped), None),
                PoolReport::Updated { .. }
            ),
            "a cap that landed short is the run's completion, not a cancel"
        );
    }
}
