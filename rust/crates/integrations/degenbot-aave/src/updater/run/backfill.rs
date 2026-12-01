//! The forward-only Aave backfill driver (ADR-111 D1-D4/D7, ADR-112 D5).
//!
//! One run owns exactly one Aave market: it takes the advisory target preview
//! with no guard held, acquires the market's ONE [`ProjectionWriterGuard`] and
//! [`BackfillWriter`], decides the run's startup mode from the STORED cursor
//! origin before any target comparison, takes the authoritative latest/finalized
//! observation that wins any preview disagreement, bootstraps the market's
//! cold-boot substrate when it is missing, and then drives the shared
//! fetch/evidence/seed/resolve/verify pipeline chunk by chunk. Every chunk
//! commits through [`BackfillChunkTx`], whose one transaction carries the
//! protocol's relational apply, the authoritative cursor triple, the registry
//! mirror, and the fence reconciliation; the relational work that must precede
//! resolution — the seed's reads and interning, and the verification rows — runs
//! in the writer's own short preparation transactions, each committed before the
//! chain reads that follow it.
//!
//! What this driver deliberately does NOT do is the journaled pipeline's
//! durability work: there is no journal, no checkpoint, no global anchor, no reorg restore
//! or replay, and no separate market stamp. Backfill's recovery contract is
//! detect-and-reset (ADR-111 D4), and its completeness claim is the numeric
//! cursor plus one terminal hash (ADR-111 D3).
//!
//! The module is the SUPPORTED Rust entry point ([`BackfillSpec`],
//! [`AaveBackfillReport`], [`run_aave_backfill`]) and the LIVE pipeline:
//! the console's `aave update` arm and the `PyO3` `run_aave_update` seam call it
//! directly, and the cross-chunk equivalence oracle drives the same surface
//! instead of a test-only hook.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use alloy::network::Ethereum;
use alloy::providers::Provider;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::get_runtime;
use degenbot_db::sync::{
    BackfillWriter, ChunkRefusal, DiagnosticWrite, Mode, PreviewGuard, ProjectionId,
    ProjectionWriterGuard, PruneError, RecoveryError, RunOutcome, RunRecord, RunRegistry, RunStart,
    StopReason, SyncError, TerminalDisposition,
};
use degenbot_db::{AaveUpdaterDb, DbError};
use degenbot_rpc::block_target::{
    observe_target_ceiling, resolve_target, BlockTargetError, BlockTargetRequest, ResolvedTarget,
};
use degenbot_rpc::chain_evidence::{ChainEvidenceError, ExactReadError};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use super::forward::{ForwardLoop, ForwardProgress};
use super::{ProgressSink, RecoveryApplyError, RunError, VerifyPolicy};

#[cfg(test)]
mod tests;

/// The command family a backfill run's admission records: the registry compares
/// a repeated refused request by (target text, family), so the family names the
/// command rather than the crate.
const BACKFILL_FAMILY: &str = "aave-backfill";

/// Every knob ONE forward-only backfill run is parameterized by: what to reach,
/// how to chunk it, how to verify it, the cooperative cancel flag, the per-chunk
/// progress sink, and the injected provider.
///
/// The target travels in both forms on purpose. [`BlockTargetRequest`] is what
/// resolution reads; the raw text is what the run registry records, so a
/// refused request is recognized as the same request on the next attempt.
pub struct BackfillSpec {
    /// The chain the market lives on (`aave_v3_markets.chain_id`).
    pub chain_id: i64,
    /// The market row's id (`aave_v3_markets.id`).
    pub market_id: i64,
    /// The parsed target request.
    pub target: BlockTargetRequest,
    /// The raw `--to-block` text the request came from, when it came from one.
    pub target_text: Option<String>,
    /// The chunk width in blocks. Must be non-zero.
    pub chunk_size: u64,
    /// The widest block range a single `eth_getLogs` request may span. Must be
    /// non-zero.
    pub max_block_range: u64,
    /// Stop after committing this many chunks; `None` runs through the target.
    pub max_chunks: Option<usize>,
    /// The run's pre-commit verification policy.
    pub verify: VerifyPolicy,
    /// The cooperative cancel flag, checked at each chunk boundary.
    pub cancel: Arc<AtomicBool>,
    /// The per-chunk progress sink.
    pub progress: Arc<dyn ProgressSink>,
    /// The injected provider (ADR-068 D5). It is the ERASED provider the target
    /// API resolves over — the same shape the console and cassette replay build —
    /// and the run wraps it for its own fetches.
    pub provider: Arc<dyn Provider<Ethereum>>,
    /// When the run's acquisition happens, in Unix milliseconds. Later registry
    /// writes are stated relative to it, so a run's timestamps hold still under
    /// a test clock.
    pub now_ms: i64,
}

