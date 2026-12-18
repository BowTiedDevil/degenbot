use std::path::{Path, PathBuf};

use rusqlite::{named_params, Connection, OptionalExtension};

#[cfg(any(test, feature = "writer", feature = "sql-ledger"))]
use crate::maintenance::MaintenanceGuard;
use crate::schema::table;
use crate::sync::error::{CursorClaim, SyncError, SyncField};
use crate::sync::fence::{
    FenceIdentity, FenceProbe, PreviewGuard, ProjectionScope, ProjectionWriterGuard,
};
use crate::sync::identity::{ProjectionFamily, ProjectionId, RunId, WriterEpoch};
use crate::sync::lifecycle::{
    ContinuousEligibility, CursorOrigin, DeclaredClear, Health, Lifecycle, Machine, Mode,
    PendingAction, RecordOrigin, RecordedMode, StopReason, TerminalDisposition,
};
use crate::sync::tx;
#[cfg(any(test, feature = "writer"))]
use crate::{connection::DegenbotDb, error::DbError};

/// A heartbeat older than this reports `Stale` health. The interval is an
/// operator-tunable default, not an ADR invariant (ADR-112 D7).
pub const HEARTBEAT_STALE_MS: i64 = 30_000;

/// How far the cursor may trail the caller's head and still count as `Live`.
pub const LAG_THRESHOLD_BLOCKS: i64 = 2;

/// The lifecycle a committed cursor `lag` blocks behind the head it observed
/// places the run in (ADR-112 D7): within [`LAG_THRESHOLD_BLOCKS`] of that head is
/// [`Lifecycle::Following`], and anything further behind is
/// [`Lifecycle::CatchingUp`]. A run's placement is its position relative to the
/// head it observed, never the command it was given.
#[must_use]
pub const fn lifecycle_at_lag(lag: i64) -> Lifecycle {
    if lag > LAG_THRESHOLD_BLOCKS {
        Lifecycle::CatchingUp
    } else {
        Lifecycle::Following
    }
}

const REGISTRY_COLUMNS: &str = "projection_key, database_identity, run_id, writer_epoch, \
process_id, mode, fence_device, fence_inode, lifecycle, stop_reason, cursor, cursor_hash, \
cursor_origin, observed_head, observed_finalized, heartbeat_at_ms, started_at_ms, stopped_at_ms, \
evidence_rows, evidence_bytes, checkpoint_identity, continuous_eligibility, \
continuous_observed_finalized, continuous_observed_at_ms, last_error, disposition, record_origin, \
predecessor_run_id, superseded_origin, record_version, clear_ack_at_ms, clear_ack_reason, \
clear_ack_record_version, clear_ack_predecessor_run_id, clear_ack_record_origin, \
refused_target_spec, refused_family";

/// The recovery evidence one run has written: row and byte counts plus the
/// latest checkpoint identity, mirrored for status and never authoritative.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvidenceUsage {
    /// Evidence rows written by this run.
    pub rows: Option<i64>,
    /// Evidence bytes written by this run.
    pub bytes: Option<i64>,
    /// The latest checkpoint identity this run wrote.
    pub checkpoint: Option<String>,
}

/// Continuous eligibility and the finalized observation that produced it.
/// Projection-persistent beside the Aave cursor, not run-owned (ADR-112 D8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuousObservation {
    /// Whether continuous resume is possible.
    pub eligibility: ContinuousEligibility,
    /// The finalized watermark the evaluation observed.
    pub observed_finalized: Option<i64>,
    /// When that observation was taken.
    pub observed_at_ms: Option<i64>,
}

impl Default for ContinuousObservation {
    fn default() -> Self {
        Self {
            eligibility: ContinuousEligibility::NotEvaluated,
            observed_finalized: None,
            observed_at_ms: None,
        }
    }
}

/// The acknowledgement a guarded clear wrote, valid only for the
/// `record_version` it pins (ADR-112 D10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearAck {
    /// When the clear ran.
    pub cleared_at_ms: i64,
    /// Why the operator cleared the record.
    pub reason: String,
    /// The record version this acknowledgement pins.
    pub record_version: i64,
    /// The run identity the acknowledgement names.
    pub predecessor_run_id: Option<u64>,
    /// The origin of the record that was acknowledged.
    pub record_origin: RecordOrigin,
}

/// One acknowledged updater record: the clearance a guarded clear wrote, the
/// projection it cleared, and the fence it validated, recreated, or re-recorded.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterClear {
    projection: ProjectionId,
    acknowledgement: ClearAck,
    fence: FenceIdentity,
}

#[cfg(any(test, feature = "writer"))]
impl UpdaterClear {
    /// The projection whose record was acknowledged.
    #[must_use]
    pub const fn projection(&self) -> &ProjectionId {
        &self.projection
    }

    /// The stored acknowledgement: the `record_version` it pins, the reason, the
    /// predecessor identity, and the origin of the record it cleared.
    #[must_use]
    pub const fn acknowledgement(&self) -> &ClearAck {
        &self.acknowledgement
    }

    /// The fence identity the clear reconciled.
    #[must_use]
    pub const fn fence(&self) -> FenceIdentity {
        self.fence
    }
}

/// Why a guarded clear was refused, by the authority that refused it.
///
/// A clear reaches two: the database's — the exclusive maintenance fence and the
/// write open — and the registry's own records — the read and the
/// compare-and-swap acknowledgement. Keeping them apart is what lets a caller
/// report a held fence as a database refusal and a moved record as a
/// coordination refusal: they are different operator verdicts, and a clear's
/// failure must not change family because it was reached through this operation
/// rather than stage by stage.
#[cfg(any(test, feature = "writer"))]
#[derive(Debug, thiserror::Error)]
pub enum UpdaterClearError {
    /// Another holder has the maintenance fence, or the write open refused.
    #[error(transparent)]
    Database(#[from] DbError),
    /// The record's own read or acknowledgement refused.
    #[error(transparent)]
    Coordination(#[from] SyncError),
}

/// The request a record was admitted under. A record whose disposition is
/// `OperatorActionRequired` names the refused request here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedRequest {
    /// The raw target the request named.
    pub target_spec: String,
    /// The command family the request named.
    pub family: String,
}

/// One current run record for one projection scope (ADR-112 D6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    /// The projection key this record belongs to.
    pub projection: String,
    /// The canonical database identity the record was written against.
    pub database_identity: String,
    /// The run identity; absent on a diagnostic.
    pub run_id: Option<RunId>,
    /// The writer epoch; absent on a diagnostic.
    pub writer_epoch: Option<WriterEpoch>,
    /// The writing process; absent on a diagnostic.
    pub process_id: Option<u32>,
    /// The mode the row stores, exactly as it spells it: a runnable one, or a
    /// pre-cutover value kept as a historical rendering. Absent on a diagnostic.
    pub mode: Option<RecordedMode>,
    /// The fence device+inode captured at acquisition.
    pub fence: Option<FenceIdentity>,
    /// Where the run is in its lifecycle.
    pub lifecycle: Lifecycle,
    /// Why the run stopped, once it has.
    pub stop_reason: Option<StopReason>,
    /// The mirrored numeric cursor; the projection rows stay authoritative.
    pub cursor: Option<i64>,
    /// The mirrored terminal resume anchor or continuous branch hash.
    pub cursor_hash: Option<String>,
    /// The mirrored completeness claim.
    pub cursor_origin: Option<CursorOrigin>,
    /// The head the writer last observed.
    pub observed_head: Option<i64>,
    /// The finalized watermark the writer last observed.
    pub observed_finalized: Option<i64>,
    /// When the writer last heartbeated.
    pub heartbeat_at_ms: Option<i64>,
    /// When the run started.
    pub started_at_ms: Option<i64>,
    /// When the run stopped.
    pub stopped_at_ms: Option<i64>,
    /// The recovery evidence this run wrote.
    pub evidence: EvidenceUsage,
    /// Continuous eligibility and its observation.
    pub continuous: ContinuousObservation,
    /// The last error the run reported.
    pub last_error: Option<String>,
    /// The supervisor consequence of the record's outcome.
    pub disposition: TerminalDisposition,
    /// Whether a run or a run-less diagnostic wrote this record.
    pub origin: RecordOrigin,
    /// The latest run-owned predecessor this record superseded.
    pub predecessor_run_id: Option<RunId>,
    /// The origin of the immediately superseded record.
    pub superseded_origin: Option<RecordOrigin>,
    /// Monotonic per projection; every record write increments it.
    pub record_version: i64,
    /// The acknowledgement of an intervention, valid only for its pinned
    /// version.
    pub clear_ack: Option<ClearAck>,
    /// The request this record was admitted under.
    pub refused: Option<RefusedRequest>,
}

