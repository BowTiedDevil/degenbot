//! The typed atomic backfill chunk writer (ADR-111 D3/D4/D7, ADR-112 D5).
//!
//! [`BackfillWriter::acquire`] is one transaction over one Aave market: admit the
//! run through the registry, read the authoritative `aave_v3_markets` row, and
//! refresh the run's mirrored cursor and continuous observation from it, so no
//! active record is ever left behind by a half-finished acquisition.
//!
//! Every chunk then commits through one [`BackfillChunkTx::commit`]: the protocol's
//! relational apply, the market row's height/hash/origin triple, the registry's
//! cursor compare-and-swap and mirror, and the fence reconciliation, all in one
//! caller-visible transaction.
//!
//! The relational apply is a parameter of that commit, never a method of its own,
//! so the protocol drives its delta semantics through this capability without ever
//! writing a cursor the registry did not compare-and-swap. The apply receives an
//! [`AaveChunkApply`], the chunk's own typed relational surface, and never the
//! connection behind it. Backfill has no recovery evidence to write: no journal,
//! checkpoint, frame, or global anchor exists here at all.
//!
//! The writer borrows the run's [`AaveUpdaterDb`] handle for its whole lifetime
//! and takes that handle's lock only inside its own synchronous windows:
//! acquisition, each preparation phase, each chunk commit, and the terminal
//! stop. No public door takes a connection, a lock, or a transaction, so a
//! driver can neither hold the write connection across an `.await` nor open a
//! transaction of its own beside the writer's.
//!
//! ```compile_fail
//! # use degenbot_db::aave_updater::AaveUpdaterDb;
//! # use degenbot_db::sync::backfill::BackfillWriter;
//! # use degenbot_db::sync::{ProjectionWriterGuard, RunRegistry, RunStart};
//! # use rusqlite::Connection;
//! // The writer acquires the handle, never a caller-held connection.
//! fn acquire(
//!     conn: &mut Connection,
//!     handle: &AaveUpdaterDb<'_>,
//!     registry: &RunRegistry,
//!     guard: ProjectionWriterGuard,
//!     request: &RunStart,
//! ) {
//!     let _writer = BackfillWriter::acquire(conn, registry, guard, request);
//! }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::aave_updater::AaveUpdaterDb;
//! # use degenbot_db::sync::backfill::BackfillWriter;
//! // The handle owns the connection; the writer cannot hand it back out.
//! fn connection<'a>(writer: &'a BackfillWriter<'_>) -> &'a rusqlite::Connection {
//!     writer.connection()
//! }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::aave_updater::AaveUpdaterDb;
//! // And the handle itself exposes no connection to acquire from.
//! fn connection(handle: &AaveUpdaterDb<'_>) -> &rusqlite::Connection {
//!     handle.connection()
//! }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::backfill::BackfillWriter;
//! // Backfill carries no recovery-evidence surface.
//! fn journal(writer: &mut BackfillWriter<'_>) { writer.journal(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::backfill::BackfillWriter;
//! // Backfill cannot mint a checkpoint or a continuous transaction.
//! fn checkpoint(writer: &mut BackfillWriter<'_>) { writer.checkpoint(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::backfill::BackfillChunkTx;
//! // The relational apply is reachable only through the commit that also writes
//! // the cursor, the registry mirror, and the fence reconciliation.
//! fn apply_alone(chunk: &BackfillChunkTx<'_, '_>) { chunk.apply(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::AaveChunkApply;
//! // The chunk mints the apply; no caller can construct or forge one.
//! fn mint() -> AaveChunkApply<'static> { AaveChunkApply::new() }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::AaveChunkApply;
//! // The apply is a typed surface, not a borrowed connection.
//! fn escape(apply: &AaveChunkApply<'_>) -> &rusqlite::Connection { apply }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::AaveChunkApply;
//! // Neither SQL text nor transaction control crosses the boundary.
//! fn roll(apply: &AaveChunkApply<'_>) { apply.rollback(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::AaveChunkApply;
//! # use degenbot_db::sync::continuous::{BranchCursor, CheckpointMetadata};
//! // Backfill writes no recovery evidence at all, so its chunk apply has no
//! // capture: that door belongs to the continuous chunk's apply.
//! fn capture(apply: &AaveChunkApply<'_>, metadata: &CheckpointMetadata, parent: BranchCursor) {
//!     apply.capture_checkpoint(metadata, parent);
//! }
//! ```
//!
//! The surface that does exist compiles, so the refusals above name absent
//! methods rather than absent types:
//!
//! ```no_run
//! use degenbot_core::canonical_head::ChainAnchor;
//! use degenbot_db::sync::backfill::{BackfillChunkTx, BackfillWriter, ChunkEvidence};
//!
//! fn evidence(first: ChainAnchor, terminal: ChainAnchor) -> ChunkEvidence {
//!     ChunkEvidence::new(first, terminal)
//! }
//!
//! fn pending(_writer: &BackfillWriter<'_>, _chunk: &BackfillChunkTx<'_, '_>) {}
//! ```

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{named_params, params, Connection, OptionalExtension};

use crate::aave_updater::AaveUpdaterDb;
use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::fence::{FenceIdentity, ProjectionWriterGuard};
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, Lifecycle, Mode};
use crate::sync::registry::{
    ContinuousObservation, RunOutcome, RunRecord, RunRegistry, RunStart, StartedRun, StatusUpdate,
};

mod prepare;
#[cfg(test)]
mod tests;

pub(crate) use prepare::PreparationWindow;
#[cfg(any(test, feature = "writer"))]
pub use prepare::{
    AaveCollateralConfigRow, AaveContractRoleRow, AavePreparation, AaveSeedPositionRow,
    AaveSeedUserRow, ReserveIdentity,
};
pub use prepare::{AavePreparationTx, BackfillPreparationError};

const MARKET_ROW_READ: &str = "SELECT chain_id, last_update_block, last_update_block_hash, \
     cursor_origin, continuous_eligibility, continuous_observed_finalized, \
     continuous_observed_at_ms FROM aave_v3_markets WHERE id = ?1";

/// The `aave_v3_markets` columns [`read_market_cursor`] decodes, in read order:
/// chain, numeric range end, terminal hash, cursor origin, and the continuous
/// observation's eligibility, finalized watermark, and timestamp.
type MarketRow = (
    i64,
    Option<i64>,
    Option<String>,
    String,
    String,
    Option<i64>,
    Option<i64>,
);

/// The `aave_v3_markets` cursor compare-and-swap every chunk capability runs
/// from its expected parent: the value the row held, and the origin that value
/// was claimed under.
///
/// The origin is rendered from its own vocabulary rather than bound, so the
/// statement keeps one shape across the capabilities that own it.
fn market_cursor_write(origin: CursorOrigin) -> String {
    format!(
        "UPDATE aave_v3_markets SET last_update_block = :height, \
         last_update_block_hash = :hash, cursor_origin = '{}' \
         WHERE id = :market AND chain_id = :expected_chain \
           AND last_update_block IS :expected_height \
           AND last_update_block_hash IS :expected_hash \
           AND cursor_origin IS :expected_origin",
        origin.as_str()
    )
}