/// The final report from one forward-only backfill run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AaveBackfillReport {
    /// The chain the run processed.
    pub chain_id: i64,
    /// The market the run processed (`aave_v3_markets.id`).
    pub market_id: i64,
    /// The first block the run would process: the stored cursor's next block, or
    /// the market's deployment block on a cold boot.
    pub from_block: u64,
    /// The concrete target the run resolved.
    pub to_block: u64,
    /// The exact anchor of the run's LAST COMMITTED chunk, which is the block its
    /// committed cursor triple names. `None` when the run committed no chunk: a
    /// clean no-op, an administrative stop before the first chunk, or a refusal.
    /// It is the anchor this run resolved from the chain it read, never a claim
    /// copied from the request.
    pub terminal: Option<ChainAnchor>,
    /// The chunks this run committed.
    pub chunks_committed: usize,
    /// The canonical deltas this run applied.
    pub total_events_applied: usize,
    /// The terminal disposition the run recorded in the registry.
    pub outcome: StopReason,
}

/// Run one forward-only backfill over an already-open updater handle. The sync
/// entry point: ONE `block_on` of the process-wide shared runtime, so the fleet's
/// bare worker threads poll the whole driver future on their own thread.
///
/// The handle is the run's write authority: [`degenbot_db::AaveUpdaterDb`] owns
/// the connection the chunk commits and the preparation windows write through,
/// and [`BackfillWriter`] takes its lock inside each of those synchronous
/// windows. Nothing here holds a lock, a connection, or a transaction across an
/// `.await`.
///
/// # Errors
///
/// See [`run_aave_backfill_driver`].
pub fn run_aave_backfill(
    db: &AaveUpdaterDb<'_>,
    spec: BackfillSpec,
) -> Result<AaveBackfillReport, RunError> {
    if spec.chunk_size == 0 || spec.max_block_range == 0 {
        return Err(RunError::Provider(ProviderError::InvalidBlockRange {
            from: 1,
            to: 0,
        }));
    }
    get_runtime().block_on(run_aave_backfill_driver(db, spec))
}

