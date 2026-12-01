use alloy::primitives::B256;
use thiserror::Error;

use crate::error::DbError;
use crate::sync::continuous::{EvidenceError, PruneError};
use crate::sync::lifecycle::{
    CursorOrigin, DeclaredClear, Lifecycle, PendingAction, StopReason, TerminalDisposition,
};

/// Why a chunk capability refused the claim it was handed, decided before the
/// relational apply runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ChunkRefusal {
    /// The stored origin is `Unknown` (a pool exchange row with no origin
    /// recorded, or an ambiguous migrated claim): the numeric claim cannot be
    /// trusted, and an administrative reset must establish a bootstrap start
    /// first.
    #[error("the stored cursor origin is unknown: an administrative reset is required")]
    ResetRequired,

    /// A continuous claim — the stored origin, or the mode the caller asked for —
    /// cannot advance through a backfill chunk.
    #[error("the claim is continuous: a backfill chunk cannot advance it")]
    ModeMismatch,

    /// `ColdBoot` claims no position, so a terminal hash beside it contradicts the
    /// origin. The numeric column is not a completeness claim here: activation stamps
    /// the deployment block into it as the "activated here" marker, and the first
    /// chunk's commit writes over that stamp.
    #[error(
        "a cold-boot chunk needs no claim, but the row holds height {height:?} and hash {hash:?}"
    )]
    ColdBootClaim {
        /// The stored numeric column, which is only an activation stamp here.
        height: Option<u64>,
        /// The stored terminal hash, which a bootstrap start must not carry.
        hash: Option<B256>,
    },

    /// `Forward` names an exact position, so the pair must be complete.
    #[error("a forward chunk needs a height and its terminal hash, but the row holds height {height:?} and hash {hash:?}")]
    ForwardClaim {
        /// The stored numeric claim, which a forward cursor requires.
        height: Option<u64>,
        /// The stored terminal hash, which a forward cursor requires.
        hash: Option<B256>,
    },

    /// A pool scope's `Forward` origin names the marker it resumes from, so an
    /// origin with no stored marker cannot resume.
    #[error("the stored origin is forward, but the exchange holds no last_update_block marker")]
    PoolMarkerMissing,

    /// A pool scope's `ColdBoot` origin claims no position and begins at block 1,
    /// so a stored marker contradicts the origin.
    #[error("the stored origin is a cold boot, but the exchange already holds marker {marker}")]
    PoolMarkerStamped {
        /// The stored marker the cold boot contradicts.
        marker: u64,
    },

    /// The chunk's whole range sits at or below the stored cursor: the target is
    /// already covered, so the run stops clean instead of replaying it.
    #[error("the terminal block {terminal} is at or below the stored cursor {stored}")]
    AlreadyAdvanced {
        /// The chunk's terminal height.
        terminal: u64,
        /// The stored authoritative height.
        stored: u64,
    },

    /// The chunk straddles the stored position: part of it is already covered, so
    /// it is neither a forward chunk nor an already-advanced one.
    #[error("the first block {first} does not advance past the stored cursor {stored}")]
    NotForward {
        /// The chunk's first block height.
        first: u64,
        /// The stored authoritative height.
        stored: u64,
    },

    /// A forward chunk continues at the very next height, so a gap is a violated
    /// evidence invariant even when the parent hash happens to match.
    #[error("the first block {first} does not continue {stored}: a chunk starts at the stored height plus one")]
    Gap {
        /// The chunk's first block height.
        first: u64,
        /// The stored authoritative height.
        stored: u64,
    },

    /// The first block must belong to the market's own chain.
    #[error("the first block is on chain {chain}, but the market is on chain {market}")]
    FirstChain {
        /// The first block's chain.
        chain: u64,
        /// The market's chain.
        market: u64,
    },

    /// The terminal block must belong to the market's own chain.
    #[error("the terminal block is on chain {chain}, but the market is on chain {market}")]
    TerminalChain {
        /// The terminal block's chain.
        chain: u64,
        /// The market's chain.
        market: u64,
    },

    /// The first block must build on the stored terminal hash, so a mid-run chain
    /// replacement is caught before the apply.
    ///
    /// A forward claim is one numeric position plus one terminal hash, so a
    /// stored terminal the chain no longer states is the noncanonical stored
    /// parent its detect-and-reset contract names (ADR-111 D4): nothing about
    /// the chunk is a continuation, and no retry reads a different answer. Only
    /// continuous progress recovers in place, and it never reaches this refusal
    /// because its own branch proof is a canonical header read taken before any
    /// transaction opens.
    #[error("the first block builds on {parent:?}, not the stored terminal hash {expected:?}")]
    ParentMismatch {
        /// The first block's parent hash.
        parent: B256,
        /// The stored terminal hash.
        expected: B256,
    },

    /// The committed range end is the terminal height, so it cannot sit below the
    /// chunk's first block.
    #[error("the terminal block {terminal} sits below the first block {first}")]
    TerminalBelowFirst {
        /// The chunk's first block height.
        first: u64,
        /// The chunk's terminal height.
        terminal: u64,
    },

    /// The stored origin is not continuous, so no continuous chunk can advance
    /// it: a continuous run resumes only the claim its own origin states.
    #[error("the stored cursor origin is {origin:?}: a continuous chunk cannot advance it")]
    NotContinuous {
        /// The stored origin the caller offered.
        origin: CursorOrigin,
    },

    /// The market claims a continuous cursor but stores no branch cursor row.
    /// The evidence that names the exact unfinalized position is the one a
    /// continuous run cannot reconstruct, so the claim needs a reset.
    #[error("the market stores no continuous branch cursor")]
    BranchMissing,

    /// The chunk's evidence belongs to another market, so committing it would
    /// write one market's frame into another market's branch.
    #[error("the evidence names market {evidence}, not the market {market} this writer drives")]
    MarketMismatch {
        /// The market the evidence names.
        evidence: i64,
        /// The market this writer projects.
        market: i64,
    },

    /// The run's lifecycle admits no new unit.
    #[error("the run is {lifecycle} and admits no chunk")]
    Dormant {
        /// The lifecycle that refused the unit.
        lifecycle: Lifecycle,
    },

    /// The chunk's evidence carries a static checkpoint, but a capturing commit
    /// writes the checkpoint its apply returns. One chunk writes at most one
    /// checkpoint at its terminal, so the capturing door refuses evidence that
    /// already states one rather than insert both.
    #[error(
        "the chunk's evidence carries a checkpoint, which a capturing commit writes through its apply"
    )]
    CheckpointProvided,
}

