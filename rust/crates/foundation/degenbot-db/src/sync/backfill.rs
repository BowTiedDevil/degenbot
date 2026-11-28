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
//! writing a cursor the registry did not compare-and-swap. Backfill has no
//! recovery evidence to write: no journal, checkpoint, frame, or global anchor
//! exists here at all.
//!
//! ```compile_fail
//! # use degenbot_db::sync::backfill::BackfillWriter;
//! // Backfill carries no recovery-evidence surface.
//! fn journal(writer: &mut BackfillWriter) { writer.journal(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::backfill::BackfillWriter;
//! // Backfill cannot mint a checkpoint or a continuous transaction.
//! fn checkpoint(writer: &mut BackfillWriter) { writer.checkpoint(); }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::backfill::BackfillChunkTx;
//! // The relational apply is reachable only through the commit that also writes
//! // the cursor, the registry mirror, and the fence reconciliation.
//! fn apply_alone(chunk: &BackfillChunkTx<'_>) { chunk.apply(); }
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
//! fn pending(_writer: &BackfillWriter, _chunk: &BackfillChunkTx<'_>) {}
//! ```

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{named_params, params, Connection, OptionalExtension};

use crate::error::DbError;
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::fence::{FenceIdentity, ProjectionWriterGuard};
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, Lifecycle, Mode};
use crate::sync::registry::{
    ContinuousObservation, RunOutcome, RunRecord, RunRegistry, RunStart, StartedRun, StatusUpdate,
};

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

