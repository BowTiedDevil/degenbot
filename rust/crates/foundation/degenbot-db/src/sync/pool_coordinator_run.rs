//! The coordinator's single-writer run capability: one sorted multi-scope
//! projection guard plus one admitted run record through the existing
//! fence/registry machinery (ADR-112 D9/D10, ADR-119 U7).
//!
//! It is the coordinator's chunk-transaction capability: that capability owns
//! the forward chunk's exchange marker/origin mirror, while the coordinator
//! keeps per-pool cursors authoritative and only needs exclusion, run lifecycle
//! evidence, and fence reconciliation across its own atomic commits.

use std::path::Path;

use crate::pool_updater::PoolUpdaterDb;
use crate::sync::error::SyncError;
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::registry::{
    RunOutcome, RunRecord, RunRegistry, RunStart, StartedRun, StatusUpdate,
};
use crate::sync::tx;
use crate::DbError;

/// One coordinator run holding the selected exchanges' exclusive projection
/// fences and its admitted run record(s).
///
/// The guard and records are the existing registry machinery, not a parallel
/// lock: acquisition is `ProjectionWriterGuard::acquire` (sorted scope order)
/// followed by `RunRegistry::start_on` in one transaction. Dropping the
/// capability without `stop` releases the fences while leaving the active
/// record as crash evidence; a later acquisition with the same intact fence
/// supersedes it, while a lost or replaced fence is refused.
#[derive(Debug)]
pub struct PoolCoordinatorRun<'db> {
    db: &'db PoolUpdaterDb<'db>,
    guard: ProjectionWriterGuard,
    run: StartedRun,
    stopped: bool,
}

impl<'db> PoolCoordinatorRun<'db> {
    /// Acquire the sorted projection fences for `projections` and admit one run
    /// spanning every selected scope before any RPC or projection write.
    ///
    /// # Errors
    ///
    /// The fence/registry refusals of `ProjectionWriterGuard::acquire` and
    /// `RunRegistry::start_on` (held market, missing fence, clear required,
    /// pending operator action, or a database failure), plus a file-backed
    /// database refusal for an in-memory handle.
    pub fn acquire(
        db: &'db PoolUpdaterDb<'db>,
        projections: &[ProjectionId],
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        let database = database_path(db)?;
        let registry = RunRegistry::new(database)?;
        let guard = ProjectionWriterGuard::acquire(database, projections)?;
        let mut conn = db.lock();
        let transaction = tx::write(&mut conn)?;
        let run = registry.start_on(&transaction, &guard, request)?;
        guard.reconcile()?;
        transaction.commit()?;
        Ok(Self {
            db,
            guard,
            run,
            stopped: false,
        })
    }

    /// The run identity shared by every held scope's record.
    #[must_use]
    pub const fn run_id(&self) -> crate::sync::RunId {
        self.run.run_id()
    }

    /// The writer epoch shared by every held scope's record.
    #[must_use]
    pub const fn writer_epoch(&self) -> crate::sync::WriterEpoch {
        self.run.writer_epoch()
    }

    /// The records admitted for this run (one per held scope, in guard order).
    #[must_use]
    pub fn records(&self) -> &[RunRecord] {
        self.run.records()
    }

    /// The held projections in deterministic acquisition order.
    #[must_use]
    pub fn projections(&self) -> Vec<ProjectionId> {
        self.guard
            .scopes()
            .iter()
            .map(|scope| scope.projection.clone())
            .collect()
    }

    /// The held fence lock paths in sorted acquisition order.
    #[must_use]
    pub fn lock_paths(&self) -> Vec<std::path::PathBuf> {
        self.guard.lock_paths()
    }

    /// Reconcile every held fence against the device+inode captured at
    /// acquisition. Coordinator atomic commits call this before and after
    /// their relational work so a replaced or removed fence refuses the commit
    /// instead of adopting it silently.
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when a held fence is missing or names a
    /// different inode, or [`SyncError::Db`] when a fence cannot be stat'd.
    pub fn reconcile_guard(&self) -> Result<(), SyncError> {
        self.guard.reconcile()
    }

    /// Record one status update on every scoped record: heartbeat, lifecycle,
    /// observed head/finalized, error text, or evidence checkpoint. The update
    /// and the fence reconciliation share one compare-and-swapped transaction.
    ///
    /// # Errors
    ///
    /// A lost fence, a superseded writer, a missing record, a refused lifecycle
    /// edge, or a database failure; nothing is written on refusal.
    pub fn record_status(
        &mut self,
        update: &StatusUpdate,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        self.guard.reconcile()?;
        let mut conn = self.db.lock();
        let transaction = tx::write(&mut conn)?;
        let records = RunRegistry::status_on(&transaction, &self.run, update, now_ms)?;
        self.guard.reconcile()?;
        transaction.commit()?;
        Ok(records)
    }

    /// Record one status update on a single held projection's record, leaving
    /// the other scopes' lifecycle/evidence untouched (only their heartbeat
    /// advances). Chain-level Forever uses this so each exchange reports its
    /// own idle/catching-up evidence.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when `projection` is not held by this run,
    /// plus the same fence/record/lifecycle refusals as [`Self::record_status`].
    pub fn record_scope_status(
        &mut self,
        projection: &ProjectionId,
        update: &StatusUpdate,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        let target = projection.key();
        if !self
            .run
            .records()
            .iter()
            .any(|record| record.projection == target)
        {
            return Err(SyncError::ScopeShape {
                scopes: vec![target],
            });
        }
        let updates: Vec<(String, StatusUpdate)> = self
            .run
            .records()
            .iter()
            .map(|record| {
                let status = if record.projection == target {
                    update.clone()
                } else {
                    StatusUpdate::default()
                };
                (record.projection.clone(), status)
            })
            .collect();
        self.guard.reconcile()?;
        let mut conn = self.db.lock();
        let transaction = tx::write(&mut conn)?;
        let records = RunRegistry::scope_status_on(&transaction, &self.run, &updates, now_ms)?;
        self.guard.reconcile()?;
        transaction.commit()?;
        Ok(records)
    }

    /// Heartbeat every scoped record without changing its cursor/lifecycle.
    ///
    /// # Errors
    ///
    /// Same as [`Self::record_status`].
    pub fn heartbeat(&mut self, now_ms: i64) -> Result<Vec<RunRecord>, SyncError> {
        self.record_status(&StatusUpdate::default(), now_ms)
    }

    /// Record the run's terminal outcome on every scoped record while the
    /// fences are still held, then release them when the capability drops.
    ///
    /// # Errors
    ///
    /// A lost fence, a superseded writer, a missing record, a refused terminal
    /// transition, or a database failure; nothing is written on refusal.
    #[expect(clippy::needless_pass_by_value)]
    pub fn stop(&mut self, outcome: RunOutcome, now_ms: i64) -> Result<Vec<RunRecord>, SyncError> {
        let mut conn = self.db.lock();
        let transaction = tx::write(&mut conn)?;
        let records = RunRegistry::stop_with_status_on(
            &transaction,
            &self.run,
            &StatusUpdate::default(),
            &outcome,
            now_ms,
        )?;
        transaction.commit()?;
        self.stopped = true;
        Ok(records)
    }

    /// Whether this capability recorded its terminal outcome.
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }
}

fn database_path<'db>(db: &'db PoolUpdaterDb<'db>) -> Result<&'db Path, SyncError> {
    db.main_database_file().ok_or_else(|| {
        SyncError::Db(DbError::Decode(
            "a coordinator run needs a file-backed database: its fences name a path".to_string(),
        ))
    })
}
