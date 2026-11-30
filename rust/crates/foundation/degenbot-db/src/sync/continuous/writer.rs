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
use crate::sync::backfill::{market_scope, read_market_cursor, refresh_mirror_on, MarketCursor};
use crate::sync::continuous::{
    ContinuousDriver, DriverError, ObservationRound, RoundOutcome, StopOutcome,
};
use crate::sync::error::{ChunkRefusal, SyncError};
use crate::sync::fence::{FenceIdentity, ProjectionWriterGuard};
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{Lifecycle, Mode, StopReason};
use crate::sync::registry::{RunOutcome, RunRegistry, RunStart, StartedRun, StatusUpdate};

mod chunk;
mod startup;
#[cfg(test)]
mod tests;

pub(crate) use chunk::read_branch_cursor;
pub use chunk::{
    ContinuousChunkApply, ContinuousChunkTx, ContinuousCommittedChunk, ContinuousWriter,
};
pub use startup::{
    BaselineError, BaselineRefusal, CatchUpWriter, ResumeVerdict, StartupError, StartupObservation,
    StartupOutcome, StartupRefusal,
};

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
    /// The stop reason a caller records for a refusal that ends the run, when the
    /// refusal names one: a fence this writer no longer holds is
    /// [`StopReason::FenceCompromised`], which lands in [`Lifecycle::Failed`].
    #[must_use]
    pub const fn stop_reason(&self) -> Option<StopReason> {
        match self {
            Self::Sync(SyncError::FenceCompromised { .. }) => Some(StopReason::FenceCompromised),
            _ => None,
        }
    }
}

/// One Aave market's continuous run: the write handle, the held fence, the
/// admitted run, the authoritative cursor, and the lifecycle driver.
///
/// The handle is borrowed for the writer's whole lifetime and its lock is taken
/// only inside each synchronous window, so no caller spells a connection, a
/// lock, or a transaction beside this capability.
#[derive(Debug)]
pub struct StartingWriter<'db> {
    db: &'db AaveUpdaterDb<'db>,
    registry: RunRegistry,
    guard: ProjectionWriterGuard,
    projection: ProjectionId,
    market_id: i64,
    run: StartedRun,
    cursor: MarketCursor,
    driver: ContinuousDriver,
}

impl<'db> StartingWriter<'db> {
    /// Acquire one market's continuous run in one transaction: admit a run over
    /// the guard's single Aave market scope, read the authoritative market row,
    /// and refresh the run's mirrored cursor and continuous observation from it.
    ///
    /// A failed market read or mirror write rolls the new run record back, so
    /// acquisition never leaves an active `Starting` record behind. The guard is
    /// held for the writer's lifetime, so the fence it captured is still the fence
    /// every write reconciles against.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the guard does not hold exactly one Aave
    /// market scope, [`SyncError::Refused`] with [`ChunkRefusal::ModeMismatch`]
    /// for a request that is not continuous, any admission refusal the registry
    /// raises, or [`SyncError::Db`]/[`SyncError::Unknown`] when the market row
    /// cannot be read or its claim does not decode.
    pub fn acquire(
        db: &'db AaveUpdaterDb<'db>,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        let (projection, market_id) = market_scope(&guard)?;
        if request.mode != Mode::Continuous {
            return Err(SyncError::Refused {
                projection: projection.key(),
                refusal: ChunkRefusal::ModeMismatch,
            });
        }
        let now_ms = request.now_ms;
        let mut conn = db.lock();
        let transaction = conn.transaction()?;
        let run = registry.start_on(&transaction, &guard, request)?;
        let cursor = read_market_cursor(&transaction, &projection, market_id)?;
        refresh_mirror_on(&transaction, &run, &cursor, now_ms)?;
        transaction.commit()?;
        drop(conn);
        let driver = ContinuousDriver::new(run.run_id());
        Ok(Self {
            db,
            registry: registry.clone(),
            guard,
            projection,
            market_id,
            run,
            cursor,
            driver,
        })
    }

    /// The scope this writer holds.
    #[must_use]
    pub const fn projection(&self) -> &ProjectionId {
        &self.projection
    }

    /// The `aave_v3_markets.id` this writer projects.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The canonical database this writer holds a fence on.
    #[must_use]
    pub fn database(&self) -> &Path {
        self.guard.database()
    }

    /// The fence identity this writer holds for its scope.
    #[must_use]
    pub fn fence(&self) -> Option<FenceIdentity> {
        self.guard.fence(&self.projection)
    }

    /// The admitted run this writer's records belong to.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        &self.run
    }

    /// The authoritative cursor acquisition refreshed.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        &self.cursor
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
        let mut conn = self.db.lock();
        let transaction = conn.transaction()?;
        self.guard.reconcile()?;
        if let Some(stop) = outcome.stop() {
            RunRegistry::stop_with_status_on(
                &transaction,
                &self.run,
                &status,
                &outcome_of(stop),
                now_ms,
            )?;
        } else {
            RunRegistry::status_on(&transaction, &self.run, &status, now_ms)?;
        }
        transaction.commit()?;
        drop(conn);
        self.driver = driver;
        Ok(outcome)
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
        let mut conn = self.db.lock();
        let transaction = conn.transaction()?;
        self.guard.reconcile()?;
        RunRegistry::status_on(&transaction, &self.run, &StatusUpdate::default(), now_ms)?;
        transaction.commit()?;
        Ok(())
    }

    /// Request a stop. An ordinary reason enters `Stopping`, where no unit or
    /// round is admitted until [`Self::finish`] reaches the terminal state; a
    /// reason that terminates in [`Lifecycle::Failed`] lands there and is
    /// persisted at once.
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
        now_ms: i64,
    ) -> Result<RoundOutcome, WriterError> {
        let mut driver = self.driver.clone();
        let outcome = driver.request_stop(reason)?;
        let mut conn = self.db.lock();
        let transaction = conn.transaction()?;
        if outcome.is_terminal() {
            RunRegistry::stop_with_status_on(
                &transaction,
                &self.run,
                &StatusUpdate::default(),
                &RunOutcome {
                    reason,
                    last_error: None,
                },
                now_ms,
            )?;
        } else {
            self.guard.reconcile()?;
            let status = StatusUpdate {
                lifecycle: Some(Lifecycle::Stopping),
                ..StatusUpdate::default()
            };
            RunRegistry::status_on(&transaction, &self.run, &status, now_ms)?;
        }
        transaction.commit()?;
        drop(conn);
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
        let mut conn = self.db.lock();
        let transaction = conn.transaction()?;
        self.guard.reconcile()?;
        RunRegistry::stop_with_status_on(
            &transaction,
            &self.run,
            &StatusUpdate::default(),
            &outcome_of(stop),
            now_ms,
        )?;
        transaction.commit()?;
        drop(conn);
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
    i64::try_from(finalized).map_err(|_| SyncError::Unknown {
        field: "observed_finalized",
        value: finalized.to_string(),
    })
}

const fn outcome_of(stop: StopOutcome) -> RunOutcome {
    RunOutcome {
        reason: stop.reason(),
        last_error: None,
    }
}
