//! The continuous run's registry binding (ADR-112 D5/D6/D7).
//!
//! [`StartingWriter::acquire`] is one transaction over one Aave market: admit a
//! continuous run through the registry, read the authoritative `aave_v3_markets`
//! row, and refresh the run's mirrored cursor and continuous observation from it,
//! so no active `Starting` record is ever left behind by a half-finished
//! acquisition. The writer then owns the run for its whole life: the held fence,
//! the admitted [`StartedRun`], the authoritative [`MarketCursor`], and the
//! [`ContinuousDriver`] whose run identity is that record's.
//!
//! Every operation that moves the run follows one order — classify or refuse in
//! memory first, reconcile the held fence, write through the registry inside one
//! SQLite transaction, and only then adopt the moved driver. A driver refusal, a
//! fence the writer no longer holds, a superseded run, a lifecycle edge the
//! registry's machine refuses, and a failed write all leave the persisted record
//! and the in-memory driver exactly as they were.
//!
//! [`StartingWriter::start`] is the one operation that does not stay in this
//! phase: it consumes the startup classification into a [`ContinuousWriter`], a
//! [`CatchUpWriter`], or the terminal outcome a refusal recorded. The admission
//! below is the only way to obtain the phase it consumes.
//!
//! The observation round arrives already classified, so nothing here reaches the
//! chain: no RPC can run inside a transaction this writer opens, and the round's
//! supplied facts are the only chain evidence a write ever carries.

use std::path::Path;

use crate::aave_updater::AaveUpdaterDb;
use crate::read_session::Observation;
use crate::sync::continuous::catch_up::{MarketCursor, RunHolder};
use crate::sync::continuous::pressure::{CapPressure, EvidencePressure};
use crate::sync::continuous::prune::{prune_recovery_evidence, PruneOutcome};
use crate::sync::continuous::retained::{retained_evidence, RetainedEvidence};
use crate::sync::continuous::{
    ContinuousDriver, DriverError, EvidenceError, ObservationRound, RoundOutcome, StopOutcome,
};
use crate::sync::error::{ChunkRefusal, SyncError, SyncField};
use crate::sync::fence::{FenceIdentity, ProjectionWriterGuard};
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{Lifecycle, StopReason};
use crate::sync::registry::{RunOutcome, RunRegistry, RunStart, StartedRun, StatusUpdate};

mod chunk;
mod proof;
mod recovery;
mod startup;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use chunk::{
    ContinuousChunkApply, ContinuousChunkOutcome, ContinuousChunkTx, ContinuousCommittedChunk,
    ContinuousWriter,
};
pub use recovery::{ContinuousRecoveryApply, RecoveryError, RecoveryOutcome, RecoveryRefusal};
pub use startup::{
    BaselineError, BaselineRefusal, ResumeVerdict, StartupError, StartupObservation,
    StartupOutcome, StartupRefusal,
};

/// What one idle reap observed and what bounding the evidence left behind.
///
/// The report states the prune's own account — the recovery base it selected, the
/// rows it removed, the rows and storage that survive — so an operator can see
/// that finality advancing bounded the run without reading the evidence tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleReapReport {
    observed_head: i64,
    observed_finalized: u64,
    recovery_base: Option<u64>,
    removed_checkpoints: u64,
    removed_frames: u64,
    removed_deltas: u64,
    removed_creations: u64,
    retained: RetainedEvidence,
}

impl IdleReapReport {
    /// The head the reap's observation reported.
    #[must_use]
    pub const fn observed_head(self) -> i64 {
        self.observed_head
    }

    /// The finalized watermark that bounded the evidence.
    #[must_use]
    pub const fn observed_finalized(self) -> u64 {
        self.observed_finalized
    }

    /// The recovery base the reap retained: the newest checkpoint at or below the
    /// observed watermark, or `None` when the market retained no eligible base and
    /// nothing was pruned.
    #[must_use]
    pub const fn recovery_base(self) -> Option<u64> {
        self.recovery_base
    }

    /// The checkpoint rows the reap removed.
    #[must_use]
    pub const fn removed_checkpoints(self) -> u64 {
        self.removed_checkpoints
    }

    /// The frame rows the reap removed.
    #[must_use]
    pub const fn removed_frames(self) -> u64 {
        self.removed_frames
    }

