use alloy::primitives::{Address, B256};
use thiserror::Error;

use crate::error::DbError;
use crate::sync::continuous::{EvidenceError, PruneError};
use crate::sync::lifecycle::{
    CursorOrigin, DeclaredClear, Lifecycle, PendingAction, StopReason, TerminalDisposition,
};

/// The completeness claim an exchange that carries bootstrap-staged rows still states: the
/// two marker states a staged bootstrap can be interrupted under.
///
/// A bootstrap commits its intermediate batches WITHOUT stating the exchange's marker - rows
/// read at one block cannot be claimed complete before the whole enumeration has been read -
/// so the marker a staged exchange holds is either no marker at all (a first, interrupted
/// bootstrap) or an EARLIER one (a later bootstrap staged rows above the position it states).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedClaim {
    /// No marker at all: the cold-boot claim an interrupted first bootstrap leaves.
    ColdBoot,
    /// An earlier marker: a later bootstrap staged its rows above the stated position.
    Marker(u64),
}

impl std::fmt::Display for StagedClaim {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ColdBoot => formatter.write_str("no completeness marker (a cold-boot claim)"),
            Self::Marker(marker) => write!(formatter, "its marker at block {marker}"),
        }
    }
}

/// What the database holds that claims a block this run's claim does not cover: the
/// pool row a re-insert would collide with, or the V3 map a chunk's events cannot be
/// ordered after. Both ride the one typed refusal because both state the same claim
/// mismatch and name the same remedies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedState {
    /// A pool ROW the base upsert would insert a second time.
    Row,
    /// A pool liquidity MAP stamped ahead of the chunk's first event: the events cannot
    /// be ordered after the stamp, so the map may be bootstrap-staged above the marker
    /// this run resumes from.
    Map {
        /// The block the stored map is stamped at.
        stamp: u64,
        /// The block of the chunk's first liquidity event.
        event: u64,
    },
}

impl std::fmt::Display for StagedState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Row => formatter.write_str("bootstrap-staged pool rows"),
            Self::Map { stamp, event } => write!(
                formatter,
                "a bootstrap-staged liquidity map stamped at block {stamp} that this \
                 run's events at block {event} do not follow"
            ),
        }
    }
}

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

    /// The scope holds BOOTSTRAP-STAGED pool rows: a bootstrap committed them at its read
    /// block and stated no completeness marker for them (it was interrupted or capped), so
    /// this run resumes from a marker those rows are not part of and its base upsert would
    /// INSERT an `(address, chain)` row the database already holds - `SQLITE_CONSTRAINT`
    /// would roll the whole chunk back with nothing to tell the operator why.
    ///
    /// Two doors, and the refusal names both: finish the bootstrap (it claims the rows it
    /// staged), or reset the exchange (the purge discards them).
    #[error(
        "the exchange holds {staged} at {pool} while it states {claim} - this run cannot be ordered after it; remedy: resume initialization (`degenbot pool update`) or reset the exchange (`degenbot pool reset`)"
    )]
    BootstrapStaged {
        /// The pool the staged state belongs to.
        pool: Address,
        /// What the database holds: a row awaiting its claiming commit, or a map
        /// stamped ahead of this run's events.
        staged: StagedState,
        /// The completeness claim the exchange still states.
        claim: StagedClaim,
    },

    /// The V4 twin of [`Self::BootstrapStaged`]. A PoolManager/pool-id pair is not
    /// a V3 pool address, so the managed identity stays typed instead of being
    /// truncated or rendered into the V3 field.
    #[error(
        "the exchange holds {staged} for V4 PoolManager {manager} pool {pool_hash} while it states {claim} - this run cannot be ordered after it; remedy: resume initialization (`degenbot pool update`) or reset the exchange (`degenbot pool reset`)"
    )]
    BootstrapStagedV4 {
        /// The `PoolManager` that owns the staged pool.
        manager: Address,
        /// The managed pool's bytes32 `PoolId` (its database `pool_hash`).
        pool_hash: B256,
        /// A staged row or a map stamped ahead of this run's events.
        staged: StagedState,
        /// The completeness claim the exchange still states.
        claim: StagedClaim,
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
            Self::AlreadyAdvanced { .. } => StopReason::AlreadyAdvanced,
            // Staged rows are an operator's decision, not a retry and not a reset-first
            // dead end: the same request is refused until the state is completed
            // (`pool update`) or cleared (`pool reset`), and both are a DIFFERENT
            // request, so the record must not be the intervention that locks the door the
            // remedy comes through.
            Self::BootstrapStaged { .. } | Self::BootstrapStagedV4 { .. } => {
                StopReason::ModeMismatch
            }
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

/// The stored-vocabulary field a `SyncError::Unknown` refusal was reading.
///
/// A typed field vocabulary keeps raise sites and operator/test branches on the
/// same names instead of letting whichever SQL literal a call site wrote define
/// the classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncField {
    ProjectionKey,
    Mode,
    Lifecycle,
    StopReason,
    Disposition,
    CursorOrigin,
    ContinuousEligibility,
    RecordOrigin,
    RunId,
    WriterEpoch,
    FenceDevice,
    FenceInode,
    PredecessorRunId,
    ClearAckPredecessorRunId,
    ProcessId,
    BlockHeight,
    ObservedFinalized,
    ContinuousObservedFinalized,
    AaveMarketsChainId,
    AaveMarketsLastUpdateBlock,
    AaveMarketsLastUpdateBlockHash,
    AaveMarketsCursorOrigin,
}

