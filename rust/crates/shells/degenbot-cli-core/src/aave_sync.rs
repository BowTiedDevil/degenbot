//! `aave sync`: the foreground continuous block driver (M2.3e, reorg recovery
//! from M2.5b).
//!
//! The arm is a thin console over the committed continuous engine. It owns the
//! invocation's order and nothing else: acquire the run's fence and identity
//! through [`StartingWriter`], acquire ONE validated observation and the
//! finalized anchor it names, classify once, drive the journal-free catch-up
//! when the classification requires it, and then follow the chain one block at a
//! time through [`ContinuousBlockEngine`], proving the branch before every pass
//! and recovering it when the chain no longer serves it.
//!
//! # The foreground state machine
//!
//! One invocation traverses three phases, and the type system carries each
//! boundary:
//!
//! - **`Starting`** ([`sync`]'s acquisition): the market row, the transport, the
//!   run registry, the projection fence, the validated observation, and the
//!   classification. It ends in one of the two live shapes `StartupOutcome`
//!   admits, or in a terminal run record with the fence released.
//! - **`CatchingUp`** ([`catch_up`]): only a classified [`CatchUpWriter`]
//!   reaches it. The journal-free catch-up runs to the finalized baseline, and
//!   the baseline commit consumes the writer into a [`ContinuousWriter`]. A
//!   refusal records the run's terminal outcome and releases the fence.
//! - **`Following`** ([`follow`]): only a [`ContinuousBlockEngine`] reaches it.
//!   The loop processes every block from the branch cursor's next height through the
//!   currently validated observed head, then idles on a bounded, interruptible
//!   wait and re-observes. It is the only phase that exits clean, and it exits
//!   only through a cooperative cancel or a loud failure.
//!
//! Cancellation is observed at block boundaries and during the idle wait; it
//! records `AdministrativeStop` and releases the fence, so external supervision
//! owns the restart.
//!
//! Reorg recovery is the fourth phase, and it is the only one that rewinds the
//! branch. Every following pass first proves the run's own cursor against the
//! chain's canonical block at that height, bounded by the observed head; a
//! mismatch — or a branch the head sits below — recovers the branch through the
//! engine: `Recovering` is persisted, the retained evidence is walked deepest-first
//! against canonical headers read outside every transaction, the deepest position
//! still canonical at or above the finalized watermark becomes the recovered
//! branch, its checkpoint is restored and its span replayed in one fenced
//! transaction, and the run continues catching up on the replacement branch in the
//! same process. A branch the evidence cannot base stops with the typed
//! `ResetRequired` reason, every row unchanged. A candidate whose own exact
//! anchor names another parent between the pass's proof and its header read is a
//! typed branch discontinuity, not a run failure: the next pass observes afresh
//! and recovers under that observation.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use degenbot_aave::{
    run_aave_catch_up, AaveChunkProgress, BranchVerdict, CatchUpSpec, CheckpointCadence,
    CheckpointIdentity, ContinuousBlockEngine, ContinuousBlockOutcome, ContinuousBlockReport,
    ContinuousEngineSpec, ContinuousRecovery, NoProgress, ProgressSink, RunError, VerifyPolicy,
};
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::{Observation, ObservationError};
use degenbot_db::sync::{
    CatchUpWriter, ChunkRefusal, ContinuousWriter, EvidenceLimits, Mode, ProjectionId,
    ProjectionWriterGuard, ResumeVerdict, RunOutcome, RunRegistry, RunStart, StartingWriter,
    StartupObservation, StartupOutcome, StopReason, SyncError, WriterError,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::chain_evidence::resolve_anchor_at;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;

use crate::aave::{acquisition_ms, map_market_run_error, RPC_MAX_RETRIES};
use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::CliError;
use crate::pool::shared_runtime_block_on;
use crate::report::AaveReport;

/// How long the caught-up loop waits between observations before it reads the
/// chain's head again.
const IDLE_POLL: Duration = Duration::from_secs(1);

/// The longest single sleep inside [`IDLE_POLL`]: a cooperative cancel is
/// observed within one slice, never after the whole poll.
const IDLE_SLICE: Duration = Duration::from_millis(50);

/// The `aave sync` flags, projected onto the run's specs.
pub(crate) struct SyncArgs {
    /// Catch-up chunk width in blocks.
    pub(crate) chunk_size: u64,
    /// The widest block range one `eth_getLogs` request may span.
    pub(crate) max_block_range: u64,
    /// The block cadence a checkpoint is captured at.
    pub(crate) checkpoint_cadence: u64,
    /// The most unfinalized blocks one candidate block may leave above the
    /// observed finalized watermark.
    pub(crate) max_unfinalized_blocks: u64,
    /// The most recovery-evidence storage, in bytes, one market may retain.
    pub(crate) max_evidence_bytes: u64,
    /// The per-block touched-position verify.
    pub(crate) verify_chunk: bool,
    /// The market-wide interval verify.
    pub(crate) verify_all: bool,
    /// The interval for the market-wide gate.
    pub(crate) verify_all_interval: u64,
}

impl SyncArgs {
    /// Refuse a zero width before anything is acquired: each width is a block
    /// count, and zero selects no block at all. The evidence policy this returns
    /// is the typed form of the two cap flags, so a run's limits are stated once
    /// and judged by the engine it builds.
    ///
    /// # Errors
    ///
    /// [`CliError::InvalidArgument`] naming the flag.
    fn validate(&self) -> Result<EvidenceLimits, CliError> {
        for (flag, width) in [
            ("--chunk", self.chunk_size),
            ("--max-block-range", self.max_block_range),
            ("--checkpoint-cadence", self.checkpoint_cadence),
            ("--max-unfinalized-blocks", self.max_unfinalized_blocks),
        ] {
            if width == 0 {
                return Err(CliError::InvalidArgument(format!(
                    "{flag} must be at least one block"
                )));
            }
        }
        if self.max_evidence_bytes == 0 {
            return Err(CliError::InvalidArgument(
                "--max-evidence-bytes must be at least one byte".to_string(),
            ));
        }
        EvidenceLimits::new(self.max_unfinalized_blocks, self.max_evidence_bytes)
            .map_err(|refusal| CliError::InvalidArgument(refusal.to_string()))
    }

    /// The pre-commit gates these flags select. The completion half never fires
    /// on an ordinary block, so it stays the run's own opt-in.
    fn verify(&self) -> VerifyPolicy {
        VerifyPolicy {
            verify_chunk: self.verify_chunk,
            verify_all_interval: self.verify_all.then_some(self.verify_all_interval),
            verify_all_at_completion: self.verify_all,
        }
    }
}

/// Execute `aave sync`: follow one market's continuous branch in the foreground.
///
/// # Errors
///
/// [`CliError::InvalidArgument`] for a zero width or an inactive market,
/// [`CliError::UnknownAaveMarket`] when the row does not exist, the console's
/// acquisition taxonomy for a held fence or a blocked record, and
/// [`CliError::AaveSync`] for every failure a run recorded a terminal outcome
/// for.
pub(crate) fn sync(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    chain_id: u64,
    market_name: &str,
    args: &SyncArgs,
) -> Result<AaveReport, CliError> {
    require_no_runtime()?;
    let limits = args.validate()?;
    let database_path = ctx.database_path()?.value;
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let market = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        handle.market(chain, market_name)?
    };
    let Some(market) = market else {
        return Err(CliError::UnknownAaveMarket {
            chain_id,
            market_name: market_name.to_string(),
        });
    };
    if !market.active {
        return Err(CliError::InvalidArgument(format!(
            "Aave market {:?} on chain {chain_id} is not active; run `degenbot aave activate`",
            market.name
        )));
    }
    let rpc_url = ctx.node_request_uri_for(chain_id)?.value;
    let provider = build_provider(&rpc_url)?;
    let (db, _state) = AaveUpdaterDb::open(&database_path)?;
    let registry = RunRegistry::new(&database_path)?;
    let projection = ProjectionId::aave_market(&database_path, market.id)?;
    let guard = ProjectionWriterGuard::acquire(&database_path, std::slice::from_ref(&projection))
        .map_err(|error| map_sync_error(error, market.id))?;
    let now_ms = acquisition_ms()?;
    let starting = StartingWriter::acquire(
        &db,
        &registry,
        guard,
        &RunStart {
            mode: Mode::Continuous,
            target_spec: Some("finalized".to_string()),
            family: Some("aave".to_string()),
            pending_action_resolved: false,
            now_ms,
        },
    )
    .map_err(|error| map_sync_error(error, market.id))?;
    let run = Run {
        market_id: market.id,
        chain_id: chain,
        market_name: &market.name,
        args,
        limits,
        cancel,
        now_ms,
    };

    let classified = classify(&provider, &run, starting)?;

    match classified {
        StartupOutcome::Continuous(writer) => follow_from_writer(&db, &provider, &run, writer),
        StartupOutcome::CatchUp(writer) => catch_up(&db, &provider, &run, writer),
        StartupOutcome::Stopped(stop) => Err(CliError::AaveSync {
            market_id: market.id,
            reason: stop.reason(),
            message: "continuous startup refused".to_string(),
        }),
    }
}

