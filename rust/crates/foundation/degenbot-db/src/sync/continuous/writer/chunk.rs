//! The atomic continuous chunk capability (ADR-111 D5/D6, ADR-112 D5).
//!
//! [`ContinuousWriter`] is one Aave market's continuous run: the [`StartingWriter`]
//! a completed baseline or resume hands it, plus the exact branch cursor every
//! chunk extends. [`ContinuousWriter::from_starting`] is the door a resume takes,
//! and it proves the claim it resumes: the market's origin is `Continuous`, a
//! branch cursor row exists, and its exact anchor is the numeric/hash mirror's.
//! A baseline installs its branch inside the commit that writes the rows, so
//! `from_converted` adopts the position that commit proved. Startup
//! classification, journal-free catch-up, and baseline creation are `startup`'s
//! work: this module owns the chunk that extends a branch once one exists.
//!
//! A chunk commits through one [`ContinuousChunkTx::commit`]: the fence, the exact
//! market and branch cursors, the registry preflight, the protocol's relational
//! apply, the frame, its ordered deltas, the optional checkpoint, both cursors,
//! the numeric mirror, and the run status, all in one caller-visible transaction.
//! The apply is a parameter of that commit and its [`AaveChunkApply`] is that
//! commit's mint, so the protocol can write its relational deltas through this
//! capability without reaching a cursor, a mirror, or a fence.
//!
//! Two rules hold the shape. One unit is one block: the frame states its terminal
//! and parent identity inline, and it is appended even when the block carried no
//! delta, because a delta-only journal cannot name an ancestor. And only a
//! committed chunk adopts the new in-memory cursor: every refusal rolls the whole
//! transaction back and leaves the writer where it was.

use std::path::Path;

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{named_params, params, Connection, OptionalExtension};

use super::StartingWriter;
use crate::error::DbError;
use crate::sync::backfill::{
    display_column, read_market_cursor, write_market_claim, AaveChunkApply, BackfillCommitError,
    MarketCursor,
};
use crate::sync::continuous::{
    BlockFrame, BranchCursor, CanonicalDeltaEncoding, CheckpointRecord, ContinuousChunkEvidence,
    ContinuousDriver, DeltaSequence, EvidenceError, ObservationRound, RoundOutcome, StopOutcome,
    WriterError,
};
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::fence::FenceIdentity;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, StopReason};
use crate::sync::registry::{
    ContinuousObservation, EvidenceUsage, RunRecord, RunRegistry, StartedRun, StatusUpdate,
};

#[cfg(test)]
mod tests;

const BRANCH_CURSOR_READ: &str =
    "SELECT market_id, block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1";

const BRANCH_CURSOR_WRITE: &str = "\
UPDATE aave_v3_continuous_cursor SET block_number = :height, block_hash = :hash \
WHERE market_id = :market \
  AND block_number = :expected_height \
  AND block_hash = :expected_hash";

const FRAME_APPEND: &str = "\
INSERT INTO aave_v3_continuous_frames \
     (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
VALUES (:market, :height, :hash, :parent_height, :parent_hash)";

const DELTA_APPEND: &str = "\
INSERT INTO aave_v3_continuous_deltas \
     (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
VALUES (:market, :frame, :sequence, :version, :encoding)";

const CHECKPOINT_APPEND: &str = "\
INSERT INTO aave_v3_continuous_checkpoints \
     (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
VALUES (:market, :height, :hash, :version, :payload)";

const BRANCH_CURSOR_INSERT: &str = "\
INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
VALUES (:market, :height, :hash)";

/// One market's continuous run: the admitted run and lifecycle driver the
/// [`StartingWriter`] owns, and the exact branch cursor every chunk extends.
///
/// The handle is borrowed for the writer's whole lifetime and its lock is taken
/// only inside each synchronous window, so no caller spells a connection, a lock,
/// or a transaction beside this capability.
#[derive(Debug)]
pub struct ContinuousWriter<'db> {
    inner: StartingWriter<'db>,
    branch: BranchCursor,
}

