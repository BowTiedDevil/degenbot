//! The reusable continuous sync runner (ADR-111 D8): the full-lifecycle
//! interface a Rust consumer drives one foreground continuous run through, with
//! no caller-owned recovery flag, reap watermark, or terminal choreography.
//!
//! The runner owns the run's whole supervision loop and nothing of its
//! durability: startup classification, the journal-free catch-up handoff, the
//! branch proof and its recovery, the idle reap watermark, the two bounded
//! failure budgets' round feeding, and ONE terminal epilogue that records the
//! run's disposition and releases its fence. [`ContinuousBlockEngine`] stays the
//! one-block interface and owns every commit; the continuous driver stays the
//! sole owner of the lifecycle and both strike counters; the runner only
//! classifies acquired facts into [`ObservationRound`]s and orchestrates.
//!
//! The classification seam is exactly [`Observation::acquire`]: a provider-class
//! failure is one [`ObservationRound::Unavailable`] strike, a successful head
//! whose finalized read came back null is one
//! [`ObservationRound::FinalizedUnsupported`] strike, and any other unusable fact
//! is an immediate structural failure with no retry sleep. Startup is fail-fast
//! and takes no strikes; only an established following or catching-up run pays
//! the bounded paused rounds [`PollPolicy::retry_delay`] states. A provider
//! failure while fetching a block or resolving a terminal anchor is still an
//! immediate [`StopReason::ObservationExhausted`], never a round pause.
//!
//! The clock is the acquisition time advanced by the runner's own elapsed time —
//! the same monotonic wall clock the engine's registry writes state — so a
//! terminal record is stamped when it happened, not when the run started.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use degenbot_core::errors::ProviderError;
use degenbot_db::read_session::{Observation, ObservationError, ObservationProvider};
use degenbot_db::sync::{
    terminate, CanonicalRound, CatchUpWriter, ClosedOutcome, ClosesRun, ContinuousWriter,
    Lifecycle, ObservationRound, ResetRequired, RoundOutcome, StartingWriter, StartupError,
    StartupObservation, StartupOutcome, StopReason, StopRefusal, WriterError, RETRY_DELAY_MS,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::chain_evidence::resolve_anchor_at;
use degenbot_rpc::provider::AlloyProvider;

use super::{
    run_aave_catch_up_async, BranchVerdict, CatchUpDone, CatchUpReport, CatchUpSpec,
    CheckpointCadence, CheckpointIdentity, ContinuousBlockEngine, ContinuousBlockOutcome,
    ContinuousBlockReport, ContinuousEngineSpec, ContinuousRecovery, EvidenceLimits,
};
use crate::updater::run::{
    AaveChunkProgress, ContinuousTransition, FollowCandidate, ProgressSink, ResolvedStop, RunError,
    StoppingPolicy, VerifyPolicy,
};

/// The chain-observation adapter one runner acquires validated evidence through
/// (ADR-112 D3's seam, widened to a dyn-compatible door so a runner is not
/// generic over its provider).
///
/// The blanket implementation over [`ObservationProvider`] is the production
/// path: acquisition is always [`Observation::acquire`], so raw facts are minted
/// and refused by `degenbot-db` and no caller can fabricate evidence.
pub trait ObservationSource: Send + Sync {
    /// Acquire one validated observation, or state why the seam refused.
    fn acquire(&self) -> Pin<Box<dyn Future<Output = Result<Observation, ObservationError>> + '_>>;
}

impl<P: ObservationProvider + Send + Sync> ObservationSource for P {
    fn acquire(&self) -> Pin<Box<dyn Future<Output = Result<Observation, ObservationError>> + '_>> {
        Box::pin(Observation::acquire(self))
    }
}

/// The wall-clock waits one runner takes between observation rounds (ADR-111
/// D8). Production runs pay the fixed delays; a harness injects a compressed
/// policy so a paused round costs milliseconds, never a measured 30 seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollPolicy {
    /// How long a pass with no block to process waits before it re-observes.
    pub idle_poll: Duration,
    /// The longest single sleep inside one wait: a cooperative cancel is
    /// observed within one slice, never after the whole poll.
    pub idle_slice: Duration,
    /// How long a run one strike round paused waits before its next observation.
    /// The machine's [`RETRY_DELAY_MS`] states the production contract; this is
    /// the wall clock the runner sleeps.
    pub retry_delay: Duration,
}

impl PollPolicy {
    /// The production waits: one-second idle polls in fifty-millisecond slices,
    /// and the fixed [`RETRY_DELAY_MS`] every paused round pays.
    #[must_use]
    pub const fn production() -> Self {
        Self {
            idle_poll: Duration::from_secs(1),
            idle_slice: Duration::from_millis(50),
            retry_delay: Duration::from_millis(RETRY_DELAY_MS as u64),
        }
    }
}

/// Every knob one continuous sync run is parameterized by: the observation and
/// provider adapters, the cooperative cancel, the poll policy, the catch-up and
/// engine policies, the progress/event sink, and the clock.
pub struct ContinuousSyncSpec {
    /// The validated-observation adapter: one acquisition per pass.
    pub observe: Arc<dyn ObservationSource>,
    /// The injected provider (ADR-068 D5): the anchors and hashes the run proves
    /// its branch and its candidates against.
    pub provider: AlloyProvider,
    /// The cooperative cancel flag, checked at every pass, block boundary, and
    /// wait slice.
    pub cancel: Arc<AtomicBool>,
    /// The wall-clock waits between rounds.
    pub poll: PollPolicy,
    /// The journal-free catch-up's chunk width in blocks. Must be non-zero.
    pub chunk_size: u64,
    /// The widest block range a single `eth_getLogs` request may span. Must be
    /// non-zero.
    pub max_block_range: u64,
    /// Stop the catch-up after this many chunks; `None` runs through the baseline.
    pub max_chunks: Option<usize>,
    /// The block cadence checkpoints are captured at.
    pub cadence: CheckpointCadence,
    /// The run's evidence policy.
    pub limits: EvidenceLimits,
    /// The run's pre-commit verification policy.
    pub verify: VerifyPolicy,
    /// The per-chunk progress and committed-lifecycle-transition sink.
    pub progress: Arc<dyn ProgressSink>,
    /// When the run's acquisition happened, in Unix milliseconds.
    pub now_ms: i64,
}