/// The invocation facts every phase of one run shares.
struct Run<'a> {
    market_id: i64,
    chain_id: i64,
    market_name: &'a str,
    args: &'a SyncArgs,
    /// The evidence policy the flags state, validated before acquisition.
    limits: EvidenceLimits,
    cancel: &'a CancelHandle,
    /// The acquisition wall clock the engine's registry writes are stated against.
    now_ms: i64,
}

/// A failure that ended (or prevented) a run: the stop reason the run recorded,
/// and the console failure the operator sees. Both travel together so the run's
/// record and the exit code cannot disagree.
struct SyncFailure {
    reason: StopReason,
    /// Boxed: the console's failure vocabulary is wider than a reference-sized
    /// error, and every driver step returns one.
    error: Box<CliError>,
}

impl SyncFailure {
    fn new(reason: StopReason, error: CliError) -> Self {
        Self {
            reason,
            error: Box::new(error),
        }
    }

    /// The failure a core [`RunError`] states, through the console's own run
    /// taxonomy.
    fn run(error: RunError, market_id: i64) -> Self {
        let reason = error.stop_reason();
        Self::new(reason, map_market_run_error(error, market_id, None))
    }

    /// The failure an unnamed refusal states.
    fn message(reason: StopReason, error: impl std::fmt::Display, market_id: i64) -> Self {
        Self::new(
            reason,
            CliError::AaveSync {
                market_id,
                reason,
                message: error.to_string(),
            },
        )
    }