impl RunRecord {
    /// Whether the record describes a run that has not reached a terminal
    /// lifecycle. A diagnostic is never active: it never held a fence.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.origin == RecordOrigin::RunOwned && !self.lifecycle.is_terminal()
    }

    /// The administrative clear this record declares, named by the family its
    /// projection key belongs to: a reset is one door per family, so a blocked
    /// pool exchange names the pool door and a blocked market names the aave one.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the record's projection key names no family.
    pub fn declared_clear(&self) -> Result<DeclaredClear, SyncError> {
        let family = ProjectionFamily::parse(&self.projection)?;
        Ok(self
            .stop_reason
            .map_or(DeclaredClear::ClearUpdater, |stop| {
                stop.declared_clear(family)
            }))
    }

    /// The stored mode no run this binary admits can advance under, unless an
    /// operator's acknowledgement pinned to the record's current version declared
    /// the dead record cleared. This is the run boundary's question; the record's
    /// own read never asks it.
    #[must_use]
    pub(crate) fn refused_run_mode(&self) -> Option<&str> {
        let stored = self.mode.as_ref().and_then(RecordedMode::historical)?;
        let acknowledged = self
            .clear_ack
            .as_ref()
            .is_some_and(|ack| ack.record_version == self.record_version);
        if acknowledged {
            None
        } else {
            Some(stored)
        }
    }

    /// Whether automatic restart is admitted: an `InterventionRequired` record
    /// needs an acknowledgement pinned to its current version.
    #[must_use]
    pub fn clear_satisfied(&self) -> bool {
        self.disposition != TerminalDisposition::InterventionRequired
            || self
                .clear_ack
                .as_ref()
                .is_some_and(|ack| ack.record_version == self.record_version)
    }

    /// The reader-time health of this record's run (ADR-112 D7).
    #[must_use]
    pub fn health(&self, probe: FenceProbe, observed_head: Option<i64>, now_ms: i64) -> Health {
        if !self.is_active() {
            return Health::NotApplicable;
        }
        let (identity, held) = match probe {
            FenceProbe::Missing => return Health::Compromised,
            FenceProbe::Free(identity) => (identity, false),
            FenceProbe::Held(identity) => (identity, true),
        };
        let Some(recorded) = self.fence else {
            return Health::Compromised;
        };
        if recorded != identity {
            return Health::Compromised;
        }
        if !held {
            return Health::Stale;
        }
        let Some(heartbeat) = self.heartbeat_at_ms else {
            return Health::Stale;
        };
        if now_ms - heartbeat > HEARTBEAT_STALE_MS {
            return Health::Stale;
        }
        match (self.cursor, observed_head) {
            (Some(cursor), Some(known_head)) if known_head - cursor > LAG_THRESHOLD_BLOCKS => {
                Health::Lagging
            }
            (Some(_), Some(_)) => Health::Live,
            _ => Health::Unknown,
        }
    }

    fn repeats(&self, request: &RunStart) -> bool {
        let Some(refused) = self.refused.as_ref() else {
            return false;
        };
        self.mode
            .as_ref()
            .is_none_or(|mode| mode.runnable() == Some(request.mode))
            && refused.target_spec == request.target_spec.clone().unwrap_or_default()
            && refused.family == request.family.clone().unwrap_or_default()
    }

    fn apply_status(&mut self, update: &StatusUpdate) {
        if let Some(lifecycle) = update.lifecycle {
            self.lifecycle = lifecycle;
        }
        if let Some(cursor) = update.cursor {
            self.cursor = Some(cursor);
        } else if update.clear_cursor {
            self.cursor = None;
        }
        if let Some(hash) = update.cursor_hash.as_ref() {
            self.cursor_hash = Some(hash.clone());
        } else if update.clear_cursor {
            self.cursor_hash = None;
        }
        if let Some(origin) = update.cursor_origin {
            self.cursor_origin = Some(origin);
        }
        if let Some(head) = update.observed_head {
            self.observed_head = Some(head);
        }
        if let Some(finalized) = update.observed_finalized {
            self.observed_finalized = Some(finalized);
        }
        if let Some(evidence) = update.evidence.as_ref() {
            self.evidence = evidence.clone();
        }
        if let Some(continuous) = update.continuous.as_ref() {
            self.continuous = continuous.clone();
        }
        if let Some(error) = update.last_error.as_ref() {
            self.last_error = Some(error.clone());
        }
    }
}

/// What one acquisition asks for: its mode and the request its admission is
/// compared against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStart {
    /// The write mode the acquisition intends.
    pub mode: Mode,
    /// The raw target the request names, when it names one.
    pub target_spec: Option<String>,
    /// The command family the request names, when it names one.
    pub family: Option<String>,
    /// Whether the caller's own eligibility preview proved this request now
    /// resolves the pending action the predecessor record names. It clears a
    /// repeated-request refusal for an above-ceiling stop only, where finality
    /// advancing is what makes the same request eligible; every other
    /// operator-action reason still needs the operator.
    pub pending_action_resolved: bool,
    /// When the acquisition happens.
    pub now_ms: i64,
}

impl RunStart {
    fn refused(&self) -> Option<RefusedRequest> {
        match (self.target_spec.as_ref(), self.family.as_ref()) {
            (Some(target_spec), Some(family)) => Some(RefusedRequest {
                target_spec: target_spec.clone(),
                family: family.clone(),
            }),
            _ => None,
        }
    }
}

/// The records one admitted run created, sharing one `RunId` and epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedRun {
    run_id: RunId,
    writer_epoch: WriterEpoch,
    records: Vec<RunRecord>,
}

impl StartedRun {
    /// The run identity every scoped record shares.
    #[must_use]
    pub const fn run_id(&self) -> RunId {
        self.run_id
    }

    /// The writer epoch every scoped record shares.
    #[must_use]
    pub const fn writer_epoch(&self) -> WriterEpoch {
        self.writer_epoch
    }

    /// The records this run created, one per scope.
    #[must_use]
    pub fn records(&self) -> &[RunRecord] {
        &self.records
    }
}

/// The chunk/status write a run performs inside its own compare-and-swap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusUpdate {
    /// The lifecycle the run moved to.
    pub lifecycle: Option<Lifecycle>,
    /// The mirrored numeric cursor after the unit.
    pub cursor: Option<i64>,
    /// The mirrored terminal resume anchor or branch hash.
    pub cursor_hash: Option<String>,
    /// Whether this update mirrors a claim that carries no terminal hash. The
    /// cleared dimensions are the ones this update does not supply: a mirror
    /// refreshed from a pool exchange row must drop whatever a predecessor left
    /// behind rather than carry it forward, and a `ColdBoot` row with no marker
    /// has no numeric position to mirror either. A supplied `cursor` or
    /// `cursor_hash` wins over the clear.
    pub clear_cursor: bool,
    /// The mirrored completeness claim.
    pub cursor_origin: Option<CursorOrigin>,
    /// The head the writer observed.
    pub observed_head: Option<i64>,
    /// The finalized watermark the writer observed.
    pub observed_finalized: Option<i64>,
    /// The recovery evidence this run wrote.
    pub evidence: Option<EvidenceUsage>,
    /// Continuous eligibility and its observation.
    pub continuous: Option<ContinuousObservation>,
    /// The last error to record.
    pub last_error: Option<String>,
}

/// A run's terminal outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// Why the run stopped.
    pub reason: StopReason,
    /// The error text the record carries.
    pub last_error: Option<String>,
}

/// The acknowledgement a guarded clear writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledge {
    /// The `record_version` the caller inspected; a moved record is refused.
    pub expected_version: i64,
    /// Why the operator cleared the record.
    pub reason: String,
    /// The administrative clear the record declares.
    pub declared: DeclaredClear,
    /// When the clear runs.
    pub now_ms: i64,
}

/// The run-less diagnostic a preview-scope write records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticWrite {
    /// The projection whose record the diagnostic replaces.
    pub projection: ProjectionId,
    /// The predecessor `record_version` the caller revalidated; `None` when it
    /// observed no predecessor.
    pub expected_version: Option<i64>,
    /// The failure the diagnostic records.
    pub reason: StopReason,
    /// The raw target the refused request named.
    pub target_spec: String,
    /// The command family the refused request named.
    pub family: String,
    /// The error text the record carries.
    pub last_error: Option<String>,
    /// When the diagnostic was observed.
    pub now_ms: i64,
}

/// The run registry of one canonical database.
///
/// A registry operation takes a connection because the registry shares the one
/// connection its updater handle owns. The connection-bound operations are the
/// `sql-ledger` fixture lane's, beside the `pub(crate)` bodies the typed doors
/// compose.
#[derive(Debug, Clone)]
pub struct RunRegistry {
    database: PathBuf,
    identity: String,
}

impl RunRegistry {
    /// The registry over `database`.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] when the database's canonical identity cannot be
    /// resolved.
    pub fn new(database: &Path) -> Result<Self, SyncError> {
        let database = crate::ops::canonical_database_path(database)?;
        let identity = database.display().to_string();
        Ok(Self { database, identity })
    }

    /// The canonical database this registry belongs to.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// The current record of `projection`, when one exists.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] on a query or decode failure.
    #[cfg(any(test, feature = "sql-ledger"))]
    pub fn load(
        &self,
        conn: &Connection,
        projection: &ProjectionId,
    ) -> Result<Option<RunRecord>, SyncError> {
        self.load_record_on(conn, projection)
    }

