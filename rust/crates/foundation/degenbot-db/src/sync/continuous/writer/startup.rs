//! Startup classification, journal-free catch-up, and the atomic baseline
//! (ADR-111 D5/D7, ADR-112 D5).
//!
//! [`StartingWriter::start`] consumes the startup phase and answers with one of
//! three typed continuations: a [`ContinuousWriter`] when stored continuous
//! evidence proves its own branch, a [`CatchUpWriter`] when the run has to reach
//! its finalized baseline first, or a [`StartupOutcome::Stopped`] carrying the
//! reason and disposition a permanent refusal reached through
//! `Starting -> Stopping -> Stopped` with the fence released. Nothing is guessed
//! from a numeric cursor: the stored origin selects the classification before any
//! comparison runs.
//!
//! [`CatchUpWriter`] is the only startup phase that can mint the ordinary
//! [`BackfillChunkTx`]: catch-up moves relational state and the forward numeric
//! cursor only, so it can never write a continuous frame, delta, checkpoint, or
//! branch row. [`CatchUpWriter::finish_baseline`] is the single door that turns
//! caught-up forward progress into a baseline, and it hands the run to
//! [`ContinuousWriter`] only after that transaction commits. A refused baseline
//! writes nothing and gives the writer back, so no live run is ever left holding
//! a free fence.

use std::path::Path;

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{named_params, Connection};
use thiserror::Error;

use super::chunk::{append_checkpoint, insert_branch_cursor, read_branch_cursor};
use super::{StartingWriter, WriterError};
use crate::read_session::Observation;
use crate::sync::backfill::{
    read_market_cursor, write_market_claim, AavePreparationTx, BackfillChunkTx,
    BackfillPreparationError, BackfillWriter, BackfillWriterParts, ChunkEvidence, MarketCursor,
};
use crate::sync::continuous::checkpoint::{
    capture_market_checkpoint, AAVE_MARKET_CHECKPOINT_VERSION,
};
use crate::sync::continuous::coverage::{validate_recovery_chain, CoverageError};
use crate::sync::continuous::{
    BranchCursor, CheckpointMetadata, CheckpointRecord, ContinuousDriver, ContinuousWriter,
    StopOutcome,
};
use crate::sync::error::SyncError;
use crate::sync::fence::FenceIdentity;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, StopReason};
use crate::sync::registry::{
    ContinuousObservation, EvidenceUsage, RunOutcome, RunRecord, RunRegistry, StartedRun,
    StatusUpdate,
};

#[cfg(test)]
mod tests;

const MARKET_ELIGIBILITY_WRITE: &str = "UPDATE aave_v3_markets \
     SET continuous_eligibility = :eligibility, \
         continuous_observed_finalized = :finalized, \
         continuous_observed_at_ms = :observed_at \
     WHERE id = :market";

/// The caller's verdict about the stored `Forward` resume anchor: whether the
/// height/hash pair it holds is the canonical block at that height.
///
/// The verdict is acquired by the caller, outside every transaction this module
/// opens, so no door below reaches the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeVerdict {
    /// The stored pair is the canonical block at its height.
    Canonical,
    /// The stored pair is not canonical: the chain replaced that block, so the
    /// stored branch is no longer one this run may continue.
    Noncanonical,
}

/// The chain facts one startup classification is decided on: the validated
/// observation, the finalized block it named, and the caller's canonical verdict
/// for the stored `Forward` resume anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupObservation {
    observation: Observation,
    finalized: ChainAnchor,
    resume: ResumeVerdict,
}

impl StartupObservation {
    /// The startup evidence these facts state.
    ///
    /// # Errors
    ///
    /// [`StartupError::NotFinalized`] when the observation carries no finalized
    /// watermark, and [`StartupError::WatermarkMismatch`] when the finalized
    /// anchor is not the block that watermark names.
    pub fn new(
        observation: Observation,
        finalized: ChainAnchor,
        resume: ResumeVerdict,
    ) -> Result<Self, StartupError> {
        let Some(watermark) = observation.finalized() else {
            return Err(StartupError::NotFinalized);
        };
        if watermark != finalized.number() {
            return Err(StartupError::WatermarkMismatch {
                anchor: finalized.number(),
                watermark,
            });
        }
        Ok(Self {
            observation,
            finalized,
            resume,
        })
    }