/// The authoritative resume state one `aave_v3_markets` row holds: its chain, the
/// numeric range end, the terminal hash at that height, the completeness claim
/// that decides whether either number means anything, and the continuous
/// observation beside it (ADR-111 D3/D7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketCursor {
    chain_id: u64,
    height: Option<u64>,
    hash: Option<B256>,
    origin: CursorOrigin,
    continuous: ContinuousObservation,
}

impl MarketCursor {
    /// The chain the market's cursor belongs to.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// The numeric range end, absent for a bootstrap start.
    #[must_use]
    pub const fn height(&self) -> Option<u64> {
        self.height
    }

    /// The terminal hash at [`Self::height`], absent for a bootstrap start.
    #[must_use]
    pub const fn hash(&self) -> Option<B256> {
        self.hash
    }

    /// The completeness claim the pair carries.
    #[must_use]
    pub const fn origin(&self) -> CursorOrigin {
        self.origin
    }

    /// Continuous eligibility and the finalized observation beside the cursor.
    #[must_use]
    pub const fn continuous(&self) -> &ContinuousObservation {
        &self.continuous
    }

    pub(crate) fn claim(&self) -> CursorClaim {
        CursorClaim {
            chain: Some(self.chain_id),
            height: self.height.and_then(display_column),
            hash: self.hash.map(alloy::hex::encode_prefixed),
            origin: Some(self.origin),
        }
    }

    /// This cursor carrying a fresh continuous observation beside it, with its
    /// position unchanged.
    pub(crate) fn with_continuous(&self, continuous: ContinuousObservation) -> Self {
        Self {
            continuous,
            ..self.clone()
        }
    }

    /// This cursor advanced to `height`/`hash` under `origin`, carrying
    /// `continuous` beside it: the position a committed chunk installs.
    pub(crate) fn advanced(
        &self,
        height: u64,
        hash: B256,
        origin: CursorOrigin,
        continuous: ContinuousObservation,
    ) -> Self {
        Self {
            chain_id: self.chain_id,
            height: Some(height),
            hash: Some(hash),
            origin,
            continuous,
        }
    }

    fn continues(&self, expected: ResumableCursor) -> bool {
        match expected {
            ResumableCursor::ColdBoot { chain, stamped } => {
                self.chain_id == chain
                    && matches!(self.origin, CursorOrigin::ColdBoot)
                    && self.height == stamped
                    && self.hash.is_none()
            }
            ResumableCursor::Forward {
                chain,
                height,
                hash,
            } => {
                self.chain_id == chain
                    && matches!(self.origin, CursorOrigin::Forward)
                    && matches!(self.height, Some(current) if current == height)
                    && matches!(self.hash, Some(current) if current == hash)
            }
        }
    }
}

/// The authoritative position a chunk continues from, once the stored claim proves
/// it can resume at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumableCursor {
    ColdBoot { chain: u64, stamped: Option<u64> },
    Forward { chain: u64, height: u64, hash: B256 },
}

impl ResumableCursor {
    const fn chain(self) -> u64 {
        match self {
            Self::ColdBoot { chain, .. } | Self::Forward { chain, .. } => chain,
        }
    }

    const fn origin(self) -> CursorOrigin {
        match self {
            Self::ColdBoot { .. } => CursorOrigin::ColdBoot,
            Self::Forward { .. } => CursorOrigin::Forward,
        }
    }

    /// The numeric column this cursor expects to find on the row — the value the
    /// commit's compare-and-swap names, not a completeness claim.
    ///
    /// A cold boot claims no position, but activation stamps the deployment block
    /// into the numeric column as the "activated here" marker. That stamp is inert
    /// for resumption (the run's start is the deployment block itself, never the
    /// stamp) and the commit writes over it.
    const fn height(self) -> Option<u64> {
        match self {
            Self::ColdBoot { stamped, .. } => stamped,
            Self::Forward { height, .. } => Some(height),
        }
    }

    const fn hash(self) -> Option<B256> {
        match self {
            Self::ColdBoot { .. } => None,
            Self::Forward { hash, .. } => Some(hash),
        }
    }

    fn claim(self) -> CursorClaim {
        CursorClaim {
            chain: Some(self.chain()),
            height: self.height().and_then(display_column),
            hash: self.hash().map(alloy::hex::encode_prefixed),
            origin: Some(self.origin()),
        }
    }

    fn mirror_claim(self) -> CursorClaim {
        CursorClaim {
            chain: None,
            ..self.claim()
        }
    }
}

/// One chunk's exact chain evidence: the first block it processes and the terminal
/// block whose height becomes the committed numeric range end.
///
/// The range end is derived from [`Self::terminal`] and from nothing else, so a
/// last-event position can never be mistaken for the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkEvidence {
    first: ChainAnchor,
    terminal: ChainAnchor,
}

impl ChunkEvidence {
    /// A chunk from `first` to `terminal`, inclusive.
    #[must_use]
    pub const fn new(first: ChainAnchor, terminal: ChainAnchor) -> Self {
        Self { first, terminal }
    }

    /// The chunk's first block.
    #[must_use]
    pub const fn first(&self) -> ChainAnchor {
        self.first
    }

    /// The chunk's terminal block.
    #[must_use]
    pub const fn terminal(&self) -> ChainAnchor {
        self.terminal
    }

    /// The numeric range end the chunk commits: the terminal height.
    #[must_use]
    pub const fn range_end(&self) -> u64 {
        self.terminal.number()
    }
}

/// What one committed chunk advanced to: the market's new authoritative cursor,
/// the registry record that mirrors it, and the apply's own output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedChunk<T> {
    cursor: MarketCursor,
    record: RunRecord,
    output: T,
}

impl<T> CommittedChunk<T> {
    /// The market row's cursor after the commit.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        &self.cursor
    }

    /// The registry record after the commit.
    #[must_use]
    pub const fn record(&self) -> &RunRecord {
        &self.record
    }

    /// The apply's own output, returned unchanged beside the committed state.
    #[must_use]
    pub const fn output(&self) -> &T {
        &self.output
    }

    /// The apply's own output, moved out of the commit's report.
    #[must_use]
    pub fn into_output(self) -> T {
        self.output
    }
}

/// The run one writer holds: the write handle, the registry its records live in,
/// the held projection fence, the scope that fence guards, and the admitted run,
/// market, and authoritative cursor every write is validated against.
///
/// One definition for the phases that hand one run between capabilities — the
/// backfill writer, and the continuous starting writer beside its lifecycle
/// driver — so a conversion moves one value instead of restating the same fields
/// in a second shape, and every write window follows the same order.
#[derive(Debug)]
pub(crate) struct RunHolder<'db> {
    /// The run's write handle.
    pub(crate) db: &'db AaveUpdaterDb<'db>,
    /// The registry this run's records live in.
    pub(crate) registry: RunRegistry,
    /// The held projection fence.
    pub(crate) guard: ProjectionWriterGuard,
    /// The scope the fence guards.
    pub(crate) projection: ProjectionId,
    /// The `aave_v3_markets.id` the run projects.
    pub(crate) market_id: i64,
    /// The admitted run.
    pub(crate) run: StartedRun,
    /// The authoritative cursor the run last committed or refreshed.
    pub(crate) cursor: MarketCursor,
}