    /// Every current record in the registry, in projection-key order: the
    /// whole-database half of the console's read-only status snapshot
    /// (ADR-112 D11).
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] on a query or decode failure.
    pub(crate) fn records_on(conn: &Connection) -> Result<Vec<RunRecord>, SyncError> {
        let sql = format!(
            "SELECT {REGISTRY_COLUMNS} FROM {} ORDER BY projection_key",
            table::UPDATER_RUN_REGISTRY
        );
        let mut statement = conn.prepare(&sql)?;
        let stored = statement.query_map([], StoredRow::decode)?;
        let mut records = Vec::new();
        for row in stored {
            records.push(row?.into_record()?);
        }
        Ok(records)
    }

    /// The `&Connection`-bound body behind the fixture lane's `load`: the same
    /// projection check and record read the read session's registry mirror and
    /// each updater handle's `run_record` run on their own connection.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] on a query or decode failure.
    pub(crate) fn load_record_on(
        &self,
        conn: &Connection,
        projection: &ProjectionId,
    ) -> Result<Option<RunRecord>, SyncError> {
        self.check_projection(projection)?;
        load_on(conn, &projection.key())
    }

    /// Admit a run over every scope the guard holds, creating a new `RunId` and
    /// writer epoch.
    ///
    /// A multi-scope admission is all-or-nothing: any blocking record refuses
    /// the whole run, and nothing is written.
    ///
    /// # Errors
    ///
    /// [`SyncError::ClearRequired`], [`SyncError::OperatorActionPending`],
    /// [`SyncError::FenceCompromised`], [`SyncError::GuardMismatch`], or
    /// [`SyncError::Db`].
    #[cfg(any(test, feature = "sql-ledger"))]
    #[expect(clippy::needless_pass_by_value)]
    pub fn start(
        &self,
        conn: &mut Connection,
        guard: &ProjectionWriterGuard,
        request: RunStart,
    ) -> Result<StartedRun, SyncError> {
        let transaction = tx::write(conn)?;
        let started = self.start_on(&transaction, guard, &request)?;
        transaction.commit()?;
        Ok(started)
    }

    /// Admit a run on a connection the caller already holds a transaction on:
    /// the same admission gates and the same record writes as [`Self::start`],
    /// with the commit left to the caller.
    ///
    /// This is the primitive a typed capability composes into its acquisition, so
    /// a failed authoritative read or mirror refresh cannot leave an active run
    /// record behind.
    ///
    /// # Errors
    ///
    /// [`SyncError::ClearRequired`], [`SyncError::OperatorActionPending`],
    /// [`SyncError::FenceCompromised`], [`SyncError::GuardMismatch`], or
    /// [`SyncError::Db`].
    pub(crate) fn start_on(
        &self,
        conn: &Connection,
        guard: &ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<StartedRun, SyncError> {
        self.check_guard(guard)?;
        let run_id = RunId::mint();
        let writer_epoch = WriterEpoch::next();
        let mut records = Vec::with_capacity(guard.scopes().len());
        for scope in guard.scopes() {
            let previous = load_on(conn, &scope.projection.key())?;
            if let Some(previous) = previous.as_ref() {
                admit(previous, request, scope)?;
            }
            let record = started_record(
                &self.identity,
                scope,
                previous.as_ref(),
                run_id,
                writer_epoch,
                request,
            );
            store_on(conn, &record)?;
            records.push(record);
        }
        Ok(StartedRun {
            run_id,
            writer_epoch,
            records,
        })
    }

    /// Write one chunk's status into every scoped record, inside one
    /// transaction, compare-and-swapping the run identity and epoch.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::RecordMissing`], or [`SyncError::Db`].
    #[cfg(any(test, feature = "sql-ledger"))]
    #[expect(clippy::needless_pass_by_value)]
    pub fn record_status(
        &self,
        conn: &mut Connection,
        run: &StartedRun,
        update: StatusUpdate,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        let transaction = tx::write(conn)?;
        let records = Self::write_run_records_on(&transaction, run, |record, _| {
            apply_status_update(record, &update, now_ms)
        })?;
        transaction.commit()?;
        Ok(records)
    }

    /// Write one chunk's status into every scoped record on a connection the
    /// caller already holds a transaction on: the same lifecycle transition,
    /// run-identity/epoch compare-and-swap, record-version increment, and
    /// heartbeat as [`Self::record_status`], with the commit left to the caller.
    ///
    /// This is the primitive a typed capability composes into its own chunk
    /// transaction, so the registry mirror can never advance separately from the
    /// relational state it describes.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::RecordMissing`], [`SyncError::Transition`] when the mode's
    /// machine refuses the edge, or [`SyncError::Db`].
    pub(crate) fn status_on(
        conn: &Connection,
        run: &StartedRun,
        update: &StatusUpdate,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        Self::scope_status_on(conn, run, &uniform_updates(run, update), now_ms)
    }

    /// Write one status per scoped record on a connection the caller already
    /// holds a transaction on, so a run whose scopes are at different cursors
    /// mirrors each one from its own authoritative row.
    ///
    /// Every held record is updated exactly once: `updates` must name each scope
    /// in `run` once, and a missing, duplicated, or foreign scope is
    /// [`SyncError::ScopeShape`] with nothing written. The single-market
    /// [`Self::status_on`] is this capability with one status for every scope.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] for a scope set that does not match the run,
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::RecordMissing`], [`SyncError::Transition`] when the mode's
    /// machine refuses the edge, or [`SyncError::Db`].
    pub(crate) fn scope_status_on(
        conn: &Connection,
        run: &StartedRun,
        updates: &[(String, StatusUpdate)],
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        Self::write_scoped_entries_on(conn, run, updates, |record, update| {
            apply_status_update(record, update, now_ms)
        })
    }

    /// Validate a chunk's registry contract without writing anything: every
    /// scoped record must still carry the run identity and epoch, and the cursor
    /// mirror the chunk expected.
    ///
    /// This is the pre-apply half of the chunk's registry contract, so a
    /// superseded run or a moved mirror refuses before the relational apply runs.
    /// The writing half ([`Self::chunk_status_on`]) revalidates through the same
    /// check, so nothing can move the record between the two.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::CursorMoved`] when the mirrored cursor is not the expected
    /// one, [`SyncError::RecordMissing`], or [`SyncError::Db`].
    pub(crate) fn preflight_on(
        conn: &Connection,
        run: &StartedRun,
        expected: &CursorClaim,
    ) -> Result<(), SyncError> {
        Self::scope_preflight_on(conn, run, &uniform_claims(run, expected))
    }

    /// Validate a multi-scope chunk's registry contract without writing anything,
    /// each scope against its own expected mirror.
    ///
    /// The scopes of a multi-exchange run start at different heights, so one
    /// expected claim cannot describe them all: `expected` must name each scope in
    /// `run` exactly once, and a missing, duplicated, or foreign scope is
    /// [`SyncError::ScopeShape`] before any record is read.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] for a scope set that does not match the run,
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::CursorMoved`] when a mirrored cursor is not the expected one,
    /// [`SyncError::RecordMissing`], or [`SyncError::Db`].
    pub(crate) fn scope_preflight_on(
        conn: &Connection,
        run: &StartedRun,
        expected: &[(String, CursorClaim)],
    ) -> Result<(), SyncError> {
        let claims = ordered_entries(run, expected)?;
        for (started, claim) in run.records.iter().zip(claims) {
            let record =
                load_on(conn, &started.projection)?.ok_or_else(|| SyncError::RecordMissing {
                    projection: started.projection.clone(),
                })?;
            check_chunk_contract(run, &record, claim)?;
        }
        Ok(())
    }

    /// Write one chunk's status on a connection the caller already holds a
    /// transaction on, revalidating the run identity/epoch and the mirrored
    /// cursor the chunk expected before advancing it: a mirror that moved is
    /// [`SyncError::CursorMoved`], never a silently advanced record.
    ///
    /// The run-identity and epoch compare-and-swap stays distinct: a superseded
    /// writer is [`SyncError::StaleWriter`] whether or not the mirror also moved.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::CursorMoved`] when the mirrored cursor is not the expected
    /// one, [`SyncError::RecordMissing`], [`SyncError::Transition`], or
    /// [`SyncError::Db`].
    pub(crate) fn chunk_status_on(
        conn: &Connection,
        run: &StartedRun,
        expected: &CursorClaim,
        update: &StatusUpdate,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        Self::scope_chunk_status_on(
            conn,
            run,
            &uniform_claims(run, expected),
            &uniform_updates(run, update),
            now_ms,
        )
    }

    /// The per-scope sibling of [`Self::chunk_status_on`]: each scope's expected
    /// mirror is revalidated against its own record, and each scope's record then
    /// moves to that scope's own status, all inside the caller's transaction.
    ///
    /// Both slices must name each scope in `run` exactly once; a missing,
    /// duplicated, or foreign entry in either is [`SyncError::ScopeShape`] with
    /// nothing written.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] for a scope set that does not match the run,
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::CursorMoved`] when a mirrored cursor is not the expected one,
    /// [`SyncError::RecordMissing`], [`SyncError::Transition`], or
    /// [`SyncError::Db`].
    pub(crate) fn scope_chunk_status_on(
        conn: &Connection,
        run: &StartedRun,
        expected: &[(String, CursorClaim)],
        updates: &[(String, StatusUpdate)],
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        let claims = ordered_entries(run, expected)?;
        let statuses = ordered_entries(run, updates)?;
        Self::write_run_records_on(conn, run, |record, index| {
            check_chunk_contract(run, record, claims[index])?;
            apply_status_update(record, statuses[index], now_ms)
        })
    }

    /// Heartbeat every scoped record without moving a cursor.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::record_status`].
    #[cfg(any(test, feature = "sql-ledger"))]
    pub fn heartbeat(
        &self,
        conn: &mut Connection,
        run: &StartedRun,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        let transaction = tx::write(conn)?;
        let records = Self::write_run_records_on(&transaction, run, |record, _| {
            record.heartbeat_at_ms = Some(now_ms);
            Ok(())
        })?;
        transaction.commit()?;
        Ok(records)
    }

    /// Record the run's terminal outcome on every scoped record.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::record_status`].
    #[cfg(any(test, feature = "sql-ledger"))]
    pub fn stop(
        &self,
        conn: &mut Connection,
        run: &StartedRun,
        outcome: RunOutcome,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        self.stop_on(conn, run, outcome, now_ms)
    }

    /// The `&Connection`-bound body behind the fixture lane's `stop`: the same
    /// terminal transition each backfill writer records at the end of its own
    /// window.
    ///
    /// # Errors
    ///
    /// Same conditions as the fixture lane's `stop`.
    #[cfg(any(test, feature = "sql-ledger"))]
    #[expect(clippy::unused_self)]
    #[expect(clippy::needless_pass_by_value)]
    pub(crate) fn stop_on(
        &self,
        conn: &mut Connection,
        run: &StartedRun,
        outcome: RunOutcome,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        let transaction = tx::write(conn)?;
        let records = Self::stop_with_status_on(
            &transaction,
            run,
            &StatusUpdate::default(),
            &outcome,
            now_ms,
        )?;
        transaction.commit()?;
        Ok(records)
    }

    /// Write one status and the run's terminal outcome into every scoped record in
    /// one compare-and-swapped write, on a connection the caller already holds a
    /// transaction on: a round that ends the run lands the facts it observed and
    /// the outcome that ended it together, so no record ever shows one without the
    /// other.
    ///
    /// The status of a terminal write carries no lifecycle: the outcome's terminal
    /// lifecycle is the record's, exactly as the fixture lane's `stop_on` writes
    /// it, because the machine's last edge is the caller's to take.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::RecordMissing`], [`SyncError::Transition`] when the status's
    /// own lifecycle is not an edge of the mode's machine, or [`SyncError::Db`].
    pub(crate) fn stop_with_status_on(
        conn: &Connection,
        run: &StartedRun,
        update: &StatusUpdate,
        outcome: &RunOutcome,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        Self::write_run_records_on(conn, run, |record, _| {
            apply_status_update(record, update, now_ms)?;
            apply_outcome(record, outcome, now_ms)
        })
    }

    /// Acknowledge an `InterventionRequired` record under exclusive maintenance,
    /// reconciling the fence first: a missing fence is recreated and a foreign
    /// inode is re-recorded, never replaced.
    ///
    /// The hold, the projection, and the named clear must all describe this
    /// registry and this record: an acknowledgement from another database, or
    /// for a different declared clear, writes nothing.
    ///
    /// The acknowledgement pins the version the write produces; every later
    /// record write increments that version and invalidates the
    /// acknowledgement.
    ///
    /// A record that stores a mode no run this binary can advance under owes no
    /// declared clear: a pre-cutover record is acknowledged on the operator's
    /// word, because a clear is the only remedy such a record admits and a clear
    /// never rewrites the mode it stores.
    ///
    /// The maintenance hold is the capability, so a clear cannot be spelled
    /// without one:
    ///
    /// ```compile_fail
    /// use degenbot_db::sync::{Acknowledge, DeclaredClear, ProjectionId, RunRegistry, SyncError};
    /// use rusqlite::Connection;
    ///
    /// fn clear_without_the_maintenance_hold(
    ///     registry: &RunRegistry,
    ///     conn: &mut Connection,
    ///     projection: &ProjectionId,
    /// ) -> Result<(), SyncError> {
    ///     registry.acknowledge(
    ///         conn,
    ///         projection,
    ///         Acknowledge {
    ///             expected_version: 1,
    ///             reason: "operator cleared the record".to_string(),
    ///             declared: DeclaredClear::ClearUpdater,
    ///             now_ms: 0,
    ///         },
    ///     )?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// [`SyncError::DatabaseMismatch`], [`SyncError::RecordMissing`],
    /// [`SyncError::NothingToClear`], [`SyncError::RecordChanged`],
    /// [`SyncError::ClearMismatch`], [`SyncError::FenceCompromised`], or
    /// [`SyncError::Db`].
    #[cfg(any(test, feature = "sql-ledger"))]
    pub fn acknowledge(
        &self,
        conn: &mut Connection,
        maintenance: &MaintenanceGuard,
        projection: &ProjectionId,
        acknowledgement: Acknowledge,
    ) -> Result<RunRecord, SyncError> {
        self.acknowledge_on(conn, maintenance, projection, acknowledgement)
    }

    /// The `&Connection`-bound body behind the fixture lane's `acknowledge`,
    /// and the body the guarded clear composes inside its own open and hold.
    ///
    /// # Errors
    ///
    /// Same conditions as the fixture lane's `acknowledge`.
    #[cfg(any(test, feature = "writer", feature = "sql-ledger"))]
    pub(crate) fn acknowledge_on(
        &self,
        conn: &mut Connection,
        maintenance: &MaintenanceGuard,
        projection: &ProjectionId,
        acknowledgement: Acknowledge,
    ) -> Result<RunRecord, SyncError> {
        let transaction = tx::write(conn)?;
        let record = self.acknowledge_in(&transaction, maintenance, projection, acknowledgement)?;
        transaction.commit()?;
        Ok(record)
    }

    /// The acknowledgement body the caller's transaction commits: the typed
    /// capability that owns a transaction composes it, so the clear and the
    /// state it authorizes cannot separate.
    ///
    /// # Errors
    ///
    /// Same conditions as the fixture lane's `acknowledge`.
    #[cfg(any(test, feature = "writer", feature = "sql-ledger"))]
    pub(crate) fn acknowledge_in(
        &self,
        conn: &Connection,
        maintenance: &MaintenanceGuard,
        projection: &ProjectionId,
        acknowledgement: Acknowledge,
    ) -> Result<RunRecord, SyncError> {
        if maintenance.database() != self.database {
            return Err(SyncError::DatabaseMismatch {
                subject: format!("maintenance hold on {}", maintenance.database().display()),
                database: maintenance.database().display().to_string(),
                registry: self.identity.clone(),
            });
        }
        self.check_projection(projection)?;
        let mut record =
            load_on(conn, &projection.key())?.ok_or_else(|| SyncError::RecordMissing {
                projection: projection.key(),
            })?;
        if record.refused_run_mode().is_none() {
            if record.disposition != TerminalDisposition::InterventionRequired {
                return Err(SyncError::NothingToClear {
                    projection: projection.key(),
                    disposition: record.disposition,
                });
            }
            let expected_clear = record.declared_clear()?;
            if acknowledgement.declared != expected_clear {
                return Err(SyncError::ClearMismatch {
                    projection: projection.key(),
                    declared: acknowledgement.declared,
                    expected: expected_clear,
                });
            }
        }
        if acknowledgement.expected_version != record.record_version {
            return Err(SyncError::RecordChanged {
                projection: projection.key(),
                expected_version: Some(acknowledgement.expected_version),
                current_version: Some(record.record_version),
            });
        }
        record.fence = Some(FenceIdentity::capture(&projection.lock_path())?);
        record.record_version += 1;
        record.clear_ack = Some(ClearAck {
            cleared_at_ms: acknowledgement.now_ms,
            reason: acknowledgement.reason,
            record_version: record.record_version,
            predecessor_run_id: record.run_id.or(record.predecessor_run_id).map(RunId::get),
            record_origin: record.origin,
        });
        store_on(conn, &record)?;
        Ok(record)
    }

    /// Acknowledge one projection's updater record: open this registry's
    /// database for writes under the EXCLUSIVE maintenance fence, read the
    /// record under that hold, and acknowledge the version that read saw.
    ///
    /// The hold comes first, so no participant can race the clear. The write
    /// open and the connection's lock are this operation's own, so a caller
    /// never spells either, and the expected-version compare-and-swap is the
    /// version the load under that hold returned — a clear can never
    /// acknowledge blind. The registry then reconciles the fence exactly as
    /// [`Self::acknowledge`] documents: a missing fence is recreated, a foreign
    /// inode is re-recorded, an intact one is left untouched.
    ///
    /// # Errors
    ///
    /// [`UpdaterClearError::Database`] when another holder has the maintenance
    /// fence ([`DbError::MaintenanceHeld`]) or the write open refuses, and
    /// [`UpdaterClearError::Coordination`] when the projection has no record
    /// ([`SyncError::RecordMissing`]) or [`Self::acknowledge`] refuses.
    #[cfg(any(test, feature = "writer"))]
    pub fn acknowledge_updater(
        &self,
        projection: &ProjectionId,
        reason: &str,
        now_ms: i64,
    ) -> Result<UpdaterClear, UpdaterClearError> {
        let maintenance = MaintenanceGuard::acquire(self.database())?;
        let (db, _state) = DegenbotDb::open_for_writes(self.database())?;
        let mut conn = db.lock();
        let record =
            self.load_record_on(&conn, projection)?
                .ok_or_else(|| SyncError::RecordMissing {
                    projection: projection.key(),
                })?;
        let cleared = self.acknowledge_on(
            &mut conn,
            &maintenance,
            projection,
            Acknowledge {
                expected_version: record.record_version,
                reason: reason.to_string(),
                declared: DeclaredClear::ClearUpdater,
                now_ms,
            },
        )?;
        let acknowledgement = cleared.clear_ack.ok_or_else(|| {
            UpdaterClearError::Database(DbError::MissingRow(format!(
                "clear acknowledgement on {}",
                projection.key()
            )))
        })?;
        let fence = cleared.fence.ok_or_else(|| {
            UpdaterClearError::Database(DbError::MissingRow(format!(
                "fence identity on {}",
                projection.key()
            )))
        })?;
        Ok(UpdaterClear {
            projection: projection.clone(),
            acknowledgement,
            fence,
        })
    }

    /// Record one run-less diagnostic under the preview scope that authorizes
    /// it.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::record_diagnostics`].
    #[cfg(any(test, feature = "sql-ledger"))]
    pub fn record_diagnostic(
        &self,
        conn: &mut Connection,
        guard: &PreviewGuard,
        write: DiagnosticWrite,
    ) -> Result<RunRecord, SyncError> {
        self.record_diagnostic_on(conn, guard, write)
    }

    /// The `&Connection`-bound body behind the fixture lane's
    /// `record_diagnostic`, and the Aave updater handle's diagnostic door.
    ///
    /// # Errors
    ///
    /// Same conditions as the fixture lane's `record_diagnostics`.
    pub(crate) fn record_diagnostic_on(
        &self,
        conn: &mut Connection,
        guard: &PreviewGuard,
        write: DiagnosticWrite,
    ) -> Result<RunRecord, SyncError> {
        let mut records = self.record_diagnostics_on(conn, guard, &[write])?;
        records.pop().ok_or_else(|| SyncError::NoScopes)
    }

    /// Record a batch of run-less diagnostics in one transaction: every
    /// guard coverage and predecessor revalidation must hold, or nothing is
    /// written.
    ///
    /// Each diagnostic carries the predecessor identity, the refused request,
    /// and no writer identity or epoch. The guard must hold this database and
    /// every write's projection scope; the substrate never mints an epoch for a
    /// diagnostic.
    ///
    /// A diagnostic replaces only a terminal record: an active run — even one
    /// whose fence is provably free — is refused as [`SyncError::RunActive`],
    /// because normal writer supersession owns that case.
    ///
    /// # Errors
    ///
    /// [`SyncError::GuardMismatch`], [`SyncError::DatabaseMismatch`],
    /// [`SyncError::ScopeNotHeld`], [`SyncError::RecordChanged`] when a
    /// predecessor moved or vanished, or [`SyncError::Db`].
    #[cfg(any(test, feature = "sql-ledger"))]
    pub fn record_diagnostics(
        &self,
        conn: &mut Connection,
        guard: &PreviewGuard,
        writes: &[DiagnosticWrite],
    ) -> Result<Vec<RunRecord>, SyncError> {
        self.record_diagnostics_on(conn, guard, writes)
    }

    /// The `&Connection`-bound body behind the fixture lane's
    /// `record_diagnostics`, and the pool updater handle's diagnostic door.
    ///
    /// # Errors
    ///
    /// Same conditions as the fixture lane's `record_diagnostics`.
    pub(crate) fn record_diagnostics_on(
        &self,
        conn: &mut Connection,
        guard: &PreviewGuard,
        writes: &[DiagnosticWrite],
    ) -> Result<Vec<RunRecord>, SyncError> {
        if guard.database() != self.database {
            return Err(SyncError::GuardMismatch {
                guard: guard.database().display().to_string(),
                registry: self.identity.clone(),
            });
        }
        if writes.is_empty() {
            return Err(SyncError::NoScopes);
        }
        let transaction = tx::write(conn)?;
        let mut records = Vec::with_capacity(writes.len());
        for write in writes {
            self.check_projection(&write.projection)?;
            if !guard
                .scopes()
                .iter()
                .any(|scope| scope.projection == write.projection)
            {
                return Err(SyncError::ScopeNotHeld {
                    projection: write.projection.key(),
                });
            }
            let previous = load_on(&transaction, &write.projection.key())?;
            if previous.as_ref().is_some_and(RunRecord::is_active) {
                return Err(SyncError::RunActive {
                    projection: write.projection.key(),
                });
            }
            let current_version = previous.as_ref().map(|record| record.record_version);
            if write.expected_version != current_version {
                return Err(SyncError::RecordChanged {
                    projection: write.projection.key(),
                    expected_version: write.expected_version,
                    current_version,
                });
            }
            let record =
                diagnostic_record(&self.identity, &write.projection, previous.as_ref(), write)?;
            store_on(&transaction, &record)?;
            records.push(record);
        }
        transaction.commit()?;
        Ok(records)
    }

    fn check_projection(&self, projection: &ProjectionId) -> Result<(), SyncError> {
        if projection.database() == self.database {
            Ok(())
        } else {
            Err(SyncError::DatabaseMismatch {
                subject: projection.key(),
                database: projection.database().display().to_string(),
                registry: self.identity.clone(),
            })
        }
    }

    fn check_guard(&self, guard: &ProjectionWriterGuard) -> Result<(), SyncError> {
        if guard.database() == self.database {
            Ok(())
        } else {
            Err(SyncError::GuardMismatch {
                guard: guard.database().display().to_string(),
                registry: self.identity.clone(),
            })
        }
    }

    fn write_scoped_entries_on<T, F>(
        conn: &Connection,
        run: &StartedRun,
        entries: &[(String, T)],
        mut mutate: F,
    ) -> Result<Vec<RunRecord>, SyncError>
    where
        F: FnMut(&mut RunRecord, &T) -> Result<(), SyncError>,
    {
        let ordered = ordered_entries(run, entries)?;
        Self::write_run_records_on(conn, run, |record, index| mutate(record, ordered[index]))
    }

    /// The one record-write loop every status, chunk, and terminal write shares:
    /// load the scope's record, compare-and-swap the run identity and epoch,
    /// apply the caller's mutation, and store it at the next record version with
    /// any pinned acknowledgement dropped.
    fn write_run_records_on<F>(
        conn: &Connection,
        run: &StartedRun,
        mut update: F,
    ) -> Result<Vec<RunRecord>, SyncError>
    where
        F: FnMut(&mut RunRecord, usize) -> Result<(), SyncError>,
    {
        let mut records = Vec::with_capacity(run.records.len());
        for (index, started) in run.records.iter().enumerate() {
            let mut current =
                load_on(conn, &started.projection)?.ok_or_else(|| SyncError::RecordMissing {
                    projection: started.projection.clone(),
                })?;
            check_run_identity(run, &current)?;
            update(&mut current, index)?;
            current.record_version += 1;
            current.clear_ack = None;
            store_on(conn, &current)?;
            records.push(current);
        }
        Ok(records)
    }
}