impl ChunkRefusal {
    /// The terminal stop reason this refusal maps to: an unresumable origin and a
    /// stored parent the chain no longer states both need an administrative
    /// reset, a mode disagreement is the operator's own choice, an already
    /// covered range stops clean, and evidence that is not a continuation is a
    /// violated invariant.
    #[must_use]
    pub const fn stop_reason(self) -> StopReason {
        match self {
            Self::ResetRequired | Self::BranchMissing | Self::ParentMismatch { .. } => {
                StopReason::ResetRequired
            }
            Self::ModeMismatch | Self::NotContinuous { .. } => StopReason::ModeMismatch,
            Self::AlreadyAdvanced { .. } => StopReason::AlreadyAdvanced,
            Self::ColdBootClaim { .. }
            | Self::ForwardClaim { .. }
            | Self::PoolMarkerMissing
            | Self::PoolMarkerStamped { .. }
            | Self::NotForward { .. }
            | Self::Gap { .. }
            | Self::FirstChain { .. }
            | Self::TerminalChain { .. }
            | Self::TerminalBelowFirst { .. }
            | Self::MarketMismatch { .. }
            | Self::CheckpointProvided
            | Self::Dormant { .. } => StopReason::InternalFailure,
        }
    }
}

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

    /// A typed continuous-evidence value could not state the row it came from
    /// or the row it must become.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),

    /// The recovery evidence a commit or an idle reap must bound no longer proves
    /// the market's branch, so nothing was pruned, appended, or mirrored: the
    /// caller's transaction rolls the whole write back with this refusal.
    #[error(transparent)]
    RecoveryEvidence(Box<PruneError>),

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

    /// A capability was handed the wrong scope shape: an Aave backfill writer
    /// drives exactly one market, a pool writer drives one chain's exchange
    /// scopes, and every scope-aware write names each held scope exactly once.
    #[error("a capability was handed a scope shape it cannot drive: {scopes:?}")]
    ScopeShape {
        /// The held scopes' registry keys.
        scopes: Vec<String>,
    },

    /// A chunk capability refused the claim it was handed, before any write.
    #[error("{projection} refused the claim: {refusal}")]
    Refused {
        /// The refused projection's key.
        projection: String,
        /// The typed refusal.
        refusal: ChunkRefusal,
    },

    /// The authoritative cursor moved after the chunk named it: an
    /// expected-parent or expected-cursor mismatch inside a valid epoch, which
    /// backfill answers by re-reading and verifying canonicity rather than
    /// adopting the new position.
    #[error("{0}")]
    CursorMoved(Box<CursorMove>),
}