impl<'db> RunHolder<'db> {
    /// One write window over the held handle: the lock, one transaction, the
    /// caller's write, and the commit. Nothing a window wrote survives a refusal.
    pub(crate) fn transaction<T>(
        &self,
        write: impl FnOnce(&Connection) -> Result<T, SyncError>,
    ) -> Result<T, SyncError> {
        let mut conn = self.db.lock();
        let transaction = conn.transaction()?;
        let output = write(&transaction)?;
        transaction.commit()?;
        Ok(output)
    }

    /// A status write's window: the held fence reconciled inside the transaction
    /// first, then the caller's write, then the commit.
    ///
    /// A terminal record for a fence that is already gone is the one write that
    /// takes [`Self::transaction`] instead: the missing fence is exactly what the
    /// record reports, so reconciling it first would refuse the record of it.
    pub(crate) fn fenced_status<T>(
        &self,
        write: impl FnOnce(&Connection) -> Result<T, SyncError>,
    ) -> Result<T, SyncError> {
        self.transaction(|transaction| {
            self.guard.reconcile()?;
            write(transaction)
        })
    }

    /// Adopt the cursor a committed write installed. A caller holds the new value
    /// back until its window commits, so a refusal leaves the holder where it was.
    pub(crate) fn adopt_cursor(&mut self, cursor: MarketCursor) {
        self.cursor = cursor;
    }

    /// Admit one run over the guard's single Aave market scope in one
    /// transaction: the registry's admission, the authoritative market row, and
    /// the run's mirrored cursor and continuous observation from it.
    ///
    /// A failed market read or mirror write rolls the new run record back, so
    /// admission never leaves an active `Starting` record behind, and the guard is
    /// held for the holder's lifetime, so the fence it captured is the fence every
    /// write reconciles against.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the guard does not hold exactly one Aave
    /// market scope, [`SyncError::Refused`] with [`ChunkRefusal::ModeMismatch`]
    /// for a request whose mode is not `mode`, any admission refusal the registry
    /// raises, or [`SyncError::Db`]/[`SyncError::Unknown`] when the market row
    /// cannot be read or its claim does not decode.
    pub(crate) fn admit(
        db: &'db AaveUpdaterDb<'db>,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
        mode: Mode,
    ) -> Result<Self, SyncError> {
        let (projection, market_id) = market_scope(&guard)?;
        if request.mode != mode {
            return Err(refused(&projection, ChunkRefusal::ModeMismatch));
        }
        let now_ms = request.now_ms;
        let mut conn = db.lock();
        let transaction = conn.transaction()?;
        let run = registry.start_on(&transaction, &guard, request)?;
        let cursor = read_market_cursor(&transaction, &projection, market_id)?;
        refresh_mirror_on(&transaction, &run, &cursor, now_ms)?;
        transaction.commit()?;
        drop(conn);
        Ok(Self {
            db,
            registry: registry.clone(),
            guard,
            projection,
            market_id,
            run,
            cursor,
        })
    }
}

/// One Aave market's backfill capability: one run's holder, and the refreshed
/// authoritative cursor every chunk is validated against.
///
/// The handle is borrowed for the writer's whole lifetime, so the connection a
/// chunk commit or a preparation phase writes through is this capability's and
/// never a caller's; the lock is taken inside each of those synchronous
/// windows and dropped before the writer returns.
#[derive(Debug)]
pub struct BackfillWriter<'db> {
    holder: RunHolder<'db>,
}

impl<'db> BackfillWriter<'db> {
    /// Acquire one market's backfill capability: a run admitted by one
    /// transaction over the guard's single Aave market scope, under the backfill
    /// mode.
    ///
    /// # Errors
    ///
    /// [`RunHolder::admit`]'s refusals, with [`ChunkRefusal::ModeMismatch`] for a
    /// continuous request.
    pub fn acquire(
        db: &'db AaveUpdaterDb<'db>,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        Ok(Self::over(RunHolder::admit(
            db,
            registry,
            guard,
            request,
            Mode::Backfill,
        )?))
    }

    /// The capability over one run's already-admitted holder.
    ///
    /// This is the internal mint a startup phase uses: a continuous run's
    /// journal-free catch-up is the ordinary chunk over the continuous run's own
    /// identity and fence, so the holder conversion is what keeps one capability
    /// rather than two implementations of the same commit.
    pub(crate) const fn over(holder: RunHolder<'db>) -> Self {
        Self { holder }
    }

    /// The run this capability holds, so a caller that composes a window outside
    /// the chunk can hand the run back after it.
    pub(crate) fn into_holder(self) -> RunHolder<'db> {
        self.holder
    }

    /// The fence identity this writer holds for its scope.
    #[must_use]
    pub(crate) fn fence(&self) -> Option<FenceIdentity> {
        self.holder.guard.fence(&self.holder.projection)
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
    pub fn database(&self) -> &std::path::Path {
        self.holder.guard.database()
    }

    /// The admitted run this writer's records belong to.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        &self.holder.run
    }

    /// The authoritative cursor the writer last committed or refreshed.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        &self.holder.cursor
    }

    /// Name the next chunk's chain evidence, validating it against the
    /// authoritative cursor and the market's chain.
    ///
    /// # Errors
    ///
    /// [`SyncError::Refused`] carrying the typed [`ChunkRefusal`]: an `Unknown`
    /// origin refuses toward a reset, a `Continuous` origin reports a mode
    /// mismatch, a whole chunk at or below the stored cursor is
    /// [`ChunkRefusal::AlreadyAdvanced`], a partial overlap is
    /// [`ChunkRefusal::NotForward`], a height gap is [`ChunkRefusal::Gap`], and a
    /// chunk that leaves the market's chain or does not build on the stored
    /// terminal hash is refused before anything is written.
    pub fn chunk(
        &mut self,
        evidence: ChunkEvidence,
    ) -> Result<BackfillChunkTx<'_, 'db>, SyncError> {
        let expected = resumable_cursor(&self.holder.projection, &self.holder.cursor)?;
        validate_evidence(
            &self.holder.projection,
            &self.holder.cursor,
            expected,
            &evidence,
        )?;
        Ok(BackfillChunkTx {
            writer: self,
            evidence,
            expected,
        })
    }

    /// Run one SYNCHRONOUS preparation phase in its own short transaction: prove
    /// the held fence, the authoritative cursor, and the registry mirror still
    /// name this writer, run `prepare` over the typed
    /// [`AavePreparationTx`], prove the fence again, and commit before
    /// returning.
    ///
    /// The phase exists because a chunk's read side needs a relational starting
    /// point (the seed, which also interns the identities resolution may name)
    /// and the verification rows its comparisons judge, while ADR-112 D2 scopes
    /// that work to the writer's transaction and the plan forbids RPC inside one.
    /// So the window is short and synchronous: nothing it holds can cross an
    /// `.await`, and it neither advances the cursor nor touches the registry —
    /// the run's progress stays the chunk commit's to state.
    ///
    /// Every refusal rolls the phase back whole, including the identities the
    /// body had already interned: a preparation that refuses leaves the database
    /// as it found it, and a preparation that commits leaves only inert rows,
    /// which a later refused chunk does not remove (ADR-105 D4).
    ///
    /// # Errors
    ///
    /// [`BackfillPreparationError::Sync`] when the held fence was replaced or
    /// removed, the authoritative row or the registry mirror no longer carries
    /// the cursor this writer expects, a successor superseded the run, or a
    /// transaction fails; [`BackfillPreparationError::Prepare`] when the body
    /// refuses.
    pub fn prepare<T, E>(
        &mut self,
        prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
    ) -> Result<T, BackfillPreparationError<E>> {
        prepare::backfill_phase(self, prepare)
    }

    /// Record the run's terminal outcome through the registry. Consuming the
    /// writer releases its fence after the outcome lands.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run, or
    /// [`SyncError::Db`] when the outcome cannot be written.
    pub fn stop(self, outcome: RunOutcome, now_ms: i64) -> Result<Vec<RunRecord>, SyncError> {
        let mut conn = self.holder.db.lock();
        self.holder
            .registry
            .stop_on(&mut conn, &self.holder.run, outcome, now_ms)
    }
}

