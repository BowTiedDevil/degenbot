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
//! apply, the frame, its ordered deltas, the checkpoint, both cursors, the numeric
//! mirror, and the run status, all in one caller-visible transaction. The apply is
//! a parameter of that commit and its [`AaveChunkApply`] is that commit's mint, so
//! the protocol can write its relational deltas through this capability without
//! reaching a cursor, a mirror, or a fence. A checkpoint reaches the commit one of
//! two ways: the evidence states it for a static capture, or the apply returns it,
//! captured over the rows it just wrote.
//!
//! [`ContinuousWriter::prepare`] is the synchronous window beside the chunk: the
//! seed and verification work a chunk's read side needs, committed in its own
//! short transaction over this writer's exact branch claim.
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
use crate::read_session::Observation;
use crate::sync::backfill::{
    display_column, read_market_cursor, write_market_claim, AaveChunkApply, AavePreparationTx,
    BackfillPreparationError, ChunkCommitError, MarketCursor, PreparationWindow,
};
use crate::sync::continuous::pressure::{CapPressure, EvidencePressure};
use crate::sync::continuous::prune::prune_recovery_evidence;
use crate::sync::continuous::retained::retained_evidence;
use crate::sync::continuous::{
    capture_market_checkpoint_over, BlockFrame, BranchCursor, CanonicalDeltaEncoding,
    CheckpointError, CheckpointMetadata, CheckpointRecord, ContinuousChunkEvidence,
    ContinuousDriver, DeltaSequence, EvidenceError, EvidenceLimits, IdleReapReport,
    ObservationRound, RetainedEvidence, RoundOutcome, StopOutcome, WriterError,
};
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::fence::FenceIdentity;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{ContinuousEligibility, CursorOrigin, StopReason};
use crate::sync::registry::{
    ContinuousObservation, RunRecord, RunRegistry, StartedRun, StatusUpdate,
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
    pub(super) inner: StartingWriter<'db>,
    pub(super) branch: BranchCursor,
    limits: EvidenceLimits,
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
            let conn = starting.holder.db.lock();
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
        Self {
            inner,
            branch,
            limits: EvidenceLimits::DEFAULT,
        }
    }

    /// This run's evidence policy, as its commits judge it.
    #[must_use]
    pub const fn limits(&self) -> EvidenceLimits {
        self.limits
    }

    /// The same writer under the evidence policy `limits`.
    ///
    /// The policy is a property of the run, so it is stated once — by the engine
    /// spec that builds the continuous writer — and every commit the run makes is
    /// judged against it. A candidate that would cross the byte bound rolls back
    /// whole and reports its pressure instead of committing.
    #[must_use]
    pub const fn with_limits(mut self, limits: EvidenceLimits) -> Self {
        self.limits = limits;
        self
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

    /// Bound this market's recovery evidence by the finalized watermark a
    /// completed observation reports, without a block commit.
    ///
    /// # Errors
    ///
    /// See [`StartingWriter::reap_idle`].
    pub fn reap_idle(
        &mut self,
        observation: Observation,
        now_ms: i64,
    ) -> Result<IdleReapReport, WriterError> {
        self.inner.reap_idle(observation, now_ms)
    }

    /// Record evidence-cap pressure and stay paused, with the market's evidence
    /// and cursor untouched.
    ///
    /// # Errors
    ///
    /// See [`StartingWriter::pause`].
    pub fn pause(
        &mut self,
        pressure: CapPressure,
        now_ms: i64,
    ) -> Result<EvidencePressure, WriterError> {
        self.inner.pause(pressure, now_ms)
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

    /// Run one SYNCHRONOUS preparation phase in its own short transaction: prove
    /// the held fence, the exact branch position, the numeric mirror beside it,
    /// and the registry mirror still name this writer, run `prepare` over the
    /// typed [`AavePreparationTx`], prove the fence again, and commit before
    /// returning.
    ///
    /// The phase exists for the same reason the backfill's does: a chunk's read
    /// side needs a relational starting point (the seed, which also interns the
    /// identities resolution may name) and the verification rows its comparisons
    /// judge, while ADR-112 D2 scopes that work to the writer's transaction and the
    /// plan forbids RPC inside one. So the window is short and synchronous: nothing
    /// it holds can cross an `.await`, and it advances neither cursor and writes no
    /// frame, delta, or checkpoint — the run's progress stays the chunk commit's to
    /// state.
    ///
    /// Every refusal rolls the phase back whole, including the identities the body
    /// had already interned, so a refused preparation leaves the database as it
    /// found it and the writer holding its fence for a corrected retry.
    ///
    /// # Errors
    ///
    /// [`BackfillPreparationError::Sync`] when the held fence was replaced or
    /// removed, the branch cursor and its numeric mirror are not exactly the
    /// position this writer holds, a successor superseded the run, or a transaction
    /// fails; [`BackfillPreparationError::Prepare`] when the body refuses.
    pub fn prepare<T, E>(
        &mut self,
        prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
    ) -> Result<T, BackfillPreparationError<E>> {
        let projection = self.projection().clone();
        let market_id = self.market_id();
        let expected = self.branch;
        let market_claim = market_claim(self.cursor(), expected);
        let inner = &self.inner;
        PreparationWindow {
            db: inner.holder.db,
            guard: &inner.holder.guard,
            run: &inner.holder.run,
            mirror: branch_claim(expected),
        }
        .run(
            |transaction| {
                let market = read_market_cursor(transaction, &projection, market_id)?;
                if !states(&market, expected) {
                    return Err(SyncError::cursor_moved(
                        &projection.key(),
                        market_claim,
                        market.claim(),
                    ));
                }
                let branch = read_branch_cursor(transaction, market_id)?
                    .ok_or_else(|| refused(&projection, ChunkRefusal::BranchMissing))?;
                if branch != expected {
                    return Err(SyncError::cursor_moved(
                        &projection.key(),
                        branch_claim(expected),
                        branch_claim(branch),
                    ));
                }
                Ok(())
            },
            prepare,
        )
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
    retained: RetainedEvidence,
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

    /// The recovery evidence this market retains after the commit pruned it: the
    /// rows and storage that survive, not the rows this chunk wrote.
    #[must_use]
    pub const fn retained(&self) -> RetainedEvidence {
        self.retained
    }
}

/// What one continuous chunk's commit did with the candidate it was handed.
///
/// The two arms are the run's whole progress vocabulary: a candidate either
/// commits its evidence and both cursors, or it crosses the run's evidence
/// policy and leaves nothing behind. The capped arm is not a failure — the
/// writer has already recorded the run's `Paused` status, with the measurement
/// it took once the candidate was gone, and the caller retries the same block
/// under a fresh observation — so no refusal is expressed as a run error.
#[expect(
    clippy::large_enum_variant,
    reason = "the committed arm is the run's steady path: boxing it would allocate on every \
              block commit to shrink a value returned once per block"
)]
#[derive(Debug)]
pub enum ContinuousChunkOutcome<T> {
    /// The candidate committed: its frame, deltas, checkpoint, both cursors, the
    /// numeric mirror, the prune, and the run status are one transaction, and
    /// `output` is whatever the apply returned.
    Committed {
        /// The committed chunk: the cursors, the record, and the retained bytes.
        committed: ContinuousCommittedChunk,
        /// The apply's own value.
        output: T,
    },
    /// The candidate's projected post-reaper retained storage crossed the run's
    /// byte bound, so the whole candidate rolled back and the writer recorded the
    /// `Paused` that rollback obligates before this outcome returned: no
    /// relational row, frame, delta, checkpoint, cursor, or numeric mirror moved,
    /// and the pressure carries the retained evidence the run measured itself.
    Capped(EvidencePressure),
}

