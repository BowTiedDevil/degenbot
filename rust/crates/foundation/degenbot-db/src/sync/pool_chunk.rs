//! The typed atomic multi-exchange pool chunk writer (ADR-111 D2/D3/D4,
//! ADR-112 D5/D6).
//!
//! [`PoolChunkWriter::acquire`] is one transaction over one chain's exchange
//! scopes on one database: it admits ONE run — one [`crate::sync::RunId`] and
//! writer epoch shared by every scope — reads every `exchanges` row the sorted
//! guard holds, and refreshes each scope's registry mirror from its own row, so
//! no active record is ever left behind by a half-finished acquisition. Initial
//! heights differ freely: every scope carries its own authoritative cursor and
//! its own mirror, and nothing here assumes the exchanges were ever processed
//! together.
//!
//! Every chunk then commits through one [`PoolChunkTx::commit`]: the pool
//! driver's relational apply, every exchange row's marker/origin pair, every
//! registry mirror's cursor compare-and-swap, and every held fence
//! reconciliation, all in ONE caller-visible transaction. The chunk names one
//! common terminal height — the height every selected exchange advances to — and
//! each scope's own first height, so a mixed-height run still lands on one end.
//!
//! A pool cursor is origin-first. `ColdBoot` claims no position and begins at block 1
//! at the driver layer; a stored `Forward` — the pre-unification vocabulary — resumes
//! at the stored marker plus one, and every write this capability lands states
//! `Continuous`, the origin a run that advanced under the unified engine holds. The
//! row's anchor hash belongs to the follow phase alone: a journal-free chunk clears it
//! because it proves no branch, and a followed block states its own.
//!
//! The relational apply is a parameter of the commit, never a method of its own,
//! so the driver's delta semantics reach the database only through a chunk that
//! also moves every cursor, every mirror, and every fence it names. The apply
//! receives a [`PoolChunkApply`], the chunk's own typed relational surface, and
//! never the connection behind it.
//!
//! ```compile_fail
//! # use degenbot_db::sync::PoolChunkApply;
//! // The chunk mints the apply; no caller can construct or forge one.
//! fn mint() -> PoolChunkApply<'static> { PoolChunkApply::new() }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::PoolChunkApply;
//! // The apply is a typed surface, not a borrowed connection.
//! fn escape(apply: &PoolChunkApply<'_>) -> &rusqlite::Connection { apply }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::PoolChunkApply;
//! // Neither SQL text nor transaction control crosses the boundary.
//! fn roll(apply: &PoolChunkApply<'_>) { apply.rollback(); }
//! ```
//!
//! The writer borrows the run's [`PoolUpdaterDb`] handle for its whole lifetime
//! and takes that handle's lock only inside its own synchronous windows:
//! acquisition, each chunk commit, and the terminal stop. No public door takes a
//! connection, a lock, or a transaction, so a driver can neither hold the write
//! connection across an `.await` nor open a transaction of its own beside the
//! writer's.
//!
//! ```compile_fail
//! # use degenbot_db::pool_updater::PoolUpdaterDb;
//! # use degenbot_db::sync::{ProjectionWriterGuard, RunRegistry, RunStart};
//! # use degenbot_db::sync::PoolChunkWriter;
//! # use rusqlite::Connection;
//! // The writer acquires the handle, never a caller-held connection.
//! fn acquire(
//!     conn: &mut Connection,
//!     db: &PoolUpdaterDb<'_>,
//!     registry: &RunRegistry,
//!     guard: ProjectionWriterGuard,
//!     request: &RunStart,
//! ) {
//!     let _writer = PoolChunkWriter::acquire(conn, registry, guard, request);
//! }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::PoolChunkWriter;
//! // The handle owns the connection; the writer cannot hand it back out.
//! fn connection<'a>(writer: &'a PoolChunkWriter<'_>) -> &'a rusqlite::Connection {
//!     writer.connection()
//! }
//! ```
//!
//! ```compile_fail
//! # use degenbot_db::sync::PoolChunkWriter;
//! # use degenbot_db::sync::PoolChunkEvidence;
//! # use rusqlite::Connection;
//! // A chunk commit takes the lock itself; a caller cannot hand it a transaction.
//! fn commit(
//!     writer: &mut PoolChunkWriter<'_>,
//!     conn: &mut Connection,
//! ) {
//!     let _ = writer
//!         .chunk(PoolChunkEvidence::new(10))
//!         .map(|chunk| chunk.commit(conn, |_apply| Ok(()), 0));
//! }
//! ```
//!
//! [`run_pool_chunk`] is the one-scope runner a shell uses when its own request
//! IS one forward chunk: it acquires one exchange's fence and run, commits one
//! chunk, and records the run's terminal outcome before the fence is released,
//! so an admitted run is never abandoned. The multi-scope acquire/chunk/commit
//! form above stays the native driver's loop.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use alloy::primitives::{Address, B256};
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{named_params, params, Connection, OptionalExtension};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::pool_updater::PoolUpdaterDb;
use crate::rows::LiquidityPoolRow;
use crate::sync::continuous::catch_up::ChunkCommitError;
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{CursorOrigin, Lifecycle, StopReason};
use crate::sync::pool_continuous::{
    apply_pool_recovery, plan_pool_recovery, reap_pool_evidence, record_follow_evidence,
    retained_pool_evidence, write_pool_baseline, write_pool_checkpoint, PoolFollowEvidence,
    PoolReapReport, PoolRecoveryRefusal, PoolRecoveryReport, SurvivingAnchor,
};
use crate::sync::registry::{
    lifecycle_at_lag, RunOutcome, RunRecord, RunRegistry, RunStart, StartedRun, StatusUpdate,
};
use crate::sync::stopping::FinalizedWatermark;
use crate::sync::tx;
use crate::{LiquidityDelta, LiquidityWriteSet, PoolUpdateState};
#[cfg(any(test, feature = "writer"))]
use crate::{V2PoolRowInput, V3PoolRowInput, V4PoolRowInput};

#[cfg(test)]
mod tests;

const EXCHANGE_ROW_READ: &str =
    "SELECT chain_id, last_update_block, cursor_origin FROM exchanges WHERE id = ?1";

/// The journal-free arm: the marker a catch-up chunk reached, the origin a run that
/// has advanced under the unified engine states (ADR-111 D7: `Forward` adopts, so the
/// write states the adoption the run crossed), and no anchor — a journal-free chunk
/// proves no branch, so an anchor an earlier writer left beside an older marker is
/// cleared rather than carried onto a height it does not name.
const EXCHANGE_CURSOR_WRITE: &str = "\
UPDATE exchanges SET last_update_block = :height, last_update_block_hash = NULL, \
    cursor_origin = 'continuous' \
WHERE id = :exchange AND chain_id = :expected_chain \
  AND last_update_block IS :expected_height \
  AND cursor_origin IS :expected_origin";

/// The follow arm: the same origin, and the followed block's own anchor hash beside it,
/// because a followed block is a proven branch position (ADR-111 D2/D5).
const EXCHANGE_ANCHOR_WRITE: &str = "\
UPDATE exchanges SET last_update_block = :height, last_update_block_hash = :hash, \
    cursor_origin = 'continuous' \
WHERE id = :exchange AND chain_id = :expected_chain \
  AND last_update_block IS :expected_height \
  AND cursor_origin IS :expected_origin";

/// One exchange's authoritative resume state: its marker, its completeness
/// claim, and the chain both belong to.
///
/// This cursor is the marker and the origin; the row's anchor hash belongs to the
/// follow phase's own recovery, which is the only reader that needs a branch.
/// `ColdBoot` names no position, and a stored `Forward` names the exact height the row
/// last reached — a claim the run adopts at startup and restates as `Continuous`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolCursor {
    exchange_id: i64,
    chain_id: u64,
    height: Option<u64>,
    origin: CursorOrigin,
}

impl PoolCursor {
    /// The `exchanges.id` this cursor belongs to.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The chain the exchange's pools live on.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// The numeric marker the exchange last reached, absent for a bootstrap
    /// start.
    #[must_use]
    pub const fn height(&self) -> Option<u64> {
        self.height
    }

    /// The completeness claim the marker carries.
    #[must_use]
    pub const fn origin(&self) -> CursorOrigin {
        self.origin
    }