    /// The failure a coordination refusal states.
    fn sync(error: SyncError, market_id: i64) -> Self {
        Self::run(RunError::Sync(error), market_id)
    }

    /// The failure an observation refusal states: a transport failure is the
    /// retryable observation class; an unusable fact is a diagnosed failure.
    fn observation(error: ObservationError, market_id: i64) -> Self {
        let reason = match error {
            ObservationError::Provider { .. } => StopReason::ObservationExhausted,
            _ => StopReason::InternalFailure,
        };
        Self::message(reason, error, market_id)
    }

    fn into_error(self) -> CliError {
        *self.error
    }
}

/// Refuse to run from inside an existing runtime *before* any writer is moved
/// into a future: the shared runtime's `block_on` would refuse the call only
/// after its argument (and the writer inside it) had been constructed.
fn require_no_runtime() -> Result<(), CliError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(CliError::RuntimeNested);
    }
    Ok(())
}

/// The console's transport build: one thin provider wrapper over the resolved
/// endpoint, on the shared runtime.
fn build_provider(rpc_url: &str) -> Result<AlloyProvider, CliError> {
    match shared_runtime_block_on(AlloyProvider::new(rpc_url, RPC_MAX_RETRIES)) {
        Ok(Ok(provider)) => Ok(provider),
        Ok(Err(error)) => Err(CliError::AaveUpdate(RunError::from(error))),
        Err(cli) => Err(cli),
    }
}

/// ONE validated observation of the chain's head and finalized watermark.
fn observe(provider: &AlloyProvider, run: &Run<'_>) -> Result<Observation, SyncFailure> {
    let acquired = shared_runtime_block_on(Observation::acquire(&AlloyObservationProvider::new(
        provider.clone(),
    )))
    .map_err(|cli| SyncFailure::new(StopReason::InternalFailure, cli))?;
    acquired.map_err(|error| SyncFailure::observation(error, run.market_id))
}

/// The finalized anchor the observation's watermark names.
fn finalized_anchor(
    provider: &AlloyProvider,
    observation: Observation,
    run: &Run<'_>,
) -> Result<ChainAnchor, SyncFailure> {
    let watermark = observation.finalized().ok_or_else(|| {
        SyncFailure::message(
            StopReason::FinalizedUnsupported,
            "the provider reported no finalized watermark",
            run.market_id,
        )
    })?;
    shared_runtime_block_on(resolve_anchor_at(provider, watermark))
        .map_err(|cli| SyncFailure::new(StopReason::InternalFailure, cli))?
        .map_err(|error| SyncFailure::run(RunError::TerminalAnchor(error), run.market_id))
}

/// The caller's canonical verdict for the stored forward anchor: the node's own
/// hash at the stored height. A market with no stored pair has no resume anchor
/// to judge, so the classification ignores the verdict.
fn resume_verdict(
    provider: &AlloyProvider,
    writer: &StartingWriter<'_>,
    run: &Run<'_>,
) -> Result<ResumeVerdict, SyncFailure> {
    let cursor = writer.cursor();
    let (Some(height), Some(hash)) = (cursor.height(), cursor.hash()) else {
        return Ok(ResumeVerdict::Canonical);
    };
    let stored = shared_runtime_block_on(provider.get_block_hash_at(height))
        .map_err(|cli| SyncFailure::new(StopReason::InternalFailure, cli))?
        .map_err(|error| SyncFailure::run(RunError::Provider(error), run.market_id))?;
    Ok(if stored == Some(hash) {
        ResumeVerdict::Canonical
    } else {
        ResumeVerdict::Noncanonical
    })
}

/// Classify the acquired run: one validated observation, the finalized anchor
/// it names, the stored anchor's canonical verdict, and the classified outcome.
/// Every refusal on the way records the run's terminal outcome through the
/// writer that still holds its fence.
fn classify<'db>(
    provider: &AlloyProvider,
    run: &Run<'_>,
    starting: StartingWriter<'db>,
) -> Result<StartupOutcome<'db>, CliError> {
    let startup = match startup_observation(provider, run, &starting) {
        Ok(startup) => startup,
        Err(failure) => return Err(record_starting_failure(starting, failure, run)),
    };
    match starting.start(startup, run.now_ms) {
        Ok(outcome) => Ok(outcome),
        Err(refusal) => {
            let (writer, error) = refusal.into_parts();
            let failure = writer_failure(error, run);
            Err(record_starting_failure(writer, failure, run))
        }
    }
}