    /// The delta rows the reap removed.
    #[must_use]
    pub const fn removed_deltas(self) -> u64 {
        self.removed_deltas
    }

    /// The identity-creation rows the reap removed.
    #[must_use]
    pub const fn removed_creations(self) -> u64 {
        self.removed_creations
    }

    /// Every recovery-evidence row the reap removed.
    #[must_use]
    pub const fn removed_rows(self) -> u64 {
        self.removed_checkpoints
            .saturating_add(self.removed_frames)
            .saturating_add(self.removed_deltas)
            .saturating_add(self.removed_creations)
    }

    /// The evidence the market retains after the reap.
    #[must_use]
    pub const fn retained(self) -> RetainedEvidence {
        self.retained
    }

    fn of(
        observation: Observation,
        finalized: u64,
        pruned: PruneOutcome,
        retained: RetainedEvidence,
    ) -> Self {
        let (recovery_base, removed_checkpoints, removed_frames, removed_deltas, removed_creations) =
            match pruned {
                PruneOutcome::NoEligibleBase => (None, 0, 0, 0, 0),
                PruneOutcome::Pruned(report) => (
                    Some(report.base().height()),
                    report.removed_checkpoints(),
                    report.removed_frames(),
                    report.removed_deltas(),
                    report.removed_creations(),
                ),
            };
        Self {
            observed_head: observation.chain_head(),
            observed_finalized: finalized,
            recovery_base,
            removed_checkpoints,
            removed_frames,
            removed_deltas,
            removed_creations,
            retained,
        }
    }
}

/// Why the continuous writer refused an operation.
#[derive(Debug, thiserror::Error)]
pub enum WriterError {
    /// The lifecycle machine refused the input, and nothing was written.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The run is terminal, so it takes no further round, heartbeat, or stop.
    #[error("the run is {lifecycle} and takes no further write")]
    Terminal {
        /// The terminal state that refused the write.
        lifecycle: Lifecycle,
    },
    /// The fence, registry, or database refused the write.
    #[error(transparent)]
    Sync(#[from] SyncError),
}

impl From<rusqlite::Error> for WriterError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sync(SyncError::from(error))
    }
}

impl WriterError {
    /// The stop reason a caller records for a refusal that ends the run: a fence
    /// this writer no longer holds is [`StopReason::FenceCompromised`], which
    /// lands in [`Lifecycle::Failed`].
    ///
    /// Delegates to the nested typed refusal — the driver's transition, the
    /// coordination substrate, the database underneath it — so a class never
    /// stops at this wrapper.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            Self::Driver(error) => error.stop_reason(),
            Self::Sync(error) => error.stop_reason(),
            Self::Terminal { .. } => StopReason::InternalFailure,
        }
    }

    /// The driver-refusal class this writer refusal carries, when it is one.
    #[must_use]
    pub const fn driver(&self) -> Option<&DriverError> {
        match self {
            Self::Driver(error) => Some(error),
            Self::Terminal { .. } | Self::Sync(_) => None,
        }
    }

    /// The chunk capability's typed refusal, when this writer refusal is one.
    #[must_use]
    pub const fn chunk_refusal(&self) -> Option<&crate::sync::error::ChunkRefusal> {
        match self {
            Self::Driver(DriverError::Transition(error)) | Self::Sync(error) => {
                error.chunk_refusal()
            }
            Self::Driver(
                DriverError::NotAcceptingRounds { .. } | DriverError::NotStopping { .. },
            )
            | Self::Terminal { .. } => None,
        }
    }
}

/// A writer operation that could not complete: the error, and the writer it left
/// holding the run's fence.
///
/// An operational failure — a read, a fence reconciliation, an eligibility or
/// registry write, or a terminal record write — leaves the persisted record where
/// it was, so returning the writer is what keeps a live run from being dropped
/// behind a free fence. A caller corrects the fault and retries the operation.
#[derive(Debug)]
pub struct WriterRefusal<W, E> {
    writer: Box<W>,
    error: E,
}

impl<W, E> WriterRefusal<W, E> {
    pub(crate) const fn new(writer: Box<W>, error: E) -> Self {
        Self { writer, error }
    }

    /// Why the operation could not complete.
    #[must_use]
    pub const fn error(&self) -> &E {
        &self.error
    }