    fn claim(&self) -> CursorClaim {
        CursorClaim::positioned(
            Some(self.chain_id),
            self.height.and_then(display_column),
            None,
            self.origin,
        )
    }

    fn continues(&self, expected: PoolResume) -> bool {
        match expected {
            PoolResume::ColdBoot { chain } => {
                self.chain_id == chain
                    && matches!(self.origin, CursorOrigin::ColdBoot)
                    && self.height.is_none()
            }
            PoolResume::Forward { chain, height } => {
                self.chain_id == chain
                    && matches!(self.origin, CursorOrigin::Forward)
                    && self.height == Some(height)
            }
            PoolResume::Continuous { chain, height } => {
                self.chain_id == chain
                    && matches!(self.origin, CursorOrigin::Continuous)
                    && self.height == Some(height)
            }
        }
    }

    fn advanced(&self, terminal: u64, origin: CursorOrigin) -> Self {
        Self {
            exchange_id: self.exchange_id,
            chain_id: self.chain_id,
            height: Some(terminal),
            origin,
        }
    }
}

/// One accounted scope of a pool run: the projection its fence guards and that
/// exchange's authoritative cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolScope {
    projection: ProjectionId,
    cursor: PoolCursor,
}

impl PoolScope {
    /// The exchange scope this run holds.
    #[must_use]
    pub const fn projection(&self) -> &ProjectionId {
        &self.projection
    }

    /// The exchange's authoritative cursor as this run last read or committed
    /// it.
    #[must_use]
    pub const fn cursor(&self) -> &PoolCursor {
        &self.cursor
    }
}

/// One pool chunk: the common terminal height every scope advances to, plus each
/// scope's own first height.
///
/// The terminal height is the numeric end the cursor commits, so it is derived
/// from the driver's resolved target and from nothing else. Each scope names its
/// own start because a mixed-height run has no single first block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolChunkEvidence {
    terminal: u64,
    starts: Vec<(ProjectionId, u64)>,
    follows: Vec<PoolFollowEvidence>,
    observed_head: Option<u64>,
    marker: MarkerClaim,
}

/// What one chunk states about its held exchanges' completeness markers.
///
/// The two claims are the whole difference between "this unit is done through a
/// block" and "these rows are staged": a bootstrap that must commit many batches
/// at ONE read block cannot state a marker after each one, because every marker it
/// stated would claim chain history the remaining batches have not read yet. The
/// claim is a type rather than a flag so a staged chunk cannot also carry an anchor
/// that nothing would write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerClaim {
    /// The chunk states every held exchange's marker at its terminal height — the
    /// `continuous` origin, and the block's hash when the chunk carries a resolved
    /// anchor.
    State {
        /// The block anchor the marker names, when the rows were read at a resolved
        /// block (a followed block, or a synthesized snapshot batch).
        anchor: Option<ChainAnchor>,
    },
    /// The chunk writes rows and maps only: every held exchange row keeps the
    /// marker it already held and no cursor advances. A synthesized bootstrap's
    /// intermediate batch, which stages work toward ONE later marker.
    Hold,
}

impl PoolChunkEvidence {
    /// A chunk ending at `terminal`.
    #[must_use]
    pub const fn new(terminal: u64) -> Self {
        Self {
            terminal,
            starts: Vec::new(),
            follows: Vec::new(),
            observed_head: None,
            marker: MarkerClaim::State { anchor: None },
        }
    }

    /// A chunk whose terminal IS a resolved block anchor: a synthesized chunk
    /// states the block its rows were READ at, so every held exchange row is left
    /// naming that height, the `continuous` origin, and `hash(block)` beside it -
    /// the existing marker contract a follow chunk also states, without a frame.
    ///
    /// The terminal is derived from the anchor, so the two can never disagree. A
    /// later run adopts the marker from the height plus one and never re-reads the
    /// rows this chunk committed.
    #[must_use]
    pub const fn anchored(anchor: ChainAnchor) -> Self {
        Self {
            terminal: anchor.number(),
            starts: Vec::new(),
            follows: Vec::new(),
            observed_head: None,
            marker: MarkerClaim::State {
                anchor: Some(anchor),
            },
        }
    }

    /// A chunk that stages rows WITHOUT stating a marker: every held exchange row
    /// keeps the height, origin, and anchor it already held, and no cursor advances.
    ///
    /// A synthesized bootstrap reads its whole enumeration at ONE block, so no batch
    /// before the last may state that block as the exchange's completeness marker —
    /// the unread remainder would be skipped by the next run. The driver commits its
    /// intermediate batches here and states the marker once, in the final batch.
    #[must_use]
    pub const fn staged(terminal: u64) -> Self {
        Self {
            terminal,
            starts: Vec::new(),
            follows: Vec::new(),
            observed_head: None,
            marker: MarkerClaim::Hold,
        }
    }

    /// Whether this chunk states its held exchanges' markers. A staged chunk does
    /// not, so the capability neither writes a marker nor advances a cursor for it.
    #[must_use]
    pub const fn advances_marker(&self) -> bool {
        matches!(self.marker, MarkerClaim::State { .. })
    }

    /// The block anchor this chunk states for its marker, when it carries one.
    /// A follow chunk's anchor is per scope ([`Self::follows`]); this one is the
    /// chunk's own read block and applies to every held scope.
    #[must_use]
    pub const fn snapshot_anchor(&self) -> Option<ChainAnchor> {
        match self.marker {
            MarkerClaim::State { anchor } => anchor,
            MarkerClaim::Hold => None,
        }
    }

    /// The follow-phase evidence one held scope commits beside its relational
    /// apply: its frame, the touched pools' post-states, and the hash-bearing
    /// anchor its exchange row is left stating (ADR-111 D2/D3).
    ///
    /// A chunk carrying follow evidence advances exactly the scopes it names: the
    /// driver pushes one per held scope, and the capability refuses a set that does
    /// not name every held scope exactly once. Every frame's anchor IS the chunk's
    /// common terminal height, so the two can never disagree.
    #[must_use]
    pub fn following(mut self, follow: PoolFollowEvidence) -> Self {
        self.terminal = follow.anchor().number();
        self.follows.push(follow);
        self
    }

    /// The follow-phase evidence this chunk commits, one per scope it advances;
    /// empty for a journal-free catch-up chunk.
    #[must_use]
    pub fn follows(&self) -> &[PoolFollowEvidence] {
        &self.follows
    }

    /// The head this chunk's terminal was resolved against, when the driver
    /// observed one: the fact the chunk's lifecycle placement is judged from
    /// (ADR-112 D7).
    #[must_use]
    pub const fn observed_head(&self) -> Option<u64> {
        self.observed_head
    }

    /// State the head this chunk's terminal was resolved against. A chunk that
    /// names no head cannot prove it is current, so it is placed as catching up.
    #[must_use]
    pub const fn placed_against(mut self, head: u64) -> Self {
        self.observed_head = Some(head);
        self
    }

    /// Name one scope's first height.
    #[must_use]
    pub fn starting(mut self, projection: ProjectionId, first: u64) -> Self {
        self.starts.push((projection, first));
        self
    }

    /// The common terminal height.
    #[must_use]
    pub const fn terminal(&self) -> u64 {
        self.terminal
    }

    /// The first height named for `projection`, when the chunk names it.
    #[must_use]
    pub fn start(&self, projection: &ProjectionId) -> Option<u64> {
        self.starts
            .iter()
            .find(|(scope, _)| scope == projection)
            .map(|(_, first)| *first)
    }
}

/// What one committed pool chunk advanced to: every scope's new authoritative
/// cursor, the registry records that mirror them, and the apply's own output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolCommittedChunk<T> {
    scopes: Vec<PoolScope>,
    records: Vec<RunRecord>,
    output: T,
}

impl<T> PoolCommittedChunk<T> {
    /// Every scope with the cursor it committed.
    #[must_use]
    pub fn scopes(&self) -> &[PoolScope] {
        &self.scopes
    }

    /// The registry records after the commit, one per scope.
    #[must_use]
    pub fn records(&self) -> &[RunRecord] {
        &self.records
    }