    /// The validated observation.
    #[must_use]
    pub const fn observation(&self) -> Observation {
        self.observation
    }

    /// The finalized block the observation named: the baseline's exact target.
    #[must_use]
    pub const fn finalized(&self) -> ChainAnchor {
        self.finalized
    }

    /// When the caller took the observation.
    #[must_use]
    pub const fn observed_at_ms(&self) -> i64 {
        self.observation.observed_at_ms()
    }

    /// The caller's canonical verdict for the stored `Forward` resume anchor.
    #[must_use]
    pub const fn resume(&self) -> ResumeVerdict {
        self.resume
    }
}

/// Why the facts a caller offered cannot be a startup observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StartupError {
    /// The observation carries no finalized watermark, so no baseline target
    /// exists.
    #[error("the startup observation carries no finalized watermark")]
    NotFinalized,
    /// The finalized anchor is not the block the observation's watermark names,
    /// so the two facts describe different chains or different blocks.
    #[error("the finalized anchor sits at block {anchor}, not the observed watermark {watermark}")]
    WatermarkMismatch {
        /// The anchor's block height.
        anchor: u64,
        /// The watermark the observation reported.
        watermark: u64,
    },
}

/// What one startup classification produced.
#[derive(Debug)]
pub enum StartupOutcome<'db> {
    /// Stored continuous evidence proves its own branch, so the run resumes at it.
    Continuous(ContinuousWriter<'db>),
    /// The run must reach its finalized baseline before it follows, and only this
    /// phase can mint the journal-free chunk that gets it there.
    CatchUp(CatchUpWriter<'db>),
    /// Startup refused permanently: the run reached `Stopped` (or `Failed` for a
    /// violated invariant) and released its fence.
    Stopped(StopOutcome),
}

impl StartupOutcome<'_> {
    /// The terminal outcome, when startup refused.
    #[must_use]
    pub const fn stop(&self) -> Option<StopOutcome> {
        match self {
            Self::Stopped(stop) => Some(*stop),
            Self::Continuous(_) | Self::CatchUp(_) => None,
        }
    }

    /// Whether startup ended the run.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Stopped(_))
    }
}

/// A starting-phase operation that could not complete: the error, and the writer
/// it left holding the run's fence.
///
/// An operational failure — a read, a fence reconciliation, an eligibility or
/// registry write, or a terminal record write — leaves the persisted record where
/// it was, so returning the writer is what keeps a live `Starting` run from being
/// dropped behind a free fence. A caller corrects the fault and retries the
/// operation.
#[derive(Debug)]
pub struct StartupRefusal<'db> {
    writer: Box<StartingWriter<'db>>,
    error: WriterError,
}

impl<'db> StartupRefusal<'db> {
    pub(super) const fn new(writer: Box<StartingWriter<'db>>, error: WriterError) -> Self {
        Self { writer, error }
    }

    /// Why startup could not complete.
    #[must_use]
    pub const fn error(&self) -> &WriterError {
        &self.error
    }

    /// The writer that still holds the run's fence, usable for a corrected retry.
    #[must_use]
    pub fn writer(&self) -> &StartingWriter<'db> {
        self.writer.as_ref()
    }

    /// The writer and the error, so a caller can retry or record a terminal
    /// outcome.
    #[must_use]
    pub fn into_parts(self) -> (StartingWriter<'db>, WriterError) {
        (*self.writer, self.error)
    }
}