    /// The writer that still holds the run's fence, usable for a corrected retry.
    #[must_use]
    pub fn writer(&self) -> &W {
        self.writer.as_ref()
    }

    /// The writer and the error, so a caller can retry or record a terminal
    /// outcome.
    #[must_use]
    pub fn into_parts(self) -> (W, E) {
        (*self.writer, self.error)
    }
}

/// One Aave market's continuous run: one run's holder, and the lifecycle driver
/// that moves it.
///
/// The handle is borrowed for the writer's whole lifetime and its lock is taken
/// only inside each synchronous window, so no caller spells a connection, a
/// lock, or a transaction beside this capability.
#[derive(Debug)]
pub struct StartingWriter<'db> {
    pub(super) holder: RunHolder<'db>,
    pub(super) driver: ContinuousDriver,
    /// The failure text the terminal outcome records: handed to
    /// [`Self::request_stop`] and written by whichever terminal door lands —
    /// the stop's own terminal write or [`Self::finish`]'s.
    terminal_error: Option<String>,
}

/// How an attempt to end a run ended.
///
/// One value states the three policies every caller had been spelling for itself:
/// `Recorded` is the propagate-as-success path, `Refused` is the log-or-propagate
/// path, and `AlreadyTerminal` is the write-nothing path a bounded budget's own
/// terminal write leaves behind.
#[derive(Debug)]
pub enum ClosedOutcome {
    /// The terminal outcome committed and the fence is released.
    Recorded(StopOutcome),
    /// The run already held a terminal lifecycle: its record states the outcome,
    /// so this door wrote nothing and nothing needed releasing.
    AlreadyTerminal {
        /// The terminal lifecycle the run held.
        held: Lifecycle,
    },
    /// The stop edge or the terminal write was refused; the fence is the caller's.
    Refused(WriterError),
}

impl ClosedOutcome {
    /// The committed stop, or the refusal that stands in its place.
    ///
    /// # Errors
    ///
    /// The writer's own refusal: a terminal record owes no stop to finish, and a
    /// refused stop or write hands its error back unchanged.
    pub fn into_stop(self) -> Result<StopOutcome, WriterError> {
        match self {
            Self::Recorded(stop) => Ok(stop),
            Self::AlreadyTerminal { held } => Err(WriterError::Driver(DriverError::NotStopping {
                lifecycle: held,
            })),
            Self::Refused(error) => Err(error),
        }
    }
}

/// The writer states that hold a run's fence and can close its terminal record.
pub trait ClosesRun: Sized {
    /// The lifecycle the run holds right now.
    fn held_lifecycle(&self) -> Lifecycle;

    /// Request the stop: an ordinary reason enters `Stopping`, where no unit or
    /// round is admitted until the finish; a failure-class reason lands terminal
    /// and is persisted at once.
    ///
    /// # Errors
    ///
    /// The writer's own `request_stop` refusals.
    fn stop_requested(
        &mut self,
        reason: StopReason,
        last_error: Option<String>,
        now_ms: i64,
    ) -> Result<RoundOutcome, WriterError>;

    /// Finish a requested stop: the terminal write, then the fence release.
    ///
    /// # Errors
    ///
    /// The writer's own `finish` refusals.
    fn finished(self, now_ms: i64) -> Result<StopOutcome, WriterError>;
}

/// End a run: one terminal record and one fence release, exactly once, whichever
/// door asked.
///
/// A run whose record already holds a terminal outcome writes nothing — that is
/// the fact `FollowEnd::Recorded` used to re-encode in the runner.
pub fn terminate<W: ClosesRun>(
    mut writer: W,
    reason: StopReason,
    last_error: Option<String>,
    now_ms: i64,
) -> ClosedOutcome {
    let held = writer.held_lifecycle();
    if held.is_terminal() {
        return ClosedOutcome::AlreadyTerminal { held };
    }
    match writer.stop_requested(reason, last_error, now_ms) {
        Ok(outcome) => match outcome.stop() {
            Some(stop) => ClosedOutcome::Recorded(stop),
            None => match writer.finished(now_ms) {
                Ok(stop) => ClosedOutcome::Recorded(stop),
                Err(refusal) => ClosedOutcome::Refused(refusal),
            },
        },
        Err(refusal) => ClosedOutcome::Refused(refusal),
    }
}

