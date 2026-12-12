//! The unified pool engine: one chunk loop, one stopping policy (ADR-111
//! D1-D4/D7, ADR-112 D5/D6).
//!
//! [`run_pool_sync`] is the one pool entry point. The policy decides where the run
//! stops and nothing else: `sync` follows until the caller's interrupt, `update`
//! stops at its target, and both resolve that stop against the head this run
//! observes, capped at the observed finalized watermark, so every span it commits
//! is a [`JournalFreeChunk`] minted by the shared [`journal_free_chunk`] selector.
//!
//! One run owns one chain's unprocessed exchange scopes. It selects the scopes a
//! bounded policy's named block still leaves unprocessed, acquires their ONE
//! sorted multi-scope [`ProjectionWriterGuard`] and [`PoolChunkWriter`], classifies
//! each stored cursor origin before any chain observation, takes the authoritative
//! latest/finalized observation its stop is judged against, and then drives the
//! shared fetch/compute/verify pipeline chunk by chunk. Every chunk commits through
//! [`degenbot_db::sync::PoolChunkTx`], whose one transaction carries the relational
//! apply, every exchange row's marker/origin (and, for a followed block, its
//! hash-bearing anchor), every scope's registry mirror, and every held fence
//! reconciliation.
//!
//! A pool cursor states one claim per phase: the journal-free catch-up advances the
//! `forward` claim it was admitted under, and the baseline converts that claim to
//! `continuous` with a hash-bearing anchor (ADR-111 D2/D7). `ColdBoot` claims no
//! position and begins at block 1; a `Continuous` claim resumes at the stored
//! marker plus one.
//!
//! One run-scoped `eth_chainId` binding precedes every chunk, so an endpoint
//! serving another chain is refused before any chain-local evidence is fetched and
//! no chunk pays its own chain observation.
//!
//! The driver writes through the run's [`PoolUpdaterDb`] handle and never
//! through a connection of its own: [`PoolChunkWriter`] borrows that handle
//! for the run's lifetime and takes its lock inside acquisition, each chunk
//! commit, and the terminal stop, so no lock, connection, or transaction here
//! crosses an RPC.
//!
//! This driver IS the pool updater's chunk loop. The public entry point
//! ([`crate::run::run_pool_update`]) states one [`PoolSyncSpec`] and maps this
//! driver's report onto its own report shape; the relational apply it persists
//! through ([`crate::run::apply_chunk_relations`]) is the one the replay goldens
//! pin. Chunk telemetry and the throttled operator progress line are emitted
//! here, at the chunk boundary the shared `ChunkProgress` already names.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use alloy::eips::BlockNumberOrTag;
use alloy::network::Ethereum;
use alloy::primitives::{Address, B256};
use alloy::providers::Provider;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::get_runtime;
use degenbot_db::sync::{
    journal_free_chunk, BranchCursor, ChunkCommitError, ChunkRefusal, CursorOrigin,
    FinalizedWatermark, FollowCandidate, JournalFreeChunk, JournalFreeTarget, Mode,
    PoolChunkEvidence, PoolChunkWriter, PoolCursor, PoolFollowEvidence, ProjectionFamily,
    ProjectionId, ProjectionWriterGuard, ResolvedStop, RunOutcome, RunRecord, RunRegistry,
    RunStart, StagedClaim, StagedState, StopReason, StoppingPolicy, SurvivingAnchor, SyncError,
    TargetSpec, TouchedPool,
};
use degenbot_db::{
    DbError, PoolUpdaterDb, VerificationPass, VerificationPassKind, VerificationPassOutcome,
};
use degenbot_rpc::block_target::{observe_target_ceiling, BlockTargetError, TargetObservations};
use degenbot_rpc::chain_evidence::{resolve_anchor_at, ChainEvidenceError};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use crate::bootstrap::{
    enumerator_for, run_cold_bootstrap, stop_reason as bootstrap_stop_reason, BootstrapError,
    BootstrapStop, ColdBootSelection, NoBootstrapProgress, PoolBootstrapReport, PoolBootstrapSpec,
    BOOTSTRAP_BATCH_SIZE,
};
use crate::fetch::{
    fetch_pool_created_logs_for_spec, fetch_v3_liquidity_logs_grouped,
    fetch_v4_liquidity_logs_grouped, PoolFamily,
};
use crate::registry::DiscoveredPoolSets;
use crate::run::{
    apply_chunk_relations, compute_preverified_liquidity, map_pool_creations,
    verify_precomputed_maps, ChunkInputs, ChunkProgress, PoolCreationToWrite, ProgressSink,
    ResetDoor, RunError,
};
use crate::spec::{load_active_exchange_specs, ExchangeSpec};
use crate::verify::{
    inherited_pass_due, should_run_full_verify_at_interval, verify_all_pools_pre_commit,
    verify_inherited_map, InheritedMapCtx, PoolMapDivergence, PreCommitFullVerifyCtx,
};

/// The command family a unified pool run's admission records: the registry
/// compares a repeated refused request by (target text, family), so the family
/// names the command rather than the crate.
pub const POOL_SYNC_FAMILY: &str = "pool-sync";

/// The first block a cold-boot exchange is processed from: block 1, one past the
/// genesis marker an `exchanges` row cannot state as "processed".
const COLD_BOOT_START: u64 = 1;

/// The final report from one unified pool run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSyncReport {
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