impl<'db> ContinuousWriter<'db> {
    /// The branch cursor a starting phase's stored claim proves, or the refusal
    /// naming what the claim does not prove.
    ///
    /// The claim is proved, not assumed: the market's origin must be `Continuous`,
    /// a branch cursor row must exist, and its exact anchor must be the
    /// numeric/hash mirror's. A market that does not prove one needs
    /// [`StartingWriter::start`], whose classification decides between this
    /// resume, journal-free catch-up, and a refusal.
    ///
    /// # Errors
    ///
    /// [`SyncError::Refused`] with [`ChunkRefusal::NotContinuous`] for a market
    /// whose origin is not continuous and [`ChunkRefusal::BranchMissing`] when a
    /// continuous market stores no branch cursor, [`SyncError::CursorMoved`] when
    /// the branch cursor is not the numeric mirror's exact anchor, and
    /// [`SyncError::Db`] when the read fails.
    pub(super) fn proven_branch(starting: &StartingWriter<'_>) -> Result<BranchCursor, SyncError> {
        let projection = starting.projection();
        let origin = starting.cursor().origin();
        if origin != CursorOrigin::Continuous {
            return Err(refused(projection, ChunkRefusal::NotContinuous { origin }));
        }
        let branch = {
            let conn = starting.db.lock();
            read_branch_cursor(&conn, starting.market_id())?
        }
        .ok_or_else(|| refused(projection, ChunkRefusal::BranchMissing))?;
        if starting.cursor().height() != Some(branch.height())
            || starting.cursor().hash() != Some(branch.hash())
        {
            return Err(SyncError::cursor_moved(
                &projection.key(),
                branch_claim(branch),
                starting.cursor().claim(),
            ));
        }
        Ok(branch)
    }

    /// The continuous writer over a starting phase whose branch is proven: the
    /// resume's proof and the baseline's committed rows are both this door's
    /// evidence, and no fallible step follows either of them.
    pub(super) fn from_converted(inner: StartingWriter<'db>, branch: BranchCursor) -> Self {
        Self { inner, branch }
    }

    /// The scope this writer holds.
    #[must_use]
    pub const fn projection(&self) -> &ProjectionId {
        self.inner.projection()
    }

    /// The `aave_v3_markets.id` this writer projects.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.inner.market_id()
    }

    /// The canonical database this writer holds a fence on.
    #[must_use]
    pub fn database(&self) -> &Path {
        self.inner.database()
    }

    /// The fence identity this writer holds for its scope.
    #[must_use]
    pub fn fence(&self) -> Option<FenceIdentity> {
        self.inner.fence()
    }

    /// The admitted run this writer's records belong to.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        self.inner.run()
    }

    /// The authoritative market cursor the writer last committed or refreshed.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        self.inner.cursor()
    }

    /// The exact continuous branch position the next chunk extends.
    #[must_use]
    pub const fn branch(&self) -> BranchCursor {
        self.branch
    }

    /// The lifecycle driver this writer moves.
    #[must_use]
    pub const fn driver(&self) -> &ContinuousDriver {
        self.inner.driver()
    }

    /// Apply one completed observation round and persist what it decided.
    ///
    /// # Errors
    ///
    /// See [`StartingWriter::advance`].
    pub fn advance(
        &mut self,
        round: ObservationRound,
        now_ms: i64,
    ) -> Result<RoundOutcome, WriterError> {
        self.inner.advance(round, now_ms)
    }

    /// Heartbeat the run without moving its lifecycle, its cursor, or its
    /// evidence.
    ///
    /// # Errors
    ///
    /// See [`StartingWriter::heartbeat`].
    pub fn heartbeat(&self, now_ms: i64) -> Result<(), WriterError> {
        self.inner.heartbeat(now_ms)
    }

    /// Request a stop at the current unit's atomic boundary.
    ///
    /// # Errors
    ///
    /// See [`StartingWriter::request_stop`].
    pub fn request_stop(
        &mut self,
        reason: StopReason,
        now_ms: i64,
    ) -> Result<RoundOutcome, WriterError> {
        self.inner.request_stop(reason, now_ms)
    }

    /// Finish a requested stop and release the fence by consuming the writer.
    ///
    /// # Errors
    ///
    /// See [`StartingWriter::finish`].
    pub fn finish(self, now_ms: i64) -> Result<StopOutcome, WriterError> {
        self.inner.finish(now_ms)
    }

    /// Name the next block's evidence, validating it against the exact branch
    /// position, the market, and the driver before anything opens a transaction.
    ///
    /// # Errors
    ///
    /// [`SyncError::Refused`] with [`ChunkRefusal::Dormant`] when the lifecycle
    /// admits no unit and [`ChunkRefusal::MarketMismatch`] when the evidence names
    /// another market, and [`SyncError::CursorMoved`] when the frame does not
    /// extend the branch cursor this writer holds.
    pub fn chunk(
        &mut self,
        evidence: ContinuousChunkEvidence,
    ) -> Result<ContinuousChunkTx<'_, 'db>, SyncError> {
        let projection = self.projection();
        let lifecycle = self.driver().lifecycle();
        if !self.driver().admits_unit() {
            return Err(refused(projection, ChunkRefusal::Dormant { lifecycle }));
        }
        if evidence.frame().market_id() != self.market_id()
            || evidence.observed().market_id() != self.market_id()
        {
            return Err(refused(
                projection,
                ChunkRefusal::MarketMismatch {
                    evidence: evidence.frame().market_id(),
                    market: self.market_id(),
                },
            ));
        }
        if evidence.observed() != self.branch {
            return Err(SyncError::cursor_moved(
                &projection.key(),
                branch_claim(self.branch),
                branch_claim(evidence.observed()),
            ));
        }
        if evidence.frame().parent_height() != self.branch.height()
            || evidence.frame().parent_hash() != self.branch.hash()
        {
            return Err(SyncError::cursor_moved(
                &projection.key(),
                branch_claim(self.branch),
                frame_parent_claim(&evidence.frame()),
            ));
        }
        let expected = self.branch;
        Ok(ContinuousChunkTx {
            writer: self,
            evidence,
            expected,
        })
    }
}