impl<'db> StartingWriter<'db> {
    /// Classify the market's stored state and consume the startup phase into the
    /// continuation it admits.
    ///
    /// A `Continuous` origin requires exact branch/numeric agreement and a
    /// complete recovery chain behind the branch cursor, and records continuous
    /// eligibility with the startup observation beside the market cursor and in
    /// the registry before it converts — but only when the caller's verdict
    /// states the stored branch canonical. A noncanonical branch is a resume that
    /// has not proved anything yet: the classification states no eligibility and
    /// no observation, so the runtime's recovery pass records the first claim at
    /// the branch it restores, and a recovery the evidence cannot base leaves
    /// every row as it was. A `Forward` origin validates the caller's
    /// canonical verdict before any target comparison, then catches up below the
    /// still-finalized `F0`, captures a direct baseline at it, or records
    /// `ContinuousResetRequired` above it. A `ColdBoot` origin catches up with no
    /// resume proof, and an `Unknown` origin refuses before any catch-up.
    ///
    /// Every permanent refusal lands `Starting -> Stopping -> Stopped` with its
    /// own reason and disposition and releases the fence, so a refusal never
    /// wedges the acquisition that follows it.
    ///
    /// # Errors
    ///
    /// [`StartupRefusal`] when an operational step fails — a read, a fence
    /// reconciliation, the eligibility/registry write, or the stopping/terminal
    /// write a permanent refusal composes — and it carries the still-fenced writer
    /// that step left usable, so no failure drops a live run. A classified refusal
    /// that committed its terminal record is the returned
    /// [`StartupOutcome::Stopped`], never an error.
    pub fn start(
        self,
        startup: StartupObservation,
        now_ms: i64,
    ) -> Result<StartupOutcome<'db>, StartupRefusal<'db>> {
        if startup.finalized().chain_id() != self.cursor.chain_id() {
            return self.refuse(StopReason::InternalFailure, now_ms);
        }
        match self.cursor.origin() {
            CursorOrigin::Continuous => self.start_continuous(&startup, now_ms),
            CursorOrigin::Forward => self.start_forward(startup, now_ms),
            CursorOrigin::ColdBoot => Ok(StartupOutcome::CatchUp(self.catch_up(startup))),
            CursorOrigin::Unknown => self.refuse(StopReason::ResetRequired, now_ms),
        }
    }

    fn start_continuous(
        self,
        startup: &StartupObservation,
        now_ms: i64,
    ) -> Result<StartupOutcome<'db>, StartupRefusal<'db>> {
        let branch = match self.continuous_branch() {
            Ok(Some(branch)) => branch,
            Ok(None) => return self.refuse(StopReason::ResetRequired, now_ms),
            Err(error) => return Err(self.refusal(error)),
        };
        match self.coverage(branch) {
            Ok(()) => {}
            Err(CoverageError::Db(error)) => {
                return Err(self.refusal(WriterError::Sync(SyncError::from(error))))
            }
            Err(_) => return self.refuse(StopReason::ResetRequired, now_ms),
        }
        let starting = match startup.resume() {
            ResumeVerdict::Canonical => {
                let continuous = match eligible(startup) {
                    Ok(continuous) => continuous,
                    Err(error) => return Err(self.refusal(WriterError::Sync(error))),
                };
                if let Err(error) = self.record_continuous(&continuous, now_ms) {
                    return Err(self.refusal(error));
                }
                StartingWriter {
                    cursor: self.cursor.with_continuous(continuous),
                    ..self
                }
            }
            ResumeVerdict::Noncanonical => self,
        };
        Ok(StartupOutcome::Continuous(
            ContinuousWriter::from_converted(starting, branch),
        ))
    }

    fn start_forward(
        self,
        startup: StartupObservation,
        now_ms: i64,
    ) -> Result<StartupOutcome<'db>, StartupRefusal<'db>> {
        let (Some(height), Some(hash)) = (self.cursor.height(), self.cursor.hash()) else {
            return self.refuse(StopReason::ResetRequired, now_ms);
        };
        if startup.resume() == ResumeVerdict::Noncanonical {
            return self.refuse(StopReason::ResetRequired, now_ms);
        }
        let target = startup.finalized();
        if height > target.number() {
            let refused = match reset_required(&startup) {
                Ok(refused) => refused,
                Err(error) => return Err(self.refusal(WriterError::Sync(error))),
            };
            if let Err(error) = self.record_continuous(&refused, now_ms) {
                return Err(self.refusal(error));
            }
            return self.refuse(StopReason::ContinuousResetRequired, now_ms);
        }
        if height == target.number() && hash != target.hash() {
            return self.refuse(StopReason::ResetRequired, now_ms);
        }
        Ok(StartupOutcome::CatchUp(self.catch_up(startup)))
    }