impl<T> ContinuousChunkOutcome<T> {
    /// The committed chunk and its apply's value, or `None` for a candidate the
    /// byte bound refused.
    #[must_use]
    pub fn committed(self) -> Option<(ContinuousCommittedChunk, T)> {
        match self {
            Self::Committed { committed, output } => Some((committed, output)),
            Self::Capped(_) => None,
        }
    }

    /// The measured pressure a capped candidate recorded, or `None` for a commit.
    #[must_use]
    pub fn pressure(&self) -> Option<EvidencePressure> {
        match self {
            Self::Committed { .. } => None,
            Self::Capped(pressure) => Some(*pressure),
        }
    }

    /// Whether the byte bound refused this candidate.
    #[must_use]
    pub const fn is_capped(&self) -> bool {
        matches!(self, Self::Capped(_))
    }
}

/// One uncommitted continuous chunk's apply: the relational surface the protocol
/// writes through, beside the post-apply checkpoint capture no other chunk kind
/// has.
///
/// The value derefs to [`AaveChunkApply`], so every relational door — and a
/// fixture's raw view of the transaction — is reached exactly as it is from that
/// surface. Only [`ContinuousChunkTx::commit_capturing_with`] mints one, and only
/// here is there a capture: a backfill chunk carries no recovery evidence at all.
///
/// ```compile_fail
/// # use degenbot_db::sync::ContinuousChunkApply;
/// // The capturing commit mints the wrapper; no caller can construct or forge
/// // one around a relational apply it holds.
/// fn mint(apply: degenbot_db::sync::AaveChunkApply<'static>) -> ContinuousChunkApply<'static> {
///     ContinuousChunkApply::over(apply)
/// }
/// ```
///
/// The surface that does exist is exported and derefs, so the refusal above names
/// an absent constructor rather than an absent type:
///
/// ```no_run
/// use degenbot_db::sync::{AaveChunkApply, ContinuousChunkApply};
///
/// fn relational<'a>(chunk: &'a ContinuousChunkApply<'a>) -> &'a AaveChunkApply<'a> {
///     chunk
/// }
/// ```
#[derive(Debug)]
pub struct ContinuousChunkApply<'tx> {
    apply: AaveChunkApply<'tx>,
    transaction: &'tx Connection,
}