/// One side of a moved-cursor refusal. A dimension its source does not carry is
/// `None`: the run registry mirror has no chain, while the market row always does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorClaim {
    /// The chain the cursor belongs to, for an authoritative market row.
    pub chain: Option<u64>,
    /// The numeric range end, in the stored column's own domain.
    pub height: Option<i64>,
    /// The terminal hash as its source spells it.
    pub hash: Option<String>,
    /// The completeness claim.
    pub origin: Option<CursorOrigin>,
}

/// The two cursors a moved-cursor refusal names: the one the chunk expected, and
/// the one it found. Boxed inside [`SyncError::CursorMoved`] so every error the
/// coordination substrate returns stays small.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorMove {
    /// The projection whose cursor moved.
    pub projection: String,
    /// The cursor the chunk named.
    pub expected: CursorClaim,
    /// The cursor the source now holds.
    pub current: CursorClaim,
}

impl std::fmt::Display for CursorMove {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} cursor moved (expected {:?}, found {:?})",
            self.projection, self.expected, self.current
        )
    }
}

impl SyncError {
    /// The terminal stop reason this coordination refusal records: a lost fence
    /// and a moved cursor keep their own classes, a held market and a superseded
    /// writer are settled by the supervisor's next acquisition, and a lifecycle,
    /// evidence, or database-decode defect needs a person.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            Self::FenceCompromised { .. } => StopReason::FenceCompromised,
            Self::CursorMoved(_) => StopReason::CursorMoved,
            Self::Refused { refusal, .. } => refusal.stop_reason(),
            Self::MarketHeld { .. } | Self::StaleWriter { .. } => StopReason::AnchorUnavailable,
            Self::Db(error) => error.stop_reason(),
            _ => StopReason::InternalFailure,
        }
    }

    /// The [`Self::CursorMoved`] outcome for one expected/found pair.
    #[must_use]
    pub fn cursor_moved(projection: &str, expected: CursorClaim, current: CursorClaim) -> Self {
        Self::CursorMoved(Box::new(CursorMove {
            projection: projection.to_string(),
            expected,
            current,
        }))
    }
}

impl From<rusqlite::Error> for SyncError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(DbError::Sqlite(error))
    }
}

impl From<PruneError> for SyncError {
    fn from(error: PruneError) -> Self {
        match error {
            PruneError::Sync(error) => error,
            error => Self::RecoveryEvidence(Box::new(error)),
        }
    }
}
