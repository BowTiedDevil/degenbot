//! Typed read refusals: the policy verdict, never a string.

use alloy::primitives::B256;
use thiserror::Error;

use crate::error::DbError;
use crate::projection::ProjectionError;
use crate::read_session::status::ScopeStatus;
use crate::sync::error::SyncError;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{Health, Lifecycle};

/// Why an active run's fence is stale, so the diagnostic names the cause
/// without collapsing the policy class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StaleCause {
    /// The fence file is present and free while the record says a run is
    /// active: stale immediately, even inside the heartbeat grace period.
    #[error("the projection writer fence is free under an active run")]
    FenceFree,
    /// The fence is held, but the writer's heartbeat is past its grace period.
    #[error("the writer's heartbeat is {heartbeat_age_ms}ms old, past its grace period")]
    HeartbeatOld {
        /// How old the recorded heartbeat is at the read's clock.
        heartbeat_age_ms: i64,
    },
    /// The fence is held and the record carries no heartbeat at all.
    #[error("the run records no heartbeat")]
    NoHeartbeat,
}

/// Why a read policy refused the scope, carrying the status it judged.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    /// No run record exists for the scope, so there is no status to trust.
    #[error("no run record exists")]
    NoStatus,
    /// The record's lifecycle is not `Following`.
    #[error("lifecycle is {lifecycle}, not following")]
    NotFollowing {
        /// The lifecycle the record carries.
        lifecycle: Lifecycle,
    },
    /// The active run is stale: its fence is free, or its heartbeat outlived
    /// the grace period.
    #[error("the active run is stale: {cause}")]
    Stale {
        /// Which staleness the status derived.
        cause: StaleCause,
    },
    /// The fence is missing, or its identity is not the recorded one.
    #[error("the projection fence cannot be reconciled: {fault}")]
    Compromised {
        /// What could not be reconciled.
        fault: String,
    },
    /// The derived health admits no current read (lagging, or no health at
    /// all).
    #[error("derived health is {health:?}, not live")]
    NotLive {
        /// The health the record derives.
        health: Health,
    },
    /// The scope family has no finalized Aave witness: only an Aave market's
    /// exact cursor can be proven settled, so a pool scope never mints one.
    #[error("the {family:?} scope family has no finalized Aave cursor")]
    UnsupportedFamily {
        /// The family that cannot be proven.
        family: ProjectionFamily,
    },
    /// The scope stores no exact projection cursor, so it has no position a
    /// finalized proof could certify.
    #[error("the scope stores no exact projection cursor")]
    MissingCursor,
    /// The cursor claims a bootstrap start: no exact position and no hash.
    #[error("the stored cursor origin is cold boot, which claims no exact position")]
    ColdBoot,
    /// The cursor claims an ambiguous migrated numeric state, which needs a
    /// reset before any position can be trusted.
    #[error("the stored cursor origin is unknown, so no exact position can be trusted")]
    Unknown,
    /// The stored terminal cursor height is not the one the peek read.
    #[error(
        "the stored terminal cursor height changed from {peeked} to {stored} between the peek \
         and the proof"
    )]
    CursorAdvanced {
        /// The height the coherent peek read.
        peeked: u64,
        /// The height the proof transaction read.
        stored: u64,
    },
    /// The stored exact hash is not the canonical one the provider certified at
    /// that height.
    ///
    /// The conflict is boxed because every read door returns this error: two
    /// inline hashes would make the `Result`'s error the larger half of every
    /// read signature.
    #[error("the stored exact cursor is not the certified canonical position: {conflict}")]
    NoncanonicalCursor {
        /// The hashes that disagree.
        conflict: Box<CursorHashConflict>,
    },
    /// The stored cursor sits above the actual finalized watermark.
    #[error("the cursor at {cursor_height} is above the finalized watermark {watermark}")]
    AboveFinalized {
        /// The height the proof transaction read.
        cursor_height: u64,
        /// The actual finalized watermark the provider reported.
        watermark: u64,
    },
}

/// The two hashes a noncanonical cursor refusal reports: what the scope stores
/// and what the provider certified at the same height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorHashConflict {
    /// The hash the proof transaction read.
    pub stored: B256,
    /// The canonical hash the provider reported.
    pub canonical: B256,
}

impl std::fmt::Display for CursorHashConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "stored {:#x}, certified canonical {:#x}",
            self.stored, self.canonical
        )
    }
}

/// A refused read session: the owning failure, evidence the policy has
/// outlived, or the status that refused a current read.
#[derive(Debug, Error)]
pub enum ReadError {
    /// The database or transaction failure underneath the session.
    #[error(transparent)]
    Db(#[from] DbError),

    /// The coordination read (registry record, fence probe) failed.
    #[error(transparent)]
    Sync(#[from] SyncError),

    /// The exact projection cursor cannot be read as an exact identity.
    #[error(transparent)]
    Projection(#[from] ProjectionError),

    /// The evidence is older than the policy's bound. The policy reads the
    /// scope's status first, so this refusal carries the snapshot the stale
    /// evidence would have judged.
    #[error("the {projection} observation is {age_ms}ms old, past the {bound_ms}ms bound")]
    ObservationStale {
        /// The scope the evidence was offered for.
        projection: ProjectionId,
        /// The evidence's age at the session's clock.
        age_ms: i64,
        /// The policy's bound.
        bound_ms: i64,
        /// The status this transaction read before refusing.
        status: Box<ScopeStatus>,
    },

    /// The policy refused the scope and the closure never ran.
    #[error("{projection} does not admit the requested read: {refusal}")]
    Refused {
        /// The scope the read was asked for.
        projection: ProjectionId,
        /// The status the refusal was judged from.
        status: Box<ScopeStatus>,
        /// Why the status does not admit a current read.
        #[source]
        refusal: Refusal,
    },
}

impl ReadError {
    /// A policy refusal carrying the status this transaction judged.
    pub(super) fn refused(scope: &ProjectionId, status: ScopeStatus, refusal: Refusal) -> Self {
        Self::Refused {
            projection: scope.clone(),
            status: Box::new(status),
            refusal,
        }
    }
}

impl From<rusqlite::Error> for ReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(DbError::Sqlite(error))
    }
}