impl ClosesRun for StartingWriter<'_> {
    fn held_lifecycle(&self) -> Lifecycle {
        Self::held_lifecycle(self)
    }

    fn stop_requested(
        &mut self,
        reason: StopReason,
        last_error: Option<String>,
        now_ms: i64,
    ) -> Result<RoundOutcome, WriterError> {
        Self::request_stop(self, reason, last_error, now_ms)
    }

    fn finished(self, now_ms: i64) -> Result<StopOutcome, WriterError> {
        Self::finish(self, now_ms)
    }
}

impl<'db> StartingWriter<'db> {
    /// The lifecycle the run holds right now.
    #[must_use]
    pub fn held_lifecycle(&self) -> Lifecycle {
        self.driver.lifecycle()
    }

    /// Acquire one market's continuous run: a run admitted by one transaction
    /// over the guard's single Aave market scope, with a driver whose run
    /// identity is that record's.
    ///
    /// # Errors
    ///
    /// [`RunHolder::admit`]'s refusals.
    pub fn acquire(
        db: &'db AaveUpdaterDb<'db>,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        let holder = RunHolder::admit(db, registry, guard, request)?;
        let driver = ContinuousDriver::new(holder.run.run_id());
        Ok(Self {
            holder,
            driver,
            terminal_error: None,
        })
    }

    /// The scope this writer holds.
    #[must_use]
    pub const fn projection(&self) -> &ProjectionId {
        &self.holder.projection
    }