impl SyncField {
    /// The column/vocabulary label rendered in refusals.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectionKey => "projection key",
            Self::Mode => "mode",
            Self::Lifecycle => "lifecycle",
            Self::StopReason => "stop reason",
            Self::Disposition => "disposition",
            Self::CursorOrigin => "cursor origin",
            Self::ContinuousEligibility => "continuous eligibility",
            Self::RecordOrigin => "record origin",
            Self::RunId => "run_id",
            Self::WriterEpoch => "writer_epoch",
            Self::FenceDevice => "fence_device",
            Self::FenceInode => "fence_inode",
            Self::PredecessorRunId => "predecessor_run_id",
            Self::ClearAckPredecessorRunId => "clear_ack_predecessor_run_id",
            Self::ProcessId => "process_id",
            Self::BlockHeight => "block height",
            Self::ObservedFinalized => "observed_finalized",
            Self::ContinuousObservedFinalized => "continuous_observed_finalized",
            Self::AaveMarketsChainId => "aave_v3_markets.chain_id",
            Self::AaveMarketsLastUpdateBlock => "aave_v3_markets.last_update_block",
            Self::AaveMarketsLastUpdateBlockHash => "aave_v3_markets.last_update_block_hash",
            Self::AaveMarketsCursorOrigin => "aave_v3_markets.cursor_origin",
        }
    }
}

impl std::fmt::Display for SyncField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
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
        field: SyncField,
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

impl CursorClaim {
    /// A claim stating what a source's own columns hold: the chain that source is
    /// authoritative for, the stored numeric height, the terminal hash as that
    /// source spells it, and its completeness claim. A dimension the source does
    /// not carry is `None`.
    pub(crate) const fn new(
        chain: Option<u64>,
        height: Option<i64>,
        hash: Option<String>,
        origin: Option<CursorOrigin>,
    ) -> Self {
        Self {
            chain,
            height,
            hash,
            origin,
        }
    }

    /// A typed cursor as its claim: the terminal hash as the evidence modules
    /// spell it, and the completeness claim stated.
    pub(crate) fn positioned(
        chain: Option<u64>,
        height: Option<i64>,
        hash: Option<B256>,
        origin: CursorOrigin,
    ) -> Self {
        Self::new(
            chain,
            height,
            hash.map(alloy::hex::encode_prefixed),
            Some(origin),
        )
    }

    /// This claim as the source `chain` states it: the authoritative market row
    /// beside a branch position that carries no chain of its own.
    pub(crate) fn on_chain(self, chain: u64) -> Self {
        Self {
            chain: Some(chain),
            ..self
        }
    }