impl<'tx> ContinuousChunkApply<'tx> {
    /// The wrapper over one chunk's own transaction.
    pub(crate) const fn over(transaction: &'tx Connection) -> Self {
        Self {
            apply: AaveChunkApply::over(transaction),
            transaction,
        }
    }

    /// Stream this chunk's checkpoint from the rows the apply has written: the
    /// market's relational state as it stands now, anchored at `metadata`'s
    /// terminal block, and proved against the `parent` anchor the chunk extends.
    ///
    /// The chunk's own cursors still name `parent` when this runs — the frame,
    /// the branch cursor, the numeric mirror, and the run status are the commit's
    /// to write, after the apply — so the anchor the database holds is the parent
    /// the capture states, never the terminal it records.
    ///
    /// # Errors
    ///
    /// [`CheckpointError::Anchor`] when `metadata` names another market, when the
    /// market stores no branch cursor or numeric anchor, or when either stored
    /// anchor is not `parent`; the codec's own version, column, and value
    /// refusals for a payload it cannot write.
    pub fn capture_checkpoint(
        &self,
        metadata: &CheckpointMetadata,
        parent: BranchCursor,
    ) -> Result<CheckpointRecord, CheckpointError> {
        capture_market_checkpoint_over(self.transaction, metadata, parent)
    }
}

impl<'tx> std::ops::Deref for ContinuousChunkApply<'tx> {
    type Target = AaveChunkApply<'tx>;