    /// The branch cursor this market's stored claim proves, when it proves one.
    ///
    /// A claim that stores no branch row, or one that disagrees with the mirror, is
    /// not a continuous branch this run can resume: it is a classification
    /// refusal, while a failed read is an operational one.
    ///
    /// # Errors
    ///
    /// [`WriterError::Sync`] when the branch row cannot be read.
    fn continuous_branch(&self) -> Result<Option<BranchCursor>, WriterError> {
        match ContinuousWriter::proven_branch(self) {
            Ok(branch) => Ok(Some(branch)),
            Err(error @ SyncError::Db(_)) => Err(WriterError::Sync(error)),
            Err(_) => Ok(None),
        }
    }

    /// Whether the retained evidence behind `branch` reaches it.
    ///
    /// # Errors
    ///
    /// The first structural defect [`validate_recovery_chain`] reports.
    fn coverage(&self, branch: BranchCursor) -> Result<(), CoverageError> {
        let conn = self.db.lock();
        let verdict = validate_recovery_chain(&conn, self.market_id, branch);
        drop(conn);
        verdict
    }

    /// Record continuous eligibility with the observation that produced it,
    /// beside the market cursor and in the registry, in one transaction.
    ///
    /// # Errors
    ///
    /// [`WriterError::Sync`] when the fence was replaced or removed, a height
    /// does not fit its column, or the write fails.
    fn record_continuous(
        &self,
        continuous: &ContinuousObservation,
        now_ms: i64,
    ) -> Result<(), WriterError> {
        let mut conn = self.db.lock();
        let transaction = conn.transaction()?;
        self.guard.reconcile()?;
        write_market_eligibility(&transaction, self.market_id, continuous)?;
        RunRegistry::status_on(
            &transaction,
            &self.run,
            &StatusUpdate {
                continuous: Some(continuous.clone()),
                ..StatusUpdate::default()
            },
            now_ms,
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// End the run at a permanent refusal: `Starting -> Stopping -> Stopped` with
    /// this reason, then the fence released only after the terminal record commits.
    ///
    /// A failed stopping or terminal write hands the writer back instead of
    /// dropping it, so a refusal's own failure cannot strand a live run.
    fn refuse(
        mut self,
        reason: StopReason,
        now_ms: i64,
    ) -> Result<StartupOutcome<'db>, StartupRefusal<'db>> {
        match self.request_stop(reason, now_ms) {
            Ok(outcome) => {
                if let Some(stop) = outcome.stop() {
                    return Ok(StartupOutcome::Stopped(stop));
                }
            }
            Err(error) => return Err(self.refusal(error)),
        }
        match self.try_finish(now_ms) {
            Ok(stop) => Ok(StartupOutcome::Stopped(stop)),
            Err(refusal) => Err(refusal),
        }
    }

    fn refusal(self, error: WriterError) -> StartupRefusal<'db> {
        StartupRefusal::new(Box::new(self), error)
    }

    fn catch_up(self, startup: StartupObservation) -> CatchUpWriter<'db> {
        let StartingWriter {
            db,
            registry,
            guard,
            projection,
            market_id,
            run,
            cursor,
            driver,
        } = self;
        CatchUpWriter {
            inner: BackfillWriter::from_parts(
                db, registry, guard, projection, market_id, run, cursor,
            ),
            driver,
            startup,
        }
    }
}

/// One market's journal-free catch-up toward its finalized baseline.
///
/// The value is the continuous run's fence and identity in the backfill
/// capability's shape, so [`Self::chunk`] is the ordinary [`BackfillChunkTx`]
/// over the same run, epoch, and fence. Catch-up therefore moves relational state
/// and the forward numeric cursor only: no frame, delta, checkpoint, or branch
/// row is reachable from this phase.
#[derive(Debug)]
pub struct CatchUpWriter<'db> {
    inner: BackfillWriter<'db>,
    driver: ContinuousDriver,
    startup: StartupObservation,
}