/// What one foreground continuous sync committed: the branch it followed and why
/// it stopped, in the console report's terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuousSyncReport {
    /// The chain the market trades on.
    pub chain_id: i64,
    /// The `aave_v3_markets.id` the run projected.
    pub market_id: i64,
    /// The branch position the run started from; `None` when it held none (a
    /// cold-boot catch-up's first commits).
    pub from_block: Option<u64>,
    /// The branch position it stopped at.
    pub to_block: Option<u64>,
    /// The commits the run made: one per followed block, or one per committed
    /// catch-up chunk before a cancel.
    pub chunks_committed: usize,
    /// The canonical deltas those commits applied.
    pub total_events_applied: usize,
    /// The checkpoint heights the followed blocks captured.
    pub checkpoints: Vec<u64>,
    /// Why the run stopped.
    pub outcome: StopReason,
}

/// Why one continuous sync run ended other than its clean administrative stop:
/// every arm states the stop reason the run records beside the typed refusal
/// the console renders, so the record and the exit code cannot disagree.
#[derive(Debug, thiserror::Error)]
pub enum ContinuousSyncError {
    /// A run unit refused: a block, an anchor, the catch-up, the engine's
    /// construction, or a writer refusal a run stage reported.
    #[error("continuous run: {error}")]
    Run {
        /// The stop reason the run records for this refusal.
        reason: StopReason,
        /// The typed refusal the console maps through its run taxonomy.
        error: RunError,
    },
    /// The observation seam refused a fact at startup: a provider-class failure
    /// is the exhausted observation class, an unusable fact is structural.
    #[error("continuous observation: {error}")]
    Observation {
        /// The stop reason the run records for this refusal.
        reason: StopReason,
        /// The seam's typed refusal.
        error: ObservationError,
    },
    /// The startup writer refused its classification or its terminal write.
    #[error("continuous startup: {error}")]
    Startup {
        /// The stop reason the run records for this refusal.
        reason: StopReason,
        /// The writer's typed refusal.
        error: WriterError,
    },
    /// The chain's own evidence cannot base an automatic recovery: nothing was
    /// written, and the run stops with [`StopReason::ResetRequired`].
    #[error("continuous recovery: {error}")]
    RecoveryUnavailable {
        /// The stop reason the run records for this refusal.
        reason: StopReason,
        /// The typed recovery unavailability.
        error: ResetRequired,
    },
    /// A structural refusal with no wider console taxonomy: an unusable observed
    /// head, an uncomposable startup observation, or a bounded failure budget
    /// that already recorded the run's terminal outcome.
    #[error("{message}")]
    Refused {
        /// The stop reason the run records for this refusal.
        reason: StopReason,
        /// The operator-facing statement of the refusal.
        message: String,
    },
}

impl ContinuousSyncError {
    /// The stop reason the run records for this refusal.
    #[must_use]
    pub const fn reason(&self) -> StopReason {
        match self {
            Self::Run { reason, .. }
            | Self::Observation { reason, .. }
            | Self::Startup { reason, .. }
            | Self::RecoveryUnavailable { reason, .. }
            | Self::Refused { reason, .. } => *reason,
        }
    }
}

/// One market's continuous sync run: the acquired starting writer (fence and run
/// identity included), the spec every phase is parameterized by, and the stopping
/// policy that decides where the run ends.
///
/// The policy is DATA on one runner: `update` and `sync` are the same run with
/// different stops, never two pipelines (ADR-111 D1).
pub struct ContinuousSyncRunner<'a, 'db: 'a> {
    db: &'a AaveUpdaterDb<'db>,
    starting: StartingWriter<'db>,
    spec: ContinuousSyncSpec,
    stopping: StoppingPolicy,
    started: Instant,
}

impl<'a, 'db: 'a> ContinuousSyncRunner<'a, 'db> {
    /// The runner over one already-acquired market run. The caller owns
    /// construction — the database open, the registry, the fence, and the
    /// admitted run — and nothing else.
    #[must_use]
    pub fn new(
        db: &'a AaveUpdaterDb<'db>,
        starting: StartingWriter<'db>,
        spec: ContinuousSyncSpec,
    ) -> Self {
        Self {
            db,
            starting,
            spec,
            stopping: StoppingPolicy::sync(),
            started: Instant::now(),
        }
    }

    /// The same runner carrying the bounded stopping policy: an `update` that stops
    /// at a target this run resolves ONCE against the head it observed, through the
    /// SAME terminal path an interrupted run takes (ADR-111 D1/D4).
    #[must_use]
    pub fn bounded(self, policy: StoppingPolicy) -> Self {
        Self {
            stopping: policy,
            ..self
        }
    }

    /// Drive the run to one terminal outcome: classify the startup, hand the
    /// journal-free catch-up to its baseline when the classification demands it,
    /// follow the chain one block at a time, and record exactly one terminal
    /// disposition before the fence is released.
    ///
    /// # Errors
    ///
    /// [`ContinuousSyncError`] for every refusal that ended the run; a clean
    /// administrative stop is [`ContinuousSyncReport`], never an error.
    pub async fn run(self) -> Result<ContinuousSyncReport, ContinuousSyncError> {
        let Self {
            db,
            starting,
            spec,
            stopping,
            started,
        } = self;
        let market_id = starting.market_id();
        // The height the RUN started with, read before any phase advances the
        // cursor: it is what decides whether a covered target was a no-op or the
        // end of work the run actually did (ADR-111 D4).
        let ran_from = starting.cursor().height();
        let now_ms = spec.now_ms;
        let startup = match startup_observation(&spec, &starting).await {
            Ok(startup) => startup,
            Err(error) => return Err(close_run(starting, error, now_ms)),
        };
        let stop = match resolved_stop(stopping, &startup) {
            Ok(stop) => stop,
            Err(error) => return Err(close_run(starting, error, now_ms)),
        };
        // A bounded policy never stops above the finalized watermark: the blocks
        // above it are deferred work a later observation owns, so the block the run's
        // last commit may name is the lower of the two (ADR-111 D1/D2). A cursor that
        // already sits above the watermark is the recovery case, not this one.
        let finalized = startup.finalized().number();
        let stop = if ran_from.is_none_or(|height| height < finalized) {
            stop.map(|resolved| ResolvedStop::at(resolved.block().min(finalized)))
        } else {
            stop
        };
        let outcome = match starting.start(startup, now_ms) {
            Ok(outcome) => outcome,
            Err(refusal) => {
                let (writer, error) = refusal.into_parts();
                return Err(close_run(writer, startup_failure(error), now_ms));
            }
        };
        match outcome {
            StartupOutcome::Stopped(stop) => match stop.refusal() {
                Some(StopRefusal::ChainMismatch { market, observed }) => {
                    Err(ContinuousSyncError::Run {
                        reason: stop.reason(),
                        error: RunError::Provider(ProviderError::ChainMismatch {
                            expected: market,
                            actual: observed,
                            endpoint: "the run-scoped binding".to_string(),
                        }),
                    })
                }
                None => Err(ContinuousSyncError::Refused {
                    reason: stop.reason(),
                    message: "continuous startup refused".to_string(),
                }),
            },
            StartupOutcome::Continuous(writer) => {
                let chain_id = chain_id_of(writer.cursor().chain_id(), market_id)?;
                let engine = match build_engine(db, &spec, writer).await {
                    Ok(engine) => engine,
                    Err((writer, error)) => {
                        let reason = error.stop_reason();
                        let error = ContinuousSyncError::Run { reason, error };
                        return Err(close_run(writer, error, now_ms));
                    }
                };
                follow_and_finish(
                    engine,
                    chain_id,
                    market_id,
                    &spec,
                    &started,
                    stop,
                    CatchUpCommit {
                        started_at: ran_from,
                        from: ran_from,
                        ..CatchUpCommit::default()
                    },
                )
                .await
            }
            StartupOutcome::CatchUp(writer) => {
                let chain_id = chain_id_of(writer.cursor().chain_id(), market_id)?;
                catch_up_to_baseline(db, writer, chain_id, market_id, &spec, &started, stop).await
            }
        }
    }
}