/// The async driver body of [`run_aave_backfill`].
///
/// # The no-guard-across-RPC contract
///
/// No database guard is held across an `.await` in this future: acquisition, the
/// chunk's read phase, and the chunk's commit each take their own synchronous
/// window, and resolution itself holds no connection at all (ADR-105 D4). The
/// read phase's relational work is itself three short windows — the seed's reads
/// and interning, then the touched verification rows, then the market-wide ones —
/// each a [`BackfillWriter::prepare`] phase that commits before its own chain
/// read begins, so the interning is durable when a later chunk refuses and no
/// transaction ever spans an RPC.
///
/// # Errors
///
/// The typed target refusals ([`RunError::Target`]), the stored-state refusals
/// ([`RunError::ResetRequired`] / [`RunError::ModeMismatch`]), the coordination
/// refusals ([`RunError::Sync`]), and every stage refusal the shared chunk
/// pipeline reports.
async fn run_aave_backfill_driver(
    db: &AaveUpdaterDb<'_>,
    spec: BackfillSpec,
) -> Result<AaveBackfillReport, RunError> {
    let BackfillSpec {
        chain_id,
        market_id,
        target,
        target_text,
        chunk_size,
        max_block_range,
        max_chunks,
        verify,
        cancel,
        progress,
        provider,
        now_ms,
    } = spec;

    let (database, chain) = market_scope(db, market_id, chain_id)?;

    let projection = ProjectionId::aave_market(&database, market_id)?;
    let registry = RunRegistry::new(&database)?;
    let request = RequestIdentity::new(target_text.as_deref());
    let previous = db.run_record(&registry, &projection)?;
    let refusal = PreviewRefusal {
        db,
        database: &database,
        registry: &registry,
        projection: &projection,
        market_id,
        request: &request,
        previous: previous.as_ref(),
        now_ms,
    };

    // ADR-111 D2: the advisory preview, taken BEFORE any writer guard is held. A
    // numeric target resolves exactly and reads nothing. ADR-112 D5: a preview
    // that fails is still a registry event, recorded under the preview scope.
    let preview = match resolve_target(&provider, target).await {
        Ok(preview) => preview,
        Err(error) => return Err(refusal.record(&error)),
    };
    let pending_action_resolved =
        if repeats_pending_action(previous.as_ref(), &request, Mode::Backfill) {
            match eligibility(&provider, target, preview).await {
                Ok(()) => true,
                Err(error) => return Err(refusal.record(&error)),
            }
        } else {
            false
        };

    // The ONE guard and the ONE writer this run holds, over exactly one scope.
    let guard = ProjectionWriterGuard::acquire(&database, std::slice::from_ref(&projection))?;
    let mut writer = BackfillWriter::acquire(
        db,
        &registry,
        guard,
        &RunStart {
            mode: Mode::Backfill,
            target_spec: Some(request.target_spec.clone()),
            family: Some(request.family.clone()),
            pending_action_resolved,
            now_ms,
        },
    )?;

    let alloy_provider = Arc::new(AlloyProvider::from_provider(Arc::clone(&provider)));
    let fetcher = LogFetcher::new(Arc::clone(&alloy_provider), max_block_range);
    let flow = BackfillFlow {
        forward: ForwardLoop {
            db,
            target_provider: &provider,
            provider: &alloy_provider,
            fetcher: &fetcher,
            chain,
            chain_id,
            market_id,
            chunk_size,
            max_chunks,
            verify,
            cancel: &cancel,
            progress: &progress,
            now_ms,
            started: Instant::now(),
        },
        target,
        preview,
    };

    let outcome = flow.drive(&mut writer).await;
    let reason = match &outcome {
        Ok(summary) => summary.outcome,
        Err(error) => error.stop_reason(),
    };
    let last_error = outcome.as_ref().err().map(ToString::to_string);
    let stopped = writer.stop(RunOutcome { reason, last_error }, flow.forward.now_ms());
    terminal_exit(outcome, stopped, market_id)
}

/// The market's database file and chain, after proving the row names the chain
/// the caller asked for.
fn market_scope(
    db: &AaveUpdaterDb<'_>,
    market_id: i64,
    chain_id: i64,
) -> Result<(PathBuf, u64), RunError> {
    let database = db
        .main_database_file()
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            RunError::Db(DbError::Decode(
                "a forward-only backfill needs a file-backed database: its fence names a path"
                    .to_string(),
            ))
        })?;
    let market = db
        .fetch_aave_market_row(market_id)?
        .ok_or(RunError::MarketNotFound(market_id))?;
    if market.chain_id != chain_id {
        return Err(RunError::Db(DbError::Decode(format!(
            "market {market_id} chain_id {} != requested {chain_id}",
            market.chain_id
        ))));
    }
    let chain = u64::try_from(chain_id).map_err(|_| {
        RunError::Db(DbError::Decode(format!(
            "market {market_id} carries chain id {chain_id}, which is not a chain identifier"
        )))
    })?;
    Ok((database, chain))
}