impl<'db> CatchUpWriter<'db> {
    /// The scope this writer holds.
    #[must_use]
    pub const fn projection(&self) -> &ProjectionId {
        self.inner.projection()
    }

    /// The `aave_v3_markets.id` this writer projects.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.inner.market_id()
    }

    /// The canonical database this writer holds a fence on.
    #[must_use]
    pub fn database(&self) -> &Path {
        self.inner.database()
    }

    /// The fence identity this writer holds for its scope.
    #[must_use]
    pub fn fence(&self) -> Option<FenceIdentity> {
        self.inner.fence()
    }

    /// The admitted run this writer's records belong to.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        self.inner.run()
    }

    /// The authoritative market cursor the writer last committed or refreshed.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        self.inner.cursor()
    }

    /// The lifecycle driver this writer moves.
    #[must_use]
    pub const fn driver(&self) -> &ContinuousDriver {
        &self.driver
    }

    /// The startup observation the baseline records.
    #[must_use]
    pub const fn startup(&self) -> &StartupObservation {
        &self.startup
    }

    /// The finalized block the catch-up must reach before the baseline.
    #[must_use]
    pub const fn target(&self) -> ChainAnchor {
        self.startup.finalized()
    }

    /// Name the next catch-up chunk's chain evidence.
    ///
    /// # Errors
    ///
    /// Every refusal [`BackfillWriter::chunk`] reports: an unresumable stored
    /// claim, a chunk that does not continue the authoritative cursor, or one on
    /// another chain.
    pub fn chunk(
        &mut self,
        evidence: ChunkEvidence,
    ) -> Result<BackfillChunkTx<'_, 'db>, SyncError> {
        self.inner.chunk(evidence)
    }

    /// Run one SYNCHRONOUS preparation phase in its own short transaction over
    /// this writer's own forward claim: the window a catch-up chunk's relational
    /// seed and verification rows are acquired in, before its chain reads begin.
    ///
    /// Catch-up is the backfill capability over a continuous run's fence, so the
    /// window is that capability's own and a catch-up chunk writes no continuous
    /// evidence from it.
    ///
    /// # Errors
    ///
    /// As [`BackfillWriter::prepare`].
    pub fn prepare<T, E>(
        &mut self,
        prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
    ) -> Result<T, BackfillPreparationError<E>> {
        self.inner.prepare(prepare)
    }

    /// Record the run's terminal outcome through the registry and release the
    /// fence: the coherent exit for a catch-up that will not reach its baseline,
    /// so an abandoned catch-up never leaves an active record behind a free
    /// fence.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run, and
    /// [`SyncError::Db`] when the outcome cannot be written.
    pub fn stop(self, outcome: RunOutcome, now_ms: i64) -> Result<Vec<RunRecord>, SyncError> {
        self.inner.stop(outcome, now_ms)
    }

    /// Commit the baseline at [`Self::target`] and consume into the continuous
    /// writer, only after that transaction commits.
    ///
    /// # Errors
    ///
    /// Converts into the returned [`BaselineRefusal`] together with the writer
    /// that still holds the run's fence, so a caller corrects and retries instead
    /// of losing a live run.
    pub fn finish_baseline(
        self,
        now_ms: i64,
    ) -> Result<ContinuousWriter<'db>, BaselineRefusal<'db>> {
        let CatchUpWriter {
            inner,
            driver,
            startup,
        } = self;
        let parts = inner.into_parts();
        let baseline = match commit_baseline(&parts, &startup, now_ms) {
            Ok(baseline) => baseline,
            Err(error) => {
                let BackfillWriterParts {
                    db,
                    registry,
                    guard,
                    projection,
                    market_id,
                    run,
                    cursor,
                } = parts;
                let inner = BackfillWriter::from_parts(
                    db, registry, guard, projection, market_id, run, cursor,
                );
                return Err(BaselineRefusal {
                    writer: Box::new(CatchUpWriter {
                        inner,
                        driver,
                        startup,
                    }),
                    error,
                });
            }
        };
        let BackfillWriterParts {
            db,
            registry,
            guard,
            projection,
            market_id,
            run,
            cursor: _,
        } = parts;
        let starting = StartingWriter {
            db,
            registry,
            guard,
            projection,
            market_id,
            run,
            cursor: baseline.cursor,
            driver,
        };
        Ok(ContinuousWriter::from_converted(starting, baseline.branch))
    }
}

