//! The journal-free catch-up capability: one market's forward numeric advance,
//! and the one atomic chunk it commits through (ADR-111 D2/D5/D7, ADR-112 D5).
//!
//! [`CatchUpWriter`] is the continuous run's fence, identity, and startup
//! observation in the forward capability's shape. Catch-up moves relational state
//! and the forward numeric cursor only: no frame, delta, checkpoint, or branch row
//! is reachable from this phase, and [`CatchUpWriter::finish_baseline`] is the one
//! door that turns caught-up progress into a continuous baseline.
//!
//! Every chunk commits through one [`CatchUpChunkTx::commit`]: the protocol's
//! relational apply, the market row's height/hash/origin triple, the registry's
//! cursor compare-and-swap and mirror, and the fence reconciliation, all in one
//! caller-visible transaction.
//!
//! The relational apply is a parameter of that commit, never a method of its own,
//! so the protocol drives its delta semantics through this capability without ever
//! writing a cursor the registry did not compare-and-swap. The apply receives an
//! [`AaveChunkApply`], the chunk's own typed relational surface, and never the
//! connection behind it. Catch-up has no recovery evidence to write: no journal,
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
//! # use degenbot_db::sync::continuous::CatchUpWriter;
//! // The handle owns the connection; the writer cannot hand it back out.
//! fn connection<'a>(writer: &'a CatchUpWriter<'_>) -> &'a rusqlite::Connection {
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
//! # use degenbot_db::sync::continuous::CatchUpWriter;
//! // Catch-up carries no recovery-evidence surface.
//! fn journal(writer: &mut CatchUpWriter<'_>) { writer.journal(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::continuous::CatchUpWriter;
//! // Catch-up cannot mint a checkpoint or a continuous transaction.
//! fn checkpoint(writer: &mut CatchUpWriter<'_>) { writer.checkpoint(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::continuous::CatchUpChunkTx;
//! // The relational apply is reachable only through the commit that also writes
//! // the cursor, the registry mirror, and the fence reconciliation.
//! fn apply_alone(chunk: &CatchUpChunkTx<'_, '_>) { chunk.apply(); }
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
//! // Catch-up writes no recovery evidence at all, so its chunk apply has no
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
//! use degenbot_db::sync::continuous::{CatchUpChunkTx, CatchUpWriter, ChunkEvidence};
//!
//! fn evidence(first: ChainAnchor, terminal: ChainAnchor) -> ChunkEvidence {
//!     ChunkEvidence::new(first, terminal)
//! }
//!
//! fn pending(_writer: &CatchUpWriter<'_>, _chunk: &CatchUpChunkTx<'_, '_>) {}
//! ```

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{named_params, params, Connection, OptionalExtension};

use crate::aave_updater::AaveUpdaterDb;
use crate::error::DbError;
use crate::sync::continuous::prepare::{run_preparation, AavePreparationTx, ChunkPreparationError};
use crate::sync::continuous::writer::WriterError;
use crate::sync::continuous::{
    AaveChunkApply, ContinuousDriver, RoundOutcome, StartupObservation, StopOutcome,
};
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError, SyncField};
use crate::sync::fence::{FenceIdentity, ProjectionWriterGuard};
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, Lifecycle, StopReason};
use crate::sync::registry::{
    lifecycle_at_lag, ContinuousObservation, RunOutcome, RunRecord, RunRegistry, RunStart,
    StartedRun, StatusUpdate,
};
use crate::sync::tx;
use crate::sync::ClosesRun;