/// Why one typed chunk commit failed: the capability's own coordination verdict,
/// or the protocol's relational apply.
///
/// The split is load-bearing. Each chunk kind's apply is its own protocol's or
/// driver's (ADR-111 D3), so a verification divergence or a parse refusal belongs
/// to that apply's error type and must reach its caller unchanged; a fence,
/// cursor, registry, or database refusal belongs to this capability and reaches
/// its caller as a [`SyncError`] (ADR-112 D5).
#[derive(Debug)]
pub enum ChunkCommitError<E> {
    /// The capability refused the chunk: a replaced or missing fence, a moved
    /// authoritative cursor or registry mirror, a superseded run, or a failed
    /// write.
    Sync(SyncError),
    /// The caller's relational apply refused the chunk.
    Apply(E),
}

impl<E> ChunkCommitError<E> {
    /// The capability's refusal, or the apply's own failure, as the
    /// [`SyncError`] form when the apply's failures have one.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] when the apply's failure is a database refusal.
    pub fn into_sync(self) -> SyncError
    where
        E: Into<DbError>,
    {
        match self {
            Self::Sync(error) => error,
            Self::Apply(error) => SyncError::from(error.into()),
        }
    }
}

impl<E> From<SyncError> for ChunkCommitError<E> {
    fn from(error: SyncError) -> Self {
        Self::Sync(error)
    }
}

impl<E: std::fmt::Display> std::fmt::Display for ChunkCommitError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sync(error) => error.fmt(formatter),
            Self::Apply(error) => error.fmt(formatter),
        }
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for ChunkCommitError<E> {}

/// One uncommitted Aave chunk's relational surface: the typed half of the chunk
/// its apply closure may write through.
///
/// [`BackfillChunkTx::commit`] and the continuous chunk commit mint this value
/// after the fence reconciliation, the authoritative-cursor validation, and the
/// registry mirror preflight have passed, over the same transaction the
/// capability is about to commit. It has
/// no constructor, no connection or transaction accessor, and no SQL door, so a
/// protocol's apply can write the chunk's asset, configuration, GHO and position
/// rows, read the state those rows key, and look up the identities they name —
/// and can move no cursor, no mirror, and no fence.
#[derive(Debug)]
pub struct AaveChunkApply<'tx> {
    transaction: &'tx Connection,
}