/// The startup evidence the classification is decided on.
fn startup_observation(
    provider: &AlloyProvider,
    run: &Run<'_>,
    starting: &StartingWriter<'_>,
) -> Result<StartupObservation, SyncFailure> {
    let observation = observe(provider, run)?;
    let finalized = finalized_anchor(provider, observation, run)?;
    let resume = resume_verdict(provider, starting, run)?;
    StartupObservation::new(observation, finalized, resume)
        .map_err(|error| SyncFailure::message(StopReason::AnchorUnavailable, error, run.market_id))
}

/// Record the failure a writer still holds the fence for, and return it.
fn record_starting_failure(
    writer: StartingWriter<'_>,
    failure: SyncFailure,
    run: &Run<'_>,
) -> CliError {
    let mut writer = writer;
    let now_ms = acquisition_ms().unwrap_or(i64::MAX);
    match writer.request_stop(failure.reason, now_ms) {
        Ok(outcome) if outcome.stop().is_some() => return failure.into_error(),
        Ok(_) => {}
        Err(error) => {
            tracing::error!(
                market_id = run.market_id,
                error = %error,
                "could not record the continuous run's terminal outcome"
            );
            return failure.into_error();
        }
    }
    if let Err(error) = writer.finish(now_ms) {
        tracing::error!(
            market_id = run.market_id,
            error = %error,
            "could not release the continuous run's fence with its terminal outcome"
        );
    }
    failure.into_error()
}

/// The console failure a writer refusal states, with the run's stop reason.
fn writer_failure(error: WriterError, run: &Run<'_>) -> SyncFailure {
    match error {
        WriterError::Sync(error) => SyncFailure::sync(error, run.market_id),
        other => {
            let reason = other.stop_reason().unwrap_or(StopReason::InternalFailure);
            SyncFailure::message(reason, other, run.market_id)
        }
    }
}

/// The console mapping for a coordination refusal: the held market is the
/// operator-facing mid-update refusal, every other class keeps its own type.
fn map_sync_error(error: SyncError, market_id: i64) -> CliError {
    map_market_run_error(RunError::Sync(error), market_id, None)
}

/// A refused engine construction: the still-fenced writer, and the failure.
struct EngineRefusal<'db> {
    writer: ContinuousWriter<'db>,
    failure: SyncFailure,
}

/// Build the continuous engine over an already-proven writer.
fn build_engine<'a, 'db>(
    db: &'a AaveUpdaterDb<'db>,
    provider: &AlloyProvider,
    run: &Run<'_>,
    writer: ContinuousWriter<'db>,
) -> Result<ContinuousBlockEngine<'a, 'db>, Box<EngineRefusal<'db>>> {
    let cadence = match CheckpointCadence::every(run.args.checkpoint_cadence) {
        Ok(cadence) => cadence,
        Err(error) => {
            return Err(Box::new(EngineRefusal {
                writer,
                failure: SyncFailure::run(error, run.market_id),
            }))
        }
    };
    let spec = ContinuousEngineSpec {
        max_block_range: run.args.max_block_range,
        verify: run.args.verify(),
        cadence,
        limits: run.limits,
        progress: Arc::new(NoProgress),
        provider: provider.provider_arc(),
        now_ms: run.now_ms,
    };
    match get_runtime().block_on(ContinuousBlockEngine::try_new(db, writer, spec)) {
        Ok(engine) => Ok(engine),
        Err((writer, error)) => Err(Box::new(EngineRefusal {
            writer,
            failure: SyncFailure::run(error, run.market_id),
        })),
    }
}

/// Follow the branch an already-proven writer holds.
fn follow_from_writer<'db>(
    db: &AaveUpdaterDb<'db>,
    provider: &AlloyProvider,
    run: &Run<'_>,
    writer: ContinuousWriter<'db>,
) -> Result<AaveReport, CliError> {
    let engine = match build_engine(db, provider, run, writer) {
        Ok(engine) => engine,
        Err(refusal) => {
            record_continuous_stop(refusal.writer, refusal.failure.reason, run);
            return Err(refusal.failure.into_error());
        }
    };
    follow(provider, run, engine)
}