    /// `projection`'s committed cursor, when the chunk covered it.
    #[must_use]
    pub fn cursor(&self, projection: &ProjectionId) -> Option<&PoolCursor> {
        self.scopes
            .iter()
            .find(|scope| &scope.projection == projection)
            .map(PoolScope::cursor)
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

/// One chain's pool chunk capability: the run's write handle, the held
/// fences, the admitted run, and the per-scope authoritative cursors every chunk
/// is validated against.
///
/// The handle is borrowed for the writer's whole lifetime, so the connection a
/// chunk commit or the terminal stop writes through is this capability's and
/// never a caller's; the lock is taken inside each of those synchronous windows
/// and dropped before the writer returns.
#[derive(Debug)]
pub struct PoolChunkWriter<'db> {
    db: &'db PoolUpdaterDb<'db>,
    registry: RunRegistry,
    guard: ProjectionWriterGuard,
    chain_id: u64,
    scopes: Vec<PoolScope>,
    run: StartedRun,
}

impl<'db> PoolChunkWriter<'db> {
    /// Acquire one chain's exchange scopes in one transaction: admit a single
    /// run over every scope the guard holds, read each exchange's row, and
    /// refresh that scope's mirror from it.
    ///
    /// A failed row read, chain mismatch, or mirror write rolls the new run
    /// records back, so acquisition never leaves an active `Starting` record
    /// behind. The guard is held for the writer's lifetime, so the fences it
    /// captured are the fences every chunk reconciles against. The handle's lock
    /// is taken for this transaction and dropped before the writer is returned.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the guard does not hold one chain's pool
    /// exchange scopes, [`SyncError::CursorMoved`] when an exchange row belongs to
    /// another chain
    /// than its scope names, any admission refusal the registry raises,
    /// [`SyncError::Unknown`] when a stored chain or marker cannot be decoded,
    /// or [`SyncError::Db`] when a row is missing or a write fails.
    pub fn acquire(
        db: &'db PoolUpdaterDb<'db>,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        let (chain_id, projections) = pool_scopes(&guard)?;
        let Some(announced) = projections.first() else {
            return Err(SyncError::NoScopes);
        };
        let _ = announced;
        let now_ms = request.now_ms;
        let mut conn = db.lock();
        let transaction = tx::write(&mut conn)?;
        let run = registry.start_on(&transaction, &guard, request)?;
        let mut scopes = Vec::with_capacity(projections.len());
        let mut mirrors = Vec::with_capacity(projections.len());
        for projection in projections {
            let cursor = read_pool_cursor(&transaction, &projection)?;
            if cursor.chain_id() != chain_id {
                return Err(SyncError::cursor_moved(
                    &projection.key(),
                    scope_claim(chain_id),
                    cursor.claim(),
                ));
            }
            mirrors.push((projection.key(), mirror_update(&cursor)?));
            scopes.push(PoolScope { projection, cursor });
        }
        RunRegistry::scope_status_on(&transaction, &run, &mirrors, now_ms)?;
        transaction.commit()?;
        drop(conn);
        Ok(Self {
            db,
            registry: registry.clone(),
            guard,
            chain_id,
            scopes,
            run,
        })
    }

    /// The chain every scope of this writer belongs to.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// The accounted scopes, in the guard's sorted acquisition order.
    #[must_use]
    pub fn scopes(&self) -> &[PoolScope] {
        &self.scopes
    }

    /// `projection`'s authoritative cursor, when this writer holds that scope.
    #[must_use]
    pub fn cursor(&self, projection: &ProjectionId) -> Option<&PoolCursor> {
        self.scopes
            .iter()
            .find(|scope| &scope.projection == projection)
            .map(PoolScope::cursor)
    }

    /// The canonical database this writer holds fences on.
    #[must_use]
    pub fn database(&self) -> &Path {
        self.guard.database()
    }

    /// The admitted run this writer's records belong to.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        &self.run
    }

    /// Name the next chunk: one common terminal height and every scope's own
    /// first height, validated forward from that scope's authoritative cursor
    /// before anything is written.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the evidence does not name each held scope
    /// exactly once — its starts, and its follow evidence when it carries any — and
    /// [`SyncError::Refused`] carrying the typed
    /// [`ChunkRefusal`]: an `Unknown` origin refuses toward a reset, a malformed
    /// marker/origin pair names the origin that contradicts it, a whole chunk at or
    /// below the stored marker is [`ChunkRefusal::AlreadyAdvanced`], a partial overlap is
    /// [`ChunkRefusal::NotForward`], a height gap is [`ChunkRefusal::Gap`], and a
    /// scope whose first block sits above the common terminal is
    /// [`ChunkRefusal::TerminalBelowFirst`].
    pub fn chunk(
        &mut self,
        evidence: PoolChunkEvidence,
    ) -> Result<PoolChunkTx<'_, 'db>, SyncError> {
        let expected: Vec<PoolResume> = self
            .scopes
            .iter()
            .map(resumable)
            .collect::<Result<_, _>>()?;
        let starts = chunk_starts(&self.scopes, &evidence)?;
        let follows = chunk_follows(&self.scopes, &evidence)?;
        for ((scope, expected), first) in self.scopes.iter().zip(&expected).zip(&starts) {
            validate_start(scope, *expected, *first, evidence.terminal())?;
        }
        Ok(PoolChunkTx {
            writer: self,
            evidence,
            expected,
            follows,
        })
    }

    /// Mint every held scope's first hash-bearing baseline: the checkpoint over the
    /// exchange's pools at `anchor` and the anchor on its row, in ONE transaction
    /// under the handle's lock (ADR-111 D7, Q12). The writer's cursors advance to the
    /// anchor's block with the `continuous` origin, so a resumed run continues from a
    /// proven lineage instead of the hash-less marker.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the writer holds no pool exchange scope,
    /// [`SyncError::FenceCompromised`] when a held fence was replaced, or
    /// [`SyncError::Db`] when a read or a write fails — the transaction rolls the
    /// whole baseline back.
    pub fn baseline(&mut self, anchor: ChainAnchor, now_ms: i64) -> Result<usize, SyncError> {
        let mut conn = self.db.lock();
        let transaction = tx::write(&mut conn)?;
        self.guard.reconcile()?;
        let mut subjects = 0_usize;
        for scope in &mut self.scopes {
            let exchange_id =
                exchange_of(scope.projection()).ok_or_else(|| SyncError::ScopeShape {
                    scopes: vec![scope.projection().key()],
                })?;
            subjects += write_pool_baseline(&transaction, exchange_id, anchor)?;
            scope.cursor = scope
                .cursor
                .advanced(anchor.number(), CursorOrigin::Continuous);
        }
        let mut mirrors = Vec::with_capacity(self.scopes.len());
        for scope in &self.scopes {
            mirrors.push((scope.projection().key(), mirror_update(scope.cursor())?));
        }
        RunRegistry::scope_status_on(&transaction, &self.run, &mirrors, now_ms)?;
        self.guard.reconcile()?;
        transaction.commit()?;
        Ok(subjects)
    }

    /// One scope's hash-bearing anchor, read under the handle's lock for this call
    /// only: the exchange row's `last_update_block_hash`, absent for a hash-less
    /// marker.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the projection is not a pool exchange, or
    /// [`SyncError::Db`] when the row cannot be read.
    pub fn anchor_hash(&mut self, projection: &ProjectionId) -> Result<Option<String>, SyncError> {
        let (_, exchange_id) = pool_family(projection)?;
        let conn = self.db.lock();
        Ok(conn.query_row(
            "SELECT last_update_block_hash FROM exchanges WHERE id = ?1",
            params![exchange_id],
            |row| row.get(0),
        )?)
    }

    /// Capture one scope's checkpoint at `anchor`, in ONE transaction under the
    /// handle's lock.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`], [`SyncError::FenceCompromised`] when a held fence
    /// was replaced, or [`SyncError::Db`] when a read or a write fails.
    pub fn checkpoint(
        &mut self,
        projection: &ProjectionId,
        anchor: ChainAnchor,
    ) -> Result<usize, SyncError> {
        let exchange_id = exchange_of(projection).ok_or_else(|| SyncError::ScopeShape {
            scopes: vec![projection.key()],
        })?;
        let mut conn = self.db.lock();
        let transaction = tx::write(&mut conn)?;
        self.guard.reconcile()?;
        let subjects = write_pool_checkpoint(&transaction, exchange_id, anchor)?;
        self.guard.reconcile()?;
        transaction.commit()?;
        Ok(subjects)
    }