/// The stop this run's policy names against the head its startup observation
/// reported.
///
/// An `update` resolves "now" to that head ONCE, so the stop the run is measured
/// against cannot move while the run works; `sync` names none (ADR-111 D4).
///
/// # Errors
///
/// [`ContinuousSyncError::Refused`] when the observed head is not a chain height,
/// which no target can be resolved against.
fn resolved_stop(
    stopping: StoppingPolicy,
    startup: &StartupObservation,
) -> Result<Option<ResolvedStop>, ContinuousSyncError> {
    let observed = startup.observation().chain_head();
    let head = u64::try_from(observed).map_err(|_| ContinuousSyncError::Refused {
        reason: StopReason::InternalFailure,
        message: format!("the observed head {observed} is not a chain height"),
    })?;
    Ok(stopping.stop_at(head))
}

/// The end of a run whose own policy stop closed its catch-up below the
/// watermark: the advance is the work, so the run records its clean stop and no
/// follow phase follows it.
///
/// # Errors
///
/// The terminal record's own coordination refusal.
fn finish_bounded(
    writer: CatchUpWriter<'_>,
    report: CatchUpReport,
    chain_id: i64,
    market_id: i64,
    spec: &ContinuousSyncSpec,
    started: &Instant,
    start: Option<u64>,
) -> Result<ContinuousSyncReport, ContinuousSyncError> {
    let committed = writer.cursor().height();
    let stopped_ms = wall_ms(started, spec.now_ms);
    if let Err(refusal) =
        terminate(writer, StopReason::TargetComplete, None, stopped_ms).into_stop()
    {
        return Err(ContinuousSyncError::Run {
            reason: StopReason::InternalFailure,
            error: RunError::ContinuousWriter(refusal),
        });
    }
    Ok(ContinuousSyncReport {
        chain_id,
        market_id,
        from_block: Some(report.from_block).or(start),
        to_block: committed.or(Some(report.to_block)),
        chunks_committed: report.chunks_committed,
        total_events_applied: report.total_events_applied,
        checkpoints: Vec::new(),
        outcome: StopReason::TargetComplete,
    })
}

/// The chain identity as the report states it, or the same decode refusal the
/// engine's own chain check states.
fn chain_id_of(chain: u64, market_id: i64) -> Result<i64, ContinuousSyncError> {
    i64::try_from(chain).map_err(|_| ContinuousSyncError::Run {
        reason: StopReason::InternalFailure,
        error: RunError::Db(degenbot_db::DbError::Decode(format!(
            "market {market_id} trades on chain {chain}, which is not a chain identifier"
        ))),
    })
}

/// The runner's monotonic wall clock: the acquisition time advanced by the
/// elapsed time since, the same clock the engine states its registry writes on.
fn wall_ms(started: &Instant, now_ms: i64) -> i64 {
    let elapsed = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    now_ms.saturating_add(elapsed)
}

/// ONE validated observation of the chain's head and finalized watermark, with
/// the startup's fail-fast classification: a provider-class refusal is the
/// exhausted observation class, and an unusable fact is structural.
async fn observe(spec: &ContinuousSyncSpec) -> Result<Observation, ContinuousSyncError> {
    spec.observe.acquire().await.map_err(|error| {
        let reason = error.stop_reason();
        ContinuousSyncError::Observation { reason, error }
    })
}

/// The finalized anchor the observation's watermark names at startup: fail-fast,
/// so a null watermark refuses before any run is established.
async fn startup_finalized(
    spec: &ContinuousSyncSpec,
    observation: Observation,
) -> Result<degenbot_core::canonical_head::ChainAnchor, ContinuousSyncError> {
    let watermark = observation
        .finalized()
        .ok_or_else(|| ContinuousSyncError::Refused {
            reason: StopReason::FinalizedUnsupported,
            message: "the provider reported no finalized watermark".to_string(),
        })?;
    match resolve_anchor_at(&spec.provider, watermark).await {
        Ok(anchor) => Ok(anchor),
        Err(error) => {
            let error = RunError::TerminalAnchor(error);
            let reason = error.stop_reason();
            Err(ContinuousSyncError::Run { reason, error })
        }
    }
}

/// The caller's canonical verdict for the stored forward anchor: the node's own
/// hash at the stored height. A market with no stored pair has no resume anchor
/// to judge, so the classification ignores the verdict.
async fn resume_verdict(
    spec: &ContinuousSyncSpec,
    starting: &StartingWriter<'_>,
) -> Result<degenbot_db::sync::ResumeVerdict, ContinuousSyncError> {
    let cursor = starting.cursor();
    let (Some(height), Some(hash)) = (cursor.height(), cursor.hash()) else {
        return Ok(degenbot_db::sync::ResumeVerdict::Canonical);
    };
    let stored = spec
        .provider
        .get_block_hash_at(height)
        .await
        .map_err(|error| {
            let error = RunError::Provider(error);
            let reason = error.stop_reason();
            ContinuousSyncError::Run { reason, error }
        })?;
    Ok(if stored == Some(hash) {
        degenbot_db::sync::ResumeVerdict::Canonical
    } else {
        degenbot_db::sync::ResumeVerdict::Noncanonical
    })
}