/// What one committed chunk advanced to: the market's new authoritative cursor,
/// the branch position it installed, and the registry record that mirrors it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuousCommittedChunk {
    cursor: MarketCursor,
    branch: BranchCursor,
    record: RunRecord,
}

impl ContinuousCommittedChunk {
    /// The market row's cursor after the commit.
    #[must_use]
    pub const fn cursor(&self) -> &MarketCursor {
        &self.cursor
    }

    /// The branch position the commit installed.
    #[must_use]
    pub const fn branch(&self) -> BranchCursor {
        self.branch
    }

    /// The registry record after the commit.
    #[must_use]
    pub const fn record(&self) -> &RunRecord {
        &self.record
    }
}

/// One uncommitted continuous chunk: its evidence, the branch position it
/// extends, and the capability that can commit it.
///
/// The type has no other constructor and no other operation, so the protocol's
/// relational apply is only reachable through [`Self::commit`].
#[derive(Debug)]
pub struct ContinuousChunkTx<'writer, 'db> {
    writer: &'writer mut ContinuousWriter<'db>,
    evidence: ContinuousChunkEvidence,
    expected: BranchCursor,
}

impl ContinuousChunkTx<'_, '_> {
    /// Commit the chunk in one transaction, in this order: reconcile the fence,
    /// reload the market's numeric mirror and the branch cursor, preflight the
    /// registry's identity/epoch and mirrored cursor **without writing**, run the
    /// protocol's relational apply, reconcile the fence again, append exactly one
    /// frame, insert the caller's deltas under commit-assigned sequences, insert
    /// the optional checkpoint, compare-and-swap the branch cursor from the
    /// expected parent, compare-and-swap the numeric mirror under the continuous
    /// origin, then write the registry's own
    /// mirror, evidence usage, continuous observation, and heartbeat as the last
    /// statement before the commit.
    ///
    /// The registry write comes last on purpose: a closure that moves the run
    /// identity or the mirror during the apply must not be overwritten by a status
    /// record written before it ran. Every refusal rolls the whole chunk back, and
    /// every check that does not need the closure runs before it, so a stale
    /// capability never touches relational state.
    ///
    /// The apply receives the chunk's [`AaveChunkApply`] — the typed relational
    /// surface over this transaction. This commit is its production mint. The
    /// apply is the protocol's, so this form flattens a failed apply into
    /// [`SyncError::Db`]: a caller whose apply has its own typed failure uses
    /// [`Self::commit_with`] instead, which keeps that failure concrete beside the
    /// capability's own refusals.
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when the held fence was replaced or removed
    /// before or during the apply, [`SyncError::CursorMoved`] when the numeric
    /// mirror, the branch cursor, or the registry mirror no longer holds the
    /// branch position the chunk extends, [`SyncError::StaleWriter`] when a
    /// successor superseded the run, [`SyncError::Refused`] with
    /// [`ChunkRefusal::BranchMissing`] when the branch cursor row vanished — a
    /// chunk never recreates one — and [`SyncError::Db`] when the apply or a
    /// write fails.
    pub fn commit<F>(self, apply: F, now_ms: i64) -> Result<ContinuousCommittedChunk, SyncError>
    where
        F: FnOnce(&AaveChunkApply<'_>) -> Result<(), DbError>,
    {
        self.commit_with(apply, now_ms)
            .map_err(BackfillCommitError::into_sync)
    }

    /// The typed sibling of [`Self::commit`]: the same transaction, the same
    /// order, the same rollback, the same production mint of [`AaveChunkApply`],
    /// with the protocol's own apply failure preserved as
    /// [`BackfillCommitError::Apply`].
    ///
    /// # Errors
    ///
    /// [`BackfillCommitError::Sync`] for every condition [`Self::commit`] reports
    /// about the capability itself, and [`BackfillCommitError::Apply`] when the
    /// closure refuses.
    pub fn commit_with<F, E>(
        self,
        apply: F,
        now_ms: i64,
    ) -> Result<ContinuousCommittedChunk, BackfillCommitError<E>>
    where
        F: FnOnce(&AaveChunkApply<'_>) -> Result<(), E>,
    {
        let ContinuousChunkTx {
            writer,
            evidence,
            expected,
        } = self;
        let CommitState {
            columns,
            status,
            cursor: next_cursor,
            branch: next,
        } = commit_state(writer, &evidence).map_err(BackfillCommitError::Sync)?;
        let projection = writer.projection().clone();
        let market_id = writer.market_id();
        let terminal = evidence.frame().terminal();
        let mirror = branch_claim(expected);
        let market_claim = CursorClaim {
            chain: Some(writer.cursor().chain_id()),
            ..mirror.clone()
        };
        let db = writer.inner.db;
        let mut conn = db.lock();
        let transaction = conn
            .transaction()
            .map_err(|error| BackfillCommitError::Sync(SyncError::from(error)))?;
        writer
            .inner
            .guard
            .reconcile()
            .map_err(BackfillCommitError::Sync)?;
        let market = read_market_cursor(&transaction, &projection, market_id)
            .map_err(BackfillCommitError::Sync)?;
        if !states(&market, expected) {
            return Err(BackfillCommitError::Sync(SyncError::cursor_moved(
                &projection.key(),
                market_claim,
                market.claim(),
            )));
        }
        let branch = read_branch_cursor(&transaction, market_id)
            .map_err(BackfillCommitError::Sync)?
            .ok_or_else(|| {
                BackfillCommitError::Sync(refused(&projection, ChunkRefusal::BranchMissing))
            })?;
        if branch != expected {
            return Err(BackfillCommitError::Sync(SyncError::cursor_moved(
                &projection.key(),
                mirror,
                branch_claim(branch),
            )));
        }
        RunRegistry::preflight_on(&transaction, writer.run(), &mirror)
            .map_err(BackfillCommitError::Sync)?;
        apply(&AaveChunkApply::over(&transaction)).map_err(BackfillCommitError::Apply)?;
        writer
            .inner
            .guard
            .reconcile()
            .map_err(BackfillCommitError::Sync)?;
        append_frame(&transaction, market_id, &columns).map_err(BackfillCommitError::Sync)?;
        append_deltas(&transaction, market_id, terminal.hash(), evidence.deltas())
            .map_err(BackfillCommitError::Sync)?;
        if let Some(record) = evidence.checkpoint() {
            append_checkpoint(&transaction, record).map_err(BackfillCommitError::Sync)?;
        }
        write_branch(&transaction, &projection, market_id, &columns, expected)
            .map_err(BackfillCommitError::Sync)?;
        write_market_claim(
            &transaction,
            &projection,
            market_id,
            &market_claim,
            columns.number,
            terminal.hash(),
            CursorOrigin::Continuous,
        )
        .map_err(BackfillCommitError::Sync)?;
        let records =
            RunRegistry::chunk_status_on(&transaction, writer.run(), &mirror, &status, now_ms)
                .map_err(BackfillCommitError::Sync)?;
        let record = records
            .into_iter()
            .next()
            .ok_or(SyncError::NoScopes)
            .map_err(BackfillCommitError::Sync)?;
        transaction
            .commit()
            .map_err(|error| BackfillCommitError::Sync(SyncError::from(error)))?;
        drop(conn);
        writer.branch = next;
        writer.inner.cursor = next_cursor.clone();
        Ok(ContinuousCommittedChunk {
            cursor: next_cursor,
            branch: next,
            record,
        })
    }
}

/// What one chunk's commit states besides its rows: the registry update, the
/// numeric cursor it installs, and the branch position it advances to.
struct CommitState {
    columns: FrameColumns,
    status: StatusUpdate,
    cursor: MarketCursor,
    branch: BranchCursor,
}

/// The registry update and the two cursors one chunk's evidence states, computed
/// before the transaction opens so nothing after its commit can fail.
fn commit_state(
    writer: &ContinuousWriter<'_>,
    evidence: &ContinuousChunkEvidence,
) -> Result<CommitState, SyncError> {
    let terminal = evidence.frame().terminal();
    let columns = FrameColumns::of(&evidence.frame())?;
    let observation = evidence.observation();
    let Some(finalized) = observation.finalized() else {
        return Err(SyncError::from(EvidenceError::NotFinalized));
    };
    let observed_finalized = finalized_column(finalized)?;
    let continuous = ContinuousObservation {
        eligibility: ContinuousEligibility::Eligible,
        observed_finalized: Some(observed_finalized),
        observed_at_ms: Some(observation.observed_at_ms()),
    };
    Ok(CommitState {
        status: StatusUpdate {
            cursor: Some(columns.number),
            cursor_hash: Some(columns.hash.clone()),
            cursor_origin: Some(CursorOrigin::Continuous),
            observed_head: Some(observation.chain_head()),
            observed_finalized: Some(observed_finalized),
            evidence: Some(evidence_usage(evidence)),
            continuous: Some(continuous.clone()),
            ..StatusUpdate::default()
        },
        cursor: writer.cursor().advanced(
            terminal.number(),
            terminal.hash(),
            CursorOrigin::Continuous,
            continuous,
        ),
        branch: next_branch(writer.market_id(), terminal)?,
        columns,
    })
}

/// One frame's stored columns: its terminal height and hash and its parent's,
/// rendered once so the frame row, the branch cursor, and the numeric mirror all
/// state the same anchor.
struct FrameColumns {
    number: i64,
    hash: String,
    parent_number: i64,
    parent_hash: String,
}

impl FrameColumns {
    fn of(frame: &BlockFrame) -> Result<Self, SyncError> {
        let (_, number, hash, parent_number, parent_hash) = frame.to_columns()?;
        Ok(Self {
            number,
            hash,
            parent_number,
            parent_hash,
        })
    }
}

/// Whether `market` is exactly `branch`, claimed under the continuous origin:
/// the state a committed chunk advances from.
fn states(market: &MarketCursor, branch: BranchCursor) -> bool {
    market.origin() == CursorOrigin::Continuous
        && market.height() == Some(branch.height())
        && market.hash() == Some(branch.hash())
}

pub(super) fn read_branch_cursor(
    conn: &Connection,
    market_id: i64,
) -> Result<Option<BranchCursor>, SyncError> {
    let stored: Option<(i64, i64, String)> = conn
        .query_row(BRANCH_CURSOR_READ, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    stored
        .map(|(market_id, height, hash)| BranchCursor::from_columns(market_id, height, &hash))
        .transpose()
        .map_err(SyncError::from)
}

/// Insert one market's first branch cursor: the baseline's position, written
/// beside the checkpoint captured at it.
pub(super) fn insert_branch_cursor(
    conn: &Connection,
    branch: BranchCursor,
) -> Result<(), SyncError> {
    let (market_id, height, hash) = branch.to_columns();
    conn.execute(
        BRANCH_CURSOR_INSERT,
        named_params! {
            ":market": market_id,
            ":height": height,
            ":hash": hash,
        },
    )?;
    Ok(())
}

fn append_frame(
    conn: &Connection,
    market_id: i64,
    columns: &FrameColumns,
) -> Result<(), SyncError> {
    conn.execute(
        FRAME_APPEND,
        named_params! {
            ":market": market_id,
            ":height": columns.number,
            ":hash": columns.hash,
            ":parent_height": columns.parent_number,
            ":parent_hash": columns.parent_hash,
        },
    )?;
    Ok(())
}

fn append_deltas(
    conn: &Connection,
    market_id: i64,
    frame_hash: B256,
    deltas: &[CanonicalDeltaEncoding],
) -> Result<(), SyncError> {
    let frame_hash = alloy::hex::encode_prefixed(frame_hash);
    for (index, delta) in deltas.iter().enumerate() {
        let sequence = DeltaSequence::new(u64::try_from(index).unwrap_or(u64::MAX))?;
        conn.execute(
            DELTA_APPEND,
            named_params! {
                ":market": market_id,
                ":frame": frame_hash,
                ":sequence": sequence.column(),
                ":version": delta.encoding_version(),
                ":encoding": delta.delta_encoding(),
            },
        )?;
    }
    Ok(())
}

pub(super) fn append_checkpoint(
    conn: &Connection,
    record: &CheckpointRecord,
) -> Result<(), SyncError> {
    let (market_id, number, hash, version, payload) = record.to_columns();
    conn.execute(
        CHECKPOINT_APPEND,
        named_params! {
            ":market": market_id,
            ":height": number,
            ":hash": hash,
            ":version": version,
            ":payload": payload,
        },
    )?;
    Ok(())
}

/// Advance the market's exact branch cursor from `expected` to `columns`: the
/// compare-and-swap that refuses a branch a caller moved, rather than writing over
/// it.
fn write_branch(
    conn: &Connection,
    projection: &ProjectionId,
    market_id: i64,
    columns: &FrameColumns,
    expected: BranchCursor,
) -> Result<(), SyncError> {
    let written = conn.execute(
        BRANCH_CURSOR_WRITE,
        named_params! {
            ":market": market_id,
            ":height": columns.number,
            ":hash": columns.hash,
            ":expected_height": expected.to_columns().1,
            ":expected_hash": alloy::hex::encode_prefixed(expected.hash()),
        },
    )?;
    if written == 1 {
        return Ok(());
    }
    match read_branch_cursor(conn, market_id)? {
        Some(current) => Err(SyncError::cursor_moved(
            &projection.key(),
            branch_claim(expected),
            branch_claim(current),
        )),
        None => Err(refused(projection, ChunkRefusal::BranchMissing)),
    }
}

/// What one chunk's evidence rows cost, as the run's registry mirror states it:
/// the frame, its deltas, and the optional checkpoint, and the versioned bytes
/// those rows store.
fn evidence_usage(evidence: &ContinuousChunkEvidence) -> EvidenceUsage {
    let deltas = evidence.deltas();
    let checkpoint = evidence.checkpoint();
    let rows =
        1 + i64::try_from(deltas.len()).unwrap_or(i64::MAX) + i64::from(checkpoint.is_some());
    let bytes = deltas
        .iter()
        .map(|delta| delta.encoding_version().len() + delta.delta_encoding().len())
        .sum::<usize>()
        + checkpoint.map_or(0, |record| {
            record.metadata().encoding_version().len() + record.payload().len()
        });
    EvidenceUsage {
        rows: Some(rows),
        bytes: Some(i64::try_from(bytes).unwrap_or(i64::MAX)),
        checkpoint: checkpoint.map(checkpoint_identity),
    }
}

fn checkpoint_identity(record: &CheckpointRecord) -> String {
    format!(
        "{}:{}",
        record.metadata().height(),
        alloy::hex::encode_prefixed(record.metadata().hash())
    )
}

fn finalized_column(finalized: u64) -> Result<i64, SyncError> {
    i64::try_from(finalized).map_err(|_| SyncError::Unknown {
        field: "observed_finalized",
        value: finalized.to_string(),
    })
}

fn next_branch(market_id: i64, terminal: ChainAnchor) -> Result<BranchCursor, SyncError> {
    Ok(BranchCursor::new(
        market_id,
        terminal.number(),
        terminal.hash(),
    )?)
}

fn branch_claim(branch: BranchCursor) -> CursorClaim {
    CursorClaim {
        chain: None,
        height: Some(branch.to_columns().1),
        hash: Some(alloy::hex::encode_prefixed(branch.hash())),
        origin: Some(CursorOrigin::Continuous),
    }
}

fn frame_parent_claim(frame: &BlockFrame) -> CursorClaim {
    CursorClaim {
        chain: None,
        height: display_column(frame.parent_height()),
        hash: Some(alloy::hex::encode_prefixed(frame.parent_hash())),
        origin: Some(CursorOrigin::Continuous),
    }
}

fn refused(projection: &ProjectionId, refusal: ChunkRefusal) -> SyncError {
    SyncError::Refused {
        projection: projection.key(),
        refusal,
    }
}