/// The caller's per-scope entries in the run's own scope order, or
/// [`SyncError::ScopeShape`] when the set is missing, duplicated, or foreign.
///
/// A record's scope is the `projection_key` it was admitted under, so the entries
/// are matched by that key rather than by position: a caller that reorders its
/// slices still updates each record exactly once.
fn ordered_entries<'entries, T>(
    run: &StartedRun,
    entries: &'entries [(String, T)],
) -> Result<Vec<&'entries T>, SyncError> {
    let mut ordered: Vec<Option<&T>> = vec![None; run.records.len()];
    let mut complete = entries.len() == run.records.len();
    for (key, entry) in entries {
        match run
            .records
            .iter()
            .position(|record| &record.projection == key)
        {
            Some(index) if ordered[index].is_none() => ordered[index] = Some(entry),
            _ => complete = false,
        }
    }
    if !complete || ordered.iter().any(Option::is_none) {
        return Err(SyncError::ScopeShape {
            scopes: entries.iter().map(|(key, _)| key.clone()).collect(),
        });
    }
    Ok(ordered.into_iter().flatten().collect())
}

fn uniform_claims(run: &StartedRun, claim: &CursorClaim) -> Vec<(String, CursorClaim)> {
    run.records
        .iter()
        .map(|record| (record.projection.clone(), claim.clone()))
        .collect()
}