    fn deref(&self) -> &Self::Target {
        &self.apply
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
    /// The outcome is the commit's own: [`ContinuousChunkOutcome::Committed`] for
    /// the block that committed, or [`ContinuousChunkOutcome::Capped`] when the
    /// candidate's projected post-reaper evidence crossed the run's byte bound, in
    /// which case the whole candidate rolled back and the writer recorded the run's
    /// `Paused` status in a transaction of its own before answering. A pause the
    /// database, the fence, or the registry refuses is this commit's failure, never
    /// a capped outcome.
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
    pub fn commit<F>(self, apply: F, now_ms: i64) -> Result<ContinuousChunkOutcome<()>, SyncError>
    where
        F: FnOnce(&AaveChunkApply<'_>) -> Result<(), DbError>,
    {
        self.commit_with(apply, now_ms)
            .map_err(ChunkCommitError::into_sync)
    }

    /// The typed sibling of [`Self::commit`]: the same transaction, the same
    /// order, the same rollback, the same production mint of [`AaveChunkApply`],
    /// with the protocol's own apply failure preserved as
    /// [`ChunkCommitError::Apply`].
    ///
    /// The closure's own output is the commit's output: a caller that builds the
    /// block's report inside the transaction reads it from
    /// [`ContinuousChunkOutcome::Committed`] instead of writing it into
    /// caller-owned state beside the commit.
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
    ) -> Result<ContinuousChunkOutcome<T>, ChunkCommitError<E>>
    where
        F: FnOnce(&AaveChunkApply<'_>) -> Result<T, E>,
    {
        self.commit_inner(|chunk| apply(chunk).map(|output| (output, None)), now_ms)
    }

    /// The capturing sibling of [`Self::commit_with`]: the same transaction, the
    /// same order, and the same rollback, with the chunk's checkpoint left to the
    /// apply.
    ///
    /// The closure receives the chunk's [`ContinuousChunkApply`] — the relational
    /// surface a chunk commit mints, plus the capture door only a continuous
    /// chunk's apply carries — and returns its own application output and the
    /// checkpoint it captured over the rows it just wrote, or `None` for a block
    /// that records no checkpoint, in which case the chunk writes no checkpoint
    /// row. The returned checkpoint must
    /// name this market and this frame's terminal block: a capture at any other
    /// anchor is the capability's refusal and rolls the whole chunk back, so a
    /// checkpoint row never states a position the frame does not.
    ///
    /// Only one checkpoint can be written at one terminal, so evidence that already
    /// carries a static checkpoint is refused rather than inserted beside the
    /// apply's: a caller that supplies the checkpoint through its apply leaves
    /// [`ContinuousChunkEvidence`]'s checkpoint empty.
    ///
    /// # Errors
    ///
    /// [`ChunkCommitError::Sync`] for every condition [`Self::commit`] reports
    /// about the capability itself, for evidence that states a static checkpoint
    /// ([`SyncError::Refused`] with [`ChunkRefusal::CheckpointProvided`]), and for
    /// a returned capture at another market or anchor
    /// ([`EvidenceError::MarketDisagreement`],
    /// [`EvidenceError::CheckpointDisagreement`]); [`ChunkCommitError::Apply`]
    /// when the closure refuses.
    pub fn commit_capturing_with<F, T, E>(
        self,
        apply: F,
        now_ms: i64,
    ) -> Result<ContinuousChunkOutcome<T>, ChunkCommitError<E>>
    where
        F: FnOnce(&ContinuousChunkApply<'_>) -> Result<(T, Option<CheckpointRecord>), E>,
    {
        if self.evidence.checkpoint().is_some() {
            return Err(ChunkCommitError::Sync(refused(
                self.writer.projection(),
                ChunkRefusal::CheckpointProvided,
            )));
        }
        self.commit_inner(apply, now_ms)
    }

    /// The one commit body both typed forms share.
    fn commit_inner<F, T, E>(
        self,
        apply: F,
        now_ms: i64,
    ) -> Result<ContinuousChunkOutcome<T>, ChunkCommitError<E>>
    where
        F: FnOnce(&ContinuousChunkApply<'_>) -> Result<(T, Option<CheckpointRecord>), E>,
    {
        let ContinuousChunkTx {
            writer,
            evidence,
            expected,
        } = self;
        let limits = writer.limits();
        let observation = evidence.observation();
        let CommitState {
            columns,
            status,
            cursor: next_cursor,
            branch: next,
            finalized,
        } = commit_state(writer, &evidence).map_err(ChunkCommitError::Sync)?;
        let projection = writer.projection().clone();
        let market_id = writer.market_id();
        let terminal = evidence.frame().terminal();
        let mirror = branch_claim(expected);
        let market_claim = market_claim(writer.cursor(), expected);
        let db = writer.inner.holder.db;
        let mut conn = db.lock();
        let transaction = conn
            .transaction()
            .map_err(|error| ChunkCommitError::Sync(SyncError::from(error)))?;
        prove_extends(&transaction, writer, expected, &market_claim, &mirror)
            .map_err(ChunkCommitError::Sync)?;
        let (output, capture) =
            apply(&ContinuousChunkApply::over(&transaction)).map_err(ChunkCommitError::Apply)?;
        let checkpoint = captured(terminal, capture, market_id)
            .map_err(ChunkCommitError::Sync)?
            .or_else(|| evidence.checkpoint().cloned());
        writer
            .inner
            .holder
            .guard
            .reconcile()
            .map_err(ChunkCommitError::Sync)?;
        write_evidence(
            &transaction,
            &ChunkRows {
                projection: &projection,
                market_id,
                columns: &columns,
                terminal,
                expected,
                market_claim: &market_claim,
                deltas: evidence.deltas(),
                checkpoint: checkpoint.as_ref(),
            },
        )
        .map_err(ChunkCommitError::Sync)?;
        crate::identity::attach_identity_creations_on_conn(
            &transaction,
            market_id,
            &columns.hash,
            &columns.parent_hash,
        )
        .map_err(|error| ChunkCommitError::Sync(SyncError::from(error)))?;
        let retained =
            bound_evidence(&transaction, market_id, finalized).map_err(ChunkCommitError::Sync)?;
        if !limits.admits_evidence_bytes(retained.bytes()) {
            let pressure = CapPressure::evidence_bytes(retained.bytes(), limits, observation);
            // Dropping the transaction rolls the whole candidate back: the apply's
            // relational rows, the frame, its deltas, the checkpoint, both
            // cursors, the numeric mirror, and the prune above. The writer then
            // records the pause in its own transaction and owns that write's
            // error, so a capped commit returns only once the run is paused.
            drop(transaction);
            drop(conn);
            let (paused, measured) = writer
                .inner
                .pause_record(pressure, now_ms)
                .map_err(ChunkCommitError::Sync)?;
            writer.inner.driver = paused;
            return Ok(ContinuousChunkOutcome::Capped(measured));
        }
        let status = StatusUpdate {
            evidence: Some(retained.usage()),
            ..status
        };
        let records =
            RunRegistry::chunk_status_on(&transaction, writer.run(), &mirror, &status, now_ms)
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
        writer.branch = next;
        writer.inner.holder.adopt_cursor(next_cursor.clone());
        Ok(ContinuousChunkOutcome::Committed {
            committed: ContinuousCommittedChunk {
                cursor: next_cursor,
                branch: next,
                record,
                retained,
            },
            output,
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
    finalized: u64,
}

/// The registry update — everything but the evidence usage, which is measured
/// after the reaper draws its bound — and the two cursors one chunk's evidence
/// states, computed before the transaction opens so nothing after its commit can
/// fail.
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
        finalized,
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

pub(crate) fn read_branch_cursor(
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

/// One chunk's evidence rows, as the commit writes them.
struct ChunkRows<'a> {
    projection: &'a ProjectionId,
    market_id: i64,
    columns: &'a FrameColumns,
    terminal: ChainAnchor,
    expected: BranchCursor,
    market_claim: &'a CursorClaim,
    deltas: &'a [CanonicalDeltaEncoding],
    checkpoint: Option<&'a CheckpointRecord>,
}

/// Write one chunk's evidence in commit order: the frame, its ordered deltas,
/// the checkpoint when one is written, the branch cursor's compare-and-swap, and
/// the numeric mirror's.
fn write_evidence(conn: &Connection, rows: &ChunkRows<'_>) -> Result<(), SyncError> {
    let ChunkRows {
        projection,
        market_id,
        columns,
        terminal,
        expected,
        market_claim,
        deltas,
        checkpoint,
    } = rows;
    append_frame(conn, *market_id, columns)?;
    append_deltas(conn, *market_id, terminal.hash(), deltas)?;
    if let Some(record) = checkpoint {
        append_checkpoint(conn, record)?;
    }
    write_branch(
        conn,
        projection,
        *market_id,
        columns.number,
        &columns.hash,
        *expected,
    )?;
    write_market_claim(
        conn,
        projection,
        *market_id,
        market_claim,
        columns.number,
        terminal.hash(),
        CursorOrigin::Continuous,
    )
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
    number: i64,
    hash: &str,
    expected: BranchCursor,
) -> Result<(), SyncError> {
    let written = conn.execute(
        BRANCH_CURSOR_WRITE,
        named_params! {
            ":market": market_id,
            ":height": number,
            ":hash": hash,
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

/// Advance the market's branch cursor to a recovered position, refusing a
/// branch a caller moved rather than writing over it.
pub(super) fn install_recovered_branch(
    conn: &Connection,
    projection: &ProjectionId,
    market_id: i64,
    terminal: BranchCursor,
    expected: BranchCursor,
) -> Result<(), SyncError> {
    let number = i64::try_from(terminal.height()).map_err(|_| SyncError::Unknown {
        field: "block height",
        value: terminal.height().to_string(),
    })?;
    write_branch(
        conn,
        projection,
        market_id,
        number,
        &alloy::hex::encode_prefixed(terminal.hash()),
        expected,
    )
}

/// Prove the chunk still extends the position it was built on: the held fence,
/// the numeric mirror, the branch cursor, and the registry mirror, read and
/// compared under the open transaction before anything is written.
fn prove_extends(
    transaction: &Connection,
    writer: &ContinuousWriter<'_>,
    expected: BranchCursor,
    market_claim: &CursorClaim,
    mirror: &CursorClaim,
) -> Result<(), SyncError> {
    writer.inner.holder.guard.reconcile()?;
    let projection = writer.projection();
    let market_id = writer.market_id();
    let market = read_market_cursor(transaction, projection, market_id)?;
    if !states(&market, expected) {
        return Err(SyncError::cursor_moved(
            &projection.key(),
            market_claim.clone(),
            market.claim(),
        ));
    }
    let branch = read_branch_cursor(transaction, market_id)?
        .ok_or_else(|| refused(projection, ChunkRefusal::BranchMissing))?;
    if branch != expected {
        return Err(SyncError::cursor_moved(
            &projection.key(),
            mirror.clone(),
            branch_claim(branch),
        ));
    }
    RunRegistry::preflight_on(transaction, writer.run(), mirror)
}

/// Bound the evidence this transaction wrote, then measure what survives: the
/// reaper prunes to the recovery base the observed watermark selects, and the
/// measurement describes the rows that remain, all inside the caller's
/// transaction so a refusal anywhere rolls the bound back with the block.
fn bound_evidence(
    transaction: &Connection,
    market_id: i64,
    finalized: u64,
) -> Result<RetainedEvidence, SyncError> {
    prune_recovery_evidence(transaction, market_id, finalized).map_err(SyncError::from)?;
    retained_evidence(transaction, market_id).map_err(SyncError::from)
}

/// The checkpoint a capturing apply returned, proved to anchor this frame's
/// terminal block in this market.
///
/// A capture is the apply's value, so its anchor is the only thing that can
/// disagree with the frame beside it: a metadata naming another market or another
/// block is a refusal, and a `None` capture states that the block records no
/// checkpoint at all.
fn captured(
    terminal: ChainAnchor,
    capture: Option<CheckpointRecord>,
    market_id: i64,
) -> Result<Option<CheckpointRecord>, SyncError> {
    let Some(record) = capture else {
        return Ok(None);
    };
    let metadata = record.metadata();
    if metadata.market_id() != market_id {
        return Err(SyncError::from(EvidenceError::MarketDisagreement {
            market: market_id,
            stated: metadata.market_id(),
        }));
    }
    if metadata.height() != terminal.number() || metadata.hash() != terminal.hash() {
        return Err(SyncError::from(EvidenceError::CheckpointDisagreement {
            checkpoint_height: metadata.height(),
            checkpoint_hash: metadata.hash(),
            terminal_height: terminal.number(),
            terminal_hash: terminal.hash(),
        }));
    }
    Ok(Some(record))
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

/// The market's authoritative claim at `branch`: the branch position beside the
/// chain the market trades on.
fn market_claim(cursor: &MarketCursor, branch: BranchCursor) -> CursorClaim {
    CursorClaim {
        chain: Some(cursor.chain_id()),
        ..branch_claim(branch)
    }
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