/// The startup evidence the classification is decided on: one validated
/// observation, the finalized anchor it names, and the stored anchor's canonical
/// verdict.
async fn startup_observation(
    spec: &ContinuousSyncSpec,
    starting: &StartingWriter<'_>,
) -> Result<StartupObservation, ContinuousSyncError> {
    let observation = observe(spec).await?;
    let finalized = startup_finalized(spec, observation).await?;
    let resume = resume_verdict(spec, starting).await?;
    StartupObservation::new(observation, finalized, resume).map_err(|error: StartupError| {
        ContinuousSyncError::Refused {
            reason: StopReason::AnchorUnavailable,
            message: error.to_string(),
        }
    })
}

/// The typed failure a startup writer refusal states, through the console's own
/// run taxonomy.
fn startup_failure(error: WriterError) -> ContinuousSyncError {
    match error {
        WriterError::Sync(error) => {
            let error = RunError::Sync(error);
            let reason = error.stop_reason();
            ContinuousSyncError::Run { reason, error }
        }
        other => ContinuousSyncError::Startup {
            reason: other.stop_reason(),
            error: other,
        },
    }
}

/// Record the failure a fenced writer still holds: one terminal outcome through
/// the runner's one termination door, then the failure itself.
///
/// A refusal is logged rather than swallowed — this path exists only to state the
/// run's end, and the fence it leaves behind is exactly what an operator's next
/// admission reports.
fn close_run<W: ClosesRun>(
    writer: W,
    error: ContinuousSyncError,
    now_ms: i64,
) -> ContinuousSyncError {
    let reason = error.reason();
    let message = error.to_string();
    if let ClosedOutcome::Refused(refusal) = terminate(writer, reason, Some(message), now_ms) {
        tracing::error!(
            error = %refusal,
            "could not record the continuous run's terminal outcome"
        );
    }
    error
}

/// Build the continuous engine over an already-proven writer.
#[expect(
    clippy::result_large_err,
    reason = "the refusal carries the fenced writer the caller must record a stop through"
)]
async fn build_engine<'a, 'db>(
    db: &'a AaveUpdaterDb<'db>,
    spec: &ContinuousSyncSpec,
    writer: ContinuousWriter<'db>,
) -> Result<ContinuousBlockEngine<'a, 'db>, (ContinuousWriter<'db>, RunError)> {
    let engine_spec = ContinuousEngineSpec {
        max_block_range: spec.max_block_range,
        verify: spec.verify,
        cadence: spec.cadence,
        limits: spec.limits,
        progress: Arc::clone(&spec.progress),
        provider: spec.provider.provider_arc(),
        now_ms: spec.now_ms,
    };
    ContinuousBlockEngine::try_new(db, writer, engine_spec).await
}

/// Drive the journal-free catch-up to its finalized baseline, then follow from
/// the writer its baseline mints. A cancelled or administratively stopped
/// catch-up (including a max-chunks cap landing short) is a clean report over
/// the chunks it committed; every other refusal records one terminal outcome
/// and releases the fence.
async fn catch_up_to_baseline<'db>(
    db: &AaveUpdaterDb<'db>,
    writer: CatchUpWriter<'db>,
    chain_id: i64,
    market_id: i64,
    spec: &ContinuousSyncSpec,
    started: &Instant,
    stop: Option<ResolvedStop>,
) -> Result<ContinuousSyncReport, ContinuousSyncError> {
    let start = writer.cursor().height();
    let tally = Arc::new(CatchUpTally {
        committed: AtomicUsize::new(0),
        events: AtomicUsize::new(0),
        sink: Arc::clone(&spec.progress),
    });
    let catch_up_spec = CatchUpSpec {
        chunk_size: spec.chunk_size,
        max_block_range: spec.max_block_range,
        max_chunks: spec.max_chunks,
        verify: spec.verify,
        cancel: Arc::clone(&spec.cancel),
        progress: tally.clone(),
        provider: spec.provider.provider_arc(),
        now_ms: spec.now_ms,
        stop,
    };
    let baseline = match run_aave_catch_up_async(db, writer, catch_up_spec).await {
        Ok(baseline) => baseline,
        Err(refusal) => {
            let (writer, error) = refusal.into_parts();
            let reason = error.stop_reason();
            let committed = writer.cursor().height();
            let now_ms = wall_ms(started, spec.now_ms);
            let closed = close_run(writer, ContinuousSyncError::Run { reason, error }, now_ms);
            if matches!(
                reason,
                StopReason::Cancelled | StopReason::AdministrativeStop
            ) {
                return Ok(ContinuousSyncReport {
                    chain_id,
                    market_id,
                    from_block: start,
                    to_block: committed,
                    chunks_committed: tally.blocks(),
                    total_events_applied: tally.events(),
                    checkpoints: Vec::new(),
                    outcome: reason,
                });
            }
            return Err(closed);
        }
    };
    let baseline = match baseline {
        CatchUpDone::Baselined(baseline) => baseline,
        CatchUpDone::Completed { writer, report } => {
            return finish_bounded(writer, report, chain_id, market_id, spec, started, start);
        }
    };
    let engine = match build_engine(db, spec, baseline.writer).await {
        Ok(engine) => engine,
        Err((writer, error)) => {
            let reason = error.stop_reason();
            let error = ContinuousSyncError::Run { reason, error };
            return Err(close_run(writer, error, wall_ms(started, spec.now_ms)));
        }
    };
    follow_and_finish(
        engine,
        chain_id,
        market_id,
        spec,
        started,
        stop,
        CatchUpCommit {
            started_at: start,
            from: Some(baseline.report.from_block).or(start),
            chunks: tally.blocks(),
            events: tally.events(),
        },
    )
    .await
}

/// What the bounded catch-up committed before the follow loop took over: the
/// cursor it started from, and the chunks and events its commits applied.
///
/// A run's report is ONE surface (ADR-111 D8), so a catch-up's commits are
/// carried into it rather than living only in the catch-up's own tally.
#[derive(Default)]
struct CatchUpCommit {
    /// The cursor the run STARTED from: the no-op classification reads this and
    /// nothing else (IMFA7P), so a catch-up's own progress never turns a
    /// completed target into `AlreadyAdvanced`.
    started_at: Option<u64>,
    /// What the report states as the run's first block: the first block the
    /// catch-up fetched, so a cold boot names its work instead of `None`.
    from: Option<u64>,
    chunks: usize,
    events: usize,
}