/// Drive the journal-free catch-up to its finalized baseline, then follow.
fn catch_up<'db>(
    db: &AaveUpdaterDb<'db>,
    provider: &AlloyProvider,
    run: &Run<'_>,
    writer: CatchUpWriter<'db>,
) -> Result<AaveReport, CliError> {
    let tally = Arc::new(ProgressTally::default());
    let spec = CatchUpSpec {
        chunk_size: run.args.chunk_size,
        max_block_range: run.args.max_block_range,
        max_chunks: None,
        verify: run.args.verify(),
        cancel: run.cancel.flag(),
        progress: tally.clone(),
        provider: provider.provider_arc(),
        now_ms: run.now_ms,
    };
    let baseline = match run_aave_catch_up(db, writer, spec) {
        Ok(baseline) => baseline,
        Err(refusal) => {
            let (writer, error) = refusal.into_parts();
            let reason = error.stop_reason();
            let message = error.to_string();
            let committed = writer.cursor().height();
            record_catch_up_stop(
                writer,
                RunOutcome {
                    reason,
                    last_error: Some(message.clone()),
                },
                run,
            );
            if reason == StopReason::AdministrativeStop {
                let (blocks, events) = tally.committed();
                return Ok(AaveReport::Synced {
                    chain_id: run.chain_id,
                    market_id: run.market_id,
                    market_name: run.market_name.to_string(),
                    from_block: committed,
                    to_block: committed,
                    chunks_committed: blocks,
                    total_events_applied: events,
                    checkpoints: Vec::new(),
                    outcome: reason,
                });
            }
            return Err(SyncFailure::run(error, run.market_id).into_error());
        }
    };
    let engine = match build_engine(db, provider, run, baseline.writer) {
        Ok(engine) => engine,
        Err(refusal) => {
            record_continuous_stop(refusal.writer, refusal.failure.reason, run);
            return Err(refusal.failure.into_error());
        }
    };
    follow(provider, run, engine)
}

/// Stop a continuous writer after a refused engine construction, recording the
/// reason and releasing the fence through the writer's own doors.
fn record_continuous_stop(mut writer: ContinuousWriter<'_>, reason: StopReason, run: &Run<'_>) {
    let now_ms = acquisition_ms().unwrap_or(i64::MAX);
    match writer.request_stop(reason, now_ms) {
        Ok(outcome) if outcome.stop().is_some() => return,
        Ok(_) => {}
        Err(error) => {
            tracing::error!(
                market_id = run.market_id,
                error = %error,
                "could not record the continuous run's terminal outcome"
            );
            return;
        }
    }
    if let Err(error) = writer.finish(now_ms) {
        tracing::error!(
            market_id = run.market_id,
            error = %error,
            "could not release the continuous run's fence with its terminal outcome"
        );
    }
}

/// Record an abandoned catch-up's terminal outcome and release its fence.
fn record_catch_up_stop(writer: CatchUpWriter<'_>, outcome: RunOutcome, run: &Run<'_>) {
    let now_ms = acquisition_ms().unwrap_or(i64::MAX);
    if let Err(error) = writer.stop(outcome, now_ms) {
        tracing::error!(
            market_id = run.market_id,
            error = %error,
            "could not record the abandoned catch-up's terminal outcome"
        );
    }
}

/// What the following loop committed, in the report's terms.
#[derive(Default)]
struct FollowTally {
    blocks: usize,
    events: usize,
    checkpoints: Vec<u64>,
    end: Option<u64>,
}

impl FollowTally {
    fn record(&mut self, report: &ContinuousBlockReport) {
        self.blocks += 1;
        self.events += report.events_applied();
        if let Some(checkpoint) = report.checkpoint {
            self.checkpoints.push(checkpoint.height());
        }
        self.end = Some(report.cursor.height());
    }
}

/// Follow the chain: every block from the branch's next height through the
/// observed head, then a bounded idle wait and a fresh observation.
fn follow(
    provider: &AlloyProvider,
    run: &Run<'_>,
    engine: ContinuousBlockEngine<'_, '_>,
) -> Result<AaveReport, CliError> {
    let mut engine = engine;
    let start = Some(engine.branch().height());
    let mut tally = FollowTally::default();
    let outcome = follow_loop(&mut engine, provider, run, &mut tally);
    let (reason, failure) = match outcome {
        Ok(reason) => (reason, None),
        Err(failure) => (failure.reason, Some(failure.into_error())),
    };
    let now_ms = acquisition_ms().unwrap_or(i64::MAX);
    let stopped = engine.finish(reason, now_ms);
    if let Some(error) = failure {
        if let Err(refusal) = stopped {
            tracing::error!(
                market_id = run.market_id,
                error = %refusal,
                "could not record the continuous run's terminal outcome"
            );
        }
        return Err(error);
    }
    let stop = stopped.map_err(|error| map_market_run_error(error, run.market_id, None))?;
    Ok(AaveReport::Synced {
        chain_id: run.chain_id,
        market_id: run.market_id,
        market_name: run.market_name.to_string(),
        from_block: start,
        to_block: tally.end.or(start),
        chunks_committed: tally.blocks,
        total_events_applied: tally.events,
        checkpoints: tally.checkpoints,
        outcome: stop.reason(),
    })
}