    /// Retain one scope's recovery base at `watermark` and retire what sits below it.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] or [`SyncError::Db`].
    pub fn reap(
        &mut self,
        projection: &ProjectionId,
        watermark: FinalizedWatermark,
    ) -> Result<PoolReapReport, SyncError> {
        let exchange_id = exchange_of(projection).ok_or_else(|| SyncError::ScopeShape {
            scopes: vec![projection.key()],
        })?;
        let conn = self.db.lock();
        Ok(reap_pool_evidence(&conn, exchange_id, watermark)?)
    }

    /// Every anchor one scope retains, oldest first: each followed frame's and each
    /// checkpoint's `(height, hash)`. The caller proves canonicity with the chain;
    /// nothing here reads one.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] or [`SyncError::Db`].
    pub fn retained_anchors(
        &mut self,
        projection: &ProjectionId,
    ) -> Result<Vec<(u64, String)>, SyncError> {
        let exchange_id = exchange_of(projection).ok_or_else(|| SyncError::ScopeShape {
            scopes: vec![projection.key()],
        })?;
        let conn = self.db.lock();
        let retained = retained_pool_evidence(&conn, exchange_id)?;
        let mut anchors: Vec<(u64, String)> = retained
            .frames
            .iter()
            .map(|frame| (frame.height, frame.hash.clone()))
            .chain(
                retained
                    .checkpoints
                    .iter()
                    .map(|checkpoint| (checkpoint.height, checkpoint.hash.clone())),
            )
            .collect();
        anchors.sort();
        anchors.dedup();
        Ok(anchors)
    }

    /// Rewind one scope to `surviving` in ONE transaction: the reconstruction from the
    /// retained evidence, the abandoned branch's rows and frames, and the anchor the
    /// exchange row states from here on (ADR-111 D6).
    ///
    /// # Errors
    ///
    /// [`PoolRecoveryDoorError::Refused`] for a rewind the retained evidence cannot
    /// prove — nothing was written — and [`PoolRecoveryDoorError::Sync`] for a
    /// coordination refusal or a failed write, whose transaction rolled back.
    pub fn recover(
        &mut self,
        projection: &ProjectionId,
        surviving: SurvivingAnchor,
        watermark: FinalizedWatermark,
        now_ms: i64,
    ) -> Result<PoolRecoveryReport, PoolRecoveryDoorError> {
        let exchange_id = exchange_of(projection).ok_or_else(|| {
            PoolRecoveryDoorError::Sync(SyncError::ScopeShape {
                scopes: vec![projection.key()],
            })
        })?;
        let mut conn = self.db.lock();
        let transaction = tx::write(&mut conn)
            .map_err(|error| PoolRecoveryDoorError::Sync(SyncError::from(error)))?;
        self.guard
            .reconcile()
            .map_err(PoolRecoveryDoorError::Sync)?;
        let plan = plan_pool_recovery(&transaction, exchange_id, surviving, watermark)
            .map_err(PoolRecoveryDoorError::Refused)?;
        let report = apply_pool_recovery(&transaction, plan)
            .map_err(|error| PoolRecoveryDoorError::Sync(SyncError::from(error)))?;
        for scope in &mut self.scopes {
            if scope.projection() == projection {
                scope.cursor = scope
                    .cursor
                    .advanced(report.anchor().number(), CursorOrigin::Continuous);
            }
        }
        let mut mirrors = Vec::with_capacity(self.scopes.len());
        for scope in &self.scopes {
            mirrors.push((
                scope.projection().key(),
                mirror_update(scope.cursor()).map_err(PoolRecoveryDoorError::Sync)?,
            ));
        }
        RunRegistry::scope_status_on(&transaction, &self.run, &mirrors, now_ms)
            .map_err(PoolRecoveryDoorError::Sync)?;
        self.guard
            .reconcile()
            .map_err(PoolRecoveryDoorError::Sync)?;
        transaction
            .commit()
            .map_err(|error| PoolRecoveryDoorError::Sync(SyncError::from(error)))?;
        Ok(report)
    }

    /// Record the run's terminal outcome on every scoped record in one
    /// transaction, under the handle's lock, for this call only. Consuming the
    /// writer releases every held fence after the outcome lands.
    ///
    /// # Errors
    ///
    /// [`SyncError::StaleWriter`] when a successor superseded the run, or
    /// [`SyncError::Db`] when the outcome cannot be written.
    pub fn stop(self, outcome: RunOutcome, now_ms: i64) -> Result<Vec<RunRecord>, SyncError> {
        let mut conn = self.db.lock();
        self.registry.stop_on(&mut conn, &self.run, outcome, now_ms)
    }
}

/// What one completed one-scope chunk run left behind: the committed chunk and
/// the terminal records its stop wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolChunkCompletion {
    committed: PoolCommittedChunk<()>,
    records: Vec<RunRecord>,
}

impl PoolChunkCompletion {
    /// The committed chunk: every scope's new authoritative cursor and the
    /// registry records that mirror them.
    #[must_use]
    pub const fn chunk(&self) -> &PoolCommittedChunk<()> {
        &self.committed
    }

    /// The terminal records the run's stop wrote.
    #[must_use]
    pub fn records(&self) -> &[RunRecord] {
        &self.records
    }
}

/// Why one scope's rewind could not run, or ran and failed to land.
#[derive(Debug)]
pub enum PoolRecoveryDoorError {
    /// The retained evidence cannot prove a common ancestor: the typed refusal,
    /// with nothing written and the projection owed to the reset door.
    Refused(PoolRecoveryRefusal),
    /// The coordination substrate or the database refused the write; the rewind's
    /// transaction rolled back.
    Sync(SyncError),
}

impl std::fmt::Display for PoolRecoveryDoorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(formatter),
            Self::Sync(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for PoolRecoveryDoorError {}

impl PoolRecoveryDoorError {
    /// The stop reason a run records for this refusal.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            Self::Refused(refusal) => refusal.stop_reason(),
            Self::Sync(error) => error.stop_reason(),
        }
    }
}

/// Why one one-scope chunk run failed.
///
/// Every variant but [`Self::Sync`] describes a run that had already been
/// admitted, and the two admitted variants state opposite things about its
/// terminal record: [`Self::Commit`] means the refusal was recorded first, while
/// [`Self::Stop`] means the terminal write was attempted and failed, so the run's
/// outcome is unrecorded and its record may still read as active.
#[derive(Debug)]
pub enum PoolChunkError<E> {
    /// The acquisition refused the run before it was admitted: the handle does
    /// not name the projection's database, the fence is held elsewhere, or the
    /// registry declined. Admission is all-or-nothing, so no record is left
    /// active and no terminal outcome is owed.
    Sync(SyncError),

    /// The admitted run's chunk was refused: a chunk validation, a cursor,
    /// fence, or registry refusal, or the apply's own failure. The chunk's
    /// transaction rolled back, and the run recorded `InternalFailure` carrying
    /// this error's text before releasing its fence.
    Commit {
        /// The capability's or the apply's own refusal.
        attempt: Box<ChunkCommitError<E>>,
    },

    /// The terminal write failed, so the run's outcome is unrecorded — not
    /// recorded-failed: a committed chunk leaves its rows and cursor landed with
    /// no `TargetComplete` beside them. `attempt` is the chunk's own refusal when
    /// the chunk failed too, so neither half is lost.
    Stop {
        /// The chunk's refusal, when it failed before the stop did.
        attempt: Option<Box<ChunkCommitError<E>>>,
        /// The terminal record's own refusal.
        stop: SyncError,
    },
}

impl<E> PoolChunkError<E> {
    /// The chunk's own refusal, when the chunk failed.
    #[must_use]
    pub fn attempt(&self) -> Option<&ChunkCommitError<E>> {
        match self {
            Self::Sync(_) => None,
            Self::Commit { attempt } => Some(attempt),
            Self::Stop { attempt, .. } => attempt.as_deref(),
        }
    }
}