/// One run, one epilogue (ADR-111 D8): every path — completion, clean no-op,
/// cancellation, and refusal — records its terminal disposition through the
/// writer. A run that did its work but could not record its terminal outcome has
/// no state a supervisor can trust, so it reports the bookkeeping failure; a run
/// that had already failed keeps its own error.
fn terminal_exit(
    outcome: Result<AaveBackfillReport, RunError>,
    stopped: Result<Vec<RunRecord>, SyncError>,
    market_id: i64,
) -> Result<AaveBackfillReport, RunError> {
    match (outcome, stopped) {
        (Ok(summary), Ok(_records)) => Ok(summary),
        (Ok(_summary), Err(bookkeeping)) => {
            degenbot_core::op_error!(
                domain = aave,
                market_id = market_id,
                err = %bookkeeping,
                "AAVE-BACKFILL-STOP-FAIL"
            );
            Err(RunError::Sync(bookkeeping))
        }
        (Err(error), Ok(_records)) => Err(error),
        (Err(error), Err(bookkeeping)) => {
            degenbot_core::op_error!(
                domain = aave,
                market_id = market_id,
                err = %bookkeeping,
                "AAVE-BACKFILL-STOP-FAIL"
            );
            Err(error)
        }
    }
}

/// The run's own flow: the shared forward chunk loop, the request it serves,
/// and the preview its concrete target is judged against.
struct BackfillFlow<'a> {
    forward: ForwardLoop<'a>,
    target: BlockTargetRequest,
    preview: ResolvedTarget,
}

impl BackfillFlow<'_> {
    /// Drive one run to its target: classify the stored cursor, resolve the
    /// concrete target against the authoritative fresh observation, and then
    /// commit chunk after chunk through the shared loop.
    ///
    /// # Errors
    ///
    /// The startup and stage refusals; a clean no-op, a completed target, and an
    /// administrative stop are `Ok` reports carrying their disposition.
    async fn drive(&self, writer: &mut BackfillWriter<'_>) -> Result<AaveBackfillReport, RunError> {
        let forward = &self.forward;
        let (start, stored) = forward.startup(writer.cursor()).await?;
        if forward.cancelled() {
            return Ok(self.report(start, self.preview.block, StopReason::AdministrativeStop));
        }
        // The endpoint's chain is a proved fact by now (the stored claim's anchor, or
        // the market row's own chain), so the run binds it ONCE before any chunk work:
        // every later lineage and evidence read inherits that observation instead of
        // asking the node for its chain id per header (ADR-111 D2). Placement is
        // deliberate — after the startup check, before the first fetch — so a
        // cold-boot run cancelled above still issues no RPC.
        forward.provider.bind_to_chain(forward.chain).await?;
        let (target, observations) = forward.concrete_target(self.target, self.preview).await?;
        // The stored numeric cursor covers the target: a no-op that acquires no
        // chunk evidence and writes nothing.
        if stored.is_some_and(|height| target <= height) {
            return Ok(self.report(start, target, StopReason::AlreadyAdvanced));
        }
        observations.validate(target)?;
        let progress = forward.drive_chunks(writer, start, start, target).await?;
        Ok(self.landed(start, &progress))
    }

    /// The report skeleton every exit states: the run's identity, its span, and
    /// its disposition.
    fn report(&self, from_block: u64, to_block: u64, outcome: StopReason) -> AaveBackfillReport {
        AaveBackfillReport {
            chain_id: self.forward.chain_id,
            market_id: self.forward.market_id,
            from_block,
            to_block,
            terminal: None,
            chunks_committed: 0,
            total_events_applied: 0,
            outcome,
        }
    }

    /// The report the loop's own progress states: the chunks it committed, the
    /// deltas they applied, the anchor the last one names, where it landed, and
    /// the disposition it reached.
    fn landed(&self, from_block: u64, progress: &ForwardProgress) -> AaveBackfillReport {
        AaveBackfillReport {
            to_block: progress.to_block,
            terminal: progress.terminal,
            chunks_committed: progress.chunks_committed,
            total_events_applied: progress.total_events_applied,
            outcome: progress.outcome,
            ..self.report(from_block, progress.to_block, StopReason::TargetComplete)
        }
    }
}