/// What one catch-up committed, as its progress sink reported it, forwarded to
/// the caller's own sink.
struct CatchUpTally {
    committed: AtomicUsize,
    events: AtomicUsize,
    sink: Arc<dyn ProgressSink>,
}

impl CatchUpTally {
    fn blocks(&self) -> usize {
        self.committed.load(Ordering::Relaxed)
    }

    fn events(&self) -> usize {
        self.events.load(Ordering::Relaxed)
    }
}

impl ProgressSink for CatchUpTally {
    fn report_chunk(&self, progress: &AaveChunkProgress) {
        self.sink.report_chunk(progress);
        if !progress.committed {
            return;
        }
        self.committed.fetch_add(1, Ordering::Relaxed);
        self.events
            .fetch_add(progress.events_applied, Ordering::Relaxed);
    }

    fn report_transition(&self, transition: &ContinuousTransition) {
        self.sink.report_transition(transition);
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

/// How one follow loop ended: the clean administrative stop, the failure whose
/// terminal outcome the epilogue still records, or a bounded failure budget that
/// already recorded one. The refusals travel boxed: the runner's failure
/// vocabulary is wider than a reference-sized value, and every supervision step
/// returns one.
enum FollowEnd {
    /// The run reached a clean stop at a boundary: the caller's interrupt, the
    /// policy's target, or a target its cursor already covered. The reason rides
    /// along because ONE terminal path serves all three (ADR-111 D4).
    Reached(StopReason),
    /// The run failed; the epilogue records this reason as its terminal outcome
    /// and surfaces the error.
    Failure {
        /// The stop reason to record.
        reason: StopReason,
        /// The refusal to surface.
        error: Box<ContinuousSyncError>,
    },
}

/// The loop-carried supervision state the runner owns: the recovery request a
/// discontinuity leaves behind, the reap watermark, the strike pause this
/// runner's own rounds recorded, the last no-progress status line, and the
/// committed tally.
#[derive(Default)]
struct LoopState {
    recover: bool,
    reaped: Option<u64>,
    strike_pause: bool,
    no_progress_at: Option<Instant>,
    tally: FollowTally,
}

impl LoopState {
    /// Whether a status line reporting NO progress may print now, stamping the
    /// interval. A caught-up pass and a candidate paused at an evidence cap both
    /// repeat on every poll until the chain or a prune moves them, so each is
    /// worth one line per interval rather than one per poll.
    fn admit_no_progress_line(&mut self, now: Instant) -> bool {
        if self
            .no_progress_at
            .is_some_and(|previous| now.duration_since(previous) < NO_PROGRESS_STATUS_INTERVAL)
        {
            return false;
        }
        self.no_progress_at = Some(now);
        true
    }
}

/// Follow the chain to one terminal outcome, then run the one terminal epilogue.
///
/// Every clean end — the caller's interrupt, the policy's target, and a target the
/// cursor already covered — takes the SAME `finish` call and leaves the same
/// record, evidence, and fence release; only the recorded reason differs
/// (ADR-111 D4, Q22).
async fn follow_and_finish(
    mut engine: ContinuousBlockEngine<'_, '_>,
    chain_id: i64,
    market_id: i64,
    spec: &ContinuousSyncSpec,
    started: &Instant,
    stop: Option<ResolvedStop>,
    catch_up: CatchUpCommit,
) -> Result<ContinuousSyncReport, ContinuousSyncError> {
    let start = engine.branch().height();
    announce_run(chain_id, market_id, start);
    let mut state = LoopState::default();
    let end = drive_follow(&mut engine, spec, &mut state, stop, catch_up.started_at).await;
    let now_ms = wall_ms(started, spec.now_ms);
    match end {
        FollowEnd::Reached(reason) => {
            let outcome = match engine.terminate(reason, None, now_ms) {
                ClosedOutcome::Recorded(stop) => stop.reason(),
                ClosedOutcome::AlreadyTerminal { .. } => reason,
                ClosedOutcome::Refused(refusal) => {
                    let reason = refusal.stop_reason();
                    return Err(ContinuousSyncError::Run {
                        reason,
                        error: refusal.into(),
                    });
                }
            };
            Ok(ContinuousSyncReport {
                chain_id,
                market_id,
                from_block: catch_up.from.or(Some(start)),
                to_block: state.tally.end.or(Some(start)),
                chunks_committed: catch_up.chunks + state.tally.blocks,
                total_events_applied: catch_up.events + state.tally.events,
                checkpoints: state.tally.checkpoints,
                outcome,
            })
        }
        FollowEnd::Failure { reason, error } => {
            if let ClosedOutcome::Refused(refusal) =
                engine.terminate(reason, Some(error.to_string()), now_ms)
            {
                tracing::error!(
                    error = %refusal,
                    "could not record the continuous run's terminal outcome"
                );
            }
            Err(*error)
        }
    }
}

/// The follow loop: one observation round per pass, the branch proof and its
/// recovery, the idle reap, and every block from the branch's next height through
/// the observed head, bounded by the policy's stop when there is one. It returns
/// how it ended; the epilogue owns the one terminal record.
async fn drive_follow(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    spec: &ContinuousSyncSpec,
    state: &mut LoopState,
    stop: Option<ResolvedStop>,
    ran_from: Option<u64>,
) -> FollowEnd {
    loop {
        if spec.cancel.load(Ordering::Acquire) {
            return FollowEnd::Reached(StopReason::Cancelled);
        }
        let observation = match spec.observe.acquire().await {
            Ok(observation) => observation,
            Err(error) => {
                let round = match &error {
                    ObservationError::Provider { .. } => ObservationRound::Unavailable,
                    ObservationError::InvalidFact { .. }
                    | ObservationError::CursorHeightMismatch { .. }
                    | ObservationError::MissingFinalized
                    | ObservationError::MissingCanonicalHash => {
                        let reason = error.stop_reason();
                        return FollowEnd::Failure {
                            reason,
                            error: Box::new(ContinuousSyncError::Observation { reason, error }),
                        };
                    }
                };
                match strike_round(engine, spec, round, state).await {
                    Ok(()) => continue,
                    Err(end) => return end,
                }
            }
        };
        if observation.finalized().is_none() {
            match strike_round(engine, spec, ObservationRound::FinalizedUnsupported, state).await {
                Ok(()) => continue,
                Err(end) => return end,
            }
        }
        let Ok(head) = u64::try_from(observation.chain_head()) else {
            return FollowEnd::Failure {
                reason: StopReason::InternalFailure,
                error: Box::new(ContinuousSyncError::Refused {
                    reason: StopReason::InternalFailure,
                    message: format!(
                        "the observed head {} is not a chain height",
                        observation.chain_head()
                    ),
                }),
            };
        };
        if let Err(end) = prove_branch(engine, observation, state).await {
            return end;
        }
        if let Err(end) = reap_watermark(engine, observation, state) {
            return end;
        }
        if let Err(end) = resume_struck_pause(engine, observation, state) {
            return end;
        }
        let branch = engine.branch().height();
        let pass_head = match stop {
            Some(stop) => head.min(stop.block()),
            None => head,
        };
        if branch < pass_head {
            if let Some(end) = drive_span(engine, spec, observation, pass_head, state).await {
                return end;
            }
            continue;
        }
        if let Some(stop) = stop {
            if branch >= stop.block() {
                // A target the run's STARTING cursor already covered is the no-op
                // outcome; one the run reached from below is work it did. The
                // distinction reads the starting height, never the height a
                // journal-free catch-up advanced to before the follow phase began.
                let reason = if ran_from.is_some_and(|height| height >= stop.block()) {
                    StopReason::AlreadyAdvanced
                } else {
                    StopReason::TargetComplete
                };
                return FollowEnd::Reached(reason);
            }
        }
        if let Some(finalized) = observation.finalized() {
            announce_caught_up(engine, state, head, finalized);
        }
        if !wait_for(spec, spec.poll.idle_poll).await {
            return FollowEnd::Reached(StopReason::Cancelled);
        }
    }
}

/// The pass's work span: every block from the branch's next height through the
/// observed head. It returns the loop end when the span stopped the run, and
/// `None` when the pass continues — after a recovery request (which forces a
/// fresh observation first), after a cap pause's wait, or after the span's last
/// block.
async fn drive_span(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    spec: &ContinuousSyncSpec,
    observation: Observation,
    head: u64,
    state: &mut LoopState,
) -> Option<FollowEnd> {
    let mut paused = false;
    for number in engine.branch().height().saturating_add(1)..=head {
        if spec.cancel.load(Ordering::Acquire) {
            return Some(FollowEnd::Reached(StopReason::Cancelled));
        }
        let anchor = match resolve_anchor_at(&spec.provider, number).await {
            Ok(anchor) => anchor,
            Err(error) => {
                let error = RunError::TerminalAnchor(error);
                let reason = error.stop_reason();
                return Some(FollowEnd::Failure {
                    reason,
                    error: Box::new(ContinuousSyncError::Run { reason, error }),
                });
            }
        };
        let candidate = match FollowCandidate::next_after(engine.branch(), anchor) {
            Ok(candidate) => candidate,
            Err(error) => {
                let reason = error.stop_reason();
                return Some(FollowEnd::Failure {
                    reason,
                    error: Box::new(ContinuousSyncError::Run { reason, error }),
                });
            }
        };
        match engine.process_block(candidate.anchor(), observation).await {
            Ok(ContinuousBlockOutcome::Committed(report)) => {
                state.tally.record(&report);
                state.strike_pause = false;
                announce_block(&report);
            }
            Ok(ContinuousBlockOutcome::Paused(pressure)) => {
                state.strike_pause = false;
                if state.admit_no_progress_line(Instant::now()) {
                    degenbot_core::op_info!(
                        domain = aave,
                        chain_id = engine.chain_id(),
                        market_id = engine.market_id(),
                        block = number,
                        unfinalized_blocks = pressure.cap().unfinalized().unwrap_or(u64::MAX),
                        projected_bytes = pressure.cap().projected().unwrap_or(u64::MAX),
                        max_unfinalized_blocks = pressure.limits().max_unfinalized_blocks(),
                        max_evidence_bytes = pressure.limits().max_evidence_bytes(),
                        retained_rows = pressure.retained().rows(),
                        retained_bytes = pressure.retained().bytes(),
                        "aave continuous: candidate paused at an evidence cap"
                    );
                }
                paused = true;
                break;
            }
            Ok(ContinuousBlockOutcome::RecoveryDue(_)) => {
                state.recover = true;
                break;
            }
            Err(error) => {
                let reason = error.stop_reason();
                return Some(FollowEnd::Failure {
                    reason,
                    error: Box::new(ContinuousSyncError::Run { reason, error }),
                });
            }
        }
    }
    if state.recover {
        return None;
    }
    if paused && !wait_for(spec, spec.poll.idle_poll).await {
        return Some(FollowEnd::Reached(StopReason::Cancelled));
    }
    None
}

/// The interval between the status lines that report NO progress: a caught-up
/// pass proves the loop is still live and a candidate paused at an evidence cap
/// states what it waits on, and both would otherwise repeat on every poll.
const NO_PROGRESS_STATUS_INTERVAL: Duration = Duration::from_secs(60);

/// Announce the run the follow loop is about to drive: the branch position every
/// later status line advances from.
fn announce_run(chain_id: i64, market_id: i64, from_block: u64) {
    degenbot_core::op_info!(
        domain = aave,
        chain_id,
        market_id,
        from_block,
        "aave continuous: following"
    );
}

/// Announce one committed block: its applied deltas, the pre-commit verify
/// gate's own numbers, and the checkpoint a cadence block captured beside it.
fn announce_block(report: &ContinuousBlockReport) {
    let progress = &report.progress;
    let verify_ms = u64::try_from(progress.verify_time.as_millis()).unwrap_or(u64::MAX);
    let touched_users = u64::try_from(progress.touched_user_addresses.len()).unwrap_or(u64::MAX);
    degenbot_core::op_info!(
        domain = aave,
        chain_id = report.chain_id,
        market_id = report.market_id,
        block = report.block,
        events_applied = report.events_applied(),
        touched_users,
        verify_ms,
        "aave continuous: block committed"
    );
    if let Some(checkpoint) = report.checkpoint {
        degenbot_core::op_info!(
            domain = aave,
            chain_id = report.chain_id,
            market_id = report.market_id,
            block = report.block,
            checkpoint = CheckpointIdentity::height(checkpoint),
            "aave continuous: checkpoint captured"
        );
    }
}

/// Announce a caught-up pass: the observed head against the branch the run holds
/// and the finalized watermark that bounds it prove the loop is live with no
/// block to process.
fn announce_caught_up(
    engine: &ContinuousBlockEngine<'_, '_>,
    state: &mut LoopState,
    head: u64,
    finalized: u64,
) {
    if !state.admit_no_progress_line(Instant::now()) {
        return;
    }
    degenbot_core::op_info!(
        domain = aave,
        chain_id = engine.chain_id(),
        market_id = engine.market_id(),
        branch = engine.branch().height(),
        head,
        finalized,
        "aave continuous: caught up"
    );
}

/// Feed one bounded-failure round and answer its outcome: a paused round waits
/// the policy's retry delay and the pass retries, a terminal round has already
/// recorded the run's outcome, and anything else keeps the loop going.
async fn strike_round(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    spec: &ContinuousSyncSpec,
    round: ObservationRound,
    state: &mut LoopState,
) -> Result<(), FollowEnd> {
    let outcome = match engine.advance_round(round) {
        Ok(outcome) => outcome,
        Err(error) => {
            let reason = error.stop_reason();
            return Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            });
        }
    };
    match outcome {
        RoundOutcome::Paused { retry_delay_ms } => {
            state.strike_pause = true;
            degenbot_core::op_info!(
                domain = aave,
                chain_id = engine.chain_id(),
                market_id = engine.market_id(),
                retry_delay_ms,
                "aave continuous: round paused; retrying after the fixed delay"
            );
            if wait_for(spec, spec.poll.retry_delay).await {
                Ok(())
            } else {
                Err(FollowEnd::Reached(StopReason::Cancelled))
            }
        }
        RoundOutcome::Stopped(stop) | RoundOutcome::Failed(stop) => Err(FollowEnd::Failure {
            reason: stop.reason(),
            error: Box::new(ContinuousSyncError::Refused {
                reason: stop.reason(),
                message: strike_message(stop.reason()),
            }),
        }),
        RoundOutcome::Continuing(_) | RoundOutcome::Stopping(_) => Ok(()),
    }
}