impl<E: std::fmt::Display> std::fmt::Display for PoolChunkError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sync(error) => error.fmt(formatter),
            Self::Commit { attempt } => attempt.fmt(formatter),
            Self::Stop {
                attempt: None,
                stop,
            } => write!(
                formatter,
                "the committed chunk's terminal record failed: {stop}"
            ),
            Self::Stop {
                attempt: Some(attempt),
                stop,
            } => write!(
                formatter,
                "{attempt} (and its terminal record failed: {stop})"
            ),
        }
    }
}

impl<E> From<SyncError> for PoolChunkError<E> {
    fn from(error: SyncError) -> Self {
        Self::Sync(error)
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for PoolChunkError<E> {}

/// Run ONE pool-exchange chunk through the typed capability: acquire that
/// exchange's fence, its run, and its authoritative cursor, commit the caller's
/// relational apply with the cursor in one transaction, and record the run's
/// terminal outcome before the fence is released.
///
/// This is the door a shell uses when its own request IS one forward chunk: the
/// rows it decoded and the range end it reached cannot land separately. The
/// multi-scope [`PoolChunkWriter`] form stays the native driver's loop;
/// nothing here changes what acquire, chunk, and commit mean. The apply receives
/// the chunk's [`PoolChunkApply`] and never a connection.
///
/// # Errors
///
/// [`PoolChunkError::Sync`] when the handle, the fence, or the registry refuses
/// the run outright; [`PoolChunkError::Commit`] when the admitted run's chunk is
/// refused, with `InternalFailure` and the refusal's text already recorded; and
/// [`PoolChunkError::Stop`] when the terminal write itself fails — a chunk that
/// already committed stays committed, with no terminal outcome beside it.
pub fn run_pool_chunk<F, E>(
    db: &PoolUpdaterDb<'_>,
    projection: &ProjectionId,
    evidence: PoolChunkEvidence,
    request: &RunStart,
    apply: F,
) -> Result<PoolChunkCompletion, PoolChunkError<E>>
where
    F: FnOnce(&PoolChunkApply<'_>) -> Result<(), E>,
    E: std::fmt::Display,
{
    let database = db.main_database_file().ok_or_else(|| {
        PoolChunkError::Sync(SyncError::Db(DbError::Decode(
            "a pool chunk run needs a file-backed database: its fence names a path".to_string(),
        )))
    })?;
    let guarded = crate::ops::canonical_database_path(database).map_err(SyncError::from)?;
    if guarded != projection.database() {
        return Err(PoolChunkError::Sync(SyncError::DatabaseMismatch {
            subject: "the open handle".to_string(),
            database: guarded.display().to_string(),
            registry: projection.database().display().to_string(),
        }));
    }
    let registry = RunRegistry::new(projection.database())?;
    let guard =
        ProjectionWriterGuard::acquire(projection.database(), std::slice::from_ref(projection))?;
    let mut writer = PoolChunkWriter::acquire(db, &registry, guard, request)?;
    let attempt = match writer.chunk(evidence) {
        Ok(chunk) => chunk.commit_with(apply, request.now_ms),
        Err(error) => Err(ChunkCommitError::Sync(error)),
    };
    let terminal = RunOutcome {
        reason: if attempt.is_ok() {
            StopReason::TargetComplete
        } else {
            StopReason::InternalFailure
        },
        last_error: attempt.as_ref().err().map(ToString::to_string),
    };
    let stopped = writer.stop(terminal, request.now_ms);
    match (attempt, stopped) {
        (Ok(committed), Ok(records)) => Ok(PoolChunkCompletion { committed, records }),
        (Ok(_), Err(stop)) => Err(PoolChunkError::Stop {
            attempt: None,
            stop,
        }),
        (Err(attempt), Ok(_)) => Err(PoolChunkError::Commit {
            attempt: Box::new(attempt),
        }),
        (Err(attempt), Err(stop)) => Err(PoolChunkError::Stop {
            attempt: Some(Box::new(attempt)),
            stop,
        }),
    }
}

/// One uncommitted pool chunk's relational surface: the typed half of the chunk
/// its apply closure may write through.
///
/// [`PoolChunkTx::commit`] mints this value after the fence
/// reconciliation, the per-scope row and cursor validation, and the registry
/// mirror preflight have passed, over the same transaction the capability is
/// about to commit. It has no constructor, no connection or transaction
/// accessor, and no SQL door, so a driver's apply can create pool rows, read the
/// pool state those rows key, and compute and persist a V3/V4 liquidity delta —
/// and can move no cursor, no mirror, and no fence.
#[derive(Debug)]
pub struct PoolChunkApply<'tx> {
    transaction: &'tx Connection,
    created_v4_states: RefCell<HashMap<(Address, B256), PoolUpdateState>>,
}

// The creation upserts are the write substrate's: their `DegenbotDb` bodies carry
// `cfg(any(test, feature = "writer"))`, so a read-only build keeps this type and the
// commit signatures beside it and compiles only the doors its own build has.
#[cfg(any(test, feature = "writer"))]
impl PoolChunkApply<'_> {
    /// Upsert a batch of V2 pool rows for `exchange_id` on `chain`.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V2 family discriminator, or
    /// [`DbError::Sqlite`] when a row's token or pool upsert fails.
    pub fn upsert_v2_pools(
        &self,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V2PoolRowInput],
    ) -> Result<(), DbError> {
        DegenbotDb::upsert_v2_pools_on_conn(
            self.transaction,
            chain,
            kind,
            exchange_id,
            fee_denominator,
            rows,
        )
    }

    /// Upsert a batch of V3 pool rows for `exchange_id` on `chain`.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V3 family discriminator, or
    /// [`DbError::Sqlite`] when a row's token or pool upsert fails.
    pub fn upsert_v3_pools(
        &self,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V3PoolRowInput],
    ) -> Result<(), DbError> {
        DegenbotDb::upsert_v3_pools_on_conn(
            self.transaction,
            chain,
            kind,
            exchange_id,
            fee_denominator,
            rows,
        )
    }

    /// Refresh ONE existing V2 pool's fee columns (and an Aerodrome row's `stable`)
    /// in place, inside this chunk's transaction - the bootstrap rerun's dynamic-pool
    /// refresh at its final anchored commit. Never inserts.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V2 family discriminator, or
    /// [`DbError::Sqlite`] when the update fails.
    pub fn refresh_v2_pool_fees(
        &self,
        kind: &str,
        pool_id: i64,
        fee_token0: i64,
        fee_token1: i64,
        stable: Option<bool>,
    ) -> Result<(), DbError> {
        DegenbotDb::refresh_v2_pool_fees_on_conn(
            self.transaction,
            kind,
            pool_id,
            fee_token0,
            fee_token1,
            stable,
        )
    }

    /// Refresh ONE existing V3 pool's fee columns in place, inside this chunk's
    /// transaction - the bootstrap rerun's dynamic-pool refresh at its final anchored
    /// commit. Never inserts, and never touches the tick rows (the rebuilt map's
    /// persist rides `persist_v3_liquidity_delta`).
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V3 family discriminator, or
    /// [`DbError::Sqlite`] when the update fails.
    pub fn refresh_v3_pool_fees(&self, kind: &str, pool_id: i64, fee: i64) -> Result<(), DbError> {
        DegenbotDb::refresh_v3_pool_fees_on_conn(self.transaction, kind, pool_id, fee)
    }

    /// Upsert a batch of V4 pools for the manager at `manager_address` on
    /// `chain`.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when no `pool_managers` row holds that address on the
    /// chain, or [`DbError::Sqlite`] when a row's token or pool upsert fails.
    pub fn upsert_v4_pools(
        &self,
        chain: i64,
        manager_address: &str,
        fee_denominator: i64,
        rows: &[V4PoolRowInput],
    ) -> Result<(), DbError> {
        let ids = DegenbotDb::upsert_v4_pools_on_conn(
            self.transaction,
            chain,
            manager_address,
            fee_denominator,
            rows,
        )?;
        let manager: Address = manager_address.parse().map_err(|error| {
            DbError::Decode(format!(
                "invalid V4 PoolManager address {manager_address:?}: {error}"
            ))
        })?;
        // Keyed by the identity, never its text: `v4_pool_update_state_for_manager`
        // resolves a discovery row this same chunk created, and a mixed-case spelling
        // of one PoolId must reach the same entry.
        let created = rows
            .iter()
            .zip(ids)
            .map(|(row, pool_id)| {
                let pool_id_hash: B256 = row.pool_hash.parse().map_err(|error| {
                    DbError::Decode(format!("invalid V4 pool hash {:?}: {error}", row.pool_hash))
                })?;
                Ok((
                    (manager, pool_id_hash),
                    PoolUpdateState {
                        pool_id,
                        tick_spacing: i32::try_from(row.tick_spacing).map_err(|_| {
                            DbError::Decode("V4 tick spacing exceeds i32".to_owned())
                        })?,
                        last_update: None,
                    },
                ))
            })
            .collect::<Result<HashMap<_, _>, DbError>>()?;
        self.created_v4_states.borrow_mut().extend(created);
        Ok(())
    }
}