/// The per-block loop. It returns the stop reason it reached, or the failure that
/// ended it; the caller owns the writer's one terminal record.
///
/// One observation round starts each pass, and the round proves the run's own
/// branch before it reaps or works: the cursor's block against the chain's
/// canonical block at that height, bounded by the observed head. A mismatch — or
/// a branch the observed head sits below, which no anchor can prove — takes the
/// recovery pass, which persists [`degenbot_db::sync::Lifecycle::Recovering`],
/// rewinds the branch to the deepest canonical retained position at or above the
/// finalized watermark, and leaves the run catching up on the replacement branch.
/// A recovery the chain's own evidence cannot base is recorded as the typed
/// [`StopReason::ResetRequired`] stop with every row unchanged.
///
/// A canonical round bounds the evidence by the finalized watermark it reports —
/// the idle reaper a paused or caught-up run needs, so a prune that now admits a
/// candidate is taken before the next attempt — and then every block from the
/// branch's next height through the observed head is offered to the engine. A
/// block the run's evidence policy refuses is
/// [`ContinuousBlockOutcome::Paused`]: it neither commits nor tallies, and the
/// pass ends in the bounded interruptible wait so the next attempt is judged
/// under a FRESH observation rather than the stale one that paused it. A typed
/// branch discontinuity is the one failure that is not a run failure: the
/// candidate's anchor left the branch between the round's proof and its own
/// header read, so the next pass observes afresh and recovers.
fn follow_loop(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    provider: &AlloyProvider,
    run: &Run<'_>,
    tally: &mut FollowTally,
) -> Result<StopReason, SyncFailure> {
    let mut reaped: Option<u64> = None;
    let mut recover = false;
    loop {
        if run.cancel.is_cancelled() {
            return Ok(StopReason::AdministrativeStop);
        }
        let observation = observe(provider, run)?;
        let head = observed_head(observation, run)?;
        prove_branch(engine, observation, run, &mut recover, &mut reaped)?;
        reap_idle(engine, observation, &mut reaped, run)?;
        let branch = engine.branch().height();
        if branch < head {
            let mut paused = false;
            for number in branch.saturating_add(1)..=head {
                if run.cancel.is_cancelled() {
                    return Ok(StopReason::AdministrativeStop);
                }
                let terminal = terminal_anchor(provider, number, run)?;
                let candidate =
                    shared_runtime_block_on(engine.process_block(terminal, observation))
                        .map_err(|cli| SyncFailure::new(StopReason::InternalFailure, cli))?;
                let outcome = match candidate {
                    Ok(outcome) => outcome,
                    Err(RunError::BranchDiscontinuity { .. }) => {
                        recover = true;
                        break;
                    }
                    Err(error) => return Err(SyncFailure::run(error, run.market_id)),
                };
                match outcome {
                    ContinuousBlockOutcome::Committed(report) => {
                        tally.record(&report);
                        degenbot_core::op_info!(
                            domain = aave,
                            chain_id = report.chain_id,
                            market_id = report.market_id,
                            block = report.block,
                            events_applied = report.events_applied(),
                            checkpoint = report
                                .checkpoint
                                .map_or(u64::MAX, CheckpointIdentity::height),
                            "aave continuous: block committed"
                        );
                    }
                    ContinuousBlockOutcome::Paused(pressure) => {
                        degenbot_core::op_info!(
                            domain = aave,
                            chain_id = run.chain_id,
                            market_id = run.market_id,
                            block = number,
                            unfinalized_blocks = pressure.cap().unfinalized().unwrap_or(u64::MAX),
                            projected_bytes = pressure.cap().projected().unwrap_or(u64::MAX),
                            max_unfinalized_blocks = pressure.limits().max_unfinalized_blocks(),
                            max_evidence_bytes = pressure.limits().max_evidence_bytes(),
                            retained_rows = pressure.retained().rows(),
                            retained_bytes = pressure.retained().bytes(),
                            "aave continuous: candidate paused at an evidence cap"
                        );
                        paused = true;
                        break;
                    }
                }
            }
            if recover {
                continue;
            }
            if paused && !idle_wait(run.cancel) {
                return Ok(StopReason::AdministrativeStop);
            }
            continue;
        }
        if !idle_wait(run.cancel) {
            return Ok(StopReason::AdministrativeStop);
        }
    }
}