/// The operator-facing statement of one exhausted failure budget.
fn strike_message(reason: StopReason) -> String {
    match reason {
        StopReason::FinalizedUnsupported => {
            "three consecutive finalized-null rounds stopped the run".to_string()
        }
        StopReason::ObservationExhausted => {
            "three consecutive spent observation rounds stopped the run".to_string()
        }
        other => format!("the continuous run stopped: {other}"),
    }
}

/// The pass's branch proof and, when the chain no longer serves the run's branch,
/// the recovery that rewinds it to the deepest canonical retained position at or
/// above the finalized watermark. A discontinuity a candidate reported is the
/// same recovery one pass later, under this FRESH observation.
async fn prove_branch(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    observation: Observation,
    state: &mut LoopState,
) -> Result<(), FollowEnd> {
    let verdict = if state.recover {
        state.recover = false;
        BranchVerdict::Noncanonical
    } else {
        match engine.check_branch(observation).await {
            Ok(verdict) => verdict,
            Err(error) => {
                let reason = error.stop_reason();
                return Err(FollowEnd::Failure {
                    reason,
                    error: Box::new(ContinuousSyncError::Run { reason, error }),
                });
            }
        }
    };
    if verdict == BranchVerdict::Canonical {
        return establish_proven_lifecycle(engine, observation);
    }
    match engine.recover(observation).await {
        Ok(ContinuousRecovery::Recovered(outcome)) => {
            state.reaped = observation.finalized();
            state.strike_pause = false;
            degenbot_core::op_info!(
                domain = aave,
                chain_id = engine.chain_id(),
                market_id = engine.market_id(),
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
                chain_id = engine.chain_id(),
                market_id = engine.market_id(),
                err = %reset,
                "aave continuous: automatic recovery is unavailable"
            );
            Err(FollowEnd::Failure {
                reason: StopReason::ResetRequired,
                error: Box::new(ContinuousSyncError::RecoveryUnavailable {
                    reason: StopReason::ResetRequired,
                    error: reset,
                }),
            })
        }
        Err(error) => {
            let reason = error.stop_reason();
            Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            })
        }
    }
}