    /// The `aave_v3_markets.id` this writer projects.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.holder.market_id
    }

    /// The canonical database this writer holds a fence on.
    #[must_use]
    pub fn database(&self) -> &Path {
        self.holder.guard.database()
    }

    /// The fence identity this writer holds for its scope.
    #[must_use]
    pub fn fence(&self) -> Option<FenceIdentity> {
        self.holder.guard.fence(&self.holder.projection)
    }

    /// The admitted run this writer's records belong to.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        &self.holder.run
    }

    /// The authoritative cursor acquisition refreshed.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        &self.holder.cursor
    }

    /// The lifecycle driver this writer moves.
    #[must_use]
    pub const fn driver(&self) -> &ContinuousDriver {
        &self.driver
    }

    /// Apply one completed observation round and persist what it decided.
    ///
    /// The round is applied to a clone of the driver, the held fence is
    /// reconciled, and the round's lifecycle — with the canonical observation's
    /// head and finalized watermark — is written inside one transaction. The
    /// in-memory driver is adopted only after that transaction commits.
    ///
    /// # Errors
    ///
    /// [`WriterError::Driver`] when the driver refuses the round,
    /// [`WriterError::Sync`] carrying [`SyncError::FenceCompromised`] when the
    /// held fence was replaced or removed, [`SyncError::StaleWriter`] when a
    /// successor superseded the run, [`SyncError::Transition`] when the
    /// registry's machine refuses the edge, [`SyncError::Unknown`] when the
    /// watermark is not a column, or [`SyncError::Db`] when the write fails.
    pub fn advance(
        &mut self,
        round: ObservationRound,
        now_ms: i64,
    ) -> Result<RoundOutcome, WriterError> {
        let held = self.driver.lifecycle();
        let mut driver = self.driver.clone();
        let outcome = driver.advance(round)?;
        let status = round_status(outcome, round, held)?;
        let stop = outcome.stop();
        self.holder.fenced_status(|transaction| match stop {
            Some(stop) => RunRegistry::stop_with_status_on(
                transaction,
                &self.holder.run,
                &status,
                &outcome_of(stop, self.terminal_error.clone()),
                now_ms,
            ),
            None => RunRegistry::status_on(transaction, &self.holder.run, &status, now_ms),
        })?;
        self.driver = driver;
        Ok(outcome)
    }

    /// Bound this run's recovery evidence by the finalized watermark a completed
    /// observation reports, without moving a block: one fenced transaction that
    /// prunes to the recovery base, measures the evidence that survives, and
    /// writes the run's observation, watermark, evidence usage, and heartbeat
    /// together.
    ///
    /// The reap writes no frame, delta, checkpoint, branch cursor, or numeric
    /// mirror, and takes no RPC: the observation is the caller's validated
    /// evidence. It is admitted exactly where a unit is (`CatchingUp`,
    /// `Following`, `Recovering`) plus `Paused`, so a caught-up or paused run
    /// bounds its evidence as finality advances; `Starting` and `Stopping` admit no
    /// reap, and it moves no lifecycle — a paused run stays paused.
    ///
    /// # Errors
    ///
    /// [`WriterError::Terminal`] for a run that has already stopped,
    /// [`WriterError::Sync`] carrying [`SyncError::Refused`] with
    /// [`ChunkRefusal::Dormant`] for a `Starting` or `Stopping` run (which takes no
    /// reap and no write), [`SyncError::Evidence`] when the observation states no
    /// finalized watermark, [`SyncError::RecoveryEvidence`] when the retained
    /// evidence does not prove the branch — in which case nothing was pruned — and
    /// the fence, supersession, and database refusals [`Self::advance`] reports.
    pub fn reap_idle(
        &mut self,
        observation: Observation,
        now_ms: i64,
    ) -> Result<IdleReapReport, WriterError> {
        if self.driver.is_terminal() {
            return Err(WriterError::Terminal {
                lifecycle: self.driver.lifecycle(),
            });
        }
        let lifecycle = self.driver.lifecycle();
        if !self.driver.admits_unit() && lifecycle != Lifecycle::Paused {
            return Err(WriterError::Sync(SyncError::Refused {
                projection: self.projection().key(),
                refusal: ChunkRefusal::Dormant { lifecycle },
            }));
        }
        let Some(finalized) = observation.finalized() else {
            return Err(WriterError::Sync(SyncError::Evidence(
                EvidenceError::NotFinalized,
            )));
        };
        let observed_finalized = observed_column(finalized)?;
        let market_id = self.holder.market_id;
        Ok(self.holder.fenced_status(|transaction| {
            let pruned = prune_recovery_evidence(transaction, market_id, finalized)
                .map_err(SyncError::from)?;
            let retained = retained_evidence(transaction, market_id).map_err(SyncError::from)?;
            let status = StatusUpdate {
                observed_head: Some(observation.chain_head()),
                observed_finalized: Some(observed_finalized),
                evidence: Some(retained.usage()),
                ..StatusUpdate::default()
            };
            RunRegistry::status_on(transaction, &self.holder.run, &status, now_ms)?;
            Ok(IdleReapReport::of(observation, finalized, pruned, retained))
        })?)
    }

    /// Record evidence-cap pressure on a run that stays alive: one fenced status
    /// transaction that measures the evidence the market currently retains and
    /// writes the run's observation, watermark, retained usage, and heartbeat
    /// beside the `Paused` lifecycle.
    ///
    /// Nothing moves but the run record: the candidate the pressure names was
    /// never applied, so no frame, delta, checkpoint, branch cursor, or numeric
    /// mirror is written, and the call takes no RPC — the observation and the
    /// pressure are the caller's validated facts. The run keeps its fence and
    /// admits no unit until a fresh canonical round resumes it, so cap pressure is
    /// never a terminal outcome and never a [`crate::sync::lifecycle::StopReason`].
    ///
    /// The retained usage this call records is measured here, after the candidate
    /// is gone: the bytes an operator reads are the ones the market actually
    /// holds, not the projection that crossed the bound.
    ///
    /// A capped chunk takes the same write from inside its own rollback, so the
    /// pre-candidate block cap is the only caller that needs this door: a
    /// candidate the commit refused is already `Paused` when its commit returns.
    ///
    /// # Errors
    ///
    /// [`WriterError::Terminal`] for a run that has already stopped,
    /// [`WriterError::Sync`] carrying [`SyncError::Refused`] with
    /// [`ChunkRefusal::Dormant`] for a `Stopping` run — which records only its
    /// requested terminal outcome — [`SyncError::Evidence`] when the pressure's
    /// observation states no finalized watermark, and the fence, supersession, and
    /// database refusals [`Self::advance`] reports.
    pub fn pause(
        &mut self,
        pressure: CapPressure,
        now_ms: i64,
    ) -> Result<EvidencePressure, WriterError> {
        if self.driver.is_terminal() {
            return Err(WriterError::Terminal {
                lifecycle: self.driver.lifecycle(),
            });
        }
        let lifecycle = self.driver.lifecycle();
        if lifecycle == Lifecycle::Stopping {
            return Err(WriterError::Sync(SyncError::Refused {
                projection: self.projection().key(),
                refusal: ChunkRefusal::Dormant { lifecycle },
            }));
        }
        let (paused, measured) = self.pause_record(pressure, now_ms)?;
        self.driver = paused;
        Ok(measured)
    }

    /// The pause write itself: move a clone of the driver to `Paused`, measure the
    /// evidence the market still retains in one fenced status transaction, and
    /// hand the moved driver back beside the measured pressure.
    ///
    /// This is the one implementation of the pause, and it is a write a caller
    /// composes into its own window: [`Self::pause`] opens that window with its
    /// own transaction, and a capped chunk commit takes it from inside its own
    /// rollback so the run is `Paused` before the commit reports the pressure.
    /// Nothing is adopted until the caller's window commits, and the caller owns
    /// that window's error.
    ///
    /// # Errors
    ///
    /// [`SyncError::Evidence`] when the pressure's observation states no finalized
    /// watermark, [`SyncError::Transition`] when the machine admits no edge to
    /// [`Lifecycle::Paused`] from the lifecycle the run is in, and the fence,
    /// supersession, transition, and database refusals [`Self::advance`] reports.
    pub(super) fn pause_record(
        &self,
        pressure: CapPressure,
        now_ms: i64,
    ) -> Result<(ContinuousDriver, EvidencePressure), SyncError> {
        let observation = pressure.observation();
        let Some(finalized) = observation.finalized() else {
            return Err(SyncError::Evidence(EvidenceError::NotFinalized));
        };
        let observed_finalized = observed_column(finalized)?;
        let lifecycle = self.driver.lifecycle();
        let mut driver = self.driver.clone();
        driver.pause_unit()?;
        let market_id = self.holder.market_id;
        let measured = self.holder.fenced_status(|transaction| {
            let retained = retained_evidence(transaction, market_id).map_err(SyncError::from)?;
            let status = StatusUpdate {
                lifecycle: (lifecycle != Lifecycle::Paused).then_some(Lifecycle::Paused),
                observed_head: Some(observation.chain_head()),
                observed_finalized: Some(observed_finalized),
                evidence: Some(retained.usage()),
                ..StatusUpdate::default()
            };
            RunRegistry::status_on(transaction, &self.holder.run, &status, now_ms)?;
            Ok(pressure.measured(retained))
        })?;
        Ok((driver, measured))
    }

    /// Heartbeat the run without moving its lifecycle or its cursor: the idle
    /// keep-alive, under the same fence and run-identity compare-and-swap every
    /// other write reconciles.
    ///
    /// # Errors
    ///
    /// [`WriterError::Terminal`] for a run that has already stopped, and the
    /// fence, supersession, and database refusals [`Self::advance`] reports.
    pub fn heartbeat(&self, now_ms: i64) -> Result<(), WriterError> {
        if self.driver.is_terminal() {
            return Err(WriterError::Terminal {
                lifecycle: self.driver.lifecycle(),
            });
        }
        self.holder.fenced_status(|transaction| {
            RunRegistry::status_on(
                transaction,
                &self.holder.run,
                &StatusUpdate::default(),
                now_ms,
            )
        })?;
        Ok(())
    }

    /// Request a stop. An ordinary reason enters `Stopping`, where no unit or
    /// round is admitted until [`Self::finish`] reaches the terminal state; a
    /// reason that terminates in [`Lifecycle::Failed`] lands there and is
    /// persisted at once. The `last_error` is the failure text the terminal
    /// outcome records, whichever door writes it: this stop's own terminal
    /// write, or [`Self::finish`]'s for a stop that lands later.
    ///
    /// The failure outcome is written without reconciling the fence on purpose:
    /// a fence that is already gone is exactly the condition that reason reports,
    /// and the record of it is what the operator's guarded clear acknowledges. No
    /// later write of this writer silently adopts a replacement inode.
    ///
    /// # Errors
    ///
    /// [`WriterError::Driver`] when the machine admits no stop edge from the
    /// current lifecycle, and the fence, supersession, transition, and database
    /// refusals [`Self::advance`] reports.
    pub fn request_stop(
        &mut self,
        reason: StopReason,
        last_error: Option<String>,
        now_ms: i64,
    ) -> Result<RoundOutcome, WriterError> {
        let mut driver = self.driver.clone();
        let outcome = driver.request_stop(reason)?;
        if outcome.is_terminal() {
            self.holder.transaction(|transaction| {
                RunRegistry::stop_with_status_on(
                    transaction,
                    &self.holder.run,
                    &StatusUpdate::default(),
                    &RunOutcome { reason, last_error },
                    now_ms,
                )
            })?;
        } else {
            self.terminal_error = last_error;
            self.holder.fenced_status(|transaction| {
                let status = StatusUpdate {
                    lifecycle: Some(Lifecycle::Stopping),
                    ..StatusUpdate::default()
                };
                RunRegistry::status_on(transaction, &self.holder.run, &status, now_ms)
            })?;
        }
        self.driver = driver;
        Ok(outcome)
    }

    /// Finish a requested stop at the current unit's atomic boundary: persist the
    /// pending reason as the run's terminal outcome, then release the fence by
    /// consuming the writer.
    ///
    /// # Errors
    ///
    /// [`WriterError::Driver`] when no stop was requested,
    /// [`SyncError::StaleWriter`] when a successor superseded the run — which
    /// writes nothing, because the successor's record is authoritative — and the
    /// fence and database refusals [`Self::advance`] reports.
    pub fn finish(mut self, now_ms: i64) -> Result<StopOutcome, WriterError> {
        self.finish_driver(now_ms)
    }

    /// The recoverable [`Self::finish`]: the same terminal write, with the writer
    /// and its error handed back when it fails, so a caller composing a refusal
    /// keeps a still-fenced run to correct or retry.
    ///
    /// The in-memory driver is restored to the state it held before the attempt,
    /// so a failed terminal write moves neither the persisted record nor the
    /// machine: the fence is released only after a committed outcome.
    ///
    /// # Errors
    ///
    /// The same refusals [`Self::finish`] reports, paired with the writer they
    /// left usable: [`WriterError::Driver`] when no stop was requested, and the
    /// fence, supersession, and database refusals of a terminal write.
    #[expect(clippy::result_large_err)]
    pub fn try_finish(mut self, now_ms: i64) -> Result<StopOutcome, StartupRefusal<'db>> {
        let before = self.driver.clone();
        match self.finish_driver(now_ms) {
            Ok(stop) => Ok(stop),
            Err(error) => {
                self.driver = before;
                Err(StartupRefusal::new(Box::new(self), error))
            }
        }
    }

    fn finish_driver(&mut self, now_ms: i64) -> Result<StopOutcome, WriterError> {
        let stop = self.driver.finish()?;
        self.holder.fenced_status(|transaction| {
            RunRegistry::stop_with_status_on(
                transaction,
                &self.holder.run,
                &StatusUpdate::default(),
                &outcome_of(stop, self.terminal_error.clone()),
                now_ms,
            )
        })?;
        Ok(stop)
    }
}