/// The canonical token a request without `--to-block` records: the default
/// request is one request, so it needs one identity rather than an absent one.
const DEFAULT_TARGET_SPEC: &str = "default";

/// The registry identity of the request this run serves: the operator's raw
/// target text when they named one, and [`DEFAULT_TARGET_SPEC`] when they did
/// not. The admission request and every diagnostic write state the same identity,
/// so a repeated request is recognized on both sides of the refusal.
struct RequestIdentity {
    target_spec: String,
    family: String,
}

impl RequestIdentity {
    fn new(raw: Option<&str>) -> Self {
        Self {
            target_spec: raw.map_or_else(|| DEFAULT_TARGET_SPEC.to_string(), ToString::to_string),
            family: BACKFILL_FAMILY.to_string(),
        }
    }
}

/// Whether the predecessor record names the pending action THIS request repeats:
/// the same request, refused for sitting above the ceiling, which finality
/// advancing on its own can make admissible.
fn repeats_pending_action(
    previous: Option<&RunRecord>,
    request: &RequestIdentity,
    mode: Mode,
) -> bool {
    previous.is_some_and(|previous| {
        previous.disposition == TerminalDisposition::OperatorActionRequired
            && previous.stop_reason == Some(StopReason::TargetAboveAllowedCeiling)
            && previous.mode.is_none_or(|stored| stored == mode)
            && previous.refused.as_ref().is_some_and(|refused| {
                refused.target_spec == request.target_spec && refused.family == request.family
            })
    })
}

/// Whether a successful advisory preview proves the repeated request eligible.
/// A tag-based or default preview validated itself against the ceiling it read; a
/// numeric request resolves without a read, so its eligibility takes its own
/// ceiling observation.
///
/// # Errors
///
/// The fresh observation's typed refusal, or the ceiling the numeric block
/// exceeds.
async fn eligibility(
    provider: &Arc<dyn Provider<Ethereum>>,
    request: BlockTargetRequest,
    preview: ResolvedTarget,
) -> Result<(), BlockTargetError> {
    if request.exact_without_chain().is_some() {
        observe_target_ceiling(provider)
            .await?
            .validate(preview.block)?;
    }
    Ok(())
}

/// One advisory preview refusal, and everything its diagnostic write needs.
struct PreviewRefusal<'a> {
    db: &'a AaveUpdaterDb<'a>,
    database: &'a Path,
    registry: &'a RunRegistry,
    projection: &'a ProjectionId,
    market_id: i64,
    request: &'a RequestIdentity,
    previous: Option<&'a RunRecord>,
    now_ms: i64,
}

impl PreviewRefusal<'_> {
    /// Record the run-less diagnostic and yield the refusal the caller reports:
    /// the preview's own error, even when the diagnostic cannot be written
    /// (ADR-112 D5).
    fn record(&self, error: &BlockTargetError) -> RunError {
        let refusal = RunError::Target(error.clone());
        let write = DiagnosticWrite {
            projection: self.projection.clone(),
            expected_version: self.previous.map(|record| record.record_version),
            reason: refusal.stop_reason(),
            target_spec: self.request.target_spec.clone(),
            family: self.request.family.clone(),
            last_error: Some(error.to_string()),
            now_ms: self.now_ms,
        };
        let recorded =
            match PreviewGuard::acquire(self.database, std::slice::from_ref(self.projection)) {
                Ok(guard) => self.db.record_diagnostic(self.registry, &guard, write),
                Err(error) => Err(error),
            };
        if let Err(bookkeeping) = recorded {
            degenbot_core::op_error!(
                domain = aave,
                market_id = self.market_id,
                err = %bookkeeping,
                "AAVE-BACKFILL-PREVIEW-DIAGNOSTIC-FAIL"
            );
        }
        refusal
    }
}