impl PoolChunkApply<'_> {
    /// The `pools` row at `address` on `chain`, when the chunk's own upserts or
    /// the committed state hold one.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read or decoded.
    pub fn pool_row(
        &self,
        address: Address,
        chain: i64,
    ) -> Result<Option<LiquidityPoolRow>, DbError> {
        DegenbotDb::fetch_pool_by_address_on_conn(self.transaction, address, chain)
    }

    /// A V4 pool's tick spacing and last-applied stamp, read from the chunk's
    /// own view of `managed_pools` + `uniswap_v4_pools`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read or decoded.
    pub fn v4_pool_update_state(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        DegenbotDb::fetch_v4_pool_update_state_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
        )
    }

    /// A V4 pool's state at one explicit `PoolManager`, including a row upserted
    /// earlier in this chunk.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read or decoded.
    pub fn v4_pool_update_state_for_manager(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        if let Ok(identity) = pool_hash.parse::<B256>() {
            if let Some(state) = self.created_v4_states.borrow().get(&(manager, identity)) {
                return Ok(Some(*state));
            }
        }
        DegenbotDb::fetch_v4_pool_update_state_for_manager_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
            manager,
        )
    }

    /// The V3 delta this chunk's events compute against the pool's committed
    /// state, or `None` when the chain holds no such pool.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the pool's state or tick rows cannot be read.
    pub fn compute_v3_liquidity_delta(
        &self,
        chain_id: i64,
        pool_address: &str,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        DegenbotDb::compute_v3_liquidity_delta_on_conn(
            self.transaction,
            chain_id,
            pool_address,
            events,
        )
    }

    /// The V4 twin of [`Self::compute_v3_liquidity_delta`].
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the pool's state or tick rows cannot be read.
    pub fn compute_v4_liquidity_delta(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        DegenbotDb::compute_v4_liquidity_delta_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
            events,
        )
    }

    /// The V4 dirty delta at one explicit `PoolManager`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the pool's state or tick rows cannot be read.
    pub fn compute_v4_liquidity_delta_for_manager(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        DegenbotDb::compute_v4_liquidity_delta_for_manager_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
            manager,
            events,
        )
    }

    /// Persist a V3 delta's event-touched rows and its last-applied stamp.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when a position row or the pool's stamp cannot be
    /// written.
    pub fn persist_v3_liquidity_delta(&self, delta: &LiquidityWriteSet) -> Result<(), DbError> {
        DegenbotDb::persist_v3_liquidity_delta_on_conn(self.transaction, delta)
    }

    /// The V4 twin of [`Self::persist_v3_liquidity_delta`].
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when a position row or the pool's stamp cannot be
    /// written.
    pub fn persist_v4_liquidity_delta(&self, delta: &LiquidityWriteSet) -> Result<(), DbError> {
        DegenbotDb::persist_v4_liquidity_delta_on_conn(self.transaction, delta)
    }
}

/// One uncommitted pool chunk: the evidence it names, the authoritative cursor
/// each scope continues from, and the capability that can commit it.
///
/// The type has no other constructor and no other operation, so the driver's
/// relational apply is only reachable through [`Self::commit`].
#[derive(Debug)]
pub struct PoolChunkTx<'writer, 'db> {
    writer: &'writer mut PoolChunkWriter<'db>,
    evidence: PoolChunkEvidence,
    expected: Vec<PoolResume>,
    /// Each held scope's follow evidence, resolved to its index in the chunk's own
    /// [`PoolChunkEvidence::follows`] in the writer's scope order; `None` for a
    /// journal-free catch-up chunk.
    follows: Option<Vec<usize>>,
}