/// The pass's branch proof and, when the chain no longer serves the run's
/// branch, the recovery that rewinds it to the deepest canonical retained
/// position at or above the finalized watermark.
///
/// A discontinuity a candidate reports is the same recovery one pass later: the
/// caller sets `recover`, and the next pass proves nothing before it recovers, so
/// the recovery rests on a FRESH observation rather than the stale one the
/// candidate was offered under.
fn prove_branch(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    observation: Observation,
    run: &Run<'_>,
    recover: &mut bool,
    reaped: &mut Option<u64>,
) -> Result<(), SyncFailure> {
    let verdict = if *recover {
        *recover = false;
        BranchVerdict::Noncanonical
    } else {
        shared_runtime_block_on(engine.check_branch(observation))
            .map_err(|cli| SyncFailure::new(StopReason::InternalFailure, cli))?
            .map_err(|error| SyncFailure::run(error, run.market_id))?
    };
    if verdict == BranchVerdict::Canonical {
        return Ok(());
    }
    let recovered = shared_runtime_block_on(engine.recover(observation))
        .map_err(|cli| SyncFailure::new(StopReason::InternalFailure, cli))?;
    match recovered {
        Ok(ContinuousRecovery::Recovered(outcome)) => {
            *reaped = observation.finalized();
            degenbot_core::op_info!(
                domain = aave,
                chain_id = run.chain_id,
                market_id = run.market_id,
                branch = outcome.branch().height(),
                replayed_frames = outcome.replayed_frames(),
                replayed_deltas = outcome.replayed_deltas(),
                removed_rows = outcome.removed().rows(),
                retained_rows = outcome.retained().rows(),
                "aave continuous: branch recovered"
            );
            Ok(())
        }
        Ok(ContinuousRecovery::ResetRequired(reset)) => {
            degenbot_core::op_error!(
                domain = aave,
                chain_id = run.chain_id,
                market_id = run.market_id,
                err = %reset,
                "aave continuous: automatic recovery is unavailable"
            );
            Err(SyncFailure::message(
                StopReason::ResetRequired,
                reset,
                run.market_id,
            ))
        }
        Err(error) => Err(SyncFailure::run(error, run.market_id)),
    }
}

/// Bound the run's recovery evidence while it is caught up: the finalized
/// watermark this idle observation reports selects the recovery base, and only a
/// watermark the loop has not already reaped is worth a transaction.
fn reap_idle(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    observation: Observation,
    reaped: &mut Option<u64>,
    run: &Run<'_>,
) -> Result<(), SyncFailure> {
    let Some(finalized) = observation.finalized() else {
        return Ok(());
    };
    if reaped.is_some_and(|previous| finalized <= previous) {
        return Ok(());
    }
    let report = match engine.reap_idle(observation) {
        Ok(report) => report,
        Err(error) if admits_no_reap(&error) => return Ok(()),
        Err(error) => return Err(SyncFailure::run(error, run.market_id)),
    };
    *reaped = Some(finalized);
    degenbot_core::op_info!(
        domain = aave,
        chain_id = run.chain_id,
        market_id = run.market_id,
        finalized = report.observed_finalized(),
        recovery_base = report.recovery_base().unwrap_or(u64::MAX),
        removed_rows = report.removed_rows(),
        retained_rows = report.retained().rows(),
        retained_bytes = report.retained().bytes(),
        "aave continuous: evidence reaped"
    );
    Ok(())
}

/// Whether the refusal is the run's own lifecycle admitting no reap: a run that
/// has not committed its first block is still `Starting`, and that commit is what
/// establishes the lifecycle the reaper needs.
fn admits_no_reap(error: &RunError) -> bool {
    matches!(
        error,
        RunError::ContinuousWriter(WriterError::Sync(SyncError::Refused {
            refusal: ChunkRefusal::Dormant { .. },
            ..
        }))
    )
}

/// The observed head as a chain height.
fn observed_head(observation: Observation, run: &Run<'_>) -> Result<u64, SyncFailure> {
    u64::try_from(observation.chain_head()).map_err(|_| {
        SyncFailure::message(
            StopReason::InternalFailure,
            format!(
                "the observed head {} is not a chain height",
                observation.chain_head()
            ),
            run.market_id,
        )
    })
}

/// Resolve one height's exact terminal anchor.
fn terminal_anchor(
    provider: &AlloyProvider,
    number: u64,
    run: &Run<'_>,
) -> Result<ChainAnchor, SyncFailure> {
    shared_runtime_block_on(resolve_anchor_at(provider, number))
        .map_err(|cli| SyncFailure::new(StopReason::InternalFailure, cli))?
        .map_err(|error| SyncFailure::run(RunError::TerminalAnchor(error), run.market_id))
}

/// Wait until the next observation poll in [`IDLE_SLICE`]-bounded sleeps, cut
/// short as soon as the cooperative cancel flag is set.
fn idle_wait(cancel: &CancelHandle) -> bool {
    idle_wait_for(cancel, IDLE_POLL, IDLE_SLICE)
}

fn idle_wait_for(cancel: &CancelHandle, poll: Duration, slice: Duration) -> bool {
    let mut waited = Duration::ZERO;
    while waited < poll {
        if cancel.is_cancelled() {
            return false;
        }
        std::thread::sleep(slice);
        waited = waited.saturating_add(slice);
    }
    !cancel.is_cancelled()
}

/// What one catch-up committed, as its progress sink reported it.
#[derive(Default)]
struct ProgressTally {
    blocks: AtomicUsize,
    events: AtomicUsize,
}

impl ProgressTally {
    fn committed(&self) -> (usize, usize) {
        (
            self.blocks.load(Ordering::Relaxed),
            self.events.load(Ordering::Relaxed),
        )
    }
}