/// The status one round writes.
///
/// A terminal round persists its lifecycle through the outcome rather than as a
/// status edge: the machine's last edge (`Stopping` to `Stopped`) is the
/// driver's to take, and the record write beside it is the terminal door. A
/// round that confirms the lifecycle the run already `held` writes no edge
/// either: the registry's machine has none from a state to itself, and the
/// confirmation is exactly the heartbeat the write already carries.
fn round_status(
    outcome: RoundOutcome,
    round: ObservationRound,
    held: Lifecycle,
) -> Result<StatusUpdate, SyncError> {
    let next = (!outcome.is_terminal()).then(|| outcome.lifecycle());
    let mut status = StatusUpdate {
        lifecycle: next.filter(|lifecycle| *lifecycle != held),
        ..StatusUpdate::default()
    };
    if let ObservationRound::Canonical(canonical) = round {
        status.observed_head = Some(canonical.chain_head());
        status.observed_finalized = Some(observed_column(canonical.observed_finalized())?);
    }
    Ok(status)
}

fn observed_column(finalized: u64) -> Result<i64, SyncError> {
    crate::integer_column::integer_column(finalized).map_err(|_| SyncError::Unknown {
        field: SyncField::ObservedFinalized,
        value: finalized.to_string(),
    })
}

fn outcome_of(stop: StopOutcome, last_error: Option<String>) -> RunOutcome {
    RunOutcome {
        reason: stop.reason(),
        last_error,
    }
}