/// A refused baseline conversion: the refusal, and the catch-up writer that still
/// holds the run's fence.
#[derive(Debug)]
pub struct BaselineRefusal<'db> {
    writer: Box<CatchUpWriter<'db>>,
    error: BaselineError,
}

impl<'db> BaselineRefusal<'db> {
    /// Why the baseline refused.
    #[must_use]
    pub const fn error(&self) -> &BaselineError {
        &self.error
    }

    /// The writer that still holds the run's fence, usable for a corrected retry.
    #[must_use]
    pub fn writer(&self) -> &CatchUpWriter<'db> {
        self.writer.as_ref()
    }

    /// The writer and the refusal, so a caller can retry or record a terminal
    /// outcome.
    #[must_use]
    pub fn into_parts(self) -> (CatchUpWriter<'db>, BaselineError) {
        (*self.writer, self.error)
    }
}

/// Why a catch-up cannot become the continuous baseline.
#[derive(Debug, Error)]
pub enum BaselineError {
    /// The catch-up cursor is not the finalized target, so no baseline may be
    /// captured there.
    #[error("the catch-up cursor {height:?} {hash:?} is not the finalized target block {target}")]
    NotAtTarget {
        /// The cursor's height.
        height: Option<u64>,
        /// The cursor's terminal hash.
        hash: Option<B256>,
        /// The finalized block height the catch-up had to reach.
        target: u64,
    },
    /// The market trades on another chain than the finalized target.
    #[error("the market trades on chain {market}, not the finalized target's chain {target}")]
    ChainMismatch {
        /// The market's chain.
        market: u64,
        /// The finalized target's chain.
        target: u64,
    },
    /// The market already stores a continuous branch cursor, so this baseline is
    /// not the branch's first.
    #[error("the market already stores a continuous branch cursor")]
    BranchPresent,
    /// The checkpoint codec refused the market's rows.
    #[error(transparent)]
    Checkpoint(#[from] crate::sync::continuous::CheckpointError),
    /// A typed evidence value could not state the row it came from.
    #[error(transparent)]
    Evidence(#[from] crate::sync::EvidenceError),
    /// The fence, cursor, registry, or database refused the write.
    #[error(transparent)]
    Sync(#[from] SyncError),
}

/// One committed baseline: the market cursor it installed and its branch.
#[derive(Debug)]
struct Baseline {
    cursor: MarketCursor,
    branch: BranchCursor,
}

/// Commit the baseline at `startup`'s finalized block in one transaction: reload
/// the authoritative cursor, stream the market's complete checkpoint, insert the
/// checkpoint and the branch cursor, install the continuous origin with its
/// eligibility observation, mirror the registry, and commit.
fn commit_baseline(
    parts: &BackfillWriterParts<'_>,
    startup: &StartupObservation,
    now_ms: i64,
) -> Result<Baseline, BaselineError> {
    let target = startup.finalized();
    let projection = &parts.projection;
    let market_id = parts.market_id;
    let cursor = &parts.cursor;
    require_target(cursor, target)?;
    let expected = cursor.claim();
    let continuous = eligible(startup)?;
    let metadata = CheckpointMetadata::new(
        market_id,
        target.number(),
        target.hash(),
        AAVE_MARKET_CHECKPOINT_VERSION,
    )?;
    let mut conn = parts.db.lock();
    let transaction = conn.transaction().map_err(SyncError::from)?;
    parts.guard.reconcile()?;
    let market = read_market_cursor(&transaction, projection, market_id)?;
    let held = market.origin() == cursor.origin()
        && market.chain_id() == cursor.chain_id()
        && market.height() == cursor.height()
        && market.hash() == cursor.hash();
    if !held {
        return Err(BaselineError::Sync(SyncError::cursor_moved(
            &projection.key(),
            expected,
            market.claim(),
        )));
    }
    if read_branch_cursor(&transaction, market_id)?.is_some() {
        return Err(BaselineError::BranchPresent);
    }
    let record = capture_market_checkpoint(&transaction, &metadata)?;
    append_checkpoint(&transaction, &record)?;
    let branch = BranchCursor::new(market_id, target.number(), target.hash())?;
    insert_branch_cursor(&transaction, branch)?;
    write_market_claim(
        &transaction,
        projection,
        market_id,
        &expected,
        column("aave_v3_markets.last_update_block", target.number())?,
        target.hash(),
        CursorOrigin::Continuous,
    )?;
    write_market_eligibility(&transaction, market_id, &continuous)?;
    RunRegistry::status_on(
        &transaction,
        &parts.run,
        &StatusUpdate {
            cursor: Some(column(
                "aave_v3_markets.last_update_block",
                target.number(),
            )?),
            cursor_hash: Some(alloy::hex::encode_prefixed(target.hash())),
            cursor_origin: Some(CursorOrigin::Continuous),
            continuous: Some(continuous.clone()),
            evidence: Some(checkpoint_usage(&record)),
            ..StatusUpdate::default()
        },
        now_ms,
    )?;
    transaction.commit().map_err(SyncError::from)?;
    drop(conn);
    Ok(Baseline {
        cursor: cursor.advanced(
            target.number(),
            target.hash(),
            CursorOrigin::Continuous,
            continuous,
        ),
        branch,
    })
}

fn require_target(cursor: &MarketCursor, target: ChainAnchor) -> Result<(), BaselineError> {
    if cursor.chain_id() != target.chain_id() {
        return Err(BaselineError::ChainMismatch {
            market: cursor.chain_id(),
            target: target.chain_id(),
        });
    }
    if cursor.height() != Some(target.number()) || cursor.hash() != Some(target.hash()) {
        return Err(BaselineError::NotAtTarget {
            height: cursor.height(),
            hash: cursor.hash(),
            target: target.number(),
        });
    }
    Ok(())
}

fn eligible(startup: &StartupObservation) -> Result<ContinuousObservation, SyncError> {
    Ok(ContinuousObservation {
        eligibility: ContinuousEligibility::Eligible,
        observed_finalized: Some(column(
            "continuous_observed_finalized",
            startup.finalized().number(),
        )?),
        observed_at_ms: Some(startup.observed_at_ms()),
    })
}

fn reset_required(startup: &StartupObservation) -> Result<ContinuousObservation, SyncError> {
    Ok(ContinuousObservation {
        eligibility: ContinuousEligibility::ContinuousResetRequired,
        observed_finalized: Some(column(
            "continuous_observed_finalized",
            startup.finalized().number(),
        )?),
        observed_at_ms: Some(startup.observed_at_ms()),
    })
}

fn checkpoint_usage(record: &CheckpointRecord) -> EvidenceUsage {
    let (_, height, hash, version, payload) = record.to_columns();
    EvidenceUsage {
        rows: Some(1),
        bytes: Some(i64::try_from(version.len() + payload.len()).unwrap_or(i64::MAX)),
        checkpoint: Some(format!("{height}:{hash}")),
    }
}

fn write_market_eligibility(
    conn: &Connection,
    market_id: i64,
    continuous: &ContinuousObservation,
) -> Result<(), SyncError> {
    conn.execute(
        MARKET_ELIGIBILITY_WRITE,
        named_params! {
            ":eligibility": continuous.eligibility.as_str(),
            ":finalized": continuous.observed_finalized,
            ":observed_at": continuous.observed_at_ms,
            ":market": market_id,
        },
    )?;
    Ok(())
}

fn column(field: &'static str, value: u64) -> Result<i64, SyncError> {
    i64::try_from(value).map_err(|_| SyncError::Unknown {
        field,
        value: value.to_string(),
    })
}