// Every door below is the write substrate's: its `DegenbotDb` body carries
// `cfg(any(test, feature = "writer"))`, so a read-only build keeps this type and
// the commit signatures beside it and compiles only the doors its own build has.
#[cfg(any(test, feature = "writer"))]
impl AaveChunkApply<'_> {
    /// Persist one configuration-family delta's collateral bitmap onto the
    /// asset's config row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_collateral_configuration_changed_on_conn`].
    pub fn apply_collateral_configuration_changed(
        &self,
        asset_id: i64,
        config_bitmap: alloy::primitives::U256,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_collateral_configuration_changed_on_conn(
            self.transaction,
            asset_id,
            config_bitmap,
        )
    }

    /// Create or update the market's isolation-mode category row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_e_mode_category_added_on_conn`].
    #[expect(clippy::too_many_arguments)]
    pub fn apply_e_mode_category_added(
        &self,
        market_id: i64,
        category_id: i64,
        ltv: u64,
        liquidation_threshold: u64,
        liquidation_bonus: u64,
        price_source: Option<&str>,
        label: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_e_mode_category_added_on_conn(
            self.transaction,
            market_id,
            category_id,
            ltv,
            liquidation_threshold,
            liquidation_bonus,
            price_source,
            label,
        )
    }

    /// Re-point an asset's e-mode category.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_emode_asset_category_changed_on_conn`].
    pub fn apply_emode_asset_category_changed(
        &self,
        asset_id: i64,
        new_category_id: i64,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_emode_asset_category_changed_on_conn(
            self.transaction,
            asset_id,
            new_category_id,
        )
    }

    /// Move an asset in or out of its e-mode category's collateral set.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_asset_collateral_in_emode_changed_on_conn`].
    pub fn apply_asset_collateral_in_emode_changed(
        &self,
        asset_id: i64,
        category_id: i64,
        is_collateral: bool,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_asset_collateral_in_emode_changed_on_conn(
            self.transaction,
            asset_id,
            category_id,
            is_collateral,
        )
    }

    /// Enable or disable one user's use of an asset as collateral, upserting the
    /// config row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_reserve_used_as_collateral_on_conn`].
    pub fn apply_reserve_used_as_collateral(
        &self,
        user_id: i64,
        asset_id: i64,
        enabled: bool,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_used_as_collateral_on_conn(
            self.transaction,
            user_id,
            asset_id,
            enabled,
        )
    }

    /// The same flag write against a config row the chunk already holds the id
    /// for: one UPDATE, no probe and no read-back.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::set_reserve_used_as_collateral_enabled_on_conn`].
    pub fn set_reserve_used_as_collateral_enabled(
        &self,
        user_id: i64,
        asset_id: i64,
        enabled: bool,
    ) -> Result<(), DbError> {
        DegenbotDb::set_reserve_used_as_collateral_enabled_on_conn(
            self.transaction,
            user_id,
            asset_id,
            enabled,
        )
    }

    /// Set one user's e-mode category.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_user_e_mode_set_on_conn`].
    pub fn apply_user_e_mode_set(&self, user_id: i64, e_mode: i64) -> Result<i64, DbError> {
        DegenbotDb::apply_user_e_mode_set_on_conn(self.transaction, user_id, e_mode)
    }

    /// Re-point the market's price oracle.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_price_oracle_updated_on_conn`].
    pub fn apply_price_oracle_updated(
        &self,
        market_id: i64,
        new_oracle_address: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_price_oracle_updated_on_conn(
            self.transaction,
            market_id,
            new_oracle_address,
        )
    }

    /// Re-point one reserve's price source.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_asset_source_updated_on_conn`].
    pub fn apply_asset_source_updated(
        &self,
        asset_id: i64,
        source_address: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_asset_source_updated_on_conn(self.transaction, asset_id, source_address)
    }

    /// Create or re-point a reserve's asset row and its token bindings.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_reserve_initialized_on_conn`].
    #[expect(clippy::too_many_arguments)]
    pub fn apply_reserve_initialized(
        &self,
        market_id: i64,
        underlying_asset_id: i64,
        a_token_id: i64,
        a_token_revision: i64,
        v_token_id: i64,
        v_token_revision: i64,
        price_source: Option<&str>,
        gho_link_token_id: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_initialized_on_conn(
            self.transaction,
            market_id,
            underlying_asset_id,
            a_token_id,
            a_token_revision,
            v_token_id,
            v_token_revision,
            price_source,
            gho_link_token_id,
        )
    }

    /// Persist one user's GHO discount percent.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_percent_updated_on_conn`].
    pub fn apply_gho_discount_percent_updated(
        &self,
        user_id: i64,
        new_discount_percent: i64,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_percent_updated_on_conn(
            self.transaction,
            user_id,
            new_discount_percent,
        )
    }

    /// Re-point the GHO row's discount rate strategy.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_rate_strategy_updated_on_conn`].
    pub fn apply_gho_discount_rate_strategy_updated(
        &self,
        gho_token_id: i64,
        new_strategy: Option<&str>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_rate_strategy_updated_on_conn(
            self.transaction,
            gho_token_id,
            new_strategy,
        )
    }

    /// Re-point the GHO row's discount token, invalidating the cached stkAAVE
    /// balances an actual generation change orphans.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_token_updated_on_conn`].
    pub fn apply_gho_discount_token_updated(
        &self,
        gho_token_id: i64,
        new_discount_token: Option<&str>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_token_updated_on_conn(
            self.transaction,
            gho_token_id,
            new_discount_token,
        )
    }

    /// Apply one stkAAVE `Transfer`'s two legs.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_stk_aave_transfer_on_conn`].
    pub fn apply_stk_aave_transfer(
        &self,
        from_user_id: Option<i64>,
        to_user_id: Option<i64>,
        amount: alloy::primitives::U256,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_stk_aave_transfer_on_conn(
            self.transaction,
            from_user_id,
            to_user_id,
            amount,
        )
    }

    /// Settle one `RewardsClaimed` event, which writes nothing.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_rewards_claimed_on_conn`].
    pub fn apply_rewards_claimed(
        &self,
        user_id: i64,
        reward_token_id: i64,
        claimer_id: i64,
        claimed_amount: alloy::primitives::U256,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_rewards_claimed_on_conn(
            self.transaction,
            user_id,
            reward_token_id,
            claimer_id,
            claimed_amount,
        )
    }

    /// Bump one scaled token's revision, clearing the GHO discount config when
    /// the upgrade deprecates it.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_upgraded_on_conn`].
    pub fn apply_upgraded(
        &self,
        asset_id: i64,
        is_a_token: bool,
        new_revision: i64,
        deprecated_gho_token_id: Option<i64>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_upgraded_on_conn(
            self.transaction,
            asset_id,
            is_a_token,
            new_revision,
            deprecated_gho_token_id,
        )
    }

    /// Bump one tracked contract's revision.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_revision_updated_on_conn`].
    pub fn apply_contract_revision_updated(
        &self,
        market_id: i64,
        contract_name: &str,
        new_revision: i64,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_revision_updated_on_conn(
            self.transaction,
            market_id,
            contract_name,
            new_revision,
        )
    }

    /// Re-point the market's pool data provider row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_pool_data_provider_updated_on_conn`].
    pub fn apply_pool_data_provider_updated(
        &self,
        market_id: i64,
        old_address: Option<&str>,
        new_address: &str,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_pool_data_provider_updated_on_conn(
            self.transaction,
            market_id,
            old_address,
            new_address,
        )
    }

    /// Insert one tracked contract row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_inserted_on_conn`].
    pub fn apply_contract_inserted(
        &self,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_inserted_on_conn(
            self.transaction,
            market_id,
            name,
            address,
            revision,
        )
    }

    /// Insert one tracked contract row unless the same `(market, name, address)`
    /// row already exists, reporting whether it wrote.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_inserted_if_absent_on_conn`].
    pub fn apply_contract_inserted_if_absent(
        &self,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<bool, DbError> {
        DegenbotDb::apply_contract_inserted_if_absent_on_conn(
            self.transaction,
            market_id,
            name,
            address,
            revision,
        )
    }

    /// Re-point one tracked contract's address in place.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_address_changed_on_conn`].
    pub fn apply_contract_address_changed(
        &self,
        market_id: i64,
        name: &str,
        old_address: &str,
        new_address: &str,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_address_changed_on_conn(
            self.transaction,
            market_id,
            name,
            old_address,
            new_address,
        )
    }

    /// Apply one scaled-balance movement against the state the chunk already
    /// holds, returning the state it wrote so the caller can record it.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_scaled_token_balance_delta_with_current_on_conn`].
    pub fn apply_scaled_token_balance_delta_with_current(
        &self,
        position: crate::schema::ScaledTokenPosition,
        position_id: i64,
        current_balance: alloy::primitives::U256,
        current_index: Option<alloy::primitives::U256>,
        balance_delta: alloy::primitives::I256,
        new_index: alloy::primitives::U256,
    ) -> Result<(alloy::primitives::U256, Option<alloy::primitives::U256>), DbError> {
        DegenbotDb::apply_scaled_token_balance_delta_with_current_on_conn(
            self.transaction,
            position,
            position_id,
            current_balance,
            current_index,
            balance_delta,
            new_index,
        )
    }

    /// Reset a bad-debt position to zero against the `last_index` the chunk
    /// already holds, returning the index it wrote.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::reset_debt_position_to_zero_with_current_on_conn`].
    pub fn reset_debt_position_to_zero_with_current(
        &self,
        position_id: i64,
        current_index: Option<alloy::primitives::U256>,
        new_index: alloy::primitives::U256,
    ) -> Result<Option<alloy::primitives::U256>, DbError> {
        DegenbotDb::reset_debt_position_to_zero_with_current_on_conn(
            self.transaction,
            position_id,
            current_index,
            new_index,
        )
    }

    /// Overwrite one user's cached stkAAVE balance.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::set_user_stk_aave_balance_on_conn`].
    pub fn set_user_stk_aave_balance(
        &self,
        user_id: i64,
        balance: alloy::primitives::U256,
    ) -> Result<(), DbError> {
        DegenbotDb::set_user_stk_aave_balance_on_conn(self.transaction, user_id, balance)
    }

    /// Delete the market's burned-down position rows.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::delete_zero_balance_positions_on_conn`].
    pub fn delete_zero_balance_positions(&self, market_id: i64) -> Result<usize, DbError> {
        DegenbotDb::delete_zero_balance_positions_on_conn(self.transaction, market_id)
    }

    /// Write buffered `ReserveDataUpdated` values as one multi-row UPDATE per
    /// slice of `rows`, in the order given.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_reserve_data_updates_on_conn`].
    pub fn apply_reserve_data_updates(
        &self,
        rows: &[crate::write::AaveReserveDataUpdate],
    ) -> Result<(), DbError> {
        DegenbotDb::apply_reserve_data_updates_on_conn(self.transaction, rows)
    }

    /// Get or create the `erc20_tokens` row one reserve names.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_erc20_token_on_conn`].
    pub fn get_or_create_erc20_token(
        &self,
        chain: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_erc20_token_on_conn(
            self.transaction,
            chain,
            address,
            name,
            symbol,
            decimals,
        )
    }

    /// Get or create one user's collateral position row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_collateral_position_on_conn`].
    pub fn get_or_create_collateral_position(
        &self,
        user_id: i64,
        asset_id: i64,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_collateral_position_on_conn(self.transaction, user_id, asset_id)
    }

    /// Get or create one user's debt position row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_debt_position_on_conn`].
    pub fn get_or_create_debt_position(&self, user_id: i64, asset_id: i64) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_debt_position_on_conn(self.transaction, user_id, asset_id)
    }

    /// A position's stored `balance`/`last_index` columns, or `None` when the id
    /// has no row.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::lookup_position_state_raw_on_conn`].
    pub fn position_state(
        &self,
        position: crate::schema::ScaledTokenPosition,
        position_id: i64,
    ) -> Result<Option<crate::write::PositionStateColumns>, DbError> {
        DegenbotDb::lookup_position_state_raw_on_conn(self.transaction, position, position_id)
    }

    /// Whether the chunk's asset row exists.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::asset_row_exists_on_conn`].
    pub fn asset_row_exists(&self, asset_id: i64) -> Result<bool, DbError> {
        DegenbotDb::asset_row_exists_on_conn(self.transaction, asset_id)
    }

    /// An asset's full row (token bindings and revisions), when it exists.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::lookup_asset_row_on_conn`].
    pub fn asset_row(&self, asset_id: i64) -> Result<Option<crate::write::AssetRow>, DbError> {
        DegenbotDb::lookup_asset_row_on_conn(self.transaction, asset_id)
    }

    /// The verification pass's position rows on the chunk's own transaction.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::verification_position_rows_on_conn`].
    pub fn verification_position_rows(
        &self,
        market_id: i64,
        position: crate::schema::ScaledTokenPosition,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveVerificationPositionRow>, DbError> {
        DegenbotDb::verification_position_rows_on_conn(
            self.transaction,
            market_id,
            position,
            user_addresses,
        )
    }

    /// The stkAAVE balance check's user rows on the chunk's own transaction.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::stk_aave_holder_rows_on_conn`].
    pub fn stk_aave_holder_rows(
        &self,
        market_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveStkAaveHolderRow>, DbError> {
        DegenbotDb::stk_aave_holder_rows_on_conn(self.transaction, market_id, user_addresses)
    }

    /// The GHO discount check's user rows on the chunk's own transaction.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::gho_discount_holder_rows_on_conn`].
    pub fn gho_discount_holder_rows(
        &self,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<crate::write::AaveGhoDiscountHolderRow>, DbError> {
        DegenbotDb::gho_discount_holder_rows_on_conn(
            self.transaction,
            market_id,
            v_token_id,
            user_addresses,
        )
    }

    /// The GHO vToken revision the discount mechanism's applicability turns on.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::lookup_asset_v_token_revision_on_conn`].
    pub fn asset_v_token_revision(
        &self,
        market_id: i64,
        v_token_id: i64,
    ) -> Result<Option<i64>, DbError> {
        DegenbotDb::lookup_asset_v_token_revision_on_conn(self.transaction, market_id, v_token_id)
    }
}

// The GHO row read is the read substrate's rather than the writer's, so a
// read-only build keeps this door beside the commits that mint the apply.
impl AaveChunkApply<'_> {
    /// The chain's GHO row, read from the chunk's own view of `aave_gho_tokens`.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_aave_gho_asset_on_conn`].
    pub fn gho_asset(&self, chain_id: i64) -> Result<Option<crate::aave::AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(self.transaction, chain_id)
    }
}

