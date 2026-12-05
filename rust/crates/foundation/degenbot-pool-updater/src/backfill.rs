//! The forward-only pool backfill driver (ADR-111 D1-D4/D7, ADR-112 D5/D6).
//!
//! One run owns one chain's unprocessed exchange scopes. It takes the advisory
//! target preview with no guard held, selects the exchanges that preview still
//! leaves unprocessed, acquires their ONE sorted multi-scope
//! [`ProjectionWriterGuard`] and [`PoolBackfillWriter`], classifies each stored
//! cursor origin before any chain observation, takes the authoritative
//! latest/finalized observation that wins any preview disagreement, and then
//! drives the shared fetch/compute/verify pipeline chunk by chunk. Every chunk
//! commits through [`degenbot_db::sync::PoolBackfillChunkTx`], whose one
//! transaction carries the relational apply, every exchange row's
//! marker/`forward` origin, every scope's registry mirror, and every held fence
//! reconciliation.
//!
//! A pool cursor is origin-first and hash-free: `ColdBoot` claims no position
//! and begins at block 1, `Forward` resumes at the stored marker plus one. There
//! is no terminal hash, no continuous observation, and no reorg restore; the
//! recovery contract is detect-and-reset, and the completeness claim is the
//! numeric marker plus the origin (ADR-111 D3/D4).
//!
//! Two target rules are structural rather than conventional. A numeric target is
//! exact and reads nothing; the default target is the finalized-bounded ceiling
//! `min(finalized, latest - DEFAULT_REORG_HORIZON)`, never the bare tip. A
//! preview refusal, an above-ceiling target, an unsupported `finalized` tag, and
//! a failed `finalized` observation are all typed refusals with no fallback
//! target. One run-scoped `eth_chainId` binding precedes every chunk, so an
//! endpoint serving another chain is refused before any chain-local evidence is
//! fetched and no chunk pays its own chain observation.
//!
//! The driver writes through the run's [`PoolUpdaterDb`] handle and never
//! through a connection of its own: [`PoolBackfillWriter`] borrows that handle
//! for the run's lifetime and takes its lock inside acquisition, each chunk
//! commit, and the terminal stop, so no lock, connection, or transaction here
//! crosses an RPC.
//!
//! TWO STOP SOURCES, ONE ENGINE (ADR-111 D1). The forward-only arm resolves its
//! request against the chain's ceiling and retires at the cutover; the unified
//! engine (`run_pool_sync`) resolves a [`StoppingPolicy`] against the head its own
//! observation reports and caps it at the observed finalized watermark, so every
//! span it commits is a [`JournalFreeChunk`] minted by the shared
//! [`journal_free_chunk`] selector. The chunk loop, the cursor classification,
//! the fetch/compute/verify pipeline, the atomic commit, and the ONE terminal
//! epilogue are the same for both: the arms differ in where they stop and in
//! nothing else.
//!
//! This driver IS the pool updater's chunk loop. The public entry point
//! ([`crate::run::run_pool_update`]) states one
//! [`PoolBackfillSpec`] and map this driver's report onto their own report
//! shape; the relational apply it persists through
//! ([`crate::run::apply_chunk_relations`]) is the one the replay goldens
//! pin. Chunk telemetry and the throttled operator progress line are emitted
//! here, at the chunk boundary the shared `ChunkProgress` already names.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use alloy::eips::BlockNumberOrTag;
use alloy::network::Ethereum;
use alloy::providers::Provider;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::get_runtime;
use degenbot_db::sync::{
    journal_free_chunk, BranchCursor, ChunkCommitError, ChunkRefusal, CursorOrigin,
    DiagnosticWrite, FinalizedWatermark, FollowCandidate, JournalFreeChunk, JournalFreeTarget,
    Mode, PoolBackfillWriter, PoolChunkEvidence, PoolCursor, PoolFollowEvidence, PreviewGuard,
    ProjectionFamily, ProjectionId, ProjectionWriterGuard, ResolvedStop, RunOutcome, RunRecord,
    RunRegistry, RunStart, StopReason, StoppingPolicy, SurvivingAnchor, SyncError, TargetSpec,
    TouchedPool,
};
use degenbot_db::{
    DbError, PoolUpdaterDb, VerificationPass, VerificationPassKind, VerificationPassOutcome,
};
use degenbot_rpc::block_target::{
    observe_target_ceiling, resolve_target, BlockTargetError, BlockTargetRequest, ResolvedTarget,
    TargetObservations,
};
use degenbot_rpc::chain_evidence::{resolve_anchor_at, ChainEvidenceError};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use crate::fetch::{
    fetch_pool_created_logs_for_spec, fetch_v3_liquidity_logs_grouped,
    fetch_v4_liquidity_logs_grouped, PoolFamily,
};
use crate::run::{
    apply_chunk_relations, compute_preverified_liquidity, map_pool_creations,
    verify_precomputed_maps, ChunkInputs, ChunkProgress, PoolCreationToWrite, ProgressSink,
    ResetDoor, RunError,
};
use crate::spec::{load_active_exchange_specs, ExchangeSpec};
use crate::verify::{
    inherited_map_present, inherited_pass_due, should_run_full_verify_at_interval,
    verify_all_pools_pre_commit, verify_inherited_map, PoolMapDivergence, PreCommitFullVerifyCtx,
};

/// The command family a pool backfill run's admission records: the registry
/// compares a repeated refused request by (target text, family), so the family
/// names the command rather than the crate.
pub const POOL_BACKFILL_FAMILY: &str = "pool-backfill";

/// The command family a unified pool run's admission records: the same
/// (target text, family) identity shape the forward-only arm states, so the two
/// surfaces never mistake one command's refused request for the other's.
pub const POOL_SYNC_FAMILY: &str = "pool-sync";

/// The canonical token a request without a target records: the default request
/// is one request, so it needs one identity rather than an absent one.
const DEFAULT_TARGET_SPEC: &str = "default";

/// The first block a cold-boot exchange is processed from: block 1, one past the
/// genesis marker an `exchanges` row cannot state as "processed".
const COLD_BOOT_START: u64 = 1;

/// Every knob ONE forward-only pool backfill run is parameterized by: what to
/// reach, how to chunk it, which market-wide verification policies to run, the
/// cooperative cancel flag, the per-chunk progress sink, and the injected
/// provider.
///
/// The target travels in both forms on purpose. [`BlockTargetRequest`] is what
/// resolution reads; the raw text is what the run registry records, so a refused
/// request is recognized as the same request on the next attempt.
pub struct PoolBackfillSpec {
    /// The chain whose exchanges this run advances.
    pub chain_id: i64,
    /// The parsed target request.
    pub target: BlockTargetRequest,
    /// The raw target text the request came from, when it came from one.
    pub target_text: Option<String>,
    /// The chunk width in blocks. Must be non-zero.
    pub chunk_size: u64,
    /// The widest block range a single `eth_getLogs` request may span. Must be
    /// non-zero.
    pub max_block_range: u64,
    /// Stop after committing this many chunks; `None` runs through the target.
    pub max_chunks: Option<usize>,
    /// The additional market-wide verification interval gate, when enabled.
    pub verify_all_interval: Option<u64>,
    /// Whether the run's final chunk carries a market-wide verification.
    pub verify_all_at_completion: bool,
    /// The cooperative cancel flag, checked at each chunk boundary.
    pub cancel: Arc<AtomicBool>,
    /// The per-chunk progress sink.
    pub progress: Arc<dyn ProgressSink>,
    /// The injected provider (ADR-068 D5): the ERASED provider the target API
    /// resolves over and the run wraps for its own fetches.
    pub provider: Arc<dyn Provider<Ethereum>>,
    /// When the run's acquisition happens, in Unix milliseconds.
    pub now_ms: i64,
}

/// The final report from one forward-only pool backfill run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolBackfillReport {
    /// The chain the run processed.
    pub chain_id: i64,
    /// The lowest block this run had to process: the coldest selected exchange's
    /// next block.
    pub from_block: u64,
    /// The concrete target the run resolved, whether or not it reached it. The
    /// unified engine states the journal-free stop here: the lower of its own
    /// request and the observed finalized watermark.
    pub to_block: u64,
    /// The blocks the run's own request named above that watermark, which are
    /// follow-phase work and no journal-free advance (ADR-111 D2). `None` when
    /// the request sat at or below the watermark.
    pub deferred_above: Option<u64>,
    /// The common terminal height of the run's last committed chunk. `None` when
    /// no chunk committed, and never an overstatement of durable progress.
    pub committed_through: Option<u64>,
    /// The chunks this run committed.
    pub chunks_committed: usize,
    /// The pool-creation rows this run wrote.
    pub total_pools_written: usize,
    /// The per-pool liquidity applies this run persisted.
    pub total_liquidity_applies: usize,
    /// The terminal disposition the run recorded in the registry.
    pub outcome: StopReason,
}