fn uniform_updates(run: &StartedRun, update: &StatusUpdate) -> Vec<(String, StatusUpdate)> {
    run.records
        .iter()
        .map(|record| (record.projection.clone(), update.clone()))
        .collect()
}

fn check_run_identity(run: &StartedRun, record: &RunRecord) -> Result<(), SyncError> {
    if record.run_id == Some(run.run_id) && record.writer_epoch == Some(run.writer_epoch) {
        return Ok(());
    }
    Err(SyncError::StaleWriter {
        projection: record.projection.clone(),
        expected_run: run.run_id.get(),
        expected_epoch: run.writer_epoch.get(),
    })
}

fn check_chunk_contract(
    run: &StartedRun,
    record: &RunRecord,
    expected: &CursorClaim,
) -> Result<(), SyncError> {
    check_run_identity(run, record)?;
    if record.cursor == expected.height
        && record.cursor_hash == expected.hash
        && record.cursor_origin == expected.origin
    {
        return Ok(());
    }
    Err(SyncError::cursor_moved(
        &record.projection,
        expected.clone(),
        mirrored_claim(record),
    ))
}

fn mirrored_claim(record: &RunRecord) -> CursorClaim {
    CursorClaim::new(
        None,
        record.cursor,
        record.cursor_hash.clone(),
        record.cursor_origin,
    )
}