/// The fixture-only raw view of the transaction an [`AaveChunkApply`] was minted
/// over: this crate's own adversarial chunk fixtures write directly to the
/// transaction to prove a mid-apply cursor move, origin move, mirror move, or
/// fence replacement rolls the chunk back. No production build carries it.
#[cfg(test)]
impl AaveChunkApply<'_> {
    /// The fixture's raw view of the apply's transaction.
    pub(crate) fn fixture_connection(&self) -> &Connection {
        self.transaction
    }
}

/// The typed apply over one chunk's own transaction: the mint every capability
/// that owns its transaction composes, so no caller outside a chunk commit can
/// hand a protocol's apply this surface.
impl<'tx> AaveChunkApply<'tx> {
    pub(crate) const fn over(transaction: &'tx Connection) -> Self {
        Self { transaction }
    }
}

/// The fixture-only mint of an [`AaveChunkApply`] over a caller's transaction.
///
/// Compiled only for this crate's own tests and the `sql-ledger` fixture build,
/// so no production build carries a way to mint the apply outside
/// [`BackfillChunkTx::commit`]. A fixture that drives the chunk apply without a
/// committed chunk (the per-effect atomicity fixtures) uses this door; the
/// production boundary is the chunk commit.
#[cfg(any(test, feature = "sql-ledger"))]
impl<'tx> AaveChunkApply<'tx> {
    /// Mint the apply over `transaction` for a fixture.
    #[must_use]
    pub const fn fixture_over(transaction: &'tx Connection) -> Self {
        Self { transaction }
    }
}

/// One uncommitted chunk: its exact evidence, the authoritative cursor it
/// continues from, and the capability that can commit it.
///
/// The type has no other constructor and no other operation, so the protocol's
/// relational apply is only reachable through [`Self::commit`].
#[derive(Debug)]
pub struct BackfillChunkTx<'writer, 'db> {
    writer: &'writer mut BackfillWriter<'db>,
    evidence: ChunkEvidence,
    expected: ResumableCursor,
}