const MARKET_CURSOR_WRITE: &str = "\
UPDATE aave_v3_markets SET last_update_block = :height, last_update_block_hash = :hash, \
     cursor_origin = 'forward' \
WHERE id = :market AND chain_id = :expected_chain \
  AND last_update_block IS :expected_height \
  AND last_update_block_hash IS :expected_hash \
  AND cursor_origin IS :expected_origin";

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

    fn claim(&self) -> CursorClaim {
        CursorClaim {
            chain: Some(self.chain_id),
            height: self.height.and_then(display_column),
            hash: self.hash.map(alloy::hex::encode_prefixed),
            origin: Some(self.origin),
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

/// What one committed chunk advanced to: the market's new authoritative cursor and
/// the registry record that mirrors it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedChunk {
    cursor: MarketCursor,
    record: RunRecord,
}

impl CommittedChunk {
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
}

/// One Aave market's backfill capability: the held fence, the admitted run, and the
/// refreshed authoritative cursor every chunk is validated against.
#[derive(Debug)]
pub struct BackfillWriter {
    registry: RunRegistry,
    guard: ProjectionWriterGuard,
    projection: ProjectionId,
    market_id: i64,
    run: StartedRun,
    cursor: MarketCursor,
}

impl BackfillWriter {
    /// Acquire one market's backfill capability in one transaction: admit a run
    /// over the guard's single Aave market scope, read the authoritative market
    /// row, and refresh the run's mirrored cursor and continuous observation from
    /// it.
    ///
    /// A failed market read or mirror write rolls the new run record back, so
    /// acquisition never leaves an active `Starting` record behind. The guard is
    /// held for the writer's lifetime, so the fence it captured is still the fence
    /// every chunk reconciles against.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the guard does not hold exactly one Aave
    /// market scope, [`SyncError::Refused`] with [`ChunkRefusal::ModeMismatch`]
    /// for a continuous request, any admission refusal the registry raises, or
    /// [`SyncError::Db`]/[`SyncError::Unknown`] when the market row cannot be read
    /// or its claim does not decode.
    pub fn acquire(
        conn: &mut Connection,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        let (projection, market_id) = market_scope(&guard)?;
        if request.mode != Mode::Backfill {
            return Err(refused(&projection, ChunkRefusal::ModeMismatch));
        }
        let now_ms = request.now_ms;
        let transaction = conn.transaction()?;
        let run = registry.start_on(&transaction, &guard, request)?;
        let cursor = read_market_cursor(&transaction, &projection, market_id)?;
        refresh_mirror_on(&transaction, &run, &cursor, now_ms)?;
        transaction.commit()?;
        Ok(Self {
            registry: registry.clone(),
            guard,
            projection,
            market_id,
            run,
            cursor,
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
    pub fn database(&self) -> &std::path::Path {
        self.guard.database()
    }

    /// The admitted run this writer's records belong to.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        &self.run
    }

    /// The authoritative cursor the writer last committed or refreshed.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        &self.cursor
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
    pub fn chunk(&mut self, evidence: ChunkEvidence) -> Result<BackfillChunkTx<'_>, SyncError> {
        let expected = resumable_cursor(&self.projection, &self.cursor)?;
        validate_evidence(&self.projection, &self.cursor, expected, &evidence)?;
        Ok(BackfillChunkTx {
            writer: self,
            evidence,
            expected,
        })
    }

    /// Record the run's terminal outcome through the registry. Consuming the
    /// writer releases its fence after the outcome lands.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run, or
    /// [`SyncError::Db`] when the outcome cannot be written.
    pub fn stop(
        self,
        conn: &mut Connection,
        outcome: RunOutcome,
        now_ms: i64,
    ) -> Result<Vec<RunRecord>, SyncError> {
        self.registry.stop(conn, &self.run, outcome, now_ms)
    }
}

/// Why one typed chunk commit failed: the capability's own coordination verdict,
/// or the protocol's relational apply.
///
/// The split is load-bearing. Backfill's apply is the protocol's (ADR-111 D3), so
/// a verification divergence or a parse refusal belongs to the protocol's own
/// error type and must reach its caller unchanged; a fence, cursor, registry, or
/// database refusal belongs to this capability and reaches its caller as a
/// [`SyncError`] (ADR-112 D5).
#[derive(Debug)]
pub enum BackfillCommitError<E> {
    /// The capability refused the chunk: a replaced or missing fence, a moved
    /// authoritative cursor or registry mirror, a superseded run, or a failed
    /// write.
    Sync(SyncError),
    /// The protocol's relational apply refused the chunk.
    Apply(E),
}

impl<E> BackfillCommitError<E> {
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

impl<E> From<SyncError> for BackfillCommitError<E> {
    fn from(error: SyncError) -> Self {
        Self::Sync(error)
    }
}

impl<E: std::fmt::Display> std::fmt::Display for BackfillCommitError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sync(error) => error.fmt(formatter),
            Self::Apply(error) => error.fmt(formatter),
        }
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for BackfillCommitError<E> {}

/// One uncommitted chunk: its exact evidence, the authoritative cursor it
/// continues from, and the capability that can commit it.
///
/// The type has no other constructor and no other operation, so the protocol's
/// relational apply is only reachable through [`Self::commit`].
#[derive(Debug)]
pub struct BackfillChunkTx<'writer> {
    writer: &'writer mut BackfillWriter,
    evidence: ChunkEvidence,
    expected: ResumableCursor,
}

impl BackfillChunkTx<'_> {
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
    /// The relational apply is the protocol's, so this form flattens a failed
    /// apply into [`SyncError::Db`]: a caller whose apply has its own typed
    /// failure uses [`Self::commit_with`] instead, which keeps that failure
    /// concrete beside the capability's own refusals.
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when the held fence was replaced or removed
    /// before or during the apply, [`SyncError::CursorMoved`] when the
    /// authoritative row or the registry mirror no longer carries the cursor the
    /// chunk named, [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::Db`] when the apply or a write fails, and [`SyncError::Unknown`]
    /// when a height does not fit its column.
    pub fn commit<F>(
        self,
        conn: &mut Connection,
        apply: F,
        now_ms: i64,
    ) -> Result<CommittedChunk, SyncError>
    where
        F: FnOnce(&Connection) -> Result<(), DbError>,
    {
        self.commit_with(conn, apply, now_ms)
            .map_err(BackfillCommitError::into_sync)
    }

    /// The typed sibling of [`Self::commit`]: the same transaction, the same
    /// order, the same rollback, with the protocol's own apply failure preserved
    /// as [`BackfillCommitError::Apply`].
    ///
    /// The two halves stay separate on purpose. A fence, cursor, registry, or
    /// database refusal is the capability's own verdict about the chunk, so it
    /// arrives as a [`SyncError`]; anything the protocol's closure returns is the
    /// protocol's verdict about the chain facts it just applied, and a caller that
    /// needs that concrete type (an Aave verification divergence, a parse
    /// refusal, a relational write failure) reads it back unchanged instead of
    /// decoding a database sentinel.
    ///
    /// # Errors
    ///
    /// [`BackfillCommitError::Sync`] for every condition [`Self::commit`] reports
    /// about the capability itself, and [`BackfillCommitError::Apply`] when the
    /// closure refuses.
    pub fn commit_with<F, E>(
        self,
        conn: &mut Connection,
        apply: F,
        now_ms: i64,
    ) -> Result<CommittedChunk, BackfillCommitError<E>>
    where
        F: FnOnce(&Connection) -> Result<(), E>,
    {
        let evidence = self.evidence;
        let expected = self.expected;
        let writer = self.writer;
        let projection = writer.projection.clone();
        let market_id = writer.market_id;
        let terminal = evidence.terminal;
        let mirror = expected.mirror_claim();
        let transaction = conn
            .transaction()
            .map_err(|error| BackfillCommitError::Sync(SyncError::from(error)))?;
        check_fence(writer).map_err(BackfillCommitError::Sync)?;
        let current = read_market_cursor(&transaction, &projection, market_id)
            .map_err(BackfillCommitError::Sync)?;
        if !current.continues(expected) {
            return Err(BackfillCommitError::Sync(cursor_moved(
                &projection,
                expected,
                &current,
            )));
        }
        RunRegistry::preflight_on(&transaction, &writer.run, &mirror)
            .map_err(BackfillCommitError::Sync)?;
        apply(&transaction).map_err(BackfillCommitError::Apply)?;
        check_fence(writer).map_err(BackfillCommitError::Sync)?;
        write_market_cursor(&transaction, &projection, market_id, expected, terminal)
            .map_err(BackfillCommitError::Sync)?;
        let status = status_update(terminal).map_err(BackfillCommitError::Sync)?;
        let records =
            RunRegistry::chunk_status_on(&transaction, &writer.run, &mirror, &status, now_ms)
                .map_err(BackfillCommitError::Sync)?;
        let record = records
            .into_iter()
            .next()
            .ok_or(SyncError::NoScopes)
            .map_err(BackfillCommitError::Sync)?;
        transaction
            .commit()
            .map_err(|error| BackfillCommitError::Sync(SyncError::from(error)))?;
        let cursor = MarketCursor {
            chain_id: writer.cursor.chain_id,
            height: Some(terminal.number()),
            hash: Some(terminal.hash()),
            origin: CursorOrigin::Forward,
            continuous: writer.cursor.continuous.clone(),
        };
        writer.cursor = cursor.clone();
        Ok(CommittedChunk { cursor, record })
    }
}

