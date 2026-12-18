//! Typed read refusals: the policy verdict, never a string.

use alloy::primitives::B256;
use thiserror::Error;

use crate::error::DbError;
use crate::read::ExchangeFamily;
use crate::read_session::pools::PoolRef;
use crate::read_session::status::ScopeStatus;
use crate::sync::error::SyncError;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{CursorOrigin, Health, Lifecycle};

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

/// Why a scope cannot join a multi-scope read on one session.
///
/// A status set is only coherent when every scope it names is read from the
/// session's own database, so a foreign scope is refused rather than silently
/// judged against the wrong file.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScopeError {
    /// The scope belongs to a different database than the session's.
    #[error("the {scope} scope is not on the session's database {}", session.display())]
    ForeignDatabase {
        /// The canonical database the session reads.
        session: std::path::PathBuf,
        /// The scope the caller asked for.
        scope: ProjectionId,
    },

    /// The scope's family is not one a pool-exchange read covers.
    #[error("the {family:?} scope family is not a pool exchange")]
    UnsupportedFamily {
        /// The family the caller asked for.
        family: ProjectionFamily,
    },

    /// The scope's family is not the Aave market family an Aave read covers.
    #[error("the {family:?} scope family is not an Aave market")]
    NotAnAaveMarket {
        /// The family the caller asked for.
        family: ProjectionFamily,
    },

    /// The scope belongs to another chain than the relational read it
    /// accompanies.
    #[error("the {scope} scope is not on chain {chain_id}")]
    ForeignChain {
        /// The chain the relational read names.
        chain_id: i64,
        /// The scope the caller asked for.
        scope: ProjectionId,
    },

    /// A pool-family door was asked on a scope that names only a chain.
    #[error(
        "the pool-family read on chain {chain_id} needs a family scope, and this scope names none"
    )]
    ChainScopeHasNoFamily {
        /// The chain the chain-only scope reads.
        chain_id: i64,
    },

    /// The pool reference names the other family than the session's scope, so
    /// the session holds no rows it could answer with.
    #[error("the {reference:?} pool reference is not a {family:?} pool")]
    PoolFamilyMismatch {
        /// The family the session's scope reads.
        family: ExchangeFamily,
        /// The reference the caller asked for.
        reference: PoolRef,
    },
}

/// Which side of the cursor agreement a fault names: the authoritative
/// `aave_v3_markets` row, or the run registry's mirror of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorSource {
    /// The market row's cursor, the authority every read certifies against.
    Market,
    /// The run registry's mirrored copy of that cursor.
    Registry,
}

impl std::fmt::Display for CursorSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Market => "the aave_v3_markets cursor",
            Self::Registry => "the registry cursor",
        })
    }
}

/// Why a scope's committed cursor cannot be read as one exact position.
///
/// The authoritative market triple and the registry's mirror of it must name the
/// same committed height, the same nonzero block hash, and the same completeness
/// claim; anything less refuses, so no read can certify a position only one side
/// names.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CursorError {
    /// The scope's market has no row, so it has no authoritative cursor.
    #[error("no aave_v3_markets row {market_id} for the scope")]
    MissingMarket {
        /// The market the scope names.
        market_id: i64,
    },

    /// A stored cursor height is not a block height.
    #[error("{side} height {value} is not a block height")]
    Height {
        /// Which side stores the height.
        side: CursorSource,
        /// The stored value.
        value: i64,
    },

    /// A stored cursor hash is not a 32-byte block hash.
    #[error("{side} hash {value:?} is not a block hash")]
    Hash {
        /// Which side stores the hash.
        side: CursorSource,
        /// The stored value.
        value: String,
    },

    /// A stored cursor hash names no block.
    #[error("{side} hash is the zero hash, which names no block")]
    ZeroHash {
        /// Which side stores the hash.
        side: CursorSource,
    },

    /// The mirror and the market name different heights.
    #[error("the registry cursor {registry} disagrees with the market cursor {market}")]
    HeightDisagreement {
        /// The height the registry's mirror names.
        registry: u64,
        /// The height the market names.
        market: u64,
    },

    /// The mirror and the market name different hashes.
    #[error(
        "the registry cursor hash {registry:#x} disagrees with the market cursor hash {market:#x}"
    )]
    HashDisagreement {
        /// The hash the registry's mirror names.
        registry: B256,
        /// The hash the market names.
        market: B256,
    },

    /// The mirror and the market claim different completeness.
    #[error(
        "the registry cursor origin {registry:?} disagrees with the market cursor origin {market:?}"
    )]
    OriginDisagreement {
        /// The claim the registry's mirror stores.
        registry: Option<CursorOrigin>,
        /// The claim the market stores.
        market: CursorOrigin,
    },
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

    /// The scope's committed cursor cannot be read as one exact position.
    #[error(transparent)]
    Cursor(#[from] CursorError),

    /// A scope cannot join the read this session performs.
    #[error(transparent)]
    Scope(#[from] ScopeError),

    /// A door was asked on a held read whose frozen cut is closing or already
    /// released. The transaction is no longer the fenced, frozen view its doors
    /// promise, so the door refuses instead of reading live unfenced state.
    #[error("the held read is closed")]
    HeldReadClosed,

    /// The handle is in-memory, so no run record or projection fence exists to
    /// judge a current read against. A [`crate::read_session::RequireCurrent`]
    /// read fails closed here rather than deriving health it cannot observe.
    #[error("the in-memory handle carries no run record or fence to admit a current read")]
    UntrackedHandle,

    /// A position read resolved no market for its pool address, so a market
    /// property such as its oracle cannot be answered as "the market names none".
    #[error("the position read resolved no market for this pool address")]
    NoMarket,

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