/// A pool backfill refusal: a typed target refusal, a coordination refusal, or a
/// shared-pipeline failure.
#[derive(Debug, thiserror::Error)]
pub enum PoolBackfillError {
    /// The target was refused, and there is no fallback target.
    #[error("block target: {0}")]
    Target(#[from] BlockTargetError),
    /// The run registry, the fence hierarchy, or the typed chunk capability
    /// refused the run. The refused chunk rolled back, so nothing advanced.
    #[error("backfill coordination: {0}")]
    Sync(#[from] SyncError),
    /// The injected endpoint is not the run's chain: the run-scoped binding
    /// refused it before any chunk evidence, so nothing was fetched or written.
    #[error("chain evidence: {0}")]
    Chain(#[from] ChainEvidenceError),
    /// The shared pipeline refused: a log fetch or decode, a verification
    /// divergence, or the relational apply. The chunk's transaction rolled back.
    #[error("{0}")]
    Run(#[from] RunError),
}

impl From<ProviderError> for PoolBackfillError {
    fn from(error: ProviderError) -> Self {
        Self::Run(RunError::Provider(error))
    }
}

impl From<DbError> for PoolBackfillError {
    fn from(error: DbError) -> Self {
        Self::Run(RunError::Db(error))
    }
}

/// Run one forward-only pool backfill over the run's own write handle. The sync
/// entry point: the driver blocks on the process-wide shared runtime for its RPC
/// phases, so it MUST NOT be called from within any tokio runtime context (the
/// same constraint every pool entry point carries).
///
/// [`PoolUpdaterDb`] is the run's write authority: it owns the ONE connection
/// the run's reads and its chunk commits use, and [`PoolBackfillWriter`] takes
/// that connection's lock inside acquisition, each chunk commit, and the
/// terminal stop. Nothing here holds a lock, a connection, or a transaction
/// across an RPC.
///
/// # Errors
///
/// See [`PoolBackfillError`].
pub fn run_pool_backfill(
    db: &PoolUpdaterDb<'_>,
    spec: PoolBackfillSpec,
) -> Result<PoolBackfillReport, PoolBackfillError> {
    if spec.chunk_size == 0 || spec.max_block_range == 0 {
        return Err(RunError::Provider(ProviderError::InvalidBlockRange { from: 1, to: 0 }).into());
    }
    if db.main_database_file().is_none() {
        return Err(no_database().into());
    }
    let specs = load_active_exchange_specs(db, spec.chain_id).map_err(RunError::from)?;
    drive(db, specs, spec)
}

/// The driver body of [`run_pool_backfill`].
///
/// No database guard is held across an RPC: the preview and the fetch phases run
/// with no lock, the read pass takes the handle's lock only inside short
/// synchronous read windows, and the chunk's commit takes its own synchronous
/// window.
#[expect(clippy::too_many_lines)]
fn drive(
    db: &PoolUpdaterDb<'_>,
    specs: Vec<ExchangeSpec>,
    spec: PoolBackfillSpec,
) -> Result<PoolBackfillReport, PoolBackfillError> {
    let PoolBackfillSpec {
        chain_id,
        target,
        target_text,
        chunk_size,
        max_block_range,
        max_chunks,
        verify_all_interval,
        verify_all_at_completion,
        cancel,
        progress,
        provider,
        now_ms,
    } = spec;
    let database = db
        .main_database_file()
        .ok_or_else(|| PoolBackfillError::from(no_database()))?;
    let rt = get_runtime();
    let registry = RunRegistry::new(database)?;
    let request = RequestIdentity::new(target_text.as_deref());
    let projections = specs
        .iter()
        .map(|exchange| ProjectionId::pool_exchange(database, chain_id, exchange.id))
        .collect::<Result<Vec<_>, _>>()?;

    // ADR-111 D2: the advisory preview, taken BEFORE any fence is held. A numeric
    // target resolves exactly and reads nothing. A preview that fails is still a
    // registry event: a run-less diagnostic over the scopes the run had not yet
    // ruled out.
    let preview = match rt.block_on(resolve_target(&provider, target)) {
        Ok(preview) => preview,
        Err(error) => {
            return Err(record_preview_refusal(
                db,
                database,
                &registry,
                &projections,
                chain_id,
                &request,
                &error,
                now_ms,
            ));
        }
    };

    // The preview target bounds which exchanges are unprocessed: a scope at or
    // beyond it is already covered and is excluded, so its fence is never taken.
    let selected: Vec<ExchangeSpec> = specs
        .into_iter()
        .filter(|exchange| unprocessed_at(exchange.last_update_block, preview.block))
        .collect();
    if selected.is_empty() {
        return Ok(PoolBackfillReport {
            chain_id,
            from_block: preview.block.saturating_add(1),
            to_block: preview.block,
            deferred_above: None,
            committed_through: None,
            chunks_committed: 0,
            total_pools_written: 0,
            total_liquidity_applies: 0,
            outcome: StopReason::AlreadyAdvanced,
        });
    }
    let selected_projections = selected
        .iter()
        .map(|exchange| ProjectionId::pool_exchange(database, chain_id, exchange.id))
        .collect::<Result<Vec<_>, _>>()?;
    let previous = previous_records(db, &registry, &selected_projections)?;
    let pending_action_resolved = previous
        .iter()
        .any(|record| names_pending_action(record.as_ref(), &request));
    if pending_action_resolved {
        if let Err(error) = eligibility(&provider, target, preview) {
            return Err(record_preview_refusal(
                db,
                database,
                &registry,
                &projections,
                chain_id,
                &request,
                &error,
                now_ms,
            ));
        }
    }

    let alloy_provider = Arc::new(AlloyProvider::from_provider(Arc::clone(&provider)));
    let fetcher = LogFetcher::new(Arc::clone(&alloy_provider), max_block_range);
    let flow = BackfillFlow {
        db,
        provider: &provider,
        alloy_provider: &alloy_provider,
        fetcher: &fetcher,
        chain_id,
        stop: StopSource::Ceiling {
            request: target,
            preview,
        },
        chunk_size,
        max_chunks,
        verify_all_interval,
        verify_all_at_completion,
        cancel: &cancel,
        progress: &progress,
        now_ms,
        started: Instant::now(),
        poll_ms: 0,
        checkpoint_cadence: 0,
    };
    drive_selected(
        db,
        &registry,
        &selected,
        &selected_projections,
        pending_action_resolved,
        &request,
        &flow,
    )
}

/// Run one unified pool run over the chain's active exchanges (ADR-111 D1,
/// Q10/Q25/Q11).
///
/// The policy decides where the run stops and nothing else: `sync` follows until
/// the caller's interrupt, `update` stops at its target, and both resolve that stop
/// against the head this run observes. THE RULE then caps it at the observed
/// finalized watermark, so every committed span is a journal-free chunk and the
/// blocks above the watermark are reported as deferred follow-phase work.
///
/// # Errors
///
/// Every refusal the forward-only arm states, minus the retiring ceiling's: the
/// coordination refusals, the chain-binding refusals, and the shared pipeline's.
pub fn run_pool_sync(
    db: &PoolUpdaterDb<'_>,
    spec: PoolSyncSpec,
) -> Result<PoolBackfillReport, PoolBackfillError> {
    let PoolSyncSpec {
        chain_id,
        stopping,
        chunk_size,
        max_block_range,
        max_chunks,
        verify_all_interval,
        verify_all_at_completion,
        cancel,
        progress,
        provider,
        now_ms,
        poll_ms,
        checkpoint_cadence,
    } = spec;
    if chunk_size == 0 || max_block_range == 0 {
        return Err(RunError::Provider(ProviderError::InvalidBlockRange { from: 1, to: 0 }).into());
    }
    let Some(database) = db.main_database_file() else {
        return Err(no_database().into());
    };
    let registry = RunRegistry::new(database)?;
    let specs = load_active_exchange_specs(db, chain_id).map_err(RunError::from)?;
    if specs.is_empty() {
        return Ok(PoolBackfillReport {
            chain_id,
            from_block: 1,
            to_block: 1,
            deferred_above: None,
            committed_through: None,
            chunks_committed: 0,
            total_pools_written: 0,
            total_liquidity_applies: 0,
            outcome: StopReason::AlreadyAdvanced,
        });
    }
    // A policy that names its block filters the scope set before the fence is
    // taken, so a scope at or past that block is already advanced for this run: it
    // takes no fence, no registry record, and no chunk (ADR-111 D2/D4). A policy
    // that resolves its stop from the chain cannot filter without a chain read,
    // and a refused acquisition reads nothing, so it keeps the full set until the
    // observation below.
    let named = stopping.named_block();
    let specs: Vec<ExchangeSpec> = specs
        .into_iter()
        .filter(|exchange| {
            named.is_none_or(|stop| unprocessed_at(exchange.last_update_block, stop))
        })
        .collect();
    if specs.is_empty() {
        return Ok(PoolBackfillReport {
            chain_id,
            from_block: 1,
            to_block: 1,
            deferred_above: None,
            committed_through: None,
            chunks_committed: 0,
            total_pools_written: 0,
            total_liquidity_applies: 0,
            outcome: StopReason::AlreadyAdvanced,
        });
    }
    let projections = specs
        .iter()
        .map(|exchange| ProjectionId::pool_exchange(database, chain_id, exchange.id))
        .collect::<Result<Vec<_>, _>>()?;
    let request = RequestIdentity::sync(stopping);
    let alloy_provider = Arc::new(AlloyProvider::from_provider(Arc::clone(&provider)));
    let fetcher = LogFetcher::new(Arc::clone(&alloy_provider), max_block_range);
    let flow = BackfillFlow {
        db,
        provider: &provider,
        alloy_provider: &alloy_provider,
        fetcher: &fetcher,
        chain_id,
        stop: StopSource::Policy(stopping),
        chunk_size,
        max_chunks,
        verify_all_interval,
        verify_all_at_completion,
        cancel: &cancel,
        progress: &progress,
        now_ms,
        started: Instant::now(),
        poll_ms,
        checkpoint_cadence,
    };
    drive_selected(db, &registry, &specs, &projections, false, &request, &flow)
}

/// The acquisition and ONE terminal epilogue every pool run shares: one sorted
/// multi-scope guard, one admitted run over the selected scopes, the flow's own
/// chunk loop, and the terminal outcome recorded before the fences are released
/// (ADR-111 D4/D8).
fn drive_selected(
    db: &PoolUpdaterDb<'_>,
    registry: &RunRegistry,
    selected: &[ExchangeSpec],
    selected_projections: &[ProjectionId],
    pending_action_resolved: bool,
    request: &RequestIdentity,
    flow: &BackfillFlow<'_>,
) -> Result<PoolBackfillReport, PoolBackfillError> {
    let Some(database) = db.main_database_file() else {
        return Err(no_database().into());
    };
    let guard = ProjectionWriterGuard::acquire(database, selected_projections)?;
    let mut writer = PoolBackfillWriter::acquire(
        db,
        registry,
        guard,
        &RunStart {
            mode: flow.mode(),
            target_spec: Some(request.target_spec.clone()),
            family: Some(request.family.clone()),
            pending_action_resolved,
            now_ms: flow.now_ms,
        },
    )?;
    let outcome = flow.drive(&mut writer, selected);
    let reason = match &outcome {
        Ok(report) => report.outcome,
        Err(error) => stop_reason(error),
    };
    let last_error = outcome.as_ref().err().map(ToString::to_string);
    let stopped = writer.stop(RunOutcome { reason, last_error }, flow.now_ms());
    terminal_exit(outcome, stopped, flow.chain_id)
}

/// Every knob ONE unified pool run is parameterized by: where it stops, how it
/// chunks the advance, which verification policies it runs, the cooperative cancel
/// flag, the per-chunk progress sink, and the injected provider.
pub struct PoolSyncSpec {
    /// The chain whose exchanges this run advances.
    pub chain_id: i64,
    /// Where the run stops: the `update` target resolved at run start, or the
    /// caller's own interrupt (ADR-111 D1).
    pub stopping: StoppingPolicy,
    /// The chunk width in blocks. Must be non-zero.
    pub chunk_size: u64,
    /// The widest block range a single `eth_getLogs` request may span. Must be
    /// non-zero.
    pub max_block_range: u64,
    /// Stop after committing this many chunks; `None` runs through the
    /// journal-free stop.
    pub max_chunks: Option<usize>,
    /// The additional market-wide verification interval gate, when enabled.
    pub verify_all_interval: Option<u64>,
    /// Whether the run's final chunk carries a market-wide verification.
    pub verify_all_at_completion: bool,
    /// The cooperative cancel flag, checked at each chunk boundary.
    pub cancel: Arc<AtomicBool>,
    /// The per-chunk progress sink.
    pub progress: Arc<dyn ProgressSink>,
    /// The injected provider (ADR-068 D5).
    pub provider: Arc<dyn Provider<Ethereum>>,
    /// When the run's acquisition happens, in Unix milliseconds.
    pub now_ms: i64,
    /// How long a caught-up follow pass waits before it re-observes the head.
    pub poll_ms: u64,
    /// Capture a checkpoint every this many followed blocks; `0` captures only the
    /// catch-up's baseline.
    pub checkpoint_cadence: u64,
}

/// The longest single sleep inside one idle poll: a cooperative cancel is observed
/// within one slice, never after the whole poll.
const IDLE_SLICE_MS: u64 = 50;

/// One exchange's follow evidence for the block a follow chunk commits.
struct FollowBlock {
    exchange_id: i64,
    anchor: ChainAnchor,
}

/// Every projection the writer holds, in its sorted acquisition order.
fn held_projections(writer: &PoolBackfillWriter<'_>) -> Vec<ProjectionId> {
    writer
        .scopes()
        .iter()
        .map(|scope| scope.projection().clone())
        .collect()
}

/// Every pool identity one chunk's inputs name: its creations and the pools whose
/// liquidity events it carries.
fn touched_pools(inputs: &ChunkInputs) -> Vec<TouchedPool> {
    let mut touched = Vec::new();
    for creation in &inputs.pool_creations {
        match creation {
            PoolCreationToWrite::V2 { row, .. } => touched.push(TouchedPool::Pool {
                address: row.address,
            }),
            PoolCreationToWrite::V3 { row, .. } => touched.push(TouchedPool::Pool {
                address: row.address,
            }),
            PoolCreationToWrite::V4 { row, .. } => touched.push(TouchedPool::ManagedPool {
                pool_hash: row.pool_hash.clone(),
            }),
        }
    }
    for address in inputs.v3_liquidity.keys() {
        touched.push(TouchedPool::Pool { address: *address });
    }
    for pool_hash in inputs.v4_liquidity.keys() {
        touched.push(TouchedPool::ManagedPool {
            pool_hash: pool_hash.clone(),
        });
    }
    touched.sort();
    touched.dedup();
    touched
}

fn no_database() -> RunError {
    RunError::Db(DbError::Decode(
        "a forward-only pool backfill needs a file-backed database: its fences name a path"
            .to_string(),
    ))
}

/// Where a pool run's stop comes from (ADR-111 D1): the retiring forward-only arm
/// resolves a request against the chain's ceiling, and the unified engine resolves
/// a stopping policy at the observed finalized watermark.
#[derive(Debug, Clone, Copy)]
enum StopSource {
    /// The forward-only arm's request, resolved and validated against the ceiling.
    Ceiling {
        /// The request the run's target came from.
        request: BlockTargetRequest,
        /// The advisory preview the request resolved to.
        preview: ResolvedTarget,
    },
    /// The unified engine's policy, capped by the observed watermark (D2).
    Policy(StoppingPolicy),
}

/// One run's flow: the chunk loop, its cursor classification, and the clock its
/// registry writes are stated against.
struct BackfillFlow<'a> {
    db: &'a PoolUpdaterDb<'a>,
    /// The provider the target API resolves over.
    provider: &'a Arc<dyn Provider<Ethereum>>,
    alloy_provider: &'a Arc<AlloyProvider>,
    fetcher: &'a LogFetcher,
    chain_id: i64,
    stop: StopSource,
    chunk_size: u64,
    max_chunks: Option<usize>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
    cancel: &'a AtomicBool,
    progress: &'a Arc<dyn ProgressSink>,
    now_ms: i64,
    started: Instant,
    poll_ms: u64,
    checkpoint_cadence: u64,
}

impl BackfillFlow<'_> {
    /// The registry mode the run records: the forward-only arm is a backfill, and the
    /// unified engine is a continuous run whatever its stopping policy (ADR-111 D1).
    const fn mode(&self) -> Mode {
        match self.stop {
            StopSource::Ceiling { .. } => Mode::Backfill,
            StopSource::Policy(_) => Mode::Continuous,
        }
    }

    /// The run's clock: the acquisition time advanced by the run's own elapsed
    /// time, so every registry write states a monotonic wall time.
    fn now_ms(&self) -> i64 {
        let elapsed = i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        self.now_ms.saturating_add(elapsed)
    }

    /// Drive one run to its stop: classify every held cursor, resolve the stop the
    /// run's own source names against the authoritative fresh observation, and then
    /// commit chunk after chunk.
    ///
    /// A cancel raised before the run starts is answered FIRST: the operator
    /// asked for a stop, so the run states no position it did not read and
    /// refuses nothing it was not asked to continue.
    fn drive(
        &self,
        writer: &mut PoolBackfillWriter,
        specs: &[ExchangeSpec],
    ) -> Result<PoolBackfillReport, PoolBackfillError> {
        if self.cancel.load(Ordering::Acquire) {
            let from_block = writer
                .scopes()
                .iter()
                .map(|scope| {
                    scope
                        .cursor()
                        .height()
                        .map_or(COLD_BOOT_START, |height| height.saturating_add(1))
                })
                .min()
                .unwrap_or(COLD_BOOT_START);
            return Ok(self.report(
                from_block,
                self.unresolved_stop(from_block),
                StopReason::AdministrativeStop,
            ));
        }
        let scopes = Self::scopes(writer, specs)?;
        let from_block = scopes
            .iter()
            .map(|scope| scope.start)
            .min()
            .unwrap_or(COLD_BOOT_START);
        match self.stop {
            StopSource::Ceiling { request, preview } => {
                self.drive_ceiling(writer, specs, request, preview, &scopes, from_block)
            }
            StopSource::Policy(policy) => {
                self.drive_policy(writer, specs, policy, &scopes, from_block)
            }
        }
    }

    /// The block a run that stopped before resolving its stop states: the
    /// forward-only arm's preview, and the unified engine's first block, which is
    /// the one position an unobserved run has read.
    fn unresolved_stop(&self, from_block: u64) -> u64 {
        match self.stop {
            StopSource::Ceiling { preview, .. } => preview.block,
            StopSource::Policy(_) => from_block,
        }
    }

    /// The forward-only arm's stop: its request resolved and validated against the
    /// chain's ceiling, then the one chunk loop (ADR-111 D1's retiring arm).
    ///
    /// The coverage judgment comes before any observation: a scope that reached
    /// the preview target between selection and acquisition is already covered,
    /// so an all-covered run pays no ceiling read at all. Only a run with real
    /// work left resolves (and validates) the target it will reach.
    fn drive_ceiling(
        &self,
        writer: &mut PoolBackfillWriter,
        specs: &[ExchangeSpec],
        request: BlockTargetRequest,
        preview: ResolvedTarget,
        scopes: &[ScopeStart],
        from_block: u64,
    ) -> Result<PoolBackfillReport, PoolBackfillError> {
        let mut report = self.report(from_block, preview.block, StopReason::TargetComplete);
        if scopes.iter().all(|scope| scope.start > preview.block) {
            report.outcome = StopReason::AlreadyAdvanced;
            return Ok(report);
        }
        self.bind_chain(writer)?;
        let (target, observations) = self.concrete_target(request, preview)?;
        report.to_block = target;
        observations.validate(target)?;
        if scopes.iter().all(|scope| scope.start > target) {
            report.outcome = StopReason::AlreadyAdvanced;
            return Ok(report);
        }
        let target = JournalFreeTarget::resolve(
            target,
            FinalizedWatermark::observed(observations.finalized),
        );
        self.drive_chunks(writer, specs, target, target.stop(), report)
    }

    /// The unified engine's stop: the policy resolved ONCE against the head this
    /// run observes, capped at the observed finalized watermark by THE RULE
    /// (ADR-111 D1/D2/D4). A request above that watermark is named as deferred
    /// follow-phase work and never advanced journal-free.
    fn drive_policy(
        &self,
        writer: &mut PoolBackfillWriter,
        specs: &[ExchangeSpec],
        policy: StoppingPolicy,
        scopes: &[ScopeStart],
        from_block: u64,
    ) -> Result<PoolBackfillReport, PoolBackfillError> {
        let mut report = self.report(from_block, from_block, StopReason::TargetComplete);
        self.bind_chain(writer)?;
        let observations = get_runtime().block_on(observe_target_ceiling(self.provider))?;
        let watermark = FinalizedWatermark::observed(observations.finalized);
        let requested = policy
            .stop_at(observations.latest)
            .map_or(observations.latest, ResolvedStop::block);
        let target = JournalFreeTarget::resolve(requested, watermark);
        report.to_block = target.stop();
        report.deferred_above = target.defers(requested).then_some(requested);
        if !scopes.iter().all(|scope| scope.start > target.stop()) {
            report = self.drive_chunks(writer, specs, target, requested, report)?;
        } else if policy.is_bounded() {
            report.outcome = exhausted_outcome(target, requested, false);
            return Ok(report);
        }
        self.mint_baseline(writer, target)?;
        match policy {
            StoppingPolicy::Update(_) => Ok(report),
            StoppingPolicy::Sync => {
                report.to_block = report.committed_through.unwrap_or(report.to_block);
                self.follow(writer, specs, report, target)
            }
        }
    }

    /// Follow the chain one block at a time from the anchor the catch-up minted,
    /// committing every block's frame, deltas, and hash-bearing anchor in the same
    /// transaction as its relational apply (ADR-111 D1/D2/D5).
    ///
    /// A block whose parent is not the anchor an exchange holds is a branch
    /// discontinuity: the exchange rewinds through its retained evidence to the
    /// deepest frame the chain still serves and continues on the replacement branch
    /// (D6). The run's only stop is the caller's interrupt, and it stops through the
    /// one terminal epilogue every other stop takes (D4).
    fn follow(
        &self,
        writer: &mut PoolBackfillWriter,
        specs: &[ExchangeSpec],
        mut report: PoolBackfillReport,
        target: JournalFreeTarget,
    ) -> Result<PoolBackfillReport, PoolBackfillError> {
        let mut reaped: Option<u64> = None;
        loop {
            if self.cancel.load(Ordering::Acquire) {
                report.outcome = StopReason::AdministrativeStop;
                return Ok(report);
            }
            let observations = get_runtime().block_on(observe_target_ceiling(self.provider))?;
            let watermark = FinalizedWatermark::observed(observations.finalized);
            if reaped.is_none_or(|previous| watermark.number() > previous) {
                for projection in held_projections(writer) {
                    writer.reap(&projection, watermark)?;
                }
                reaped = Some(watermark.number());
            }
            let Some(height) = writer
                .scopes()
                .first()
                .and_then(|scope| scope.cursor().height())
            else {
                report.outcome = StopReason::AdministrativeStop;
                return Ok(report);
            };
            if height >= observations.latest {
                if !self.idle_wait() {
                    report.outcome = StopReason::AdministrativeStop;
                    return Ok(report);
                }
                continue;
            }
            let number = height.saturating_add(1);
            let anchor = get_runtime()
                .block_on(resolve_anchor_at(self.alloy_provider, number))
                .map_err(PoolBackfillError::Chain)?;
            let parent = anchor.parent_hash().to_string();
            let mut recovered = false;
            for projection in held_projections(writer) {
                let held = writer.anchor_hash(&projection)?;
                if held.as_deref() != Some(parent.as_str()) {
                    self.rewind(writer, &projection, watermark)?;
                    recovered = true;
                }
            }
            if recovered {
                continue;
            }
            let follows: Vec<FollowBlock> = held_projections(writer)
                .into_iter()
                .map(|projection| {
                    let exchange_id = exchange_id_of(&projection)?;
                    let branch =
                        BranchCursor::new(exchange_id, height, parent.parse().unwrap_or_default())
                            .map_err(|error| {
                                PoolBackfillError::Sync(SyncError::Unknown {
                                    field: "pool follow branch",
                                    value: error.to_string(),
                                })
                            })?;
                    FollowCandidate::next_after(branch, anchor).map_err(|refusal| {
                        PoolBackfillError::Sync(SyncError::Unknown {
                            field: "pool follow candidate",
                            value: refusal.to_string(),
                        })
                    })?;
                    Ok(FollowBlock {
                        exchange_id,
                        anchor,
                    })
                })
                .collect::<Result<Vec<_>, PoolBackfillError>>()?;
            let scopes = Self::scopes(writer, specs)?;
            let committed = self.drive_chunk(
                writer,
                &scopes,
                number,
                target.stop(),
                report.chunks_committed,
                &follows,
            )?;
            report.chunks_committed += 1;
            report.committed_through = Some(number);
            report.to_block = number;
            report.total_pools_written += committed.pools_written;
            report.total_liquidity_applies += committed.liquidity_apply_count;
            if self.checkpoint_cadence > 0 && number % self.checkpoint_cadence == 0 {
                for scope in &scopes {
                    writer.checkpoint(&scope.projection, anchor)?;
                }
            }
        }
    }

    /// Rewind one exchange to the deepest retained frame the chain still serves,
    /// through the typed recovery plan: the reconstruction from the evidence, the
    /// abandoned branch's removal, and the surviving anchor (ADR-111 D6).
    fn rewind(
        &self,
        writer: &mut PoolBackfillWriter,
        projection: &ProjectionId,
        watermark: FinalizedWatermark,
    ) -> Result<(), PoolBackfillError> {
        let anchors = writer.retained_anchors(projection)?;
        for (height, hash) in anchors.iter().rev() {
            let served = get_runtime()
                .block_on(self.alloy_provider.get_block_hash_at(*height))
                .map_err(RunError::Provider)?;
            if served.map(alloy::hex::encode_prefixed).as_deref() != Some(hash.as_str()) {
                continue;
            }
            let anchor = get_runtime()
                .block_on(resolve_anchor_at(self.alloy_provider, *height))
                .map_err(PoolBackfillError::Chain)?;
            writer
                .recover(
                    projection,
                    SurvivingAnchor::new(anchor),
                    watermark,
                    self.now_ms(),
                )
                .map_err(|refusal| {
                    if refusal.stop_reason() == StopReason::ResetRequired {
                        PoolBackfillError::Sync(SyncError::Refused {
                            projection: projection.key(),
                            refusal: ChunkRefusal::ResetRequired,
                        })
                    } else {
                        PoolBackfillError::Run(RunError::Db(DbError::Decode(refusal.to_string())))
                    }
                })?;
            return Ok(());
        }
        Err(PoolBackfillError::Sync(SyncError::Refused {
            projection: projection.key(),
            refusal: ChunkRefusal::ResetRequired,
        }))
    }

    /// Wait one idle poll in cancel-bounded slices; `false` means the cooperative
    /// cancel fired.
    fn idle_wait(&self) -> bool {
        let slices = (self.poll_ms / IDLE_SLICE_MS).max(1);
        for _ in 0..slices {
            if self.cancel.load(Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(IDLE_SLICE_MS));
        }
        !self.cancel.load(Ordering::Acquire)
    }

    /// Mint every held exchange's first hash-bearing baseline: the checkpoint its
    /// rewind would restore, and the anchor hash its cursor states from here on
    /// (ADR-111 D7, Q12).
    ///
    /// A scope that already holds an anchor — or that has no committed height to
    /// anchor — is left alone.
    fn mint_baseline(
        &self,
        writer: &mut PoolBackfillWriter,
        target: JournalFreeTarget,
    ) -> Result<(), PoolBackfillError> {
        let heights: Vec<Option<u64>> = writer
            .scopes()
            .iter()
            .map(|scope| scope.cursor().height())
            .collect();
        let Some(height) = heights.first().copied().flatten() else {
            return Ok(());
        };
        if heights.iter().any(|other| *other != Some(height)) {
            return Ok(());
        }
        for projection in held_projections(writer) {
            if writer.anchor_hash(&projection)?.is_some() {
                continue;
            }
            let anchor = self.baseline_anchor(height, target, writer.chain_id())?;
            writer.baseline(anchor, self.now_ms())?;
            return Ok(());
        }
        Ok(())
    }

    /// The anchor the run's first baseline states: the observed finalized header when
    /// the advance reached the watermark it judged its spans against, and the exact
    /// header at the reached block otherwise.
    fn baseline_anchor(
        &self,
        height: u64,
        target: JournalFreeTarget,
        chain_id: u64,
    ) -> Result<ChainAnchor, PoolBackfillError> {
        if height == target.watermark().number() {
            let provider = Arc::clone(self.provider);
            let block = get_runtime().block_on(async move {
                provider
                    .get_block_by_number(BlockNumberOrTag::Finalized)
                    .await
            });
            if let Some(header) = block.ok().flatten().map(|block| block.header) {
                if header.number == height {
                    return ChainAnchor::new(chain_id, height, header.hash, header.parent_hash)
                        .map_err(|error| {
                            PoolBackfillError::Target(BlockTargetError::BlockResolution(format!(
                                "the finalized header states no usable anchor: {error}"
                            )))
                        });
                }
            }
        }
        get_runtime()
            .block_on(resolve_anchor_at(self.alloy_provider, height))
            .map_err(PoolBackfillError::Chain)
    }

    /// Bind the endpoint to this run's chain ONCE, before any chunk work
    /// (ADR-111 D2): the provider caches the verified id, so every chunk's fetch
    /// inherits one `eth_chainId` observation instead of paying one per read, and
    /// an endpoint serving another chain is refused before any chain-local
    /// evidence is fetched. A covered run states no chain-local claim, so it owes
    /// no binding.
    fn bind_chain(&self, writer: &PoolBackfillWriter) -> Result<(), PoolBackfillError> {
        get_runtime()
            .block_on(self.alloy_provider.bind_to_chain(writer.chain_id()))
            .map_err(|error| PoolBackfillError::Chain(ChainEvidenceError::from(error)))
    }

    /// The concrete block this run must reach, plus the observation it was judged
    /// against. The fresh latest/finalized observation wins any disagreement with
    /// the advisory preview: the default request IS the ceiling and is recomputed
    /// from that pair, while every explicit form keeps its previewed block.
    fn concrete_target(
        &self,
        request: BlockTargetRequest,
        preview: ResolvedTarget,
    ) -> Result<(u64, TargetObservations), PoolBackfillError> {
        let observations = get_runtime().block_on(observe_target_ceiling(self.provider))?;
        let target = match request {
            BlockTargetRequest::Default => observations.ceiling(),
            BlockTargetRequest::Explicit(_) => preview.block,
        };
        Ok((target, observations))
    }

    /// Every held scope's exchange spec, projection, and next block, in the
    /// writer's sorted acquisition order. The stored origin decides the start
    /// (ADR-111 D4/D7) before any chain observation, so a claim the driver cannot
    /// continue forward is refused without RPC.
    fn scopes(
        writer: &PoolBackfillWriter,
        specs: &[ExchangeSpec],
    ) -> Result<Vec<ScopeStart>, PoolBackfillError> {
        let mut scopes = Vec::with_capacity(writer.scopes().len());
        for scope in writer.scopes() {
            let projection = scope.projection();
            let exchange_id = exchange_id_of(projection)?;
            let spec = specs
                .iter()
                .find(|spec| spec.id == exchange_id)
                .ok_or_else(|| {
                    PoolBackfillError::from(DbError::MissingRow(format!(
                        "no active exchange spec {exchange_id} for {}",
                        projection.key()
                    )))
                })?;
            scopes.push(ScopeStart {
                spec: spec.clone(),
                projection: projection.clone(),
                start: resume_start(projection, scope.cursor())?,
            });
        }
        Ok(scopes)
    }

    /// Commit every chunk from the scopes' next blocks through the phase's stop,
    /// one common terminal height per chunk, each terminal minted by THE RULE's own
    /// selector so no committed span ends above the watermark (ADR-111 D2).
    fn drive_chunks(
        &self,
        writer: &mut PoolBackfillWriter,
        specs: &[ExchangeSpec],
        target: JournalFreeTarget,
        requested: u64,
        mut report: PoolBackfillReport,
    ) -> Result<PoolBackfillReport, PoolBackfillError> {
        self.verify_inherited_map_once(report.from_block, specs)?;
        let mut last_progress_log = Instant::now();
        loop {
            if self.cancel.load(Ordering::Acquire) {
                report.outcome = StopReason::AdministrativeStop;
                return Ok(report);
            }
            let scopes = Self::scopes(writer, specs)?;
            let starts: Vec<u64> = scopes.iter().map(|scope| scope.start).collect();
            let Some(span) = next_span(&starts, self.chunk_size, target) else {
                report.outcome =
                    exhausted_outcome(target, requested, report.committed_through.is_some());
                return Ok(report);
            };
            let chunk_start = span.start();
            let chunk_end = span.end();
            let committed = self.drive_chunk(
                writer,
                &scopes,
                chunk_end,
                target.stop(),
                report.chunks_committed,
                &[],
            )?;
            report.chunks_committed += 1;
            report.committed_through = Some(chunk_end);
            report.total_pools_written += committed.pools_written;
            report.total_liquidity_applies += committed.liquidity_apply_count;
            if last_progress_log.elapsed() >= crate::run::PROGRESS_LOG_INTERVAL
                || chunk_end >= target.stop()
            {
                degenbot_core::op_info!(
                    domain = ingest,
                    chain_id = self.chain_id,
                    chunk_start,
                    chunk_end,
                    chunks_committed = report.chunks_committed,
                    pools_written = committed.pools_written,
                    liquidity_apply_count = committed.liquidity_apply_count,
                    progress_pct =
                        crate::run::progress_percent(report.from_block, chunk_end, target.stop()),
                    "pool update: chunk committed"
                );
                last_progress_log = Instant::now();
            }
            if self
                .max_chunks
                .is_some_and(|limit| report.chunks_committed >= limit)
            {
                report.outcome = if chunk_end < target.stop() {
                    StopReason::AdministrativeStop
                } else {
                    exhausted_outcome(target, requested, true)
                };
                return Ok(report);
            }
        }
    }

    /// The ONE full pass a run takes over the map it INHERITED, before its first
    /// commit (ADR-111 D13/Q16): the deltas that built those maps were written
    /// before the gate existed, so no chunk of this run ever compared them.
    ///
    /// A GREEN pass records the trust mark that makes an adopted database
    /// trustworthy and the run continues to its own chunks. A difference is
    /// suspect state (D14): the exact differences are recorded durably and the
    /// run stops with the typed reset-door route — the old rows are never
    /// rewritten to make this run's own gate pass.
    ///
    /// The pass is taken once per chain: the mark's presence is what skips it on
    /// every later run, so a second run pays it again only when the first never
    /// earned one (Q16).
    fn verify_inherited_map_once(
        &self,
        from_block: u64,
        specs: &[ExchangeSpec],
    ) -> Result<(), PoolBackfillError> {
        let inherited_block = from_block.saturating_sub(1);
        let trust_mark_recorded = self.db.trust_mark(self.chain_id)?.is_some();
        if trust_mark_recorded {
            return Ok(());
        }
        let ctx = crate::verify::InheritedMapCtx {
            db: self.db,
            chain_id: self.chain_id,
            pool_manager_chain: self.chain_id,
            block_number: inherited_block,
            provider: self.alloy_provider,
            rt: get_runtime(),
            v4_manager_addresses: &std::collections::HashMap::new(),
        };
        let map_present = inherited_map_present(self.db, self.chain_id)?;
        if !inherited_pass_due(false, inherited_block, map_present) {
            return Ok(());
        }
        let divergences = verify_inherited_map(&ctx)?;
        let pass = VerificationPass {
            chain_id: self.chain_id,
            kind: VerificationPassKind::FirstRunInherited,
            scope: VerificationPass::chain_scope(self.chain_id),
            block_number: inherited_block,
            verified_at_ms: self.now_ms(),
            outcome: if divergences.is_empty() {
                VerificationPassOutcome::Green
            } else {
                VerificationPassOutcome::Divergent
            },
            divergence_count: u32::try_from(
                divergences
                    .iter()
                    .map(|pool| pool.divergences.len())
                    .sum::<usize>(),
            )
            .unwrap_or(u32::MAX),
            report: (!divergences.is_empty()).then(|| render_pool_divergences(&divergences)),
        };
        self.db.record_verification_pass(&pass)?;
        if divergences.is_empty() {
            return Ok(());
        }
        Err(RunError::InheritedMapSuspect {
            block_number: inherited_block,
            reset: ResetDoor::Pool {
                chain_id: self.chain_id,
                exchange_ids: specs.iter().map(|spec| spec.id).collect(),
            },
            divergences,
        }
        .into())
    }

    /// Commit ONE chunk: the shared fetch phase, the read pass, both verification
    /// gates, and the typed capability's single transaction.
    fn drive_chunk(
        &self,
        writer: &mut PoolBackfillWriter,
        scopes: &[ScopeStart],
        chunk_end: u64,
        target: u64,
        committed: usize,
        follows: &[FollowBlock],
    ) -> Result<CommittedScope, PoolBackfillError> {
        let chunk_start = scopes
            .iter()
            .map(|scope| scope.start)
            .min()
            .unwrap_or(chunk_end);
        let rpc_round_trips_start = degenbot_rpc::provider::rpc_round_trips();
        let fetch_started = Instant::now();
        let inputs = self.fetch_chunk(scopes, chunk_end)?;
        let fetch_time = fetch_started.elapsed();

        let specs: Vec<ExchangeSpec> = scopes.iter().map(|scope| scope.spec.clone()).collect();
        let compute_started = Instant::now();
        let preverified = compute_preverified_liquidity(self.db, self.chain_id, &specs, &inputs)?;
        let decode_compute_time = compute_started.elapsed();

        let verify_started = Instant::now();
        let rt = get_runtime();
        verify_precomputed_maps(self.alloy_provider, rt, chunk_end, &preverified, &inputs)?;
        let mut verify_time = verify_started.elapsed();
        let run_full =
            should_run_full_verify_at_interval(chunk_start, chunk_end, self.verify_all_interval)
                || (self.verify_all_at_completion && chunk_end >= target);
        if run_full {
            let full_started = Instant::now();
            verify_all_pools_pre_commit(&PreCommitFullVerifyCtx {
                db: self.db,
                chain_id: self.chain_id,
                pool_manager_chain: self.chain_id,
                block_number: chunk_end,
                provider: self.alloy_provider,
                rt,
                preverified: &preverified,
                v4_manager_addresses: &inputs.v4_manager_addresses,
            })?;
            verify_time += full_started.elapsed();
        }

        let mut evidence = PoolChunkEvidence::new(chunk_end);
        for scope in scopes {
            evidence = evidence.starting(scope.projection.clone(), scope.start);
        }
        if !follows.is_empty() {
            let touched = touched_pools(&inputs);
            for follow in follows {
                evidence = evidence.following(PoolFollowEvidence::new(
                    follow.exchange_id,
                    follow.anchor,
                    touched.clone(),
                ));
            }
        }

        // The window the capability owns: `commit_with` takes the handle's lock,
        // opens the chunk's transaction, and releases both before it returns.
        let lock_started = Instant::now();
        let outcome = writer.chunk(evidence)?.commit_with(
            |apply| apply_chunk_relations(apply, self.chain_id, &specs, &inputs, &preverified),
            self.now_ms(),
        );
        let write_lock_hold_time = lock_started.elapsed();

        let applied = match outcome {
            Ok(committed) => committed.into_output(),
            Err(error) => {
                // A dropped chunk's stage costs are not attributable, so they
                // stay zero; the lock hold is reported — it was held.
                self.progress.report_chunk(&ChunkProgress {
                    chain_id: self.chain_id,
                    chunk_start,
                    chunk_end,
                    pools_written: 0,
                    liquidity_apply_count: 0,
                    committed: false,
                    is_final: false,
                    fetch_time,
                    decode_compute_time,
                    verify_time,
                    apply_time: std::time::Duration::ZERO,
                    write_lock_hold_time,
                });
                return Err(commit_error(error));
            }
        };
        let progress = ChunkProgress {
            chain_id: self.chain_id,
            chunk_start,
            chunk_end,
            pools_written: applied.pools_written,
            liquidity_apply_count: applied.liquidity_apply_count,
            committed: true,
            is_final: chunk_end >= target || committed + 1 == self.max_chunks.unwrap_or(usize::MAX),
            fetch_time,
            decode_compute_time: decode_compute_time + applied.decode_compute_time,
            verify_time,
            apply_time: applied.apply_time,
            write_lock_hold_time,
        };
        self.progress.report_chunk(&progress);
        observe_chunk(&progress, rpc_round_trips_start);
        Ok(CommittedScope {
            pools_written: applied.pools_written,
            liquidity_apply_count: applied.liquidity_apply_count,
        })
    }

    /// The chunk's fetch phase across every held scope: pool creations per
    /// exchange from that exchange's own next block, ONE whole-chain V3 liquidity
    /// scan from the lowest next block, and the V4 liquidity scans per
    /// `PoolManager`.
    fn fetch_chunk(
        &self,
        scopes: &[ScopeStart],
        chunk_end: u64,
    ) -> Result<ChunkInputs, PoolBackfillError> {
        let v3_start = scopes
            .iter()
            .map(|scope| scope.start)
            .min()
            .unwrap_or(chunk_end);
        let fetched = get_runtime().block_on(async {
            let mut creations = Vec::new();
            for scope in scopes {
                let decoded = fetch_pool_created_logs_for_spec(
                    self.fetcher,
                    scope.start,
                    chunk_end,
                    &scope.spec,
                )
                .await?;
                creations.extend(
                    map_pool_creations(self.alloy_provider, &scope.spec, decoded, chunk_end)
                        .await?,
                );
            }
            let v3_liquidity =
                fetch_v3_liquidity_logs_grouped(self.fetcher, v3_start, chunk_end, None).await?;
            let mut v4_liquidity = std::collections::HashMap::new();
            let mut v4_manager_addresses = std::collections::HashMap::new();
            for scope in scopes {
                if scope.spec.family != PoolFamily::V4 {
                    continue;
                }
                let per_manager = fetch_v4_liquidity_logs_grouped(
                    self.fetcher,
                    scope.start,
                    chunk_end,
                    Some(scope.spec.factory),
                )
                .await?;
                for (pool_hash, events) in per_manager {
                    v4_manager_addresses
                        .entry(pool_hash.clone())
                        .or_insert(scope.spec.factory);
                    v4_liquidity
                        .entry(pool_hash)
                        .or_insert_with(Vec::new)
                        .extend(events);
                }
            }
            Ok::<_, ProviderError>((creations, v3_liquidity, v4_liquidity, v4_manager_addresses))
        })?;
        let (pool_creations, v3_liquidity, v4_liquidity, v4_manager_addresses) = fetched;
        Ok(ChunkInputs {
            pool_creations,
            v3_liquidity,
            v4_liquidity,
            v4_manager_addresses,
            pool_manager_chain: self.chain_id,
        })
    }

    /// The report skeleton every exit states: the run's identity, its span, and
    /// its disposition.
    fn report(&self, from_block: u64, to_block: u64, outcome: StopReason) -> PoolBackfillReport {
        PoolBackfillReport {
            chain_id: self.chain_id,
            from_block,
            to_block,
            deferred_above: None,
            committed_through: None,
            chunks_committed: 0,
            total_pools_written: 0,
            total_liquidity_applies: 0,
            outcome,
        }
    }
}

/// One accounted scope of the chunk loop: the exchange spec, its projection, and
/// the next block it must process.
struct ScopeStart {
    spec: ExchangeSpec,
    projection: ProjectionId,
    start: u64,
}

/// The divergence report a suspect pass stores: every diverging pool and every
/// named fact, so the operator who decides reads the differences the pass found
/// rather than a summary of them.
fn render_pool_divergences(divergences: &[PoolMapDivergence]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for pool in divergences {
        for fact in &pool.divergences {
            lines.push(format!("{}: {fact:?}", pool.pool));
        }
    }
    lines.join("\n")
}

/// What one committed chunk contributed to the run's totals.
struct CommittedScope {
    pools_written: usize,
    liquidity_apply_count: usize,
}

/// The passive production twin of the replay bench's stage table: one
/// observation per committed chunk, on the same boundaries [`ChunkProgress`]
/// reports (the golden numbers stay the source of truth).
fn observe_chunk(progress: &ChunkProgress, rpc_round_trips_start: u64) {
    use degenbot_core::updater_telemetry::{UpdaterKind, UpdaterStage};

    let Some(telemetry) = degenbot_core::updater_telemetry::updaters() else {
        return;
    };
    telemetry.observe_lock_hold(
        UpdaterKind::Pool,
        progress.write_lock_hold_time.as_secs_f64(),
    );
    telemetry.observe_stage(
        UpdaterKind::Pool,
        UpdaterStage::Fetch,
        progress.fetch_time.as_secs_f64(),
    );
    telemetry.observe_stage(
        UpdaterKind::Pool,
        UpdaterStage::Compute,
        progress.decode_compute_time.as_secs_f64(),
    );
    telemetry.observe_stage(
        UpdaterKind::Pool,
        UpdaterStage::Verify,
        progress.verify_time.as_secs_f64(),
    );
    telemetry.observe_stage(
        UpdaterKind::Pool,
        UpdaterStage::Apply,
        progress.apply_time.as_secs_f64(),
    );
    telemetry.add_rpc_round_trips(
        UpdaterKind::Pool,
        degenbot_rpc::provider::rpc_round_trips().saturating_sub(rpc_round_trips_start),
    );
}

/// The next block `projection` must process, from its stored origin. A claim the
/// driver cannot continue forward is refused with the capability's own
/// [`ChunkRefusal`], and the run records that refusal as its terminal outcome.
fn resume_start(projection: &ProjectionId, cursor: &PoolCursor) -> Result<u64, PoolBackfillError> {
    match (cursor.origin(), cursor.height()) {
        (CursorOrigin::ColdBoot, None) => Ok(COLD_BOOT_START),
        (CursorOrigin::Forward | CursorOrigin::Continuous, Some(height)) => {
            Ok(height.saturating_add(1))
        }
        (CursorOrigin::Unknown, _) => Err(refused(projection, ChunkRefusal::ResetRequired)),
        (CursorOrigin::ColdBoot, Some(marker)) => Err(refused(
            projection,
            ChunkRefusal::PoolMarkerStamped { marker },
        )),
        (CursorOrigin::Forward | CursorOrigin::Continuous, None) => {
            Err(refused(projection, ChunkRefusal::PoolMarkerMissing))
        }
    }
}

fn refused(projection: &ProjectionId, refusal: ChunkRefusal) -> PoolBackfillError {
    PoolBackfillError::Sync(SyncError::Refused {
        projection: projection.key(),
        refusal,
    })
}

fn exchange_id_of(projection: &ProjectionId) -> Result<i64, PoolBackfillError> {
    let ProjectionFamily::PoolExchange { exchange_id, .. } = projection.family() else {
        return Err(PoolBackfillError::Sync(SyncError::ScopeShape {
            scopes: vec![projection.key()],
        }));
    };
    Ok(exchange_id)
}

/// Whether the preview target still leaves `marker` unprocessed: a covered scope
/// is excluded before any fence is taken, so an all-covered run acquires nothing.
fn unprocessed_at(marker: Option<i64>, target: u64) -> bool {
    start_hint(marker) <= target
}

/// The next block a stored marker implies, read without its origin: a row with no
/// marker begins at block 1, and a malformed or negative marker is selected so
/// the cursor classification refuses it loudly instead of skipping the exchange.
fn start_hint(marker: Option<i64>) -> u64 {
    match marker {
        None => COLD_BOOT_START,
        Some(marker) => u64::try_from(marker).map_or(0, |marker| marker.saturating_add(1)),
    }
}

/// The next journal-free span one chunk advances every scope to: the lowest next
/// block's own chunk window, floored at the highest next block so no scope is
/// named a terminal below its first block, and minted by THE RULE's selector so
/// its end cannot sit above the watermark (ADR-111 D2).
///
/// `None` when the phase has nothing left it may advance: every scope's next block
/// sits above the stop.
fn next_span(
    starts: &[u64],
    chunk_size: u64,
    target: JournalFreeTarget,
) -> Option<JournalFreeChunk> {
    let lowest = starts.iter().copied().min()?;
    let highest = starts.iter().copied().max().unwrap_or(lowest);
    let window = chunk_size.max(highest.saturating_sub(lowest).saturating_add(1));
    journal_free_chunk(lowest, window, target)
}

/// The outcome a run records when its journal-free phase has no block left it may
/// advance: a request above the watermark is the follow-phase work it did not follow
/// (ADR-111 D2), a run that committed at least one chunk reached the target it
/// resolved, and a run that committed nothing was already covered (ADR-111 D4).
const fn exhausted_outcome(
    target: JournalFreeTarget,
    requested: u64,
    advanced: bool,
) -> StopReason {
    if target.defers(requested) {
        StopReason::FollowPhaseOwed
    } else if advanced {
        StopReason::TargetComplete
    } else {
        StopReason::AlreadyAdvanced
    }
}

/// The registry identity of the request this run serves.
struct RequestIdentity {
    target_spec: String,
    family: String,
}

impl RequestIdentity {
    /// The identity a unified-engine run records: the stopping policy the request
    /// came from.
    fn sync(stopping: StoppingPolicy) -> Self {
        let target_spec = match stopping {
            StoppingPolicy::Update(TargetSpec::Now) => "now".to_string(),
            StoppingPolicy::Update(TargetSpec::At(block)) => block.to_string(),
            StoppingPolicy::Sync => "sync".to_string(),
        };
        Self {
            target_spec,
            family: POOL_SYNC_FAMILY.to_string(),
        }
    }

    fn new(raw: Option<&str>) -> Self {
        Self {
            target_spec: raw.map_or_else(|| DEFAULT_TARGET_SPEC.to_string(), ToString::to_string),
            family: POOL_BACKFILL_FAMILY.to_string(),
        }
    }
}

fn previous_records(
    db: &PoolUpdaterDb<'_>,
    registry: &RunRegistry,
    projections: &[ProjectionId],
) -> Result<Vec<Option<RunRecord>>, SyncError> {
    projections
        .iter()
        .map(|projection| db.run_record(registry, projection))
        .collect()
}

/// Whether the predecessor record names the pending action THIS request repeats:
/// the same request, refused for sitting above the ceiling, which finality
/// advancing on its own can make admissible.
fn names_pending_action(previous: Option<&RunRecord>, request: &RequestIdentity) -> bool {
    previous.is_some_and(|previous| {
        previous.disposition == degenbot_db::sync::TerminalDisposition::OperatorActionRequired
            && previous.stop_reason == Some(StopReason::TargetAboveAllowedCeiling)
            && previous.mode.is_none_or(|stored| stored == Mode::Backfill)
            && previous.refused.as_ref().is_some_and(|refused| {
                refused.target_spec == request.target_spec && refused.family == request.family
            })
    })
}

/// Whether a successful advisory preview proves the repeated request eligible. A
/// tag-based or default preview validated itself against the ceiling it read; a
/// numeric request resolves without a read, so its eligibility takes its own
/// ceiling observation.
fn eligibility(
    provider: &Arc<dyn Provider<Ethereum>>,
    request: BlockTargetRequest,
    preview: ResolvedTarget,
) -> Result<(), BlockTargetError> {
    if request.exact_without_chain().is_some() {
        get_runtime()
            .block_on(observe_target_ceiling(provider))?
            .validate(preview.block)?;
    }
    Ok(())
}

/// Record the run-less diagnostic a refused preview owes, and yield the refusal
/// the caller reports: the preview's own error, even when the diagnostic cannot be
/// written (ADR-112 D5). Every scope the run had not yet ruled out carries the
/// refusal, so no exchange is left suggesting an untouched healthy run.
#[expect(clippy::too_many_arguments)]
fn record_preview_refusal(
    db: &PoolUpdaterDb<'_>,
    database: &Path,
    registry: &RunRegistry,
    projections: &[ProjectionId],
    chain_id: i64,
    request: &RequestIdentity,
    error: &BlockTargetError,
    now_ms: i64,
) -> PoolBackfillError {
    let refusal = PoolBackfillError::Target(error.clone());
    let recorded = previous_records(db, registry, projections).and_then(|previous| {
        let writes: Vec<DiagnosticWrite> = previous
            .into_iter()
            .zip(projections)
            .map(|(previous, projection)| DiagnosticWrite {
                projection: projection.clone(),
                expected_version: previous.map(|record| record.record_version),
                reason: stop_reason(&refusal),
                target_spec: request.target_spec.clone(),
                family: request.family.clone(),
                last_error: Some(error.to_string()),
                now_ms,
            })
            .collect();
        let guard = PreviewGuard::acquire(database, projections)?;
        db.record_diagnostics(registry, &guard, &writes)
            .map(|_records| ())
    });
    if let Err(bookkeeping) = recorded {
        degenbot_core::op_error!(
            domain = ingest,
            chain_id = chain_id,
            err = %bookkeeping,
            "POOL-BACKFILL-PREVIEW-DIAGNOSTIC-FAIL"
        );
    }
    refusal
}

/// One run, one epilogue (ADR-111 D8): every path — completion, clean no-op,
/// cancellation, and refusal — records its terminal disposition through the
/// writer. A run that did its work but could not record its terminal outcome has
/// no state a supervisor can trust, so it reports the bookkeeping failure.
fn terminal_exit(
    outcome: Result<PoolBackfillReport, PoolBackfillError>,
    stopped: Result<Vec<RunRecord>, SyncError>,
    chain_id: i64,
) -> Result<PoolBackfillReport, PoolBackfillError> {
    match (outcome, stopped) {
        (Ok(report), Ok(_records)) => Ok(report),
        (Ok(_report), Err(bookkeeping)) => {
            degenbot_core::op_error!(
                domain = ingest,
                chain_id = chain_id,
                err = %bookkeeping,
                "POOL-BACKFILL-STOP-FAIL"
            );
            Err(PoolBackfillError::Sync(bookkeeping))
        }
        (Err(error), Ok(_records)) => Err(error),
        (Err(error), Err(bookkeeping)) => {
            degenbot_core::op_error!(
                domain = ingest,
                chain_id = chain_id,
                err = %bookkeeping,
                "POOL-BACKFILL-STOP-FAIL"
            );
            Err(error)
        }
    }
}

/// The error a failed chunk commit becomes: the capability's refusal stays the
/// coordination error it is, and the apply's own failure keeps its protocol type.
fn commit_error(error: ChunkCommitError<DbError>) -> PoolBackfillError {
    match error {
        ChunkCommitError::Sync(error) => PoolBackfillError::Sync(error),
        ChunkCommitError::Apply(error) => PoolBackfillError::Run(RunError::Db(error)),
    }
}

/// The terminal stop reason a refused run records (ADR-111 D8).
fn stop_reason(error: &PoolBackfillError) -> StopReason {
    match error {
        PoolBackfillError::Target(error) => match error {
            BlockTargetError::TargetAboveAllowedCeiling { .. } => {
                StopReason::TargetAboveAllowedCeiling
            }
            BlockTargetError::FinalizedUnsupported(_) => StopReason::FinalizedUnsupported,
            BlockTargetError::FinalizedObservationFailed(_) => {
                StopReason::FinalizedObservationFailed
            }
            BlockTargetError::InvalidBlockTag(_) | BlockTargetError::BlockResolution(_) => {
                StopReason::ObservationUnavailable
            }
        },
        // A pool exchange's stored origin is decoded from its own row, so a
        // vocabulary this binary does not know states an untrustworthy claim
        // rather than a record the run cannot interpret: that one class is the
        // pool's own, and every other coordination refusal is the substrate's.
        PoolBackfillError::Sync(SyncError::Unknown { .. }) => StopReason::ResetRequired,
        PoolBackfillError::Sync(error) => error.stop_reason(),
        PoolBackfillError::Chain(error) => match error {
            ChainEvidenceError::Provider(ProviderError::ChainMismatch { .. }) => {
                StopReason::ObservationUnavailable
            }
            ChainEvidenceError::Provider(_) => StopReason::ObservationExhausted,
            ChainEvidenceError::Header(_)
            | ChainEvidenceError::Projection(_)
            | ChainEvidenceError::UnboundedFilter
            | ChainEvidenceError::CrossChainTerminal { .. } => StopReason::AnchorUnavailable,
        },
        PoolBackfillError::Run(error) => match error {
            RunError::Provider(_) => StopReason::ObservationExhausted,
            // A difference over rows this run did not write is suspect state: its
            // typed terminal is the reset route a person decides on (ADR-111
            // D14/D15), never a retry and never a repair.
            RunError::InheritedMapSuspect { .. } => StopReason::ResetRequired,
            // The driver's own pipeline never nests a refusal inside itself; the
            // nested classes are the entry points' own wrappers.
            RunError::Db(_)
            | RunError::Runtime(_)
            | RunError::Verification { .. }
            | RunError::Target(_)
            | RunError::Sync(_)
            | RunError::Chain(_) => StopReason::InternalFailure,
        },
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use alloy::primitives::{Address, B256};
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::mock::{Asserter, MockTransport};
    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::sync::{Lifecycle, RunOutcome, RunRegistry, TerminalDisposition};
    use tempfile::TempDir;

    use crate::run::NoProgress;

    const CHAIN: i64 = 1;
    const EXCHANGE: i64 = 1;

    #[test]
    fn a_scope_with_no_marker_starts_at_block_one() {
        assert_eq!(start_hint(None), 1);
        assert_eq!(start_hint(Some(0)), 1);
        assert_eq!(start_hint(Some(99)), 100);
    }

    #[test]
    fn a_negative_marker_is_selected_so_the_classification_refuses_it() {
        assert_eq!(start_hint(Some(-5)), 0);
        assert!(unprocessed_at(Some(-5), 10));
    }

    #[test]
    fn a_scope_at_or_beyond_the_target_is_already_covered() {
        assert!(unprocessed_at(None, 1));
        assert!(unprocessed_at(Some(9), 10));
        assert!(!unprocessed_at(Some(10), 10));
        assert!(!unprocessed_at(Some(11), 10));
    }

    fn journal_free(stop: u64, watermark: u64) -> JournalFreeTarget {
        JournalFreeTarget::resolve(stop, FinalizedWatermark::observed(watermark))
    }

    #[test]
    fn aligned_scopes_share_the_plain_chunk_window() {
        let target = journal_free(100, 200);
        assert_eq!(
            next_span(&[1, 1], 5, target).map(JournalFreeChunk::end),
            Some(5)
        );
        assert_eq!(
            next_span(&[100, 100], 5, journal_free(101, 200)).map(JournalFreeChunk::end),
            Some(101)
        );
    }

    #[test]
    fn a_mixed_height_chunk_ends_on_one_common_height_at_or_past_the_highest_start() {
        let target = journal_free(200, 300);
        // The laggard's window would end below the ahead scope's first block, so
        // the common end is floored at that first block.
        assert_eq!(
            next_span(&[90, 100], 5, target).map(JournalFreeChunk::end),
            Some(100)
        );
        // Past the divergence, the window and the ahead scope agree.
        assert_eq!(
            next_span(&[101, 101], 5, target).map(JournalFreeChunk::end),
            Some(105)
        );
    }

    #[test]
    fn the_stop_caps_every_chunk_window() {
        assert_eq!(
            next_span(&[1, 3], 10, journal_free(7, 100)).map(JournalFreeChunk::end),
            Some(7)
        );
    }

    #[test]
    fn no_pool_span_ends_above_the_observed_finalized_watermark() {
        // THE RULE (ADR-111 D2): a request far above the watermark leaves the
        // journal-free phase AT the watermark, and no span the selector can mint
        // ends past it.
        let requested = 10_000;
        let target = journal_free(requested, 1_000);
        assert_eq!(target.stop(), 1_000, "the watermark caps the request");
        assert!(target.defers(requested));
        let mut start = 1;
        while let Some(span) = next_span(&[start, start], 5, target) {
            assert!(
                span.end() <= 1_000,
                "a journal-free span ended at {} above the watermark",
                span.end()
            );
            start = span.end() + 1;
        }
        assert_eq!(
            start, 1_001,
            "the walk lands on the watermark and stops there"
        );
        assert_eq!(next_span(&[1_001], 5, target), None);
        assert_eq!(
            next_span(&[990, 5_000], 5, target).map(JournalFreeChunk::end),
            Some(1_000),
            "an ahead scope past the watermark cannot drag the common end above it"
        );
    }

    #[test]
    fn an_exhausted_phase_states_its_own_outcome() {
        let deferred = journal_free(1_000, 900);
        assert_eq!(
            exhausted_outcome(deferred, 1_000, true),
            StopReason::FollowPhaseOwed
        );
        assert_eq!(
            exhausted_outcome(deferred, 1_000, false),
            StopReason::FollowPhaseOwed
        );
        let reached = journal_free(900, 900);
        assert_eq!(
            exhausted_outcome(reached, 900, true),
            StopReason::TargetComplete
        );
        assert_eq!(
            exhausted_outcome(reached, 900, false),
            StopReason::AlreadyAdvanced
        );
    }

    #[test]
    fn target_refusals_map_to_their_own_stop_reasons() {
        let reason = |error: BlockTargetError| stop_reason(&PoolBackfillError::Target(error));
        assert_eq!(
            reason(BlockTargetError::FinalizedUnsupported("x".to_string())),
            StopReason::FinalizedUnsupported
        );
        assert_eq!(
            reason(BlockTargetError::FinalizedObservationFailed(
                "x".to_string()
            )),
            StopReason::FinalizedObservationFailed
        );
        assert_eq!(
            reason(BlockTargetError::TargetAboveAllowedCeiling {
                target: 10,
                ceiling: 9
            }),
            StopReason::TargetAboveAllowedCeiling
        );
        assert_eq!(
            reason(BlockTargetError::BlockResolution("x".to_string())),
            StopReason::ObservationUnavailable
        );
    }

    /// A difference over INHERITED rows is suspect state, and its typed terminal
    /// is the reset route a person decides on (ADR-111 D14/D15): not a retry, not
    /// a repair, and not the per-commit refusal's own class.
    #[test]
    fn an_inherited_map_divergence_is_a_reset_required_outcome() {
        let error = PoolBackfillError::Run(RunError::InheritedMapSuspect {
            block_number: 99,
            divergences: vec![PoolMapDivergence {
                pool: "0xpool".to_string(),
                divergences: vec![crate::verify::LiquidityDivergence::TickPresence {
                    tick: -120,
                    stored: true,
                    observed: false,
                }],
            }],
            reset: ResetDoor::Pool {
                chain_id: CHAIN,
                exchange_ids: vec![EXCHANGE],
            },
        });
        assert_eq!(stop_reason(&error), StopReason::ResetRequired);
        let rendered = error.to_string();
        assert!(rendered.contains("inherited map suspect"), "{rendered}");
        assert!(
            rendered.contains("99"),
            "the inherited tip is named: {rendered}"
        );
        assert!(
            rendered.contains("pool reset door") && rendered.contains("one exchange at a time"),
            "the route is the reset door: {rendered}"
        );
    }

    #[test]
    fn a_malformed_marker_is_a_reset_required_outcome() {
        let error = PoolBackfillError::Sync(SyncError::Unknown {
            field: "exchanges.last_update_block",
            value: "-5".to_string(),
        });
        assert_eq!(stop_reason(&error), StopReason::ResetRequired);
    }

    fn spec(last_update_block: Option<i64>) -> ExchangeSpec {
        ExchangeSpec {
            id: EXCHANGE,
            chain_id: CHAIN,
            name: "uniswap_v2".to_string(),
            factory: Address::repeat_byte(0xf1),
            family: PoolFamily::V2,
            event_topic: B256::ZERO,
            fee_denominator: 1000,
            v2_fee_token: Some(3),
            rpc_fee_call: None,
            last_update_block,
        }
    }

    /// An all-covered run takes the coverage judgment BEFORE the ceiling read: it
    /// serves no RPC at all, reports the preview target, and its clean outcome is
    /// still recorded through `writer.stop`.
    ///
    /// The scope reached the target between selection and acquisition (a peer
    /// writer's commit), so the run's own pre-acquisition snapshot is stale and the
    /// writer's authoritative cursor is the covered one.
    #[test]
    fn an_all_covered_run_reads_no_ceiling_and_records_its_clean_outcome() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("all-covered.db");
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        let (storage, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = storage
            .upsert_exchange(CHAIN, "uniswap_v2", Address::repeat_byte(0xf1), None)
            .unwrap();
        storage.set_exchange_active(exchange.id, true).unwrap();
        {
            let conn = storage.lock();
            conn.execute(
                "UPDATE exchanges SET last_update_block = 10, cursor_origin = 'forward' \
                 WHERE id = ?1",
                rusqlite::params![exchange.id],
            )
            .unwrap();
        }
        let projection = ProjectionId::pool_exchange(&path, CHAIN, exchange.id).unwrap();
        let registry = RunRegistry::new(&path).unwrap();
        let mut writer = {
            let guard =
                ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
            PoolBackfillWriter::acquire(
                &db,
                &registry,
                guard,
                &RunStart {
                    mode: Mode::Backfill,
                    target_spec: Some("10".to_string()),
                    family: Some(POOL_BACKFILL_FAMILY.to_string()),
                    pending_action_resolved: false,
                    now_ms: 1_000,
                },
            )
            .unwrap()
        };

        // An empty asserter refuses every request, so any read is a failure: the
        // guard's own negative probe.
        let asserter = Asserter::new();
        let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
        let provider: Arc<dyn Provider<Ethereum>> =
            Arc::new(ProviderBuilder::new().connect_client(client).erased());
        let alloy_provider = Arc::new(AlloyProvider::from_provider(Arc::clone(&provider)));
        let fetcher = LogFetcher::new(Arc::clone(&alloy_provider), 10);
        let cancel = AtomicBool::new(false);
        let progress: Arc<dyn ProgressSink> = Arc::new(NoProgress);
        let flow = BackfillFlow {
            db: &db,
            provider: &provider,
            alloy_provider: &alloy_provider,
            fetcher: &fetcher,
            chain_id: CHAIN,
            stop: StopSource::Ceiling {
                request: BlockTargetRequest::parse(Some("10")).unwrap(),
                preview: ResolvedTarget::numeric(10),
            },
            chunk_size: 5,
            max_chunks: None,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: &cancel,
            progress: &progress,
            now_ms: 1_000,
            started: Instant::now(),
            poll_ms: 0,
            checkpoint_cadence: 0,
        };

        let report = flow
            .drive(&mut writer, &[spec(Some(9))])
            .expect("an all-covered run is a clean no-op");

        assert_eq!(report.outcome, StopReason::AlreadyAdvanced);
        assert_eq!(report.chunks_committed, 0);
        assert_eq!(report.committed_through, None);
        assert_eq!(
            report.deferred_above, None,
            "the forward-only arm states no deferred follow-phase work"
        );
        assert_eq!(
            report.to_block, 10,
            "the no-op keeps the preview target it judged coverage against"
        );
        assert_eq!(report.from_block, 11);
        assert!(
            asserter.requests().is_empty(),
            "an all-covered run serves no ceiling read: {:?}",
            asserter.requests().len()
        );

        let stopped = writer
            .stop(
                RunOutcome {
                    reason: report.outcome,
                    last_error: None,
                },
                2_000,
            )
            .unwrap();
        assert_eq!(stopped.len(), 1);
        let record = db.run_record(&registry, &projection).unwrap().unwrap();
        assert_eq!(record.stop_reason, Some(StopReason::AlreadyAdvanced));
        assert_eq!(record.lifecycle, Lifecycle::Stopped);
        assert_eq!(record.disposition, TerminalDisposition::Clean);
        assert_eq!(record.cursor, Some(10));
    }

    #[test]
    fn cursor_refusals_map_to_their_own_stop_reasons() {
        let reason = |refusal| {
            stop_reason(&PoolBackfillError::Sync(SyncError::Refused {
                projection: "pool-exchange:1:1".to_string(),
                refusal,
            }))
        };
        assert_eq!(
            reason(ChunkRefusal::ResetRequired),
            StopReason::ResetRequired
        );
        assert_eq!(reason(ChunkRefusal::ModeMismatch), StopReason::ModeMismatch);
        assert_eq!(
            reason(ChunkRefusal::PoolMarkerMissing),
            StopReason::InternalFailure
        );
    }
}