/// A pool run's refusal: a typed target refusal, a coordination refusal, or a
/// shared-pipeline failure.
#[derive(Debug, thiserror::Error)]
pub enum PoolSyncError {
    /// A V2 cold-start snapshot could not be initialized at the run's target.
    #[error("snapshot initialization: {0}")]
    Bootstrap(#[from] BootstrapError),
    /// The target was refused, and there is no fallback target.
    #[error("block target: {0}")]
    Target(#[from] BlockTargetError),
    /// The run registry, the fence hierarchy, or the typed chunk capability
    /// refused the run. The refused chunk rolled back, so nothing advanced.
    #[error("coordination: {0}")]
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

impl From<ProviderError> for PoolSyncError {
    fn from(error: ProviderError) -> Self {
        Self::Run(RunError::Provider(error))
    }
}

impl From<DbError> for PoolSyncError {
    fn from(error: DbError) -> Self {
        Self::Run(RunError::Db(error))
    }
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
/// The coordination refusals, the chain-binding refusals, and the shared
/// pipeline's.
pub fn run_pool_sync(
    db: &PoolUpdaterDb<'_>,
    spec: PoolSyncSpec,
) -> Result<PoolSyncReport, PoolSyncError> {
    run_pool_sync_with_registry(db, spec, &DiscoveredPoolSets::default())
}

/// Advance a run with verified, externally discovered registries available to
/// non-enumerable V3 factories and V4 PoolManagers (schema-v2 registries).
///
/// # Errors
///
/// Returns the same target, chain-binding, coordination, bootstrap, and shared
/// pipeline refusals as [`run_pool_sync`].
pub fn run_pool_sync_with_registry(
    db: &PoolUpdaterDb<'_>,
    spec: PoolSyncSpec,
    discovered: &DiscoveredPoolSets,
) -> Result<PoolSyncReport, PoolSyncError> {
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
    let mut specs = load_active_exchange_specs(db, chain_id).map_err(RunError::from)?;
    if specs.is_empty() {
        return Ok(PoolSyncReport {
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
    let initialization = match initialize_cold_exchanges(
        &mut specs,
        ColdInitContext {
            db,
            chain_id,
            stopping: &stopping,
            cancel: &cancel,
            provider: &provider,
            now_ms,
            discovered,
        },
    )? {
        ColdInitialization::NotRequired => None,
        ColdInitialization::Completed(observations, report) => Some((observations, report)),
        ColdInitialization::Cancelled(report) => return Ok(report),
    };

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
        let (to_block, committed_through) =
            initialization.as_ref().map_or((1, None), |(_, report)| {
                (report.block.unwrap_or(1), report.committed_through)
            });
        return Ok(with_initialization(
            PoolSyncReport {
                chain_id,
                from_block: 1,
                to_block,
                deferred_above: None,
                committed_through,
                chunks_committed: 0,
                total_pools_written: 0,
                total_liquidity_applies: 0,
                outcome: StopReason::AlreadyAdvanced,
            },
            initialization.as_ref(),
        ));
    }
    let projections = specs
        .iter()
        .map(|exchange| ProjectionId::pool_exchange(database, chain_id, exchange.id))
        .collect::<Result<Vec<_>, _>>()?;
    let request = RequestIdentity::sync(stopping);
    let alloy_provider = Arc::new(provider.clone());
    // The run's own target observation reads the raw transport (one
    // `eth_blockNumber` / tagged block read per pass), so it takes the inner
    // arc rather than the retry wrapper.
    let observation_provider = provider.provider_arc();
    let fetcher = LogFetcher::new(Arc::clone(&alloy_provider), max_block_range);
    let flow = SyncFlow {
        db,
        provider: &observation_provider,
        alloy_provider: &alloy_provider,
        fetcher: &fetcher,
        chain_id,
        stopping,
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
        initial_observations: initialization
            .as_ref()
            .map(|(observations, _)| *observations),
        chain_bound: initialization.is_some(),
    };
    let report = drive_selected(db, &registry, &specs, &projections, false, &request, &flow)?;
    Ok(with_initialization(report, initialization.as_ref()))
}

struct ColdInitContext<'a> {
    db: &'a PoolUpdaterDb<'a>,
    chain_id: i64,
    stopping: &'a StoppingPolicy,
    cancel: &'a Arc<AtomicBool>,
    provider: &'a AlloyProvider,
    now_ms: i64,
    discovered: &'a DiscoveredPoolSets,
}

enum ColdInitialization {
    NotRequired,
    Completed(TargetObservations, PoolBootstrapReport),
    Cancelled(PoolSyncReport),
}

fn cold_bootstrap_spec(ctx: &ColdInitContext<'_>, block: Option<u64>) -> PoolBootstrapSpec {
    PoolBootstrapSpec {
        chain_id: ctx.chain_id,
        block,
        batch_size: BOOTSTRAP_BATCH_SIZE,
        max_batches: None,
        cancel: ctx.cancel.clone(),
        progress: Arc::new(NoBootstrapProgress),
        provider: ctx.provider.clone(),
        now_ms: ctx.now_ms,
    }
}

fn initialize_cold_exchanges(
    specs: &mut Vec<ExchangeSpec>,
    ctx: ColdInitContext<'_>,
) -> Result<ColdInitialization, PoolSyncError> {
    if ctx.cancel.load(Ordering::Acquire)
        || !specs.iter().any(|exchange| {
            exchange.last_update_block.is_none()
                && exchange.cursor_origin.as_deref() == Some("cold_boot")
                && (enumerator_for(&exchange.name).is_some()
                    || ctx
                        .discovered
                        .identities_for_factory(exchange.factory)
                        .is_some())
        })
    {
        return Ok(ColdInitialization::NotRequired);
    }
    let chain = u64::try_from(ctx.chain_id).map_err(|_| {
        PoolSyncError::Bootstrap(BootstrapError::InvalidChainId {
            chain_id: ctx.chain_id,
        })
    })?;
    get_runtime()
        .block_on(ctx.provider.bind_to_chain(chain))
        .map_err(|error| PoolSyncError::Chain(ChainEvidenceError::from(error)))?;
    let observations =
        get_runtime().block_on(observe_target_ceiling(&ctx.provider.provider_arc()))?;
    let discovered_target = specs
        .iter()
        .filter(|exchange| {
            exchange.last_update_block.is_none()
                && exchange.cursor_origin.as_deref() == Some("cold_boot")
        })
        .filter_map(|exchange| ctx.discovered.identities_for_factory(exchange.factory))
        .map(|registry| registry.target_block)
        .min();
    let mut discovered_report = None;
    if let Some(target) = discovered_target {
        let block = ctx
            .stopping
            .named_block()
            .map_or(target, |stop| stop.min(target));
        let report = run_cold_bootstrap(
            ctx.db,
            cold_bootstrap_spec(&ctx, Some(block)),
            observations,
            ctx.discovered,
            ColdBootSelection::DiscoveredOnly,
        )?;
        if report.outcome == BootstrapStop::Cancelled {
            return Ok(ColdInitialization::Cancelled(cancelled_initialization(
                ctx.chain_id,
                &report,
            )));
        }
        discovered_report = Some(report);
    }
    // A later-deployed enumerable factory reads at the requested stop, not below
    // its deployment. Discovered rows already carry their checkpoint marker.
    let remaining = run_cold_bootstrap(
        ctx.db,
        cold_bootstrap_spec(&ctx, ctx.stopping.named_block()),
        observations,
        ctx.discovered,
        ColdBootSelection::All,
    )?;
    let initialized = if let Some(mut first) = discovered_report {
        merge_bootstrap_report(&mut first, remaining);
        first
    } else {
        remaining
    };
    if initialized.outcome == BootstrapStop::Cancelled {
        return Ok(ColdInitialization::Cancelled(cancelled_initialization(
            ctx.chain_id,
            &initialized,
        )));
    }
    *specs = load_active_exchange_specs(ctx.db, ctx.chain_id).map_err(RunError::from)?;
    Ok(ColdInitialization::Completed(observations, initialized))
}

fn merge_bootstrap_report(total: &mut PoolBootstrapReport, next: PoolBootstrapReport) {
    total.batches_committed += next.batches_committed;
    total.pools_committed += next.pools_committed;
    total.liquidity_maps_committed += next.liquidity_maps_committed;
    total.pools_remaining = next.pools_remaining;
    total.block = next.block.or(total.block);
    total.committed_through = match (total.committed_through, next.committed_through) {
        (Some(current), Some(next)) => Some(current.min(next)),
        (current, next) => current.or(next),
    };
    total.outcome = next.outcome;
    total.exchanges.extend(next.exchanges);
}

fn cancelled_initialization(chain_id: i64, initialized: &PoolBootstrapReport) -> PoolSyncReport {
    PoolSyncReport {
        chain_id,
        from_block: 1,
        to_block: initialized.block.unwrap_or(0),
        deferred_above: None,
        committed_through: initialized.committed_through,
        chunks_committed: 0,
        total_pools_written: initialized.pools_committed,
        total_liquidity_applies: initialized.liquidity_maps_committed,
        outcome: StopReason::Cancelled,
    }
}

fn with_initialization(
    mut report: PoolSyncReport,
    initialization: Option<&(TargetObservations, PoolBootstrapReport)>,
) -> PoolSyncReport {
    if let Some((_, initialized)) = initialization {
        report.total_pools_written += initialized.pools_committed;
        report.total_liquidity_applies += initialized.liquidity_maps_committed;
        report.committed_through = report.committed_through.or(initialized.committed_through);
    }
    report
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
    flow: &SyncFlow<'_>,
) -> Result<PoolSyncReport, PoolSyncError> {
    let Some(database) = db.main_database_file() else {
        return Err(no_database().into());
    };
    let guard = ProjectionWriterGuard::acquire(database, selected_projections)?;
    let mut writer = PoolChunkWriter::acquire(
        db,
        registry,
        guard,
        &RunStart {
            mode: Mode::Continuous,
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
    /// The injected provider (ADR-068 D5), carrying the caller's retry
    /// posture: the attempt budget, the retry budget, and the per-call timeout
    /// all travel with the wrapper. A run that rebuilt its own would silently
    /// downgrade the updater's deliberate attempt budget to the hotpath
    /// default, so the wrapper itself is the seam.
    pub provider: AlloyProvider,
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

/// The facts ONE chunk is driven to: the common terminal height it advances every
/// scope to, the head it was resolved against, the phase's stop, how many chunks
/// the run already committed, and the follow evidence it commits (empty for a
/// journal-free catch-up chunk).
#[derive(Clone, Copy)]
struct ChunkFacts<'a> {
    end: u64,
    head: u64,
    target: u64,
    committed: usize,
    follows: &'a [FollowBlock],
}

/// Every projection the writer holds, in its sorted acquisition order.
fn held_projections(writer: &PoolChunkWriter<'_>) -> Vec<ProjectionId> {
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
    for (_, pool_hash) in inputs.v4_liquidity.keys() {
        touched.push(TouchedPool::ManagedPool {
            pool_hash: pool_hash.clone(),
        });
    }
    touched.sort();
    touched.dedup();
    touched
}

/// The evidence ONE chunk states: its common terminal height, the head it was
/// resolved against, every held scope's own first height, and — for a follow
/// chunk — one frame entry per scope, so no scope rides another's block.
fn chunk_evidence(
    scopes: &[ScopeStart],
    facts: &ChunkFacts<'_>,
    inputs: &ChunkInputs,
) -> PoolChunkEvidence {
    let mut evidence = PoolChunkEvidence::new(facts.end).placed_against(facts.head);
    for scope in scopes {
        evidence = evidence.starting(scope.projection.clone(), scope.start);
    }
    if !facts.follows.is_empty() {
        let touched = touched_pools(inputs);
        for follow in facts.follows {
            evidence = evidence.following(PoolFollowEvidence::new(
                follow.exchange_id,
                follow.anchor,
                touched.clone(),
            ));
        }
    }
    evidence
}

fn no_database() -> RunError {
    RunError::Db(DbError::Decode(
        "a pool run needs a file-backed database: its fences name a path".to_string(),
    ))
}

/// One run's flow: the chunk loop, its cursor classification, and the clock its
/// registry writes are stated against.
struct SyncFlow<'a> {
    db: &'a PoolUpdaterDb<'a>,
    /// The provider the run's own observation reads.
    provider: &'a Arc<dyn Provider<Ethereum>>,
    alloy_provider: &'a Arc<AlloyProvider>,
    fetcher: &'a LogFetcher,
    chain_id: i64,
    /// Where the run stops (ADR-111 D1).
    stopping: StoppingPolicy,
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
    initial_observations: Option<TargetObservations>,
    chain_bound: bool,
}

impl SyncFlow<'_> {
    /// The run's clock: the acquisition time advanced by the run's own elapsed
    /// time, so every registry write states a monotonic wall time.
    fn now_ms(&self) -> i64 {
        let elapsed = i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        self.now_ms.saturating_add(elapsed)
    }

    /// Drive one run to its stop: classify every held cursor, resolve the policy's
    /// stop against the authoritative fresh observation, and then commit chunk after
    /// chunk.
    ///
    /// A cancel raised before the run starts is answered FIRST: the operator
    /// asked for a stop, so the run states no position it did not read and
    /// refuses nothing it was not asked to continue.
    fn drive(
        &self,
        writer: &mut PoolChunkWriter,
        specs: &[ExchangeSpec],
    ) -> Result<PoolSyncReport, PoolSyncError> {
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
            return Ok(self.report(from_block, from_block, StopReason::Cancelled));
        }
        let scopes = Self::scopes(writer, specs)?;
        let from_block = scopes
            .iter()
            .map(|scope| scope.start)
            .min()
            .unwrap_or(COLD_BOOT_START);
        self.drive_policy(writer, specs, self.stopping, &scopes, from_block)
    }

    /// The unified engine's stop: the policy resolved ONCE against the head this
    /// run observes, capped at the observed finalized watermark by THE RULE
    /// (ADR-111 D1/D2/D4). A request above that watermark is named as deferred
    /// follow-phase work and never advanced journal-free.
    fn drive_policy(
        &self,
        writer: &mut PoolChunkWriter,
        specs: &[ExchangeSpec],
        policy: StoppingPolicy,
        scopes: &[ScopeStart],
        from_block: u64,
    ) -> Result<PoolSyncReport, PoolSyncError> {
        let mut report = self.report(from_block, from_block, StopReason::TargetComplete);
        self.bind_chain(writer)?;
        let observations = match self.initial_observations {
            Some(observations) => observations,
            None => get_runtime().block_on(observe_target_ceiling(self.provider))?,
        };
        let watermark = FinalizedWatermark::observed(observations.finalized);
        let requested = policy
            .stop_at(observations.latest)
            .map_or(observations.latest, ResolvedStop::block);
        let target = JournalFreeTarget::resolve(requested, watermark);
        report.to_block = target.stop();
        report.deferred_above = target.defers(requested).then_some(requested);
        if !scopes.iter().all(|scope| scope.start > target.stop()) {
            report = self.drive_chunks(
                writer,
                specs,
                scopes,
                observations.latest,
                target,
                requested,
                report,
            )?;
        } else if policy.is_bounded() {
            report.outcome = exhausted_outcome(target, requested, false);
            return Ok(report);
        }
        self.adopt_baseline(writer, target)?;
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
        writer: &mut PoolChunkWriter,
        specs: &[ExchangeSpec],
        mut report: PoolSyncReport,
        target: JournalFreeTarget,
    ) -> Result<PoolSyncReport, PoolSyncError> {
        let mut reaped: Option<u64> = None;
        loop {
            if self.cancel.load(Ordering::Acquire) {
                report.outcome = StopReason::Cancelled;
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
                    report.outcome = StopReason::Cancelled;
                    return Ok(report);
                }
                continue;
            }
            let number = height.saturating_add(1);
            let anchor = get_runtime()
                .block_on(resolve_anchor_at(self.alloy_provider, number))
                .map_err(PoolSyncError::Chain)?;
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
                                PoolSyncError::Sync(SyncError::Unknown {
                                    field: "pool follow branch",
                                    value: error.to_string(),
                                })
                            })?;
                    FollowCandidate::next_after(branch, anchor).map_err(|refusal| {
                        PoolSyncError::Sync(SyncError::Unknown {
                            field: "pool follow candidate",
                            value: refusal.to_string(),
                        })
                    })?;
                    Ok(FollowBlock {
                        exchange_id,
                        anchor,
                    })
                })
                .collect::<Result<Vec<_>, PoolSyncError>>()?;
            let scopes = Self::scopes(writer, specs)?;
            let committed = self.drive_chunk(
                writer,
                &scopes,
                ChunkFacts {
                    end: number,
                    head: observations.latest,
                    target: target.stop(),
                    committed: report.chunks_committed,
                    follows: &follows,
                },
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
        writer: &mut PoolChunkWriter,
        projection: &ProjectionId,
        watermark: FinalizedWatermark,
    ) -> Result<(), PoolSyncError> {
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
                .map_err(PoolSyncError::Chain)?;
            writer
                .recover(
                    projection,
                    SurvivingAnchor::new(anchor),
                    watermark,
                    self.now_ms(),
                )
                .map_err(|refusal| {
                    if refusal.stop_reason() == StopReason::ResetRequired {
                        PoolSyncError::Sync(SyncError::Refused {
                            projection: projection.key(),
                            refusal: ChunkRefusal::ResetRequired,
                        })
                    } else {
                        PoolSyncError::Run(RunError::Db(DbError::Decode(refusal.to_string())))
                    }
                })?;
            return Ok(());
        }
        Err(PoolSyncError::Sync(SyncError::Refused {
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

    /// Adopt every held exchange's stored claim and mint the hash-bearing baseline it
    /// resumes from: the checkpoint a rewind restores, the anchor hash the row states
    /// from here on, and the `Continuous` origin the adoption makes true (ADR-111 D7,
    /// Q5/Q12).
    ///
    /// A scope whose stored origin is already `Continuous` beside an anchor hash has
    /// nothing to adopt and is left alone, and a scope set with no committed height — or
    /// with scopes at different heights — states nothing this run may anchor.
    ///
    /// A stored `Forward` claim adopts here, and its marker is the whole claim: a
    /// journal-free chunk states no anchor, so a hash a previous writer left beside an
    /// older marker names no height this row states. The baseline is minted at the
    /// marker from the canonical header the chain serves at it, which is the check the
    /// adoption requires; a marker no header answers refuses through the run's chain
    /// class before anything is written.
    fn adopt_baseline(
        &self,
        writer: &mut PoolChunkWriter,
        target: JournalFreeTarget,
    ) -> Result<(), PoolSyncError> {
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
        let claims: Vec<(ProjectionId, CursorOrigin)> = writer
            .scopes()
            .iter()
            .map(|scope| (scope.projection().clone(), scope.cursor().origin()))
            .collect();
        let mut adopting = false;
        for (projection, origin) in claims {
            if origin == CursorOrigin::Continuous && writer.anchor_hash(&projection)?.is_some() {
                continue;
            }
            adopting = true;
            break;
        }
        if !adopting {
            return Ok(());
        }
        let anchor = self.baseline_anchor(height, target, writer.chain_id())?;
        writer.baseline(anchor, self.now_ms())?;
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
    ) -> Result<ChainAnchor, PoolSyncError> {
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
                            PoolSyncError::Target(BlockTargetError::BlockResolution(format!(
                                "the finalized header states no usable anchor: {error}"
                            )))
                        });
                }
            }
        }
        get_runtime()
            .block_on(resolve_anchor_at(self.alloy_provider, height))
            .map_err(PoolSyncError::Chain)
    }

    /// Bind the endpoint to this run's chain ONCE, before any chunk work
    /// (ADR-111 D2): the provider caches the verified id, so every chunk's fetch
    /// inherits one `eth_chainId` observation instead of paying one per read, and
    /// an endpoint serving another chain is refused before any chain-local
    /// evidence is fetched. A covered run states no chain-local claim, so it owes
    /// no binding.
    fn bind_chain(&self, writer: &PoolChunkWriter) -> Result<(), PoolSyncError> {
        if self.chain_bound {
            return Ok(());
        }
        get_runtime()
            .block_on(self.alloy_provider.bind_to_chain(writer.chain_id()))
            .map_err(|error| PoolSyncError::Chain(ChainEvidenceError::from(error)))
    }

    /// Every held scope's exchange spec, projection, and next block, in the
    /// writer's sorted acquisition order. The stored origin decides the start
    /// (ADR-111 D4/D7) before any chain observation, so a claim the driver cannot
    /// continue forward is refused without RPC.
    fn scopes(
        writer: &PoolChunkWriter,
        specs: &[ExchangeSpec],
    ) -> Result<Vec<ScopeStart>, PoolSyncError> {
        let mut scopes = Vec::with_capacity(writer.scopes().len());
        for scope in writer.scopes() {
            let projection = scope.projection();
            let exchange_id = exchange_id_of(projection)?;
            let spec = specs
                .iter()
                .find(|spec| spec.id == exchange_id)
                .ok_or_else(|| {
                    PoolSyncError::from(DbError::MissingRow(format!(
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
        writer: &mut PoolChunkWriter,
        specs: &[ExchangeSpec],
        scopes: &[ScopeStart],
        head: u64,
        target: JournalFreeTarget,
        requested: u64,
        mut report: PoolSyncReport,
    ) -> Result<PoolSyncReport, PoolSyncError> {
        self.verify_inherited_map_once(writer, report.from_block, specs, scopes)?;
        let mut last_progress_log = Instant::now();
        loop {
            if self.cancel.load(Ordering::Acquire) {
                report.outcome = StopReason::Cancelled;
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
                ChunkFacts {
                    end: chunk_end,
                    head,
                    target: target.stop(),
                    committed: report.chunks_committed,
                    follows: &[],
                },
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
        writer: &PoolChunkWriter<'_>,
        from_block: u64,
        specs: &[ExchangeSpec],
        scopes: &[ScopeStart],
    ) -> Result<(), PoolSyncError> {
        let inherited_block = from_block.saturating_sub(1);
        let trust_mark_recorded = self.db.trust_mark(self.chain_id)?.is_some();
        if trust_mark_recorded {
            return Ok(());
        }
        let scope_cursors: std::collections::HashMap<i64, u64> = scopes
            .iter()
            .map(|scope| (scope.spec.id, scope.start.saturating_sub(1)))
            .collect();
        let ctx = crate::verify::InheritedMapCtx {
            db: self.db,
            chain_id: self.chain_id,
            pool_manager_chain: self.chain_id,
            block_number: inherited_block,
            provider: self.alloy_provider,
            rt: get_runtime(),
            v4_manager_addresses: &std::collections::HashMap::new(),
            scope_cursors: &scope_cursors,
        };
        let (map_present, v4_pools) = inherited_map_presence(
            self.db,
            self.chain_id,
            specs.iter().any(|spec| spec.family == PoolFamily::V4),
        )?;
        if !inherited_pass_due(false, inherited_block, map_present) {
            return Ok(());
        }
        let divergences = verify_inherited_map_per_manager(&ctx, v4_pools.as_deref())?;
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
        // A divergent pool whose committed map is stamped ahead of the cursor
        // its scope resumes from is not suspect inheritance - it is the
        // bootstrap-staged shape (an interrupted older rerun rebuilt the map
        // above the marker that claims it): refuse with the downgrade gate's
        // typed complete-or-reset remedy rather than the reset-door suspicion.
        // Every other divergence keeps the honest InheritedMapSuspect route.
        for divergence in &divergences {
            let Ok(pool) = <Address as std::str::FromStr>::from_str(&divergence.pool) else {
                continue;
            };
            let Some(state) = self
                .db
                .v3_pool_update_state(self.chain_id, &pool.to_checksum(None))?
            else {
                continue;
            };
            let Some(stamp) = state.last_update else {
                continue;
            };
            let owners = self.db.pool_owners(self.chain_id, &[pool])?;
            let Some((_, owner)) = owners.first() else {
                continue;
            };
            let Some(scope) = scopes.iter().find(|scope| scope.spec.id == *owner) else {
                continue;
            };
            let Some(cursor) = writer
                .cursor(&scope.projection)
                .and_then(PoolCursor::height)
            else {
                continue;
            };
            if stamp.block > cursor {
                match self.staged_map_refusal(
                    writer,
                    scopes,
                    &divergence.pool,
                    None,
                    stamp.block,
                    cursor.saturating_add(1),
                ) {
                    Ok(Some(refusal)) => return Err(refusal),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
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
        writer: &mut PoolChunkWriter,
        scopes: &[ScopeStart],
        facts: ChunkFacts<'_>,
    ) -> Result<CommittedScope, PoolSyncError> {
        let ChunkFacts {
            end: chunk_end,
            target,
            committed,
            ..
        } = facts;
        let chunk_start = scopes
            .iter()
            .map(|scope| scope.start)
            .min()
            .unwrap_or(chunk_end);
        let rpc_round_trips_start = degenbot_rpc::provider::rpc_round_trips();
        let fetch_started = Instant::now();
        let mut inputs = self.fetch_chunk(scopes, chunk_end)?;
        self.filter_precursor_v3_events(scopes, &mut inputs)?;
        let fetch_time = fetch_started.elapsed();
        self.refuse_bootstrap_staged_rows(writer, scopes, &inputs)?;
        self.refuse_bootstrap_staged_v4_maps(writer, scopes, &inputs)?;

        let specs: Vec<ExchangeSpec> = scopes.iter().map(|scope| scope.spec.clone()).collect();
        let compute_started = Instant::now();
        let preverified =
            match compute_preverified_liquidity(self.db, self.chain_id, &specs, &inputs) {
                Ok(preverified) => preverified,
                Err(error) => {
                    // The pre-transaction compute refuses a staged-ahead map with the
                    // same typed DbError the in-transaction compute raises; translate
                    // it into the downgrade gate's BootstrapStaged refusal here too,
                    // where the scopes and the writer's cursor are in scope.
                    if let DbError::StagedLiquidityMap {
                        pool,
                        stamp_block,
                        event_block,
                        ..
                    } = &error
                    {
                        match self.staged_map_refusal(
                            writer,
                            scopes,
                            pool,
                            emitting_v4_manager(&inputs, pool),
                            *stamp_block,
                            *event_block,
                        ) {
                            Ok(Some(refusal)) => return Err(refusal),
                            Ok(None) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    return Err(error.into());
                }
            };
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
            verify_all_pools_pre_commit_per_manager(
                self.db,
                self.chain_id,
                chunk_end,
                self.alloy_provider,
                rt,
                &preverified,
                &inputs,
                specs.iter().any(|spec| spec.family == PoolFamily::V4),
            )?;
            verify_time += full_started.elapsed();
        }

        let evidence = chunk_evidence(scopes, &facts, &inputs);

        // The window the capability owns: `commit_with` takes the handle's lock,
        // opens the chunk's transaction, and releases both before it returns.
        let lock_started = Instant::now();
        let outcome = writer
            .chunk(evidence)
            .map_err(ChunkCommitError::Sync)
            .and_then(|handle| {
                handle.commit_with(
                    |apply| {
                        apply_chunk_relations(apply, self.chain_id, &specs, &inputs, &preverified)
                    },
                    self.now_ms(),
                )
            });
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
                return Err(self.commit_chunk_error(error, writer, scopes, &inputs));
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

    /// The downgrade gate: an ordinary run refuses to write over bootstrap-staged rows.
    ///
    /// A bootstrap commits its intermediate batches as STAGED chunks — the pool rows and
    /// their maps land, the exchange's completeness marker does not — because rows read at
    /// ONE block cannot be claimed by a marker before the whole enumeration has been read.
    /// An interrupted or capped bootstrap therefore leaves pool rows no marker claims, and
    /// a run that resumes from that marker re-reads the same history: the base upsert would
    /// INSERT a `(address, chain)` row that already exists, `SQLITE_CONSTRAINT` would roll
    /// the whole chunk back, and the operator would be told about a constraint instead of
    /// the half-finished bootstrap that caused it.
    ///
    /// A creation whose row already exists IS that collision, and it is decidable here —
    /// Drop shared-scan V3 events that predate the emitting pool owner's own
    /// cursor. A lagging owner still receives its events; a settled checkpoint
    /// does not replay the history its snapshot already includes.
    fn filter_precursor_v3_events(
        &self,
        scopes: &[ScopeStart],
        inputs: &mut ChunkInputs,
    ) -> Result<(), PoolSyncError> {
        let Some(first) = scopes.first() else {
            return Ok(());
        };
        if scopes.iter().all(|scope| scope.start == first.start) {
            return Ok(());
        }
        let starts: std::collections::HashMap<i64, u64> = scopes
            .iter()
            .map(|scope| (scope.spec.id, scope.start))
            .collect();
        let mut filtered = std::collections::HashMap::with_capacity(inputs.v3_liquidity.len());
        for (pool, events) in std::mem::take(&mut inputs.v3_liquidity) {
            let owner_starts: Vec<u64> = self
                .db
                .pool_owners(self.chain_id, &[pool])?
                .into_iter()
                .filter_map(|(_, owner)| starts.get(&owner).copied())
                .collect();
            if owner_starts.is_empty() {
                filtered.insert(pool, events);
                continue;
            }
            let events: Vec<_> = events
                .into_iter()
                .filter(|event| {
                    owner_starts
                        .iter()
                        .any(|start| event.position.block() >= *start)
                })
                .collect();
            if !events.is_empty() {
                filtered.insert(pool, events);
            }
        }
        inputs.v3_liquidity = filtered;
        Ok(())
    }

    /// on the pre-transaction read pass, before any write — so the run refuses with the
    /// remedy the operator needs. It holds under either marker state a staged bootstrap
    /// can leave: a cold-boot claim (a first, interrupted bootstrap) and an earlier marker
    /// (a later bootstrap re-run that staged rows above it).
    fn refuse_bootstrap_staged_rows(
        &self,
        writer: &PoolChunkWriter<'_>,
        scopes: &[ScopeStart],
        inputs: &ChunkInputs,
    ) -> Result<(), PoolSyncError> {
        let creations: Vec<(i64, Address)> = inputs
            .pool_creations
            .iter()
            .filter_map(|creation| match creation {
                PoolCreationToWrite::V2 { exchange_id, row } => Some((*exchange_id, row.address)),
                PoolCreationToWrite::V3 { exchange_id, row } => Some((*exchange_id, row.address)),
                PoolCreationToWrite::V4 { .. } => None,
            })
            .collect();
        let v4_creations: Vec<(i64, &str)> = inputs
            .pool_creations
            .iter()
            .filter_map(|creation| match creation {
                PoolCreationToWrite::V4 { exchange_id, row } => {
                    Some((*exchange_id, row.pool_hash.as_str()))
                }
                PoolCreationToWrite::V2 { .. } | PoolCreationToWrite::V3 { .. } => None,
            })
            .collect();
        if !creations.is_empty() {
            let addresses: Vec<Address> = creations.iter().map(|(_, pool)| *pool).collect();
            let owners = self.db.pool_owners(self.chain_id, &addresses)?;
            for (exchange_id, pool) in creations {
                let Some((_, owner)) = owners.iter().find(|(address, _)| *address == pool) else {
                    continue;
                };
                // A row another exchange owns is not this exchange's staged state: the base
                // upsert's own uniqueness refusal is the honest answer to two exchanges naming
                // one pool, and no bootstrap produced that row.
                if *owner != exchange_id {
                    continue;
                }
                let scope = scopes
                    .iter()
                    .find(|scope| scope.spec.id == exchange_id)
                    .ok_or_else(|| {
                        PoolSyncError::from(DbError::MissingRow(format!(
                            "no held scope for exchange {exchange_id}"
                        )))
                    })?;
                return Err(refused(
                    &scope.projection,
                    ChunkRefusal::BootstrapStaged {
                        pool,
                        staged: StagedState::Row,
                        claim: match writer
                            .cursor(&scope.projection)
                            .and_then(PoolCursor::height)
                        {
                            None => StagedClaim::ColdBoot,
                            Some(marker) => StagedClaim::Marker(marker),
                        },
                    },
                ));
            }
        }
        if !v4_creations.is_empty() {
            for (exchange_id, pool_hash) in v4_creations {
                let scope = scopes
                    .iter()
                    .find(|scope| scope.spec.id == exchange_id)
                    .ok_or_else(|| {
                        PoolSyncError::from(DbError::MissingRow(format!(
                            "no held scope for exchange {exchange_id}"
                        )))
                    })?;
                let owned = self
                    .db
                    .v4_pool_bootstrap_state(self.chain_id, scope.spec.factory, pool_hash)?
                    .is_some();
                if !owned {
                    continue;
                }
                let pool_hash = pool_hash.parse::<B256>().map_err(|error| {
                    DbError::Decode(format!("invalid V4 pool hash {pool_hash:?}: {error}"))
                })?;
                return Err(refused_v4(writer, scope, pool_hash, StagedState::Row));
            }
        }
        Ok(())
    }

    /// Refuse a future-stamped V4 map before the full-map compute can surface its
    /// pool-less position refusal. The state read names the `PoolId`; the ordinary
    /// map translator then proves its `PoolManager` belongs to a held scope.
    fn refuse_bootstrap_staged_v4_maps(
        &self,
        writer: &PoolChunkWriter<'_>,
        scopes: &[ScopeStart],
        inputs: &ChunkInputs,
    ) -> Result<(), PoolSyncError> {
        let mut pools: Vec<_> = inputs.v4_liquidity.iter().collect();
        pools.sort_by(|(left, _), (right, _)| left.cmp(right));
        for ((manager, pool_hash), events) in pools {
            let Some(first) = events.iter().find(|event| !event.liquidity_delta.is_zero()) else {
                continue;
            };
            let Ok(pool_id) = pool_hash.parse::<B256>() else {
                continue;
            };
            let Some(scope) = scopes.iter().find(|scope| {
                scope.spec.family == PoolFamily::V4 && scope.spec.factory == *manager
            }) else {
                continue;
            };
            let Some(staged) =
                self.db
                    .v4_pool_bootstrap_state(inputs.pool_manager_chain, *manager, pool_hash)?
            else {
                continue;
            };
            let Some(last) = staged.state.last_update else {
                continue;
            };
            let event_block = first.position.block();
            let event_log_index = first.position.log_index().unwrap_or(0);
            if (last.block, last.log_index) < (event_block, event_log_index) {
                continue;
            }
            return Err(refused_v4(
                writer,
                scope,
                pool_id,
                StagedState::Map {
                    stamp: last.block,
                    event: event_block,
                },
            ));
        }
        Ok(())
    }

    /// The error a failed chunk becomes: a staged-ahead liquidity map's typed
    /// `DbError` becomes the downgrade gate's `BootstrapStaged` refusal (both
    /// shapes name both remedies); every other failure keeps `commit_error`'s
    /// mapping. One funnel for the planning and committing surfaces alike, so
    /// neither path leaks the low-level position refusal against a future stamp.
    fn commit_chunk_error(
        &self,
        error: ChunkCommitError<DbError>,
        writer: &PoolChunkWriter<'_>,
        scopes: &[ScopeStart],
        inputs: &ChunkInputs,
    ) -> PoolSyncError {
        if let ChunkCommitError::Apply(DbError::StagedLiquidityMap {
            pool,
            stamp_block,
            event_block,
            ..
        }) = &error
        {
            match self.staged_map_refusal(
                writer,
                scopes,
                pool,
                emitting_v4_manager(inputs, pool),
                *stamp_block,
                *event_block,
            ) {
                Ok(Some(refusal)) => return refusal,
                Ok(None) => {}
                Err(error) => return error,
            }
        }
        commit_error(error)
    }

    /// The downgrade gate's map shape: a chunk compute refused a pool whose committed
    /// liquidity map is stamped at or after the chunk's first event - the map may be
    /// bootstrap-staged ahead of the marker this run resumes from. Translated here,
    /// where the scopes and the writer's cursor are in scope, into the same typed
    /// `BootstrapStaged` refusal the creation gate raises, so both shapes name both
    /// remedies. `None` when the pool belongs to no held scope: the compute's own
    /// error is then the honest answer.
    fn staged_map_refusal(
        &self,
        writer: &PoolChunkWriter<'_>,
        scopes: &[ScopeStart],
        pool: &str,
        manager: Option<Address>,
        stamp_block: u64,
        event_block: u64,
    ) -> Result<Option<PoolSyncError>, PoolSyncError> {
        if let Ok(address) = <Address as std::str::FromStr>::from_str(pool) {
            let owners = self.db.pool_owners(self.chain_id, &[address])?;
            let Some((_, owner)) = owners.first() else {
                return Ok(None);
            };
            let Some(scope) = scopes.iter().find(|scope| scope.spec.id == *owner) else {
                return Ok(None);
            };
            return Ok(Some(refused(
                &scope.projection,
                ChunkRefusal::BootstrapStaged {
                    pool: address,
                    staged: StagedState::Map {
                        stamp: stamp_block,
                        event: event_block,
                    },
                    claim: match writer
                        .cursor(&scope.projection)
                        .and_then(PoolCursor::height)
                    {
                        None => StagedClaim::ColdBoot,
                        Some(marker) => StagedClaim::Marker(marker),
                    },
                },
            )));
        }
        let Ok(pool_hash) = pool.parse::<B256>() else {
            return Ok(None);
        };
        let Some(manager) = manager else {
            return Ok(None);
        };
        let Some(scope) = scopes
            .iter()
            .find(|scope| scope.spec.family == PoolFamily::V4 && scope.spec.factory == manager)
        else {
            return Ok(None);
        };
        if self
            .db
            .v4_pool_bootstrap_state(self.chain_id, manager, pool)?
            .is_none()
        {
            return Ok(None);
        }
        Ok(Some(refused_v4(
            writer,
            scope,
            pool_hash,
            StagedState::Map {
                stamp: stamp_block,
                event: event_block,
            },
        )))
    }

    /// The chunk's fetch phase across every held scope: pool creations per
    /// exchange from that exchange's own next block, ONE whole-chain V3 liquidity
    /// scan from the lowest next block, and the V4 liquidity scans per
    /// `PoolManager`.
    fn fetch_chunk(
        &self,
        scopes: &[ScopeStart],
        chunk_end: u64,
    ) -> Result<ChunkInputs, PoolSyncError> {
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
                    let identity = (scope.spec.factory, pool_hash);
                    v4_manager_addresses
                        .entry(identity.clone())
                        .or_insert(scope.spec.factory);
                    v4_liquidity
                        .entry(identity)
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
    fn report(&self, from_block: u64, to_block: u64, outcome: StopReason) -> PoolSyncReport {
        PoolSyncReport {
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
fn resume_start(projection: &ProjectionId, cursor: &PoolCursor) -> Result<u64, PoolSyncError> {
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

fn refused(projection: &ProjectionId, refusal: ChunkRefusal) -> PoolSyncError {
    PoolSyncError::Sync(SyncError::Refused {
        projection: projection.key(),
        refusal,
    })
}

fn verify_all_pools_pre_commit_per_manager(
    db: &PoolUpdaterDb<'_>,
    chain_id: i64,
    block_number: u64,
    provider: &AlloyProvider,
    rt: &'static tokio::runtime::Runtime,
    preverified: &crate::run::PreVerifiedLiquidity,
    inputs: &ChunkInputs,
    verify_v4: bool,
) -> Result<(), RunError> {
    if !verify_v4 {
        let legacy = crate::run::PreVerifiedLiquidity {
            v3: preverified.v3.clone(),
            ..Default::default()
        };
        return verify_all_pools_pre_commit(&PreCommitFullVerifyCtx {
            db,
            chain_id,
            pool_manager_chain: chain_id,
            block_number,
            provider,
            rt,
            preverified: &legacy,
            v4_manager_addresses: &std::collections::HashMap::new(),
            scope_cursors: None,
        });
    }
    let mut managers: std::collections::BTreeSet<Address> = db
        .v4_pool_hashes(chain_id)?
        .into_iter()
        .map(|(_, manager)| manager)
        .collect();
    managers.extend(
        inputs
            .v4_manager_addresses
            .keys()
            .map(|(manager, _)| *manager),
    );
    if managers.is_empty() {
        let legacy = crate::run::PreVerifiedLiquidity {
            v3: preverified.v3.clone(),
            ..Default::default()
        };
        return verify_all_pools_pre_commit(&PreCommitFullVerifyCtx {
            db,
            chain_id,
            pool_manager_chain: chain_id,
            block_number,
            provider,
            rt,
            preverified: &legacy,
            v4_manager_addresses: &std::collections::HashMap::new(),
            scope_cursors: None,
        });
    }
    for (index, manager) in managers.into_iter().enumerate() {
        let scoped_db = db.for_v4_manager_verification(manager, index == 0);
        let mut legacy = crate::run::PreVerifiedLiquidity {
            v3: if index == 0 {
                preverified.v3.clone()
            } else {
                Default::default()
            },
            ..Default::default()
        };
        for ((candidate, pool_hash), plan) in &preverified.v4_by_manager {
            if *candidate == manager {
                legacy.v4.insert(pool_hash.clone(), plan.clone());
            }
        }
        let mut legacy_managers: std::collections::HashMap<String, Address> =
            scoped_db.v4_pool_hashes(chain_id)?.into_iter().collect();
        for ((candidate, pool_hash), emitting) in &inputs.v4_manager_addresses {
            if *candidate == manager {
                legacy_managers.insert(pool_hash.clone(), *emitting);
            }
        }
        verify_all_pools_pre_commit(&PreCommitFullVerifyCtx {
            db: &scoped_db,
            chain_id,
            pool_manager_chain: chain_id,
            block_number,
            provider,
            rt,
            preverified: &legacy,
            v4_manager_addresses: &legacy_managers,
            scope_cursors: None,
        })?;
    }
    Ok(())
}

fn inherited_map_presence(
    db: &PoolUpdaterDb<'_>,
    chain_id: i64,
    verify_v4: bool,
) -> Result<(bool, Option<Vec<(String, Address)>>), RunError> {
    let v3_present = !db.v3_pool_addresses(chain_id)?.is_empty();
    let v4_pools = if verify_v4 || !v3_present {
        Some(db.v4_pool_hashes(chain_id)?)
    } else {
        None
    };
    let map_present = v3_present || v4_pools.as_ref().is_some_and(|pools| !pools.is_empty());
    Ok((map_present, v4_pools))
}

fn verify_inherited_map_per_manager(
    ctx: &InheritedMapCtx<'_>,
    v4_pools: Option<&[(String, Address)]>,
) -> Result<Vec<PoolMapDivergence>, RunError> {
    let Some(v4_pools) = v4_pools else {
        return verify_inherited_map(ctx);
    };
    let managers: std::collections::BTreeSet<Address> =
        v4_pools.iter().map(|(_, manager)| *manager).collect();
    if managers.is_empty() {
        return verify_inherited_map(ctx);
    }
    let mut report = Vec::new();
    for (index, manager) in managers.into_iter().enumerate() {
        let scoped_db = ctx.db.for_v4_manager_verification(manager, index == 0);
        let scoped = InheritedMapCtx {
            db: &scoped_db,
            chain_id: ctx.chain_id,
            pool_manager_chain: ctx.pool_manager_chain,
            block_number: ctx.block_number,
            provider: ctx.provider,
            rt: ctx.rt,
            v4_manager_addresses: ctx.v4_manager_addresses,
            scope_cursors: ctx.scope_cursors,
        };
        report.extend(verify_inherited_map(&scoped)?);
    }
    Ok(report)
}

fn emitting_v4_manager(inputs: &ChunkInputs, pool_hash: &str) -> Option<Address> {
    let mut managers = inputs
        .v4_manager_addresses
        .iter()
        .filter(|((_, candidate), _)| candidate == pool_hash)
        .map(|((manager, _), emitting)| (*manager, *emitting));
    let (manager, emitting) = managers.next()?;
    (manager == emitting && managers.next().is_none()).then_some(manager)
}

fn refused_v4(
    writer: &PoolChunkWriter<'_>,
    scope: &ScopeStart,
    pool_hash: B256,
    staged: StagedState,
) -> PoolSyncError {
    refused(
        &scope.projection,
        ChunkRefusal::BootstrapStagedV4 {
            manager: scope.spec.factory,
            pool_hash,
            staged,
            claim: match writer
                .cursor(&scope.projection)
                .and_then(PoolCursor::height)
            {
                None => StagedClaim::ColdBoot,
                Some(marker) => StagedClaim::Marker(marker),
            },
        },
    )
}

fn exchange_id_of(projection: &ProjectionId) -> Result<i64, PoolSyncError> {
    let ProjectionFamily::PoolExchange { exchange_id, .. } = projection.family() else {
        return Err(PoolSyncError::Sync(SyncError::ScopeShape {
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
}

/// One run, one epilogue (ADR-111 D8): every path — completion, clean no-op,
/// cancellation, and refusal — records its terminal disposition through the
/// writer. A run that did its work but could not record its terminal outcome has
/// no state a supervisor can trust, so it reports the bookkeeping failure.
fn terminal_exit(
    outcome: Result<PoolSyncReport, PoolSyncError>,
    stopped: Result<Vec<RunRecord>, SyncError>,
    chain_id: i64,
) -> Result<PoolSyncReport, PoolSyncError> {
    match (outcome, stopped) {
        (Ok(report), Ok(_records)) => Ok(report),
        (Ok(_report), Err(bookkeeping)) => {
            degenbot_core::op_error!(
                domain = ingest,
                chain_id = chain_id,
                err = %bookkeeping,
                "POOL-BACKFILL-STOP-FAIL"
            );
            Err(PoolSyncError::Sync(bookkeeping))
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
fn commit_error(error: ChunkCommitError<DbError>) -> PoolSyncError {
    match error {
        ChunkCommitError::Sync(error) => PoolSyncError::Sync(error),
        ChunkCommitError::Apply(error) => PoolSyncError::Run(RunError::Db(error)),
    }
}

/// The terminal stop reason a refused run records (ADR-111 D8).
fn stop_reason(error: &PoolSyncError) -> StopReason {
    match error {
        PoolSyncError::Bootstrap(error) => bootstrap_stop_reason(error),
        PoolSyncError::Target(error) => match error {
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
        PoolSyncError::Sync(SyncError::Unknown { .. }) => StopReason::ResetRequired,
        PoolSyncError::Sync(error) => error.stop_reason(),
        PoolSyncError::Chain(error) => match error {
            ChainEvidenceError::Provider(ProviderError::ChainMismatch { .. }) => {
                StopReason::ObservationUnavailable
            }
            ChainEvidenceError::Provider(_) => StopReason::ObservationExhausted,
            ChainEvidenceError::Header(_)
            | ChainEvidenceError::Projection(_)
            | ChainEvidenceError::UnboundedFilter
            | ChainEvidenceError::CrossChainTerminal { .. } => StopReason::AnchorUnavailable,
        },
        PoolSyncError::Run(error) => match error {
            RunError::Bootstrap(error) => bootstrap_stop_reason(error),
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
mod tests {
    use super::*;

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
        let reason = |error: BlockTargetError| stop_reason(&PoolSyncError::Target(error));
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
            reason(BlockTargetError::BlockResolution("x".to_string())),
            StopReason::ObservationUnavailable
        );
    }

    /// A difference over INHERITED rows is suspect state, and its typed terminal
    /// is the reset route a person decides on (ADR-111 D14/D15): not a retry, not
    /// a repair, and not the per-commit refusal's own class.
    #[test]
    fn an_inherited_map_divergence_is_a_reset_required_outcome() {
        let error = PoolSyncError::Run(RunError::InheritedMapSuspect {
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
        let error = PoolSyncError::Sync(SyncError::Unknown {
            field: "exchanges.last_update_block",
            value: "-5".to_string(),
        });
        assert_eq!(stop_reason(&error), StopReason::ResetRequired);
    }

    #[test]
    fn cursor_refusals_map_to_their_own_stop_reasons() {
        let reason = |refusal| {
            stop_reason(&PoolSyncError::Sync(SyncError::Refused {
                projection: "pool-exchange:1:1".to_string(),
                refusal,
            }))
        };
        assert_eq!(
            reason(ChunkRefusal::ResetRequired),
            StopReason::ResetRequired
        );
        assert_eq!(
            reason(ChunkRefusal::PoolMarkerMissing),
            StopReason::InternalFailure
        );
    }
}