/// Establish the run's lifecycle from the canonical proof a pass just made.
///
/// A startup classification whose resume verdict was `Noncanonical` proves
/// nothing: it hands the runtime a `Starting` run over the stored branch, and
/// the recovery pass that follows is what records the branch's first claim. When
/// the next observation finds that branch canonical there is nothing to recover,
/// so the canonical round the proof states is what persists the run's
/// `Following`/`CatchingUp` lifecycle before any new work — the same door the
/// block path's own canonical round takes. A run that already holds an admitted
/// lifecycle writes nothing here: its block commit, strike resume, or recovery
/// owns that write.
fn establish_proven_lifecycle(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    observation: Observation,
) -> Result<(), FollowEnd> {
    if engine.lifecycle() != Lifecycle::Starting {
        return Ok(());
    }
    let round = match engine
        .cursor_height()
        .and_then(|cursor| CanonicalRound::new(observation, cursor).map_err(RunError::Round))
    {
        Ok(round) => round,
        Err(error) => {
            let reason = error.stop_reason();
            return Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            });
        }
    };
    match engine.advance_round(ObservationRound::Canonical(round)) {
        Ok(_) => Ok(()),
        Err(error) => {
            let reason = error.stop_reason();
            Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            })
        }
    }
}

/// Bound the run's recovery evidence while it is caught up: the finalized
/// watermark this idle observation reports selects the recovery base, and only a
/// watermark the loop has not already reaped is worth a transaction.
fn reap_watermark(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    observation: Observation,
    state: &mut LoopState,
) -> Result<(), FollowEnd> {
    let Some(finalized) = observation.finalized() else {
        return Ok(());
    };
    if state.reaped.is_some_and(|previous| finalized <= previous) {
        return Ok(());
    }
    let report = match engine.reap_idle(observation) {
        Ok(report) => report,
        Err(error) if error.admits_no_reap() => return Ok(()),
        Err(error) => {
            let reason = error.stop_reason();
            return Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            });
        }
    };
    state.reaped = Some(finalized);
    degenbot_core::op_info!(
        domain = aave,
        chain_id = engine.chain_id(),
        market_id = engine.market_id(),
        finalized = report.observed_finalized(),
        recovery_base = report.recovery_base().unwrap_or(u64::MAX),
        removed_rows = report.removed_rows(),
        retained_rows = report.retained().rows(),
        retained_bytes = report.retained().bytes(),
        "aave continuous: evidence reaped"
    );
    Ok(())
}