#[cfg(test)]
mod tests;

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
        CursorClaim::positioned(
            Some(self.chain_id),
            self.height.and_then(display_column),
            self.hash,
            self.origin,
        )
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

    pub(crate) fn continues(&self, expected: ResumableCursor) -> bool {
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
pub(crate) enum ResumableCursor {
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

    pub(crate) fn claim(self) -> CursorClaim {
        CursorClaim::positioned(
            Some(self.chain()),
            self.height().and_then(display_column),
            self.hash(),
            self.origin(),
        )
    }

    pub(crate) fn mirror_claim(self) -> CursorClaim {
        self.claim().mirrored()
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
        let transaction = tx::write(&mut conn)?;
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
    /// market scope, any admission refusal the registry raises, or
    /// [`SyncError::Db`]/[`SyncError::Unknown`] when the market row cannot be
    /// read or its claim does not decode.
    pub(crate) fn admit(
        db: &'db AaveUpdaterDb<'db>,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        let (projection, market_id) = market_scope(&guard)?;
        let now_ms = request.now_ms;
        let mut conn = db.lock();
        let transaction = tx::write(&mut conn)?;
        let run = registry.start_on(&transaction, &guard, request)?;
        let cursor = read_market_cursor(&transaction, &projection, market_id)?;
        refresh_mirror_on(&transaction, &run, &cursor, now_ms)?;
        transaction.commit()?;
        drop(conn);
        Ok(Self {
            db,
            guard,
            projection,
            market_id,
            run,
            cursor,
        })
    }
}

/// One market's journal-free catch-up: the run's holder, the lifecycle driver it
/// moves, and the startup observation its baseline states.
///
/// The handle is borrowed for the writer's whole lifetime, so the connection a
/// chunk commit or a preparation phase writes through is this capability's and
/// never a caller's; the lock is taken inside each of those synchronous
/// windows and dropped before the writer returns.
#[derive(Debug)]
pub struct CatchUpWriter<'db> {
    pub(crate) holder: RunHolder<'db>,
    pub(crate) driver: ContinuousDriver,
    pub(crate) startup: StartupObservation,
    /// The failure text a requested stop records: handed to [`Self::request_stop`]
    /// and written by whichever terminal door lands.
    terminal_error: Option<String>,
}

impl<'db> CatchUpWriter<'db> {
    /// The capability over one run's already-admitted holder: the internal mint
    /// the startup classification uses, so a continuous run's journal-free
    /// catch-up is the ordinary chunk over that run's own identity and fence
    /// rather than a second implementation of the same commit.
    pub(crate) const fn over(
        holder: RunHolder<'db>,
        driver: ContinuousDriver,
        startup: StartupObservation,
    ) -> Self {
        Self {
            holder,
            driver,
            startup,
            terminal_error: None,
        }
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

    /// The fence identity this writer holds for its scope.
    #[must_use]
    pub fn fence(&self) -> Option<FenceIdentity> {
        self.holder.guard.fence(&self.holder.projection)
    }

    /// The lifecycle driver this writer moves.
    #[must_use]
    pub const fn driver(&self) -> &ContinuousDriver {
        &self.driver
    }

    /// The startup observation the baseline records.
    #[must_use]
    pub const fn startup(&self) -> &StartupObservation {
        &self.startup
    }

    /// The finalized block the catch-up must reach before the baseline.
    #[must_use]
    pub const fn target(&self) -> ChainAnchor {
        self.startup.finalized()
    }

    /// Name the next catch-up chunk's chain evidence, validating it against the
    /// authoritative cursor and the market's chain.
    ///
    /// # Errors
    ///
    /// [`SyncError::Refused`] carrying the typed [`ChunkRefusal`]: an `Unknown`
    /// origin refuses toward a reset, a malformed marker/origin pair names the
    /// origin that contradicts it, a whole chunk at or below the stored cursor is
    /// [`ChunkRefusal::AlreadyAdvanced`], a partial overlap is
    /// [`ChunkRefusal::NotForward`], a height gap is [`ChunkRefusal::Gap`], and a
    /// chunk that leaves the market's chain or does not build on the stored
    /// terminal hash is refused before anything is written.
    pub fn chunk(&mut self, evidence: ChunkEvidence) -> Result<CatchUpChunkTx<'_, 'db>, SyncError> {
        let expected = resumable_cursor(&self.holder.projection, &self.holder.cursor)?;
        validate_evidence(
            &self.holder.projection,
            &self.holder.cursor,
            expected,
            &evidence,
        )?;
        Ok(CatchUpChunkTx {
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
    /// [`ChunkPreparationError::Sync`] when the held fence was replaced or
    /// removed, the authoritative row or the registry mirror no longer carries
    /// the cursor this writer expects, a successor superseded the run, or a
    /// transaction fails; [`ChunkPreparationError::Prepare`] when the body
    /// refuses.
    pub fn prepare<T, E>(
        &mut self,
        prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
    ) -> Result<T, ChunkPreparationError<E>> {
        let projection = self.holder.projection.clone();
        let market_id = self.holder.market_id;
        let expected = resumable_cursor(&projection, &self.holder.cursor)
            .map_err(ChunkPreparationError::Sync)?;
        let holder = &self.holder;
        run_preparation(
            holder.db,
            &holder.guard,
            &holder.run,
            &expected.mirror_claim(),
            |transaction| {
                let current = read_market_cursor(transaction, &projection, market_id)?;
                if current.continues(expected) {
                    return Ok(());
                }
                Err(cursor_moved(&projection, expected.claim(), &current))
            },
            prepare,
        )
    }

    /// The lifecycle the run holds right now.
    #[must_use]
    pub fn held_lifecycle(&self) -> Lifecycle {
        self.driver.lifecycle()
    }

    /// Request a stop: an ordinary reason enters `Stopping`, where no chunk is
    /// admitted until the finish; a failure-class reason lands terminal and is
    /// persisted at once. The failure outcome is written without reconciling the
    /// fence, because a fence that is already gone is what that reason reports.
    ///
    /// # Errors
    ///
    /// [`WriterError::Driver`] when the machine admits no stop edge from the
    /// current lifecycle, and the fence, supersession, transition, and database
    /// refusals the holder's own doors report.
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

    /// Finish a requested stop: persist the pending reason as the run's terminal
    /// outcome, then release the fence by consuming the writer.
    ///
    /// # Errors
    ///
    /// [`WriterError::Driver`] when no stop was requested, and the fence,
    /// supersession, transition, and database refusals the terminal write reports.
    pub fn finish(mut self, now_ms: i64) -> Result<StopOutcome, WriterError> {
        let stop = self.driver.finish()?;
        let last_error = self.terminal_error.clone();
        self.holder.fenced_status(|transaction| {
            RunRegistry::stop_with_status_on(
                transaction,
                &self.holder.run,
                &StatusUpdate::default(),
                &RunOutcome {
                    reason: stop.reason(),
                    last_error,
                },
                now_ms,
            )
        })?;
        Ok(stop)
    }
}

impl ClosesRun for CatchUpWriter<'_> {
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

/// One uncommitted chunk: its exact evidence, the authoritative cursor it
/// continues from, and the capability that can commit it.
///
/// The type has no other constructor and no other operation, so the protocol's
/// relational apply is only reachable through [`Self::commit`].
#[derive(Debug)]
pub struct CatchUpChunkTx<'writer, 'db> {
    writer: &'writer mut CatchUpWriter<'db>,
    evidence: ChunkEvidence,
    expected: ResumableCursor,
}

impl CatchUpChunkTx<'_, '_> {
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
        let transaction =
            tx::write(&mut conn).map_err(|error| ChunkCommitError::Sync(SyncError::from(error)))?;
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
        let observed_head = writer.startup.observation().chain_head();
        let status = status_update(terminal, observed_head).map_err(ChunkCommitError::Sync)?;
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
            field: SyncField::AaveMarketsChainId,
            value: chain_id.to_string(),
        })?;
    let height = height
        .map(|value| {
            u64::try_from(value).map_err(|_| SyncError::Unknown {
                field: SyncField::AaveMarketsLastUpdateBlock,
                value: value.to_string(),
            })
        })
        .transpose()?;
    let hash = hash.as_deref().map(decode_hash).transpose()?;
    if hash.is_some_and(|hash| hash.is_zero()) {
        return Err(SyncError::Unknown {
            field: SyncField::AaveMarketsLastUpdateBlockHash,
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
        field: SyncField::AaveMarketsLastUpdateBlockHash,
        value: value.to_string(),
    })?;
    if bytes.len() != 32 {
        return Err(SyncError::Unknown {
            field: SyncField::AaveMarketsLastUpdateBlockHash,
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

fn status_update(terminal: ChainAnchor, observed_head: i64) -> Result<StatusUpdate, SyncError> {
    let terminal_height = i64::try_from(terminal.number()).map_err(|_| SyncError::Unknown {
        field: SyncField::AaveMarketsLastUpdateBlock,
        value: terminal.number().to_string(),
    })?;
    Ok(StatusUpdate {
        lifecycle: Some(lifecycle_at_lag(
            observed_head.saturating_sub(terminal_height),
        )),
        observed_head: Some(observed_head),
        cursor: stored_height(Some(terminal.number()))?,
        cursor_hash: Some(alloy::hex::encode_prefixed(terminal.hash())),
        cursor_origin: Some(CursorOrigin::Forward),
        ..StatusUpdate::default()
    })
}

fn stored_height(height: Option<u64>) -> Result<Option<i64>, SyncError> {
    height
        .map(|value| stored_column(value, SyncField::AaveMarketsLastUpdateBlock))
        .transpose()
}

fn stored_column(value: u64, field: SyncField) -> Result<i64, SyncError> {
    crate::integer_column::integer_column(value).map_err(|_| SyncError::Unknown {
        field,
        value: value.to_string(),
    })
}

pub(crate) fn display_column(value: u64) -> Option<i64> {
    crate::integer_column::integer_column(value).ok()
}

pub(crate) fn resumable_cursor(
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
        (CursorOrigin::Continuous, height, hash) => Err(SyncError::Unknown {
            field: SyncField::AaveMarketsCursorOrigin,
            value: format!(
                "continuous: a catch-up chunk advances a forward claim, and the row holds \
                 height {height:?} and hash {hash:?}, for {}",
                projection.key()
            ),
        }),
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

fn check_fence(writer: &CatchUpWriter<'_>) -> Result<(), SyncError> {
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
        stored_column(terminal.number(), SyncField::AaveMarketsLastUpdateBlock)?,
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
                .map(|chain| stored_column(chain, SyncField::AaveMarketsChainId))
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

pub(crate) fn cursor_moved(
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