impl PoolChunkTx<'_, '_> {
    /// Commit the chunk in one transaction, in this order: reconcile every fence,
    /// validate every scope's expected exchange row, preflight every scope's
    /// registry identity/epoch and mirror **without writing**, run the driver's
    /// relational apply, reconcile every fence again, write every exchange's
    /// marker/`continuous` origin (and, for a followed block, its anchor hash)
    /// through its own expected-marker compare-and-swap, then write every registry
    /// mirror (cursor, origin, lifecycle, heartbeat) as the last statements before the
    /// commit. A synthesized snapshot chunk states no follow frame but does carry the
    /// block it read at, so its marker is written by the anchor arm with that block's
    /// hash.
    ///
    /// The registry writes come last on purpose: a closure that moves a mirror or
    /// a run identity during the apply would otherwise be overwritten by a status
    /// record already written before it ran. Every refusal rolls the whole chunk
    /// back, so one exchange's failed compare-and-swap leaves every other
    /// exchange and record exactly where it was.
    ///
    /// The apply receives the chunk's [`PoolChunkApply`] — the typed relational
    /// surface over this transaction, minted here and nowhere else. It is the
    /// driver's, so this form flattens a failed apply into [`SyncError::Db`]: a
    /// caller whose apply has its own typed failure uses [`Self::commit_with`]
    /// instead. The handle's lock is taken for this transaction and dropped
    /// before the committed chunk is returned.
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when a held fence was replaced or removed
    /// before or during the apply, [`SyncError::CursorMoved`] when an exchange
    /// row or a registry mirror no longer carries the cursor the chunk named,
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::Db`] when the apply or a write fails, and
    /// [`SyncError::Unknown`] when a height or chain does not fit its column.
    pub fn commit<F>(self, apply: F, now_ms: i64) -> Result<PoolCommittedChunk<()>, SyncError>
    where
        F: FnOnce(&PoolChunkApply<'_>) -> Result<(), DbError>,
    {
        self.commit_with(apply, now_ms)
            .map_err(ChunkCommitError::into_sync)
    }

    /// The typed sibling of [`Self::commit`]: the same transaction, the same
    /// order, the same rollback, the same minted [`PoolChunkApply`], with the
    /// driver's own apply failure preserved as [`ChunkCommitError::Apply`].
    ///
    /// The closure's own output is the commit's output: a caller that builds the
    /// chunk's report inside the transaction reads it from the committed value
    /// instead of writing it into caller-owned state beside the commit.
    ///
    /// # Errors
    ///
    /// [`ChunkCommitError::Sync`] for every condition [`Self::commit`]
    /// reports about the capability itself, and [`ChunkCommitError::Apply`]
    /// when the closure refuses.
    pub fn commit_with<F, T, E>(
        self,
        apply: F,
        now_ms: i64,
    ) -> Result<PoolCommittedChunk<T>, ChunkCommitError<E>>
    where
        F: FnOnce(&PoolChunkApply<'_>) -> Result<T, E>,
    {
        let Self {
            writer,
            evidence,
            expected,
            follows,
        } = self;
        let terminal = evidence.terminal();
        // The set was resolved from THIS chunk's own evidence when it was named, so
        // every index names an entry beside it and the order is the writer's.
        let follows: Option<Vec<&PoolFollowEvidence>> = follows.map(|indices| {
            indices
                .iter()
                .map(|index| &evidence.follows()[*index])
                .collect()
        });
        // One run, one origin: a chunk that advanced under the unified engine has crossed
        // the adoption, whether or not it also states a followed block's anchor.
        let origin = CursorOrigin::Continuous;
        let mut conn = writer.db.lock();
        let transaction =
            tx::write(&mut conn).map_err(|error| ChunkCommitError::Sync(SyncError::from(error)))?;
        writer.guard.reconcile().map_err(ChunkCommitError::Sync)?;
        let advances = evidence.advances_marker();
        let status = if advances {
            Some(
                chunk_status(
                    terminal,
                    origin,
                    placement(evidence.observed_head(), terminal),
                )
                .map_err(ChunkCommitError::Sync)?,
            )
        } else {
            None
        };
        let mut mirrors = Vec::with_capacity(writer.scopes.len());
        let mut updates = Vec::with_capacity(writer.scopes.len());
        for (scope, expected) in writer.scopes.iter().zip(&expected) {
            let current = read_pool_cursor(&transaction, scope.projection())
                .map_err(ChunkCommitError::Sync)?;
            if !current.continues(*expected) {
                return Err(ChunkCommitError::Sync(cursor_moved(
                    scope.projection(),
                    *expected,
                    &current,
                )));
            }
            let key = scope.projection().key();
            mirrors.push((key.clone(), expected.mirror_claim()));
            // A staged chunk advances nothing, so its status names the claim the
            // exchange already holds rather than the batch's terminal height.
            let update = match &status {
                Some(status) => status.clone(),
                None => mirror_update(scope.cursor()).map_err(ChunkCommitError::Sync)?,
            };
            updates.push((key, update));
        }
        RunRegistry::scope_preflight_on(&transaction, &writer.run, &mirrors)
            .map_err(ChunkCommitError::Sync)?;
        let output = apply(&PoolChunkApply {
            transaction: &transaction,
            created_v4_states: RefCell::new(HashMap::new()),
        })
        .map_err(ChunkCommitError::Apply)?;
        writer.guard.reconcile().map_err(ChunkCommitError::Sync)?;
        if let Some(follows) = &follows {
            record_follows(&transaction, writer.chain_id(), follows)
                .map_err(ChunkCommitError::Sync)?;
        }
        if advances {
            write_advance_cursors(
                &transaction,
                &writer.scopes,
                &expected,
                terminal,
                follows.as_deref(),
                evidence.snapshot_anchor(),
            )
            .map_err(ChunkCommitError::Sync)?;
        }
        let records = RunRegistry::scope_chunk_status_on(
            &transaction,
            &writer.run,
            &mirrors,
            &updates,
            now_ms,
        )
        .map_err(ChunkCommitError::Sync)?;
        transaction
            .commit()
            .map_err(|error| ChunkCommitError::Sync(SyncError::from(error)))?;
        drop(conn);
        if advances {
            for scope in &mut writer.scopes {
                scope.cursor = scope.cursor.advanced(terminal, origin);
            }
        }
        Ok(PoolCommittedChunk {
            scopes: writer.scopes.clone(),
            records,
            output,
        })
    }
}

/// Record each followed exchange's evidence rows inside the chunk's transaction.
fn record_follows(
    transaction: &Connection,
    chain_id: u64,
    follows: &[&PoolFollowEvidence],
) -> Result<(), SyncError> {
    let chain =
        crate::integer_column::integer_column(chain_id).map_err(|_| SyncError::Unknown {
            field: "exchanges.chain_id",
            value: chain_id.to_string(),
        })?;
    for follow in follows {
        record_follow_evidence(transaction, follow.exchange_id(), chain, follow)?;
    }
    Ok(())
}

/// One chunk's per-exchange cursor advance inside its own transaction: the row
/// anchors to the followed block when the scope followed one, else to the
/// chunk's snapshot anchor.
fn write_advance_cursors(
    transaction: &Connection,
    scopes: &[PoolScope],
    expected: &[PoolResume],
    terminal: u64,
    follows: Option<&[&PoolFollowEvidence]>,
    snapshot_anchor: Option<ChainAnchor>,
) -> Result<(), SyncError> {
    for (index, (scope, expected)) in scopes.iter().zip(expected).enumerate() {
        write_exchange_cursor(
            transaction,
            scope.projection(),
            *expected,
            terminal,
            follows
                .and_then(|follows| follows.get(index).copied())
                .map(PoolFollowEvidence::anchor)
                .or(snapshot_anchor),
        )?;
    }
    Ok(())
}

/// The authoritative position a pool chunk continues from, once the stored claim
/// proves it can resume at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolResume {
    ColdBoot { chain: u64 },
    Forward { chain: u64, height: u64 },
    Continuous { chain: u64, height: u64 },
}

impl PoolResume {
    const fn chain(self) -> u64 {
        match self {
            Self::ColdBoot { chain }
            | Self::Forward { chain, .. }
            | Self::Continuous { chain, .. } => chain,
        }
    }

    const fn origin(self) -> CursorOrigin {
        match self {
            Self::ColdBoot { .. } => CursorOrigin::ColdBoot,
            Self::Forward { .. } => CursorOrigin::Forward,
            Self::Continuous { .. } => CursorOrigin::Continuous,
        }
    }

    const fn height(self) -> Option<u64> {
        match self {
            Self::ColdBoot { .. } => None,
            Self::Forward { height, .. } | Self::Continuous { height, .. } => Some(height),
        }
    }

    /// The claim a scope is expected to still hold: the chain, the marker, and
    /// the origin the chunk continues.
    fn claim(self) -> CursorClaim {
        CursorClaim::positioned(
            Some(self.chain()),
            self.height().and_then(display_column),
            None,
            self.origin(),
        )
    }

    fn mirror_claim(self) -> CursorClaim {
        self.claim().mirrored()
    }
}

/// The claim a scope's own family makes about its exchange row before any marker
/// is read: this chain, and nothing about a position.
fn scope_claim(chain: u64) -> CursorClaim {
    CursorClaim::of_chain(chain)
}

fn pool_scopes(guard: &ProjectionWriterGuard) -> Result<(u64, Vec<ProjectionId>), SyncError> {
    let keys = || -> Vec<String> {
        guard
            .scopes()
            .iter()
            .map(|scope| scope.projection.key())
            .collect()
    };
    let mut chain: Option<u64> = None;
    let mut projections = Vec::with_capacity(guard.scopes().len());
    for scope in guard.scopes() {
        let ProjectionFamily::PoolExchange { chain_id, .. } = scope.projection.family() else {
            return Err(SyncError::ScopeShape { scopes: keys() });
        };
        let chain_id = u64::try_from(chain_id)
            .ok()
            .filter(|chain| *chain > 0)
            .ok_or_else(|| SyncError::Unknown {
                field: "pool-exchange chain",
                value: chain_id.to_string(),
            })?;
        if chain
            .replace(chain_id)
            .is_some_and(|known| known != chain_id)
        {
            return Err(SyncError::ScopeShape { scopes: keys() });
        }
        projections.push(scope.projection.clone());
    }
    match chain {
        Some(chain) => Ok((chain, projections)),
        None => Err(SyncError::ScopeShape { scopes: keys() }),
    }
}

fn pool_family(projection: &ProjectionId) -> Result<(u64, i64), SyncError> {
    let ProjectionFamily::PoolExchange {
        chain_id,
        exchange_id,
    } = projection.family()
    else {
        return Err(SyncError::ScopeShape {
            scopes: vec![projection.key()],
        });
    };
    let chain_id = u64::try_from(chain_id)
        .ok()
        .filter(|chain| *chain > 0)
        .ok_or_else(|| SyncError::Unknown {
            field: "pool-exchange chain",
            value: chain_id.to_string(),
        })?;
    Ok((chain_id, exchange_id))
}

fn read_pool_cursor(conn: &Connection, projection: &ProjectionId) -> Result<PoolCursor, SyncError> {
    let (_, exchange_id) = pool_family(projection)?;
    let row: (i64, Option<i64>, Option<String>) = conn
        .query_row(EXCHANGE_ROW_READ, params![exchange_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?
        .ok_or_else(|| {
            DbError::MissingRow(format!(
                "no exchanges row {exchange_id} for {}",
                projection.key()
            ))
        })?;
    let (chain_id, marker, origin) = row;
    let chain_id = u64::try_from(chain_id)
        .ok()
        .filter(|chain| *chain > 0)
        .ok_or_else(|| SyncError::Unknown {
            field: "exchanges.chain_id",
            value: chain_id.to_string(),
        })?;
    let height = marker
        .map(|value| {
            u64::try_from(value).map_err(|_| SyncError::Unknown {
                field: "exchanges.last_update_block",
                value: value.to_string(),
            })
        })
        .transpose()?;
    let origin = match origin.as_deref() {
        Some(value) => CursorOrigin::parse(value)?,
        None => CursorOrigin::Unknown,
    };
    Ok(PoolCursor {
        exchange_id,
        chain_id,
        height,
        origin,
    })
}

fn mirror_update(cursor: &PoolCursor) -> Result<StatusUpdate, SyncError> {
    Ok(StatusUpdate {
        cursor: cursor
            .height()
            .map(|height| stored_column(height, "exchanges.last_update_block"))
            .transpose()?,
        clear_cursor: true,
        cursor_origin: Some(cursor.origin()),
        ..StatusUpdate::default()
    })
}

/// The lifecycle a chunk's terminal places the run in, judged against the head the
/// driver resolved that terminal against (ADR-112 D7). A chunk that names no head
/// cannot prove it is current, so it is placed as catching up.
fn placement(observed_head: Option<u64>, terminal: u64) -> Lifecycle {
    observed_head.map_or(Lifecycle::CatchingUp, |head| {
        crate::integer_column::integer_column(head.saturating_sub(terminal))
            .map_or(Lifecycle::CatchingUp, lifecycle_at_lag)
    })
}

fn chunk_status(
    terminal: u64,
    origin: CursorOrigin,
    lifecycle: Lifecycle,
) -> Result<StatusUpdate, SyncError> {
    Ok(StatusUpdate {
        lifecycle: Some(lifecycle),
        cursor: Some(stored_column(terminal, "exchanges.last_update_block")?),
        clear_cursor: true,
        cursor_origin: Some(origin),
        ..StatusUpdate::default()
    })
}

fn write_exchange_cursor(
    conn: &Connection,
    projection: &ProjectionId,
    expected: PoolResume,
    terminal: u64,
    anchor: Option<ChainAnchor>,
) -> Result<(), SyncError> {
    let (_, exchange_id) = pool_family(projection)?;
    let height = stored_column(terminal, "exchanges.last_update_block")?;
    let written = match anchor {
        Some(anchor) => conn.execute(
            EXCHANGE_ANCHOR_WRITE,
            named_params! {
                ":exchange": exchange_id,
                ":height": height,
                ":hash": anchor.hash().to_string(),
                ":expected_chain": stored_column(expected.chain(), "exchanges.chain_id")?,
                ":expected_height": expected.height().and_then(display_column),
                ":expected_origin": expected.origin().as_str(),
            },
        )?,
        None => conn.execute(
            EXCHANGE_CURSOR_WRITE,
            named_params! {
                ":exchange": exchange_id,
                ":height": height,
                ":expected_chain": stored_column(expected.chain(), "exchanges.chain_id")?,
                ":expected_height": expected.height().and_then(display_column),
                ":expected_origin": expected.origin().as_str(),
            },
        )?,
    };
    if written == 1 {
        return Ok(());
    }
    let current = read_pool_cursor(conn, projection)?;
    Err(cursor_moved(projection, expected, &current))
}

fn resumable(scope: &PoolScope) -> Result<PoolResume, SyncError> {
    let cursor = scope.cursor();
    let projection = scope.projection();
    let chain = cursor.chain_id();
    match (cursor.origin(), cursor.height()) {
        (CursorOrigin::ColdBoot, None) => Ok(PoolResume::ColdBoot { chain }),
        (CursorOrigin::Forward, Some(height)) => Ok(PoolResume::Forward { chain, height }),
        (CursorOrigin::Unknown, _) => Err(refused(projection, ChunkRefusal::ResetRequired)),
        (CursorOrigin::Continuous, Some(height)) => Ok(PoolResume::Continuous { chain, height }),
        (CursorOrigin::Continuous, None) => {
            Err(refused(projection, ChunkRefusal::PoolMarkerMissing))
        }
        (CursorOrigin::ColdBoot, Some(marker)) => Err(refused(
            projection,
            ChunkRefusal::PoolMarkerStamped { marker },
        )),
        (CursorOrigin::Forward, None) => Err(refused(projection, ChunkRefusal::PoolMarkerMissing)),
    }
}

/// The `exchanges.id` a pool scope names.
fn exchange_of(projection: &ProjectionId) -> Option<i64> {
    match projection.family() {
        ProjectionFamily::PoolExchange { exchange_id, .. } => Some(exchange_id),
        ProjectionFamily::AaveMarket(_) => None,
    }
}

fn chunk_starts(scopes: &[PoolScope], evidence: &PoolChunkEvidence) -> Result<Vec<u64>, SyncError> {
    let mut complete = evidence.starts.len() == scopes.len();
    let mut starts = Vec::with_capacity(scopes.len());
    for scope in scopes {
        let mut matching = evidence
            .starts
            .iter()
            .filter(|(projection, _)| projection == scope.projection());
        match (matching.next(), matching.next()) {
            (Some((_, first)), None) => starts.push(*first),
            _ => complete = false,
        }
    }
    if !complete {
        return Err(SyncError::ScopeShape {
            scopes: evidence
                .starts
                .iter()
                .map(|(projection, _)| projection.key())
                .collect(),
        });
    }
    Ok(starts)
}

/// Each held scope's follow evidence, resolved to its index in the chunk's own
/// follows, in the writer's scope order; `None` when the chunk carries none.
///
/// A follow chunk advances exactly the scopes it names: the set must name every
/// held scope exactly once, name no scope the writer does not hold, and state the
/// chunk's one common terminal. Anything else is [`SyncError::ScopeShape`] with
/// nothing written.
fn chunk_follows(
    scopes: &[PoolScope],
    evidence: &PoolChunkEvidence,
) -> Result<Option<Vec<usize>>, SyncError> {
    if evidence.follows().is_empty() {
        return Ok(None);
    }
    let shape = || SyncError::ScopeShape {
        scopes: scopes.iter().map(|held| held.projection().key()).collect(),
    };
    let mut resolved = Vec::with_capacity(scopes.len());
    for scope in scopes {
        let exchange_id = exchange_of(scope.projection()).ok_or_else(shape)?;
        let mut matching = evidence
            .follows()
            .iter()
            .enumerate()
            .filter(|(_, follow)| follow.exchange_id() == exchange_id);
        match (matching.next(), matching.next()) {
            (Some((index, _)), None) => resolved.push(index),
            _ => return Err(shape()),
        }
    }
    if evidence.follows().len() != scopes.len() {
        return Err(shape());
    }
    if evidence
        .follows()
        .iter()
        .any(|follow| follow.anchor().number() != evidence.terminal())
    {
        return Err(shape());
    }
    Ok(Some(resolved))
}

fn validate_start(
    scope: &PoolScope,
    expected: PoolResume,
    first: u64,
    terminal: u64,
) -> Result<(), SyncError> {
    if let Some(height) = expected.height() {
        if terminal <= height {
            return Err(refused(
                scope.projection(),
                ChunkRefusal::AlreadyAdvanced {
                    terminal,
                    stored: height,
                },
            ));
        }
        if first <= height {
            return Err(refused(
                scope.projection(),
                ChunkRefusal::NotForward {
                    first,
                    stored: height,
                },
            ));
        }
        if first.checked_sub(height) != Some(1) {
            return Err(refused(
                scope.projection(),
                ChunkRefusal::Gap {
                    first,
                    stored: height,
                },
            ));
        }
    }
    if terminal < first {
        return Err(refused(
            scope.projection(),
            ChunkRefusal::TerminalBelowFirst { first, terminal },
        ));
    }
    Ok(())
}

fn stored_column(value: u64, field: &'static str) -> Result<i64, SyncError> {
    crate::integer_column::integer_column(value).map_err(|_| SyncError::Unknown {
        field,
        value: value.to_string(),
    })
}

fn display_column(value: u64) -> Option<i64> {
    crate::integer_column::integer_column(value).ok()
}

fn cursor_moved(
    projection: &ProjectionId,
    expected: PoolResume,
    current: &PoolCursor,
) -> SyncError {
    SyncError::cursor_moved(&projection.key(), expected.claim(), current.claim())
}

fn refused(projection: &ProjectionId, refusal: ChunkRefusal) -> SyncError {
    SyncError::Refused {
        projection: projection.key(),
        refusal,
    }
}