impl ProgressSink for ProgressTally {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        if !progress.committed {
            return;
        }
        self.blocks.fetch_add(1, Ordering::Relaxed);
        self.events
            .fetch_add(progress.events_applied, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    //! The driver's pure decisions: the width validation, the idle wait's
    //! bounded contract, and the verify-flag projection.
    #![expect(
        clippy::panic,
        clippy::expect_used,
        reason = "a fixture that misses its expected refusal must fail the test loudly"
    )]
    use super::*;
    use degenbot_db::sync::Lifecycle;

    fn args(chunk: u64, max_block_range: u64, cadence: u64) -> SyncArgs {
        SyncArgs {
            chunk_size: chunk,
            max_block_range,
            checkpoint_cadence: cadence,
            max_unfinalized_blocks: 256,
            max_evidence_bytes: 256 * 1024 * 1024,
            verify_chunk: true,
            verify_all: false,
            verify_all_interval: 1_000_000,
        }
    }

    #[test]
    fn every_zero_width_is_refused_by_the_flag_that_carries_it() {
        assert_eq!(
            args(2, 10_000, 32)
                .validate()
                .expect("the width flags are all nonzero"),
            EvidenceLimits::new(256, 256 * 1024 * 1024)
                .expect("the prototype policy states two nonzero bounds"),
            "the width flags state the run's typed evidence policy"
        );
        for (args, flag) in [
            (args(0, 10_000, 32), "--chunk"),
            (args(2, 0, 32), "--max-block-range"),
            (args(2, 10_000, 0), "--checkpoint-cadence"),
        ] {
            match args.validate() {
                Err(CliError::InvalidArgument(message)) => assert!(
                    message.contains(flag) && message.contains("at least one block"),
                    "{message}"
                ),
                other => panic!("{flag} must refuse zero: {other:?}"),
            }
        }
    }

    #[test]
    fn a_zero_evidence_cap_is_refused_by_its_own_flag() {
        let mut blocks = args(2, 10_000, 32);
        blocks.max_unfinalized_blocks = 0;
        match blocks.validate() {
            Err(CliError::InvalidArgument(message)) => assert!(
                message.contains("--max-unfinalized-blocks")
                    && message.contains("at least one block"),
                "{message}"
            ),
            other => panic!("a zero block cap must refuse: {other:?}"),
        }

        let mut bytes = args(2, 10_000, 32);
        bytes.max_evidence_bytes = 0;
        match bytes.validate() {
            Err(CliError::InvalidArgument(message)) => assert!(
                message.contains("--max-evidence-bytes") && message.contains("at least one byte"),
                "{message}"
            ),
            other => panic!("a zero byte cap must refuse: {other:?}"),
        }
    }

    #[test]
    fn the_verify_flags_project_onto_one_policy() {
        let plain = args(2, 10_000, 32).verify();
        assert!(plain.verify_chunk);
        assert_eq!(plain.verify_all_interval, None);
        assert!(!plain.verify_all_at_completion);

        let mut full = args(2, 10_000, 32);
        full.verify_all = true;
        full.verify_all_interval = 7;
        let policy = full.verify();
        assert_eq!(policy.verify_all_interval, Some(7));
        assert!(policy.verify_all_at_completion);
    }

    #[test]
    fn a_dormant_reap_refusal_is_not_a_run_failure() {
        let dormant = RunError::ContinuousWriter(WriterError::Sync(SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal: ChunkRefusal::Dormant {
                lifecycle: Lifecycle::Starting,
            },
        }));
        assert!(
            admits_no_reap(&dormant),
            "a run with no established lifecycle skips the reap instead of failing"
        );

        let stopped = RunError::ContinuousWriter(WriterError::Terminal {
            lifecycle: Lifecycle::Stopped,
        });
        assert!(!admits_no_reap(&stopped));

        let evidence = RunError::ContinuousWriter(WriterError::Sync(SyncError::Evidence(
            degenbot_db::sync::EvidenceError::NotFinalized,
        )));
        assert!(
            !admits_no_reap(&evidence),
            "an unusable observation is still a failure"
        );
    }

    #[test]
    fn the_idle_wait_never_outlives_its_poll_or_ignores_a_cancel() {
        let fresh = CancelHandle::new();
        assert!(
            idle_wait_for(&fresh, Duration::ZERO, Duration::from_millis(50)),
            "a zero poll returns at once"
        );

        let cancelled = CancelHandle::new();
        cancelled.cancel();
        assert!(
            !idle_wait_for(&cancelled, Duration::from_secs(30), IDLE_SLICE),
            "a cancelled handle never waits"
        );

        let mid = CancelHandle::new();
        let flag = mid.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            flag.cancel();
        });
        let elapsed = std::time::Instant::now();
        assert!(!idle_wait_for(&mid, IDLE_POLL, IDLE_SLICE));
        assert!(
            elapsed.elapsed() < IDLE_POLL,
            "the wait observes the flag inside one slice"
        );
    }
}