/// The terminal class a refused recovery records (ADR-111 D8).
///
/// The recovery transaction rolls back whole, so the distinction is what the
/// refusal says about the run's *state*, not how it failed. A typed reset, a lost
/// fence, and a moved cursor keep their own reasons because no retry repairs them.
/// A plan or decode defect — malformed retained evidence, a frame outside the
/// segment, a payload that is not this codec's document — is the same: the rows
/// are wrong, so a retry re-reads the same wrong rows.
///
/// A structural defect — a plan, a retained-evidence defect, a decode, a row that
/// must exist and does not — re-reads the same wrong rows on a retry, so it is
/// `InternalFailure`. Only an operational fault is retryable: the connection, the
/// file, a held maintenance fence, the abandoned-row deletes, the apply's own
/// relational write, and a held market or superseded writer. A typed reset, a lost
/// fence, and a moved cursor keep their own reasons because no retry repairs them.
fn recovery_stop_reason(error: &RecoveryError<RecoveryApplyError>) -> StopReason {
    match error {
        RecoveryError::ResetRequired(_) => StopReason::ResetRequired,
        RecoveryError::Sync(error) => error.stop_reason(),
        RecoveryError::Prune(error) => prune_stop_reason(error),
        RecoveryError::Db(error) | RecoveryError::Apply(RecoveryApplyError::Apply(error)) => {
            error.stop_reason()
        }
        RecoveryError::Abandoned(_) => StopReason::AnchorUnavailable,
        RecoveryError::Plan(_)
        | RecoveryError::Apply(RecoveryApplyError::Decode(_) | RecoveryApplyError::Restore(_))
        | RecoveryError::NotRecovering { .. }
        | RecoveryError::NotRestored
        | RecoveryError::Driver(_) => StopReason::InternalFailure,
    }
}

/// A prune refusal splits the same way: its own evidence defects are structural,
/// while a cursor read or a delete that failed underneath it carries the
/// coordination substrate's own class.
fn prune_stop_reason(error: &PruneError) -> StopReason {
    match error {
        PruneError::Sync(error) => error.stop_reason(),
        PruneError::Coverage(_) | PruneError::Retained(_) => StopReason::InternalFailure,
    }
}

impl RunError {
    /// The terminal stop reason a refused run records (ADR-111 D8): the
    /// classification the registry's disposition derives from, published so a
    /// console reports the run's own disposition instead of re-deriving it.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            RunError::Target(error) => match error {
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
            RunError::ResetRequired | RunError::BranchDiscontinuity { .. } => {
                StopReason::ResetRequired
            }
            RunError::ModeMismatch => StopReason::ModeMismatch,
            RunError::Cancelled => StopReason::AdministrativeStop,
            RunError::Recovery(error) => recovery_stop_reason(error),
            RunError::Segment(_) => StopReason::AnchorUnavailable,
            RunError::Provider(_)
            | RunError::TerminalAnchor(ChainEvidenceError::Provider(_))
            | RunError::ExactRead(ExactReadError::Failed { .. }) => {
                StopReason::ObservationExhausted
            }
            RunError::TerminalAnchor(error) => match error {
                ChainEvidenceError::Provider(_) => StopReason::ObservationExhausted,
                ChainEvidenceError::Header(_)
                | ChainEvidenceError::Projection(_)
                | ChainEvidenceError::UnboundedFilter
                | ChainEvidenceError::CrossChainTerminal { .. } => StopReason::AnchorUnavailable,
            },
            RunError::ExactRead(ExactReadError::Unsupported { .. }) => {
                StopReason::ObservationUnavailable
            }
            RunError::Sync(error) => match error {
                SyncError::FenceCompromised { .. } => StopReason::FenceCompromised,
                SyncError::CursorMoved(_) => StopReason::CursorMoved,
                SyncError::Refused { refusal, .. } => match refusal {
                    ChunkRefusal::ResetRequired | ChunkRefusal::ParentMismatch { .. } => {
                        StopReason::ResetRequired
                    }
                    ChunkRefusal::ModeMismatch => StopReason::ModeMismatch,
                    ChunkRefusal::AlreadyAdvanced { .. } => StopReason::AlreadyAdvanced,
                    _ => StopReason::InternalFailure,
                },
                _ => StopReason::InternalFailure,
            },
            _ => StopReason::InternalFailure,
        }
    }
}
