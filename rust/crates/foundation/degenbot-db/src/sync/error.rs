use thiserror::Error;

use crate::error::DbError;
use crate::sync::lifecycle::{DeclaredClear, Lifecycle, PendingAction, TerminalDisposition};

/// A refusal from the coordination substrate: fence acquisition, run
/// admission, or a compare-and-swap that no longer holds.
#[derive(Debug, Error)]
pub enum SyncError {
    /// The underlying file or `SQLite` failure.
    #[error(transparent)]
    Db(#[from] DbError),

    /// Another writer holds this projection's exclusive fence, and the bounded
    /// acquisition retry expired.
    #[error("{projection} is held by another writer at {lock_path}")]
    MarketHeld {
        /// The refused projection's key.
        projection: String,
        /// The held fence path.
        lock_path: String,
    },

    /// The record's `InterventionRequired` disposition has no acknowledgement
    /// pinned to its current `record_version`.
    #[error("{projection} requires {declared} before any new run")]
    ClearRequired {
        /// The blocked projection's key.
        projection: String,
        /// The administrative clear the record declares.
        declared: DeclaredClear,
    },

    /// The record's `OperatorActionRequired` disposition still describes the
    /// request this acquisition repeats.
    #[error("{projection} holds a pending {pending} action")]
    OperatorActionPending {
        /// The blocked projection's key.
        projection: String,
        /// The action the operator must take.
        pending: PendingAction,
    },

    /// The caller's run identity or epoch was superseded by a later
    /// acquisition, so the successor record is authoritative and this write
    /// must not land.
    #[error("{projection} was superseded (expected run {expected_run}, epoch {expected_epoch})")]
    StaleWriter {
        /// The projection whose record moved on.
        projection: String,
        /// The refused run identity.
        expected_run: u64,
        /// The refused writer epoch.
        expected_epoch: u64,
    },

    /// The record moved — or appeared, or vanished — between the caller's read
    /// and its conditional write.
    #[error("{projection} changed (record_version {expected_version:?} != {current_version:?})")]
    RecordChanged {
        /// The projection whose record moved.
        projection: String,
        /// The version the caller conditioned on; `None` when it expected no
        /// predecessor.
        expected_version: Option<i64>,
        /// The version the record carries; `None` when no record exists.
        current_version: Option<i64>,
    },

    /// The subject belongs to another database: a projection, a maintenance
    /// hold, or a guard cannot authorize a write on this file.
    #[error("{subject} belongs to {database}, not this registry's {registry}")]
    DatabaseMismatch {
        /// What names the other database (a projection key or a hold).
        subject: String,
        /// The database the subject names.
        database: String,
        /// The registry's own canonical database.
        registry: String,
    },

    /// The guard does not hold this projection's scope, so it authorizes
    /// nothing here.
    #[error("the guard holds no scope for {projection}")]
    ScopeNotHeld {
        /// The unheld projection.
        projection: String,
    },

    /// The record belongs to an active run, which a run-less diagnostic never
    /// replaces: normal writer supersession owns that case, even when the
    /// active run's fence is provably free.
    #[error("{projection} has an active run; a diagnostic cannot replace it")]
    RunActive {
        /// The projection whose run is still active.
        projection: String,
    },

    /// The caller named a different administrative clear than the record
    /// declares, so the acknowledgement is not the one the outcome requires.
    #[error("{projection} declares {expected}, not {declared}")]
    ClearMismatch {
        /// The projection whose record was inspected.
        projection: String,
        /// The clear the caller named.
        declared: DeclaredClear,
        /// The clear the record's outcome declares.
        expected: DeclaredClear,
    },

    /// The projection's fence cannot be reconciled with the registry: it is
    /// missing, or its device+inode is not the recorded one, while a run is
    /// active. Never an automatic takeover.
    #[error("{projection} fence is compromised: {fault}")]
    FenceCompromised {
        /// The compromised projection.
        projection: String,
        /// What could not be reconciled.
        fault: String,
    },

    /// No registry record exists for the projection.
    #[error("no run record for {projection}")]
    RecordMissing {
        /// The projection without a record.
        projection: String,
    },

    /// The record carries no intervention to acknowledge.
    #[error("{projection} has no pending intervention (disposition {disposition})")]
    NothingToClear {
        /// The projection whose record was inspected.
        projection: String,
        /// The disposition it actually carries.
        disposition: TerminalDisposition,
    },

    /// The lifecycle machine refuses this edge.
    #[error("{from} cannot become {to}")]
    Transition {
        /// The state the caller is in.
        from: Lifecycle,
        /// The state it requested.
        to: Lifecycle,
    },

    /// The guard and the registry name different databases, so the guard's
    /// fence proves nothing about the record.
    #[error("the fence guard holds {guard}, but the registry is {registry}")]
    GuardMismatch {
        /// The guard's canonical database.
        guard: String,
        /// The registry's canonical database.
        registry: String,
    },

    /// A stored vocabulary value is not one this binary knows.
    #[error("{field} has an unknown value {value:?}")]
    Unknown {
        /// The field carrying the value.
        field: &'static str,
        /// The unrecognized value.
        value: String,
    },

    /// A multi-scope acquisition named no scopes.
    #[error("a run needs at least one projection scope")]
    NoScopes,
}

impl From<rusqlite::Error> for SyncError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(DbError::Sqlite(error))
    }
}
