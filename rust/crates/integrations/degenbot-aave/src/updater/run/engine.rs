//! The one Aave engine entry: both stopping policies over one runner
//! (ADR-111 D1/D4).
//!
//! `update` and `sync` are DATA on this entry, never two pipelines: the policy
//! decides where the run stops and nothing else, and the run resolves that stop
//! ONCE against the head it observes at its start. Everything else — the fence,
//! the admitted run, the startup classification, the journal-free catch-up to the
//! baseline, the per-block follow, the bounded observation rounds, and the one
//! terminal epilogue — is the runner's, so every consumer of the engine (the
//! console, the Python seam, the cassette recorders, the replay bench, the soak)
//! drives the same supervision implementation.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use degenbot_core::runtime::get_runtime;
use degenbot_db::sync::WriterError;
use degenbot_db::sync::{
    EvidenceLimits, Mode, ProjectionId, ProjectionWriterGuard, RunRegistry, RunStart,
    StartingWriter, StoppingPolicy, TargetSpec,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_db::DbError;
use degenbot_rpc::provider::AlloyProvider;

use super::continuous::{
    CheckpointCadence, ContinuousSyncError, ContinuousSyncReport, ContinuousSyncRunner,
    ContinuousSyncSpec, ObservationSource, PollPolicy,
};
use super::{ProgressSink, RunError, VerifyPolicy};

/// Every knob one Aave run is parameterized by: the market it projects, where it
/// stops, the adapters, and the engine policies.
pub struct AaveSyncSpec {
    /// The chain the market trades on, as the run's own checks read it.
    pub chain_id: i64,
    /// The `aave_v3_markets.id` the run projects.
    pub market_id: i64,
    /// Where the run stops: the `update` target resolved at run start, or the
    /// caller's own interrupt (ADR-111 D1).
    pub stopping: StoppingPolicy,
    /// The validated-observation adapter: one acquisition per pass.
    pub observe: Arc<dyn ObservationSource>,
    /// The injected provider (ADR-068 D5).
    pub provider: AlloyProvider,
    /// The cooperative cancel flag, checked at every pass, block boundary, and
    /// wait slice.
    pub cancel: Arc<AtomicBool>,
    /// The wall-clock waits between observation rounds.
    pub poll: PollPolicy,
    /// The journal-free catch-up's chunk width in blocks. Must be non-zero.
    pub chunk_size: u64,
    /// The widest block range a single `eth_getLogs` request may span.
    pub max_block_range: u64,
    /// Stop the catch-up after this many chunks; `None` runs through the baseline.
    pub max_chunks: Option<usize>,
    /// The block cadence checkpoints are captured at.
    pub cadence: CheckpointCadence,
    /// The run's evidence policy.
    pub limits: EvidenceLimits,
    /// The run's pre-commit verification policy.
    pub verify: VerifyPolicy,
    /// The per-chunk progress sink.
    pub progress: Arc<dyn ProgressSink>,
    /// When the run's acquisition happened, in Unix milliseconds.
    pub now_ms: i64,
}

/// Drive one market's run to its policy's stop over the one engine.
///
/// The caller owns the market's resolution and the handle; this entry owns the
/// projection fence, the admitted run, and the runner. The fence is released by
/// the one terminal epilogue, so a refusal before admission releases it too.
///
/// # Errors
///
/// [`ContinuousSyncError`] for every refusal that ended the run; a clean stop —
/// a completed target, an `AlreadyAdvanced` no-op, or the caller's interrupt — is
/// a [`ContinuousSyncReport`], never an error.
#[expect(clippy::result_large_err)]
pub fn run_aave_sync(
    db: &AaveUpdaterDb<'_>,
    spec: AaveSyncSpec,
) -> Result<ContinuousSyncReport, ContinuousSyncError> {
    let AaveSyncSpec {
        chain_id: _,
        market_id,
        stopping,
        observe,
        provider,
        cancel,
        poll,
        chunk_size,
        max_block_range,
        max_chunks,
        cadence,
        limits,
        verify,
        progress,
        now_ms,
    } = spec;
    let database = db
        .main_database_file()
        .ok_or_else(|| ContinuousSyncError::Refused {
            reason: degenbot_db::sync::StopReason::InternalFailure,
            message: "an Aave run needs a file-backed database: its fences name a path".to_string(),
        })?;
    let registry = RunRegistry::new(database).map_err(startup_failure)?;
    let projection = ProjectionId::aave_market(database, market_id).map_err(startup_failure)?;
    let guard = ProjectionWriterGuard::acquire(database, std::slice::from_ref(&projection))
        .map_err(startup_failure)?;
    let starting = StartingWriter::acquire(
        db,
        &registry,
        guard,
        &RunStart {
            mode: Mode::Continuous,
            target_spec: Some(target_spec(stopping)),
            family: Some("aave".to_string()),
            pending_action_resolved: false,
            now_ms,
        },
    )
    .map_err(|error| absent_market(startup_failure(error), market_id))?;
    let runner = ContinuousSyncRunner::new(
        db,
        starting,
        ContinuousSyncSpec {
            observe,
            provider,
            cancel,
            poll,
            chunk_size,
            max_block_range,
            max_chunks,
            cadence,
            limits,
            verify,
            progress,
            now_ms,
        },
    )
    .bounded(stopping);
    get_runtime()
        .block_on(runner.run())
        .map_err(|error| absent_market(error, market_id))
}

/// The refusal a run whose market row is absent states: the coordination seam
/// reports the missing row structurally, and the run taxonomy names it, so a
/// console reports the market it could not find rather than a decode failure.
fn absent_market(error: ContinuousSyncError, market_id: i64) -> ContinuousSyncError {
    match &error {
        ContinuousSyncError::Startup {
            error: WriterError::Sync(degenbot_db::sync::SyncError::Db(DbError::MissingRow(_))),
            ..
        } => ContinuousSyncError::Run {
            reason: error.reason(),
            error: RunError::MarketNotFound(market_id),
        },
        _ => error,
    }
}

/// The request identity the run registry records: the stopping policy the
/// request came from, in the same vocabulary the pool family's engine states.
fn target_spec(stopping: StoppingPolicy) -> String {
    match stopping {
        StoppingPolicy::Update(TargetSpec::Now) => "now".to_string(),
        StoppingPolicy::Update(TargetSpec::At(block)) => block.to_string(),
        StoppingPolicy::Sync => "sync".to_string(),
    }
}

/// The startup refusal every acquisition failure becomes: the class the substrate
/// named, and the typed writer error the console maps.
fn startup_failure(error: degenbot_db::sync::SyncError) -> ContinuousSyncError {
    ContinuousSyncError::Startup {
        reason: error.stop_reason(),
        error: degenbot_db::sync::WriterError::Sync(error),
    }
}