fn market_scope(guard: &ProjectionWriterGuard) -> Result<(ProjectionId, i64), SyncError> {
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

fn read_market_cursor(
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

fn refresh_mirror_on(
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

fn display_column(value: u64) -> Option<i64> {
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

fn check_fence(writer: &BackfillWriter) -> Result<(), SyncError> {
    let path = writer.projection.lock_path();
    let held = writer
        .guard
        .fence(&writer.projection)
        .ok_or_else(|| SyncError::ScopeNotHeld {
            projection: writer.projection.key(),
        })?;
    match FenceIdentity::stat(&path)? {
        Some(current) if current == held => Ok(()),
        Some(_) => Err(SyncError::FenceCompromised {
            projection: writer.projection.key(),
            fault: format!(
                "{} no longer names the device+inode this writer holds",
                path.display()
            ),
        }),
        None => Err(SyncError::FenceCompromised {
            projection: writer.projection.key(),
            fault: format!("{} is missing", path.display()),
        }),
    }
}

fn write_market_cursor(
    conn: &Connection,
    projection: &ProjectionId,
    market_id: i64,
    expected: ResumableCursor,
    terminal: ChainAnchor,
) -> Result<(), SyncError> {
    let written = conn.execute(
        MARKET_CURSOR_WRITE,
        named_params! {
            ":market": market_id,
            ":height": stored_height(Some(terminal.number()))?,
            ":hash": alloy::hex::encode_prefixed(terminal.hash()),
            ":expected_chain": stored_column(expected.chain(), "aave_v3_markets.chain_id")?,
            ":expected_height": expected.height().and_then(display_column),
            ":expected_hash": expected.hash().map(alloy::hex::encode_prefixed),
            ":expected_origin": expected.origin().as_str(),
        },
    )?;
    if written == 1 {
        return Ok(());
    }
    let current = read_market_cursor(conn, projection, market_id)?;
    Err(cursor_moved(projection, expected, &current))
}

fn cursor_moved(
    projection: &ProjectionId,
    expected: ResumableCursor,
    current: &MarketCursor,
) -> SyncError {
    SyncError::cursor_moved(&projection.key(), expected.claim(), current.claim())
}

fn refused(projection: &ProjectionId, refusal: ChunkRefusal) -> SyncError {
    SyncError::Refused {
        projection: projection.key(),
        refusal,
    }
}