/// The machine a record's stored mode governs.
fn machine_of(record: &RunRecord) -> Result<Machine, SyncError> {
    match record.mode.as_ref() {
        Some(RecordedMode::Runnable(_)) => Ok(Machine::Continuous),
        Some(RecordedMode::Historical(value)) => Err(SyncError::Unknown {
            field: SyncField::Mode,
            value: value.clone(),
        }),
        None => Ok(Machine::Manual),
    }
}

/// The run's terminal record, written through the machine's one transition door:
/// a record that already holds a terminal lifecycle admits no second outcome.
fn apply_outcome(
    record: &mut RunRecord,
    outcome: &RunOutcome,
    now_ms: i64,
) -> Result<(), SyncError> {
    record.lifecycle =
        machine_of(record)?.transition(record.lifecycle, outcome.reason.terminal_lifecycle())?;
    record.stop_reason = Some(outcome.reason);
    record.disposition = outcome.reason.disposition();
    record.stopped_at_ms = Some(now_ms);
    record.heartbeat_at_ms = Some(now_ms);
    record.last_error.clone_from(&outcome.last_error);
    Ok(())
}

fn apply_status_update(
    record: &mut RunRecord,
    update: &StatusUpdate,
    now_ms: i64,
) -> Result<(), SyncError> {
    if let Some(next) = update.lifecycle {
        machine_of(record)?.transition(record.lifecycle, next)?;
    }
    record.apply_status(update);
    record.heartbeat_at_ms = Some(now_ms);
    Ok(())
}