/// Resume a run one of this runner's strike rounds paused: the canonical round
/// this observation states, over the branch the run already holds. A run an
/// evidence cap paused is not this runner's to resume — the engine's own reap
/// resume and the admitted block path own that.
fn resume_struck_pause(
    engine: &mut ContinuousBlockEngine<'_, '_>,
    observation: Observation,
    state: &mut LoopState,
) -> Result<(), FollowEnd> {
    if !state.strike_pause {
        return Ok(());
    }
    let cursor = match engine.cursor_height() {
        Ok(cursor) => cursor,
        Err(error) => {
            let reason = error.stop_reason();
            return Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            });
        }
    };
    let round = match CanonicalRound::new(observation, cursor) {
        Ok(round) => round,
        Err(refusal) => {
            let error = RunError::Round(refusal);
            let reason = error.stop_reason();
            return Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            });
        }
    };
    match engine.advance_round(ObservationRound::Canonical(round)) {
        Ok(_) => {
            state.strike_pause = false;
            Ok(())
        }
        Err(error) => {
            let reason = error.stop_reason();
            Err(FollowEnd::Failure {
                reason,
                error: Box::new(ContinuousSyncError::Run { reason, error }),
            })
        }
    }
}

/// Wait one poll in cancel-bounded slices; `false` means the cooperative cancel
/// fired.
async fn wait_for(spec: &ContinuousSyncSpec, poll: Duration) -> bool {
    wait_slices(spec.cancel.as_ref(), poll, spec.poll.idle_slice).await
}

/// The slice-bounded wait core [`wait_for`] and its tests share.
async fn wait_slices(cancel: &AtomicBool, poll: Duration, slice: Duration) -> bool {
    let slice = slice.max(Duration::from_millis(1));
    let mut waited = Duration::ZERO;
    while waited < poll {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        tokio::time::sleep(slice).await;
        waited = waited.saturating_add(slice);
    }
    !cancel.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    //! The runner's pure decisions: the dormant-reap classification and the
    //! cancel-bounded wait's contract.
    use super::*;
    use degenbot_core::runtime::get_runtime;
    use degenbot_db::sync::{ChunkRefusal, DriverError, SyncError};

    /// A refused terminal record never replaces the failure that ended the run:
    /// the caller's own error is what surfaces, and the refusal is a log line.
    #[test]
    fn a_failed_run_keeps_its_original_error_when_the_record_fails() {
        struct RefusingFence;

        impl ClosesRun for RefusingFence {
            fn held_lifecycle(&self) -> Lifecycle {
                Lifecycle::Following
            }

            fn stop_requested(
                &mut self,
                _reason: StopReason,
                _last_error: Option<String>,
                _now_ms: i64,
            ) -> Result<RoundOutcome, WriterError> {
                Err(WriterError::Driver(DriverError::NotStopping {
                    lifecycle: Lifecycle::Following,
                }))
            }

            fn finished(self, _now_ms: i64) -> Result<degenbot_db::sync::StopOutcome, WriterError> {
                unreachable!("a refused stop is never finished")
            }
        }

        let original = ContinuousSyncError::Refused {
            reason: StopReason::AnchorUnavailable,
            message: "the anchor this run needed".to_string(),
        };
        let surfaced = close_run(RefusingFence, original, 1_000);
        assert!(
            matches!(
                surfaced,
                ContinuousSyncError::Refused {
                    reason: StopReason::AnchorUnavailable,
                    ref message
                } if message == "the anchor this run needed"
            ),
            "{surfaced:?}"
        );
    }

    fn dormant() -> ChunkRefusal {
        ChunkRefusal::Dormant {
            lifecycle: degenbot_db::sync::Lifecycle::Starting,
        }
    }

    #[test]
    fn a_dormant_reap_refusal_is_not_a_run_failure() {
        let dormant = RunError::ContinuousWriter(WriterError::Sync(SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal: self::dormant(),
        }));
        assert!(
            dormant.admits_no_reap(),
            "a run with no established lifecycle skips the reap instead of failing"
        );

        let stopped = RunError::ContinuousWriter(WriterError::Terminal {
            lifecycle: degenbot_db::sync::Lifecycle::Stopped,
        });
        assert!(!stopped.admits_no_reap());

        let evidence = RunError::ContinuousWriter(WriterError::Sync(SyncError::Evidence(
            degenbot_db::sync::EvidenceError::EmptyEncoding { field: "frames" },
        )));
        assert!(
            !evidence.admits_no_reap(),
            "an unusable observation is still a failure"
        );
    }

    #[test]
    fn the_dormant_decision_reads_the_same_at_every_wrapper_depth() {
        let refusal = dormant();
        assert!(
            matches!(refusal, ChunkRefusal::Dormant { .. }),
            "the chunk capability's own answer"
        );
        let sync = SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal: dormant(),
        };
        assert_eq!(
            sync.chunk_refusal(),
            Some(&refusal),
            "the coordination wrapper hands the refusal through"
        );
        let driver = DriverError::Transition(sync);
        assert_eq!(driver.chunk_refusal(), Some(&refusal));
        let writer = WriterError::Driver(driver);
        assert_eq!(writer.chunk_refusal(), Some(&refusal));
        let run = RunError::ContinuousWriter(writer);
        assert!(
            run.admits_no_reap(),
            "the run's refusal keeps the capability's answer through every wrapper"
        );
    }

    #[test]
    fn the_wait_never_outlives_its_poll_or_ignores_a_cancel() {
        let fresh = AtomicBool::new(false);
        assert!(
            get_runtime().block_on(wait_slices(
                &fresh,
                Duration::ZERO,
                Duration::from_millis(50)
            )),
            "a zero poll returns at once"
        );

        let cancelled = AtomicBool::new(true);
        assert!(
            !get_runtime().block_on(wait_slices(
                &cancelled,
                Duration::from_secs(30),
                Duration::from_millis(50)
            )),
            "a cancelled handle never waits"
        );

        let mid = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&mid);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            flag.store(true, Ordering::Release);
        });
        let elapsed = Instant::now();
        assert!(!get_runtime().block_on(wait_slices(
            mid.as_ref(),
            Duration::from_secs(30),
            Duration::from_millis(50)
        )));
        assert!(
            elapsed.elapsed() < Duration::from_secs(30),
            "the wait observes the flag inside one slice"
        );
    }
}