impl BackfillChunkTx<'_, '_> {
    /// Commit the chunk in one transaction, in this order: reconcile the fence,
    /// validate the expected authoritative cursor, preflight the run registry's
    /// identity/epoch and cursor mirror **without writing**, run the protocol's
    /// relational apply, reconcile the fence again, write the market's
    /// height/hash/`forward` triple through its expected-cursor compare-and-swap,
    /// then do the registry's own compare-and-swap write (mirror, lifecycle,
    /// heartbeat) as the last statement before the commit.
    ///
    /// The registry write comes last on purpose: a closure that moves the mirror
    /// or the run identity during the apply would otherwise be overwritten by a
    /// status record already written before it ran. Every refusal rolls the whole
    /// chunk back, and every check that does not need the closure runs before it,
    /// so a stale capability never touches relational state. Continuous
    /// observation is untouched: only the baseline commit that owns it records
    /// eligibility (ADR-111 D7).
    ///
    /// The apply receives the chunk's [`AaveChunkApply`] — the typed relational
    /// surface over this transaction. A chunk commit is its sole production mint:
    /// no production build carries a constructor, and the only other door is the
    /// `sql-ledger` test-fixture mint the per-effect chunk fixtures use.
    /// The apply is the protocol's, so this form flattens a failed apply into
    /// [`SyncError::Db`]: a caller whose apply has its own typed failure uses
    /// [`Self::commit_with`] instead, which keeps that failure concrete beside
    /// the capability's own refusals.
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when the held fence was replaced or removed
    /// before or during the apply, [`SyncError::CursorMoved`] when the
    /// authoritative row or the registry mirror no longer carries the cursor the
    /// chunk named, [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::Db`] when the apply or a write fails, and [`SyncError::Unknown`]
    /// when a height does not fit its column.
    pub fn commit<F>(self, apply: F, now_ms: i64) -> Result<CommittedChunk<()>, SyncError>
    where
        F: FnOnce(&AaveChunkApply<'_>) -> Result<(), DbError>,
    {
        self.commit_with(apply, now_ms)
            .map_err(ChunkCommitError::into_sync)
    }

    /// The typed sibling of [`Self::commit`]: the same transaction, the same
    /// order, the same rollback, the same production mint of
    /// [`AaveChunkApply`], with the protocol's own apply failure preserved as
    /// [`ChunkCommitError::Apply`].
    ///
    /// The two halves stay separate on purpose. A fence, cursor, registry, or
    /// database refusal is the capability's own verdict about the chunk, so it
    /// arrives as a [`SyncError`]; anything the protocol's closure returns is the
    /// protocol's verdict about the chain facts it just applied, and a caller that
    /// needs that concrete type (an Aave verification divergence, a parse
    /// refusal, a relational write failure) reads it back unchanged instead of
    /// decoding a database sentinel.
    ///
    /// The closure's own output is the commit's output: a caller that builds the
    /// chunk's report inside the transaction reads it from the committed value
    /// instead of writing it into caller-owned state beside the commit.
    ///
    /// # Errors
    ///
    /// [`ChunkCommitError::Sync`] for every condition [`Self::commit`] reports
    /// about the capability itself, and [`ChunkCommitError::Apply`] when the
    /// closure refuses.
    pub fn commit_with<F, T, E>(
        self,
        apply: F,
        now_ms: i64,
    ) -> Result<CommittedChunk<T>, ChunkCommitError<E>>
    where
        F: FnOnce(&AaveChunkApply<'_>) -> Result<T, E>,
    {
        let evidence = self.evidence;
        let expected = self.expected;
        let writer = self.writer;
        let projection = writer.holder.projection.clone();
        let market_id = writer.holder.market_id;
        let terminal = evidence.terminal;
        let mirror = expected.mirror_claim();
        let mut conn = writer.holder.db.lock();
        let transaction = conn
            .transaction()
            .map_err(|error| ChunkCommitError::Sync(SyncError::from(error)))?;
        check_fence(writer).map_err(ChunkCommitError::Sync)?;
        let current = read_market_cursor(&transaction, &projection, market_id)
            .map_err(ChunkCommitError::Sync)?;
        if !current.continues(expected) {
            return Err(ChunkCommitError::Sync(cursor_moved(
                &projection,
                expected.claim(),
                &current,
            )));
        }
        RunRegistry::preflight_on(&transaction, &writer.holder.run, &mirror)
            .map_err(ChunkCommitError::Sync)?;
        let output = apply(&AaveChunkApply {
            transaction: &transaction,
        })
        .map_err(ChunkCommitError::Apply)?;
        check_fence(writer).map_err(ChunkCommitError::Sync)?;
        write_market_cursor(&transaction, &projection, market_id, expected, terminal)
            .map_err(ChunkCommitError::Sync)?;
        let status = status_update(terminal).map_err(ChunkCommitError::Sync)?;
        let records = RunRegistry::chunk_status_on(
            &transaction,
            &writer.holder.run,
            &mirror,
            &status,
            now_ms,
        )
        .map_err(ChunkCommitError::Sync)?;
        let record = records
            .into_iter()
            .next()
            .ok_or(SyncError::NoScopes)
            .map_err(ChunkCommitError::Sync)?;
        transaction
            .commit()
            .map_err(|error| ChunkCommitError::Sync(SyncError::from(error)))?;
        drop(conn);
        let cursor = writer.holder.cursor.advanced(
            terminal.number(),
            terminal.hash(),
            CursorOrigin::Forward,
            writer.holder.cursor.continuous.clone(),
        );
        writer.holder.adopt_cursor(cursor.clone());
        Ok(CommittedChunk {
            cursor,
            record,
            output,
        })
    }
}

pub(crate) fn market_scope(
    guard: &ProjectionWriterGuard,
) -> Result<(ProjectionId, i64), SyncError> {
    let scopes: Vec<String> = guard
        .scopes()
        .iter()
        .map(|scope| scope.projection.key())
        .collect();
    match guard.scopes() {
        [scope] => match scope.projection.family() {
            ProjectionFamily::AaveMarket(market_id) => Ok((scope.projection.clone(), market_id)),
            ProjectionFamily::PoolExchange { .. } => Err(SyncError::ScopeShape { scopes }),
        },
        _ => Err(SyncError::ScopeShape { scopes }),
    }
}

pub(crate) fn read_market_cursor(
    conn: &Connection,
    projection: &ProjectionId,
    market_id: i64,
) -> Result<MarketCursor, SyncError> {
    let row: MarketRow = conn
        .query_row(MARKET_ROW_READ, params![market_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .optional()?
        .ok_or_else(|| {
            DbError::MissingRow(format!(
                "no aave_v3_markets row {market_id} for {}",
                projection.key()
            ))
        })?;
    let (chain_id, height, hash, origin, eligibility, observed_finalized, observed_at_ms) = row;
    let chain_id = u64::try_from(chain_id)
        .ok()
        .filter(|chain| *chain > 0)
        .ok_or_else(|| SyncError::Unknown {
            field: "aave_v3_markets.chain_id",
            value: chain_id.to_string(),
        })?;
    let height = height
        .map(|value| {
            u64::try_from(value).map_err(|_| SyncError::Unknown {
                field: "aave_v3_markets.last_update_block",
                value: value.to_string(),
            })
        })
        .transpose()?;
    let hash = hash.as_deref().map(decode_hash).transpose()?;
    if hash.is_some_and(|hash| hash.is_zero()) {
        return Err(SyncError::Unknown {
            field: "aave_v3_markets.last_update_block_hash",
            value: format!("the zero hash names no block, for {}", projection.key()),
        });
    }
    Ok(MarketCursor {
        chain_id,
        height,
        hash,
        origin: CursorOrigin::parse(&origin)?,
        continuous: ContinuousObservation {
            eligibility: ContinuousEligibility::parse(&eligibility)?,
            observed_finalized,
            observed_at_ms,
        },
    })
}

fn decode_hash(value: &str) -> Result<B256, SyncError> {
    let bytes = alloy::hex::decode(value).map_err(|_| SyncError::Unknown {
        field: "aave_v3_markets.last_update_block_hash",
        value: value.to_string(),
    })?;
    if bytes.len() != 32 {
        return Err(SyncError::Unknown {
            field: "aave_v3_markets.last_update_block_hash",
            value: value.to_string(),
        });
    }
    Ok(B256::from_slice(&bytes))
}

pub(crate) fn refresh_mirror_on(
    conn: &Connection,
    run: &StartedRun,
    cursor: &MarketCursor,
    now_ms: i64,
) -> Result<(), SyncError> {
    let update = StatusUpdate {
        cursor: stored_height(cursor.height)?,
        cursor_hash: cursor.hash.map(alloy::hex::encode_prefixed),
        cursor_origin: Some(cursor.origin),
        continuous: Some(cursor.continuous.clone()),
        ..StatusUpdate::default()
    };
    RunRegistry::status_on(conn, run, &update, now_ms)?;
    Ok(())
}

fn status_update(terminal: ChainAnchor) -> Result<StatusUpdate, SyncError> {
    Ok(StatusUpdate {
        lifecycle: Some(Lifecycle::CatchingUp),
        cursor: stored_height(Some(terminal.number()))?,
        cursor_hash: Some(alloy::hex::encode_prefixed(terminal.hash())),
        cursor_origin: Some(CursorOrigin::Forward),
        ..StatusUpdate::default()
    })
}

fn stored_height(height: Option<u64>) -> Result<Option<i64>, SyncError> {
    height
        .map(|value| stored_column(value, "aave_v3_markets.last_update_block"))
        .transpose()
}

fn stored_column(value: u64, field: &'static str) -> Result<i64, SyncError> {
    i64::try_from(value).map_err(|_| SyncError::Unknown {
        field,
        value: value.to_string(),
    })
}

pub(crate) fn display_column(value: u64) -> Option<i64> {
    i64::try_from(value).ok()
}

fn resumable_cursor(
    projection: &ProjectionId,
    cursor: &MarketCursor,
) -> Result<ResumableCursor, SyncError> {
    let chain = cursor.chain_id;
    match (cursor.origin, cursor.height, cursor.hash) {
        // A cold boot claims no position. The numeric column may carry the
        // activation's deployment stamp; a terminal hash may not, because a hash is
        // a completeness claim this origin cannot make.
        (CursorOrigin::ColdBoot, stamped, None) => Ok(ResumableCursor::ColdBoot { chain, stamped }),
        (CursorOrigin::Forward, Some(height), Some(hash)) => Ok(ResumableCursor::Forward {
            chain,
            height,
            hash,
        }),
        (CursorOrigin::Unknown, _, _) => Err(refused(projection, ChunkRefusal::ResetRequired)),
        (CursorOrigin::Continuous, _, _) => Err(refused(projection, ChunkRefusal::ModeMismatch)),
        (CursorOrigin::ColdBoot, height, hash) => Err(refused(
            projection,
            ChunkRefusal::ColdBootClaim { height, hash },
        )),
        (CursorOrigin::Forward, height, hash) => Err(refused(
            projection,
            ChunkRefusal::ForwardClaim { height, hash },
        )),
    }
}

fn validate_evidence(
    projection: &ProjectionId,
    cursor: &MarketCursor,
    expected: ResumableCursor,
    evidence: &ChunkEvidence,
) -> Result<(), SyncError> {
    let first = evidence.first;
    let terminal = evidence.terminal;
    if first.chain_id() != cursor.chain_id {
        return Err(refused(
            projection,
            ChunkRefusal::FirstChain {
                chain: first.chain_id(),
                market: cursor.chain_id,
            },
        ));
    }
    if terminal.chain_id() != cursor.chain_id {
        return Err(refused(
            projection,
            ChunkRefusal::TerminalChain {
                chain: terminal.chain_id(),
                market: cursor.chain_id,
            },
        ));
    }
    if let ResumableCursor::Forward { height, hash, .. } = expected {
        if terminal.number() <= height {
            return Err(refused(
                projection,
                ChunkRefusal::AlreadyAdvanced {
                    terminal: terminal.number(),
                    stored: height,
                },
            ));
        }
        if first.number() <= height {
            return Err(refused(
                projection,
                ChunkRefusal::NotForward {
                    first: first.number(),
                    stored: height,
                },
            ));
        }
        if first.number() != height + 1 {
            return Err(refused(
                projection,
                ChunkRefusal::Gap {
                    first: first.number(),
                    stored: height,
                },
            ));
        }
        if first.parent_hash() != hash {
            return Err(refused(
                projection,
                ChunkRefusal::ParentMismatch {
                    parent: first.parent_hash(),
                    expected: hash,
                },
            ));
        }
    }
    if terminal.number() < first.number() {
        return Err(refused(
            projection,
            ChunkRefusal::TerminalBelowFirst {
                first: first.number(),
                terminal: terminal.number(),
            },
        ));
    }
    Ok(())
}

fn check_fence(writer: &BackfillWriter<'_>) -> Result<(), SyncError> {
    writer.holder.guard.reconcile()
}

fn write_market_cursor(
    conn: &Connection,
    projection: &ProjectionId,
    market_id: i64,
    expected: ResumableCursor,
    terminal: ChainAnchor,
) -> Result<(), SyncError> {
    write_market_claim(
        conn,
        projection,
        market_id,
        &expected.claim(),
        stored_column(terminal.number(), "aave_v3_markets.last_update_block")?,
        terminal.hash(),
        CursorOrigin::Forward,
    )
}

/// Advance the market's numeric mirror from `expected` to one exact anchor under
/// `origin`: the compare-and-swap every chunk commit runs after its relational
/// apply, so a moved claim refuses instead of being overwritten.
///
/// # Errors
///
/// [`SyncError::CursorMoved`] when the row no longer holds `expected`, and
/// [`SyncError::Db`] when the write fails.
pub(crate) fn write_market_claim(
    conn: &Connection,
    projection: &ProjectionId,
    market_id: i64,
    expected: &CursorClaim,
    height: i64,
    hash: B256,
    origin: CursorOrigin,
) -> Result<(), SyncError> {
    let written = conn.execute(
        &market_cursor_write(origin),
        named_params! {
            ":market": market_id,
            ":height": height,
            ":hash": alloy::hex::encode_prefixed(hash),
            ":expected_chain": expected
                .chain
                .map(|chain| stored_column(chain, "aave_v3_markets.chain_id"))
                .transpose()?,
            ":expected_height": expected.height,
            ":expected_hash": expected.hash.clone(),
            ":expected_origin": expected.origin.map(CursorOrigin::as_str),
        },
    )?;
    if written == 1 {
        return Ok(());
    }
    let current = read_market_cursor(conn, projection, market_id)?;
    Err(cursor_moved(projection, expected.clone(), &current))
}

fn cursor_moved(
    projection: &ProjectionId,
    expected: CursorClaim,
    current: &MarketCursor,
) -> SyncError {
    SyncError::cursor_moved(&projection.key(), expected, current.claim())
}

fn refused(projection: &ProjectionId, refusal: ChunkRefusal) -> SyncError {
    SyncError::Refused {
        projection: projection.key(),
        refusal,
    }
}