    /// This claim as a source that stores no chain states it: the run registry's
    /// mirror.
    pub(crate) fn mirrored(&self) -> Self {
        Self::new(None, self.height, self.hash.clone(), self.origin)
    }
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
    /// writer record ordinary writer contention (`ContentionLost`, settled by
    /// the supervisor's next acquisition) rather than an anchor fault, a wrapped
    /// database failure keeps its own class, a chunk capability's typed refusal
    /// states its own, and every lifecycle, evidence, or record defect needs a
    /// person.
    ///
    /// Total over every variant: a new coordination refusal does not compile
    /// until this method names the class it records.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            Self::FenceCompromised { .. } => StopReason::FenceCompromised,
            Self::CursorMoved(_) => StopReason::CursorMoved,
            Self::Refused { refusal, .. } => refusal.stop_reason(),
            Self::MarketHeld { .. } | Self::StaleWriter { .. } => StopReason::ContentionLost,
            Self::Db(error) => error.stop_reason(),
            Self::ClearRequired { .. }
            | Self::OperatorActionPending { .. }
            | Self::RecordChanged { .. }
            | Self::DatabaseMismatch { .. }
            | Self::ScopeNotHeld { .. }
            | Self::RunActive { .. }
            | Self::ClearMismatch { .. }
            | Self::RecordMissing { .. }
            | Self::NothingToClear { .. }
            | Self::Transition { .. }
            | Self::GuardMismatch { .. }
            | Self::Evidence(_)
            | Self::RecoveryEvidence(_)
            | Self::Unknown { .. }
            | Self::NoScopes
            | Self::ScopeShape { .. } => StopReason::InternalFailure,
        }
    }

    /// The chunk capability's typed refusal, when this coordination refusal is
    /// one: the caller reads the refusal's own class instead of destructuring
    /// the wrapper's fields.
    #[must_use]
    pub const fn chunk_refusal(&self) -> Option<&ChunkRefusal> {
        match self {
            Self::Refused { refusal, .. } => Some(refusal),
            Self::Db(_)
            | Self::MarketHeld { .. }
            | Self::ClearRequired { .. }
            | Self::OperatorActionPending { .. }
            | Self::StaleWriter { .. }
            | Self::RecordChanged { .. }
            | Self::DatabaseMismatch { .. }
            | Self::ScopeNotHeld { .. }
            | Self::RunActive { .. }
            | Self::ClearMismatch { .. }
            | Self::FenceCompromised { .. }
            | Self::RecordMissing { .. }
            | Self::NothingToClear { .. }
            | Self::Transition { .. }
            | Self::GuardMismatch { .. }
            | Self::Evidence(_)
            | Self::RecoveryEvidence(_)
            | Self::Unknown { .. }
            | Self::NoScopes
            | Self::ScopeShape { .. }
            | Self::CursorMoved(_) => None,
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

#[cfg(test)]
mod tests {
    //! The variant-by-variant coordination table: every chunk claim refusal and
    //! the classes the coordination refusals delegate. The exhaustive matches in
    //! [`ChunkRefusal::stop_reason`] and [`SyncError::stop_reason`] are the
    //! compile-time guard; these tables are the reviewed answer for each variant.

    use super::*;
    use crate::sync::continuous::EvidenceError;
    use crate::sync::lifecycle::Lifecycle;
    use crate::sync::lifecycle::TerminalDisposition;

    /// Every current chunk claim refusal and the stop reason it records.
    fn every_chunk_refusal() -> Vec<(ChunkRefusal, StopReason)> {
        vec![
            (ChunkRefusal::ResetRequired, StopReason::ResetRequired),
            (ChunkRefusal::BranchMissing, StopReason::ResetRequired),
            (
                ChunkRefusal::ParentMismatch {
                    parent: B256::ZERO,
                    expected: B256::repeat_byte(1),
                },
                StopReason::ResetRequired,
            ),
            (
                ChunkRefusal::AlreadyAdvanced {
                    terminal: 100,
                    stored: 100,
                },
                StopReason::AlreadyAdvanced,
            ),
            (
                ChunkRefusal::ColdBootClaim {
                    height: Some(1),
                    hash: None,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::ForwardClaim {
                    height: None,
                    hash: None,
                },
                StopReason::InternalFailure,
            ),
            (ChunkRefusal::PoolMarkerMissing, StopReason::InternalFailure),
            (
                ChunkRefusal::PoolMarkerStamped { marker: 40 },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::BootstrapStagedV4 {
                    manager: Address::ZERO,
                    pool_hash: B256::ZERO,
                    staged: StagedState::Row,
                    claim: StagedClaim::ColdBoot,
                },
                StopReason::ModeMismatch,
            ),
            (
                ChunkRefusal::NotForward {
                    first: 5,
                    stored: 6,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::Gap {
                    first: 8,
                    stored: 6,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::FirstChain {
                    chain: 1,
                    market: 8453,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::TerminalChain {
                    chain: 1,
                    market: 8453,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::TerminalBelowFirst {
                    first: 9,
                    terminal: 8,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::MarketMismatch {
                    evidence: 1,
                    market: 2,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::Dormant {
                    lifecycle: Lifecycle::Starting,
                },
                StopReason::InternalFailure,
            ),
            (
                ChunkRefusal::CheckpointProvided,
                StopReason::InternalFailure,
            ),
        ]
    }

    #[test]
    fn every_chunk_claim_refusal_states_its_stop_reason() {
        for (refusal, reason) in every_chunk_refusal() {
            assert_eq!(refusal.stop_reason(), reason, "{refusal}");
        }
    }

    #[test]
    fn the_coordination_wrapper_delegates_to_the_refusal_it_carries() {
        let reset = SyncError::Refused {
            projection: String::from("aave-market:1"),
            refusal: ChunkRefusal::ResetRequired,
        };
        assert_eq!(reset.stop_reason(), StopReason::ResetRequired);
        assert_eq!(reset.chunk_refusal(), Some(&ChunkRefusal::ResetRequired));
        assert_eq!(
            reset.stop_reason().disposition(),
            TerminalDisposition::InterventionRequired
        );

        let held = SyncError::MarketHeld {
            projection: String::from("aave-market:1"),
            lock_path: String::from("/tmp/degenbot.db.aave-market-1.lock"),
        };
        assert_eq!(held.stop_reason(), StopReason::ContentionLost);
        assert_eq!(held.chunk_refusal(), None);
        assert_eq!(
            held.stop_reason().disposition(),
            TerminalDisposition::Retryable
        );
    }

    /// Ordinary writer contention has its own stop reason: a held market and a
    /// superseded writer never report an unavailable resume anchor.
    #[test]
    fn contention_races_record_contention_lost_not_anchor_unavailable() {
        let projection = String::from("aave-market:1");
        let held = SyncError::MarketHeld {
            projection: projection.clone(),
            lock_path: String::from("/tmp/degenbot.db.aave-market-1.lock"),
        };
        let stale = SyncError::StaleWriter {
            projection,
            expected_run: 2,
            expected_epoch: 1,
        };
        for error in [held, stale] {
            assert_eq!(error.stop_reason(), StopReason::ContentionLost);
            assert_ne!(error.stop_reason(), StopReason::AnchorUnavailable);
            assert_eq!(
                error.stop_reason().disposition(),
                TerminalDisposition::Retryable
            );
        }
    }

    #[test]
    fn every_coordination_refusal_keeps_its_own_class_or_a_structural_one() {
        let projection = String::from("aave-market:1");
        let cases: Vec<(SyncError, StopReason)> = vec![
            (
                SyncError::Db(DbError::Sqlite(rusqlite::Error::InvalidQuery)),
                StopReason::AnchorUnavailable,
            ),
            (
                SyncError::Db(DbError::CursorResetRequired {
                    exchange_id: 4,
                    state: String::from("last_update_block=100 cursor_origin=unknown"),
                }),
                StopReason::ResetRequired,
            ),
            (
                SyncError::Db(DbError::MissingRow(String::from("aave_v3_markets 3"))),
                StopReason::InternalFailure,
            ),
            (
                SyncError::StaleWriter {
                    projection: projection.clone(),
                    expected_run: 2,
                    expected_epoch: 1,
                },
                StopReason::ContentionLost,
            ),
            (
                SyncError::FenceCompromised {
                    projection: projection.clone(),
                    fault: String::from("the fence file is gone"),
                },
                StopReason::FenceCompromised,
            ),
            (
                SyncError::cursor_moved(
                    &projection,
                    CursorClaim::new(None, None, None, None),
                    CursorClaim::new(Some(1), Some(100), None, None),
                ),
                StopReason::CursorMoved,
            ),
            (
                SyncError::RecordChanged {
                    projection: projection.clone(),
                    expected_version: Some(3),
                    current_version: Some(4),
                },
                StopReason::InternalFailure,
            ),
            (
                SyncError::Unknown {
                    field: SyncField::Mode,
                    value: String::from("sideways"),
                },
                StopReason::InternalFailure,
            ),
            (
                SyncError::Evidence(EvidenceError::NegativeColumn {
                    field: "block_number",
                    value: -1,
                }),
                StopReason::InternalFailure,
            ),
            (SyncError::NoScopes, StopReason::InternalFailure),
        ];
        for (error, reason) in cases {
            assert_eq!(error.stop_reason(), reason, "{error}");
        }
    }
}