fn admit(
    previous: &RunRecord,
    request: &RunStart,
    scope: &ProjectionScope,
) -> Result<(), SyncError> {
    if let Some(value) = previous.refused_run_mode() {
        return Err(SyncError::Unknown {
            field: SyncField::Mode,
            value: value.to_string(),
        });
    }
    if previous.disposition == TerminalDisposition::InterventionRequired
        && !previous.clear_satisfied()
    {
        return Err(SyncError::ClearRequired {
            projection: previous.projection.clone(),
            declared: previous.declared_clear()?,
        });
    }
    if previous.disposition == TerminalDisposition::OperatorActionRequired
        && previous.repeats(request)
        && !resolves_pending_action(previous, request)
    {
        return Err(SyncError::OperatorActionPending {
            projection: previous.projection.clone(),
            pending: previous
                .stop_reason
                .map_or(PendingAction::TargetSelection, StopReason::pending_action),
        });
    }
    if previous.is_active() {
        if let Some(recorded) = previous.fence {
            if recorded != scope.fence {
                return Err(SyncError::FenceCompromised {
                    projection: previous.projection.clone(),
                    fault: format!(
                        "the run recorded device {} inode {}, but its fence is now device {} inode {}",
                        recorded.device, recorded.inode, scope.fence.device, scope.fence.inode
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Whether this request answers the pending action its predecessor names: only a
/// caller-proven eligibility clears an above-ceiling refusal, because finality
/// advancing on its own makes the identical request admissible. A pending mode
/// selection is never cleared by a repeat, whatever the caller claims.
fn resolves_pending_action(previous: &RunRecord, request: &RunStart) -> bool {
    request.pending_action_resolved
        && previous.stop_reason == Some(StopReason::TargetAboveAllowedCeiling)
}

fn started_record(
    identity: &str,
    scope: &ProjectionScope,
    previous: Option<&RunRecord>,
    run_id: RunId,
    writer_epoch: WriterEpoch,
    request: &RunStart,
) -> RunRecord {
    RunRecord {
        projection: scope.projection.key(),
        database_identity: identity.to_string(),
        run_id: Some(run_id),
        writer_epoch: Some(writer_epoch),
        process_id: Some(std::process::id()),
        mode: Some(RecordedMode::Runnable(request.mode)),
        fence: Some(scope.fence),
        lifecycle: Lifecycle::Starting,
        stop_reason: None,
        cursor: previous.and_then(|record| record.cursor),
        cursor_hash: previous.and_then(|record| record.cursor_hash.clone()),
        cursor_origin: previous.and_then(|record| record.cursor_origin),
        observed_head: previous.and_then(|record| record.observed_head),
        observed_finalized: previous.and_then(|record| record.observed_finalized),
        heartbeat_at_ms: Some(request.now_ms),
        started_at_ms: Some(request.now_ms),
        stopped_at_ms: None,
        evidence: EvidenceUsage::default(),
        continuous: previous.map_or_else(ContinuousObservation::default, |record| {
            record.continuous.clone()
        }),
        last_error: None,
        disposition: TerminalDisposition::Clean,
        origin: RecordOrigin::RunOwned,
        predecessor_run_id: previous.and_then(|record| match record.origin {
            RecordOrigin::Diagnostic => record.predecessor_run_id,
            RecordOrigin::RunOwned => record.run_id,
        }),
        superseded_origin: previous.map(|record| record.origin),
        record_version: previous.map_or(1, |record| record.record_version + 1),
        clear_ack: None,
        refused: request.refused(),
    }
}

fn diagnostic_record(
    identity: &str,
    projection: &ProjectionId,
    previous: Option<&RunRecord>,
    write: &DiagnosticWrite,
) -> Result<RunRecord, SyncError> {
    Ok(RunRecord {
        projection: projection.key(),
        database_identity: identity.to_string(),
        run_id: None,
        writer_epoch: None,
        process_id: None,
        mode: None,
        fence: FenceIdentity::stat(&projection.lock_path())?,
        lifecycle: write.reason.terminal_lifecycle(),
        stop_reason: Some(write.reason),
        cursor: previous.and_then(|record| record.cursor),
        cursor_hash: previous.and_then(|record| record.cursor_hash.clone()),
        cursor_origin: previous.and_then(|record| record.cursor_origin),
        observed_head: previous.and_then(|record| record.observed_head),
        observed_finalized: previous.and_then(|record| record.observed_finalized),
        heartbeat_at_ms: Some(write.now_ms),
        started_at_ms: None,
        stopped_at_ms: Some(write.now_ms),
        evidence: previous.map_or_else(EvidenceUsage::default, |record| record.evidence.clone()),
        continuous: previous.map_or_else(ContinuousObservation::default, |record| {
            record.continuous.clone()
        }),
        last_error: write.last_error.clone(),
        disposition: write.reason.disposition(),
        origin: RecordOrigin::Diagnostic,
        predecessor_run_id: previous.and_then(|record| match record.origin {
            RecordOrigin::Diagnostic => record.predecessor_run_id,
            RecordOrigin::RunOwned => record.run_id,
        }),
        superseded_origin: previous.map(|record| record.origin),
        record_version: previous.map_or(1, |record| record.record_version + 1),
        clear_ack: None,
        refused: Some(RefusedRequest {
            target_spec: write.target_spec.clone(),
            family: write.family.clone(),
        }),
    })
}

fn load_on(conn: &Connection, projection_key: &str) -> Result<Option<RunRecord>, SyncError> {
    let sql = format!(
        "SELECT {REGISTRY_COLUMNS} FROM {} WHERE projection_key = ?1",
        table::UPDATER_RUN_REGISTRY
    );
    let stored = conn
        .query_row(&sql, rusqlite::params![projection_key], StoredRow::decode)
        .optional()?;
    stored.map(StoredRow::into_record).transpose()
}

fn store_on(conn: &Connection, record: &RunRecord) -> Result<(), SyncError> {
    let placeholders: Vec<String> = REGISTRY_COLUMNS
        .split(',')
        .map(|column| format!(":{}", column.trim()))
        .collect();
    let sql = format!(
        "INSERT OR REPLACE INTO {} ({REGISTRY_COLUMNS}) VALUES ({})",
        table::UPDATER_RUN_REGISTRY,
        placeholders.join(", ")
    );
    let run_id = record.run_id.map(|id| stored_id(id.get()));
    let writer_epoch = record.writer_epoch.map(|epoch| stored_id(epoch.get()));
    let process_id = record.process_id.map(i64::from);
    let mode = record.mode.as_ref().map(RecordedMode::as_str);
    let fence_device = record.fence.map(|fence| stored_id(fence.device));
    let fence_inode = record.fence.map(|fence| stored_id(fence.inode));
    let stop_reason = record.stop_reason.map(StopReason::as_str);
    let cursor_origin = record.cursor_origin.map(CursorOrigin::as_str);
    let continuous_eligibility = Some(record.continuous.eligibility.as_str());
    let disposition = record.disposition.as_str();
    let record_origin = record.origin.as_str();
    let predecessor_run_id = record.predecessor_run_id.map(|id| stored_id(id.get()));
    let superseded_origin = record.superseded_origin.map(RecordOrigin::as_str);
    let clear_ack_at_ms = record.clear_ack.as_ref().map(|ack| ack.cleared_at_ms);
    let clear_ack_reason = record.clear_ack.as_ref().map(|ack| ack.reason.clone());
    let clear_ack_record_version = record.clear_ack.as_ref().map(|ack| ack.record_version);
    let clear_ack_predecessor_run_id = record
        .clear_ack
        .as_ref()
        .and_then(|ack| ack.predecessor_run_id)
        .map(stored_id);
    let clear_ack_record_origin = record
        .clear_ack
        .as_ref()
        .map(|ack| ack.record_origin.as_str());
    let refused_target_spec = record
        .refused
        .as_ref()
        .map(|refused| refused.target_spec.clone());
    let refused_family = record
        .refused
        .as_ref()
        .map(|refused| refused.family.clone());

    conn.execute(
        &sql,
        named_params! {
            ":projection_key": record.projection,
            ":database_identity": record.database_identity,
            ":run_id": run_id,
            ":writer_epoch": writer_epoch,
            ":process_id": process_id,
            ":mode": mode,
            ":fence_device": fence_device,
            ":fence_inode": fence_inode,
            ":lifecycle": record.lifecycle.as_str(),
            ":stop_reason": stop_reason,
            ":cursor": record.cursor,
            ":cursor_hash": record.cursor_hash,
            ":cursor_origin": cursor_origin,
            ":observed_head": record.observed_head,
            ":observed_finalized": record.observed_finalized,
            ":heartbeat_at_ms": record.heartbeat_at_ms,
            ":started_at_ms": record.started_at_ms,
            ":stopped_at_ms": record.stopped_at_ms,
            ":evidence_rows": record.evidence.rows,
            ":evidence_bytes": record.evidence.bytes,
            ":checkpoint_identity": record.evidence.checkpoint,
            ":continuous_eligibility": continuous_eligibility,
            ":continuous_observed_finalized": record.continuous.observed_finalized,
            ":continuous_observed_at_ms": record.continuous.observed_at_ms,
            ":last_error": record.last_error,
            ":disposition": disposition,
            ":record_origin": record_origin,
            ":predecessor_run_id": predecessor_run_id,
            ":superseded_origin": superseded_origin,
            ":record_version": record.record_version,
            ":clear_ack_at_ms": clear_ack_at_ms,
            ":clear_ack_reason": clear_ack_reason,
            ":clear_ack_record_version": clear_ack_record_version,
            ":clear_ack_predecessor_run_id": clear_ack_predecessor_run_id,
            ":clear_ack_record_origin": clear_ack_record_origin,
            ":refused_target_spec": refused_target_spec,
            ":refused_family": refused_family,
        },
    )?;
    Ok(())
}

fn stored_id(value: u64) -> Option<i64> {
    crate::integer_column::integer_column_absent(value)
}

fn read_id(value: i64, field: SyncField) -> Result<u64, SyncError> {
    u64::try_from(value).map_err(|_| SyncError::Unknown {
        field,
        value: value.to_string(),
    })
}

struct StoredRow {
    projection: String,
    database_identity: String,
    run_id: Option<i64>,
    writer_epoch: Option<i64>,
    process_id: Option<i64>,
    mode: Option<String>,
    fence_device: Option<i64>,
    fence_inode: Option<i64>,
    lifecycle: String,
    stop_reason: Option<String>,
    cursor: Option<i64>,
    cursor_hash: Option<String>,
    cursor_origin: Option<String>,
    observed_head: Option<i64>,
    observed_finalized: Option<i64>,
    heartbeat_at_ms: Option<i64>,
    started_at_ms: Option<i64>,
    stopped_at_ms: Option<i64>,
    evidence_rows: Option<i64>,
    evidence_bytes: Option<i64>,
    checkpoint_identity: Option<String>,
    continuous_eligibility: Option<String>,
    continuous_observed_finalized: Option<i64>,
    continuous_observed_at_ms: Option<i64>,
    last_error: Option<String>,
    disposition: String,
    record_origin: String,
    predecessor_run_id: Option<i64>,
    superseded_origin: Option<String>,
    record_version: i64,
    clear_ack_at_ms: Option<i64>,
    clear_ack_reason: Option<String>,
    clear_ack_record_version: Option<i64>,
    clear_ack_predecessor_run_id: Option<i64>,
    clear_ack_record_origin: Option<String>,
    refused_target_spec: Option<String>,
    refused_family: Option<String>,
}

impl StoredRow {
    fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            projection: row.get(0)?,
            database_identity: row.get(1)?,
            run_id: row.get(2)?,
            writer_epoch: row.get(3)?,
            process_id: row.get(4)?,
            mode: row.get(5)?,
            fence_device: row.get(6)?,
            fence_inode: row.get(7)?,
            lifecycle: row.get(8)?,
            stop_reason: row.get(9)?,
            cursor: row.get(10)?,
            cursor_hash: row.get(11)?,
            cursor_origin: row.get(12)?,
            observed_head: row.get(13)?,
            observed_finalized: row.get(14)?,
            heartbeat_at_ms: row.get(15)?,
            started_at_ms: row.get(16)?,
            stopped_at_ms: row.get(17)?,
            evidence_rows: row.get(18)?,
            evidence_bytes: row.get(19)?,
            checkpoint_identity: row.get(20)?,
            continuous_eligibility: row.get(21)?,
            continuous_observed_finalized: row.get(22)?,
            continuous_observed_at_ms: row.get(23)?,
            last_error: row.get(24)?,
            disposition: row.get(25)?,
            record_origin: row.get(26)?,
            predecessor_run_id: row.get(27)?,
            superseded_origin: row.get(28)?,
            record_version: row.get(29)?,
            clear_ack_at_ms: row.get(30)?,
            clear_ack_reason: row.get(31)?,
            clear_ack_record_version: row.get(32)?,
            clear_ack_predecessor_run_id: row.get(33)?,
            clear_ack_record_origin: row.get(34)?,
            refused_target_spec: row.get(35)?,
            refused_family: row.get(36)?,
        })
    }

    #[expect(clippy::too_many_lines)]
    fn into_record(self) -> Result<RunRecord, SyncError> {
        let run_id = self
            .run_id
            .map(|value| read_id(value, SyncField::RunId))
            .transpose()?
            .map(RunId::from_raw);
        let writer_epoch = self
            .writer_epoch
            .map(|value| read_id(value, SyncField::WriterEpoch))
            .transpose()?
            .map(WriterEpoch::from_raw);
        let process_id = self
            .process_id
            .map(|value| {
                u32::try_from(value).map_err(|_| SyncError::Unknown {
                    field: SyncField::ProcessId,
                    value: value.to_string(),
                })
            })
            .transpose()?;
        let fence = match (self.fence_device, self.fence_inode) {
            (Some(device), Some(inode)) => Some(FenceIdentity {
                device: read_id(device, SyncField::FenceDevice)?,
                inode: read_id(inode, SyncField::FenceInode)?,
            }),
            _ => None,
        };
        let mode = self.mode.as_deref().map(RecordedMode::parse);
        let stop_reason = self
            .stop_reason
            .as_deref()
            .map(StopReason::parse)
            .transpose()?;
        let cursor_origin = self
            .cursor_origin
            .as_deref()
            .map(CursorOrigin::parse)
            .transpose()?;
        let eligibility = match self.continuous_eligibility.as_deref() {
            Some(value) => ContinuousEligibility::parse(value)?,
            None => ContinuousEligibility::NotEvaluated,
        };
        let disposition = TerminalDisposition::parse(&self.disposition)?;
        let origin = RecordOrigin::parse(&self.record_origin)?;
        let predecessor_run_id = self
            .predecessor_run_id
            .map(|value| read_id(value, SyncField::PredecessorRunId))
            .transpose()?
            .map(RunId::from_raw);
        let superseded_origin = self
            .superseded_origin
            .as_deref()
            .map(RecordOrigin::parse)
            .transpose()?;
        let clear_ack = match (
            self.clear_ack_at_ms,
            self.clear_ack_reason,
            self.clear_ack_record_version,
            self.clear_ack_record_origin.as_deref(),
        ) {
            (Some(cleared_at_ms), Some(reason), Some(record_version), Some(record_origin)) => {
                Some(ClearAck {
                    cleared_at_ms,
                    reason,
                    record_version,
                    predecessor_run_id: self
                        .clear_ack_predecessor_run_id
                        .map(|value| read_id(value, SyncField::ClearAckPredecessorRunId))
                        .transpose()?,
                    record_origin: RecordOrigin::parse(record_origin)?,
                })
            }
            _ => None,
        };
        let refused = match (self.refused_target_spec, self.refused_family) {
            (Some(target_spec), Some(family)) => Some(RefusedRequest {
                target_spec,
                family,
            }),
            _ => None,
        };
        Ok(RunRecord {
            projection: self.projection,
            database_identity: self.database_identity,
            run_id,
            writer_epoch,
            process_id,
            mode,
            fence,
            lifecycle: Lifecycle::parse(&self.lifecycle)?,
            stop_reason,
            cursor: self.cursor,
            cursor_hash: self.cursor_hash,
            cursor_origin,
            observed_head: self.observed_head,
            observed_finalized: self.observed_finalized,
            heartbeat_at_ms: self.heartbeat_at_ms,
            started_at_ms: self.started_at_ms,
            stopped_at_ms: self.stopped_at_ms,
            evidence: EvidenceUsage {
                rows: self.evidence_rows,
                bytes: self.evidence_bytes,
                checkpoint: self.checkpoint_identity,
            },
            continuous: ContinuousObservation {
                eligibility,
                observed_finalized: self.continuous_observed_finalized,
                observed_at_ms: self.continuous_observed_at_ms,
            },
            last_error: self.last_error,
            disposition,
            origin,
            predecessor_run_id,
            superseded_origin,
            record_version: self.record_version,
            clear_ack,
            refused,
        })
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::sync::fence::ProjectionWriterGuard;

    fn database(dir: &Path) -> PathBuf {
        let path = dir.join("degenbot.db");
        crate::ops::create_new_database(&path).unwrap();
        path
    }

    fn request(now_ms: i64) -> RunStart {
        RunStart {
            mode: Mode::Continuous,
            target_spec: Some("finalized".to_string()),
            family: Some("aave".to_string()),
            pending_action_resolved: false,
            now_ms,
        }
    }

    /// A stopped, `InterventionRequired` run on `aave-market:1`, and its record.
    fn stopped_run(database: &Path) -> (RunRecord, FenceIdentity) {
        let mut conn = Connection::open(database).unwrap();
        let registry = RunRegistry::new(database).unwrap();
        let projection = ProjectionId::aave_market(database, 1).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(database, std::slice::from_ref(&projection)).unwrap();
        let started = registry.start(&mut conn, &guard, request(1_000)).unwrap();
        registry
            .stop(
                &mut conn,
                &started,
                RunOutcome {
                    reason: StopReason::FinalizedUnsupported,
                    last_error: None,
                },
                2_000,
            )
            .unwrap();
        drop(guard);
        let record = registry.load(&conn, &projection).unwrap().unwrap();
        let fence = record.fence.expect("the run recorded its fence");
        (record, fence)
    }

    /// The guarded clear reports WHICH authority refused it. The maintenance fence
    /// and the write open are the database's — a held fence is the operator's
    /// contention verdict — while the record's own read and acknowledgement are
    /// coordination's — a `SyncError::Db` a record read carries stays
    /// coordination's. Collapsing the two would relabel a pre-existing
    /// coordination refusal as a database one.
    #[test]
    fn the_guarded_clear_names_the_authority_that_refused_it() {
        let dir = tempfile::tempdir().unwrap();
        let database = database(dir.path());
        let registry = RunRegistry::new(&database).unwrap();
        let projection = ProjectionId::aave_market(&database, 1).unwrap();

        assert!(
            matches!(
                registry.acknowledge_updater(
                    &projection,
                    "operator cleared the updater record",
                    1_000,
                ),
                Err(UpdaterClearError::Coordination(SyncError::RecordMissing {
                    projection: refused,
                })) if refused == projection.key()
            ),
            "a projection with no record is a coordination refusal"
        );

        let held = MaintenanceGuard::acquire(&database).unwrap();
        assert!(
            matches!(
                registry.acknowledge_updater(
                    &projection,
                    "operator cleared the updater record",
                    1_000,
                ),
                Err(UpdaterClearError::Database(DbError::MaintenanceHeld { .. }))
            ),
            "a held maintenance fence is a database refusal"
        );
        drop(held);

        let (record, fence) = stopped_run(&database);
        let cleared = registry
            .acknowledge_updater(&projection, "operator cleared the updater record", 3_000)
            .unwrap();
        assert_eq!(cleared.projection(), &projection);
        assert_eq!(
            cleared.acknowledgement().record_version,
            record.record_version + 1
        );
        assert_eq!(
            cleared.acknowledgement().record_origin,
            RecordOrigin::RunOwned
        );
        assert_eq!(cleared.fence(), fence);

        let mut conn = Connection::open(&database).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(&database, std::slice::from_ref(&projection)).unwrap();
        registry
            .start(&mut conn, &guard, request(4_000))
            .expect("the clearance admits the next acquisition");
    }

    /// An active record whose own fence identity was never recorded has
    /// nothing to reconcile the held lock against: unverifiable is
    /// `Compromised`, never `Live`.
    #[test]
    fn an_active_record_with_no_fence_identity_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let database = database(dir.path());
        let mut conn = Connection::open(&database).unwrap();
        let registry = RunRegistry::new(&database).unwrap();
        let projection = ProjectionId::aave_market(&database, 1).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(&database, std::slice::from_ref(&projection)).unwrap();
        registry.start(&mut conn, &guard, request(1_000)).unwrap();
        let mut record = registry.load(&conn, &projection).unwrap().unwrap();
        let fence = record.fence.expect("the run recorded its fence");
        assert!(record.is_active(), "a started run is active");
        record.cursor = Some(1_000);
        assert_eq!(
            record.health(FenceProbe::Held(fence), Some(1_000), 1_500),
            Health::Live,
            "the same record with its fence identity and cursor reconciles to LIVE"
        );
        record.fence = None;
        assert_eq!(
            record.health(FenceProbe::Held(fence), Some(1_000), 1_500),
            Health::Compromised,
            "an active record with no fence identity has no verifiable owner"
        );
    }

    /// A run's terminal outcome is its record's last write. The terminal door
    /// overwrote the lifecycle directly, so a second terminal write replaced the
    /// first; the machine's transition is the only door now.
    #[test]
    fn a_terminal_record_refuses_a_later_terminal_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let database = database(dir.path());
        let mut conn = Connection::open(&database).unwrap();
        let registry = RunRegistry::new(&database).unwrap();
        let projection = ProjectionId::aave_market(&database, 1).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(&database, std::slice::from_ref(&projection)).unwrap();
        let started = registry.start(&mut conn, &guard, request(1_000)).unwrap();
        registry
            .stop(
                &mut conn,
                &started,
                RunOutcome {
                    reason: StopReason::TargetComplete,
                    last_error: None,
                },
                2_000,
            )
            .expect("the first terminal outcome is the edge's own target");

        let refused = registry
            .stop(
                &mut conn,
                &started,
                RunOutcome {
                    reason: StopReason::InternalFailure,
                    last_error: Some("a later failure".to_string()),
                },
                3_000,
            )
            .expect_err("a stopped record is not a legal source for a second terminal write");
        assert!(
            matches!(
                refused,
                SyncError::Transition {
                    from: Lifecycle::Stopped,
                    to: Lifecycle::Failed
                }
            ),
            "{refused:?}"
        );
    }

    /// The refusal leaves the record stating the outcome that ended the run, not
    /// the one a later writer tried to replace it with.
    #[test]
    fn different_terminal_causes_do_not_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let database = database(dir.path());
        let mut conn = Connection::open(&database).unwrap();
        let registry = RunRegistry::new(&database).unwrap();
        let projection = ProjectionId::aave_market(&database, 1).unwrap();
        let guard =
            ProjectionWriterGuard::acquire(&database, std::slice::from_ref(&projection)).unwrap();
        let started = registry.start(&mut conn, &guard, request(1_000)).unwrap();
        registry
            .stop(
                &mut conn,
                &started,
                RunOutcome {
                    reason: StopReason::ObservationExhausted,
                    last_error: None,
                },
                2_000,
            )
            .expect("the run records the outcome that ended it");

        for reason in [
            StopReason::FenceCompromised,
            StopReason::ObservationExhausted,
        ] {
            let refused = registry
                .stop(
                    &mut conn,
                    &started,
                    RunOutcome {
                        reason,
                        last_error: Some(format!("{reason:?}")),
                    },
                    3_000,
                )
                .expect_err("a terminal record refuses every later terminal write");
            assert!(
                matches!(
                    refused,
                    SyncError::Transition {
                        from: Lifecycle::Stopped,
                        to: _
                    }
                ),
                "{reason:?}: {refused:?}"
            );
        }

        let record = registry.load(&conn, &projection).unwrap().unwrap();
        assert_eq!(record.stop_reason, Some(StopReason::ObservationExhausted));
        assert_eq!(
            record.disposition,
            StopReason::ObservationExhausted.disposition()
        );
        assert_eq!(record.stopped_at_ms, Some(2_000));
        assert_eq!(record.last_error, None);
    }
}
