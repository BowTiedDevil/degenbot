//! The typed atomic multi-exchange pool backfill chunk writer (ADR-111 D3/D4,
//! ADR-112 D5/D6).
//!
//! [`PoolBackfillWriter::acquire`] is one transaction over one chain's exchange
//! scopes on one database: it admits ONE run — one [`crate::sync::RunId`] and
//! writer epoch shared by every scope — reads every `exchanges` row the sorted
//! guard holds, and refreshes each scope's registry mirror from its own row, so
//! no active record is ever left behind by a half-finished acquisition. Initial
//! heights differ freely: every scope carries its own authoritative cursor and
//! its own mirror, and nothing here assumes the exchanges were ever processed
//! together.
//!
//! Every chunk then commits through one [`PoolBackfillChunkTx::commit`]: the pool
//! driver's relational apply, every exchange row's marker/origin pair, every
//! registry mirror's cursor compare-and-swap, and every held fence
//! reconciliation, all in ONE caller-visible transaction. The chunk names one
//! common terminal height — the height every selected exchange advances to — and
//! each scope's own first height, so a mixed-height run still lands on one end.
//!
//! A pool cursor is origin-first and hash-free. `ColdBoot` claims no position and
//! begins at block 1 at the driver layer; `Forward` resumes at the stored marker
//! plus one. There is no terminal hash, no continuous observation, and no
//! hash-adoption protocol anywhere in this capability: an `exchanges` row has a
//! numeric marker and an origin, and that pair is the whole claim.
//!
//! The relational apply is a parameter of the commit, never a method of its own,
//! so the driver's delta semantics reach the database only through a chunk that
//! also moves every cursor, every mirror, and every fence it names.

use std::path::Path;

use rusqlite::{named_params, params, Connection, OptionalExtension};

use crate::error::DbError;
use crate::sync::backfill::BackfillCommitError;
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{CursorOrigin, Lifecycle, Mode};
use crate::sync::registry::{
    RunOutcome, RunRecord, RunRegistry, RunStart, StartedRun, StatusUpdate,
};

#[cfg(test)]
mod tests;

const EXCHANGE_ROW_READ: &str =
    "SELECT chain_id, last_update_block, cursor_origin FROM exchanges WHERE id = ?1";

const EXCHANGE_CURSOR_WRITE: &str = "\
UPDATE exchanges SET last_update_block = :height, cursor_origin = 'forward' \
WHERE id = :exchange AND chain_id = :expected_chain \
  AND last_update_block IS :expected_height \
  AND cursor_origin IS :expected_origin";

/// One exchange's authoritative resume state: its marker, its completeness
/// claim, and the chain both belong to.
///
/// The pair is the whole cursor. A pool row has no terminal hash, so nothing here
/// can assert a branch: `ColdBoot` names no position, and `Forward` names the
/// exact height the row last reached.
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
        CursorClaim {
            chain: Some(self.chain_id),
            height: self.height.and_then(display_column),
            hash: None,
            origin: Some(self.origin),
        }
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
        }
    }

    fn advanced(&self, terminal: u64) -> Self {
        Self {
            exchange_id: self.exchange_id,
            chain_id: self.chain_id,
            height: Some(terminal),
            origin: CursorOrigin::Forward,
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
}

impl PoolChunkEvidence {
    /// A chunk ending at `terminal`.
    #[must_use]
    pub const fn new(terminal: u64) -> Self {
        Self {
            terminal,
            starts: Vec::new(),
        }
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
/// cursor and the registry records that mirror them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolCommittedChunk {
    scopes: Vec<PoolScope>,
    records: Vec<RunRecord>,
}

impl PoolCommittedChunk {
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
}

/// One chain's pool backfill capability: the held fences, the admitted run, and
/// the per-scope authoritative cursors every chunk is validated against.
#[derive(Debug)]
pub struct PoolBackfillWriter {
    registry: RunRegistry,
    guard: ProjectionWriterGuard,
    chain_id: u64,
    scopes: Vec<PoolScope>,
    run: StartedRun,
}

impl PoolBackfillWriter {
    /// Acquire one chain's exchange scopes in one transaction: admit a single
    /// run over every scope the guard holds, read each exchange's row, and
    /// refresh that scope's mirror from it.
    ///
    /// A failed row read, chain mismatch, or mirror write rolls the new run
    /// records back, so acquisition never leaves an active `Starting` record
    /// behind. The guard is held for the writer's lifetime, so the fences it
    /// captured are the fences every chunk reconciles against.
    ///
    /// # Errors
    ///
    /// [`SyncError::ScopeShape`] when the guard does not hold one chain's pool
    /// exchange scopes, [`SyncError::Refused`] with
    /// [`ChunkRefusal::ModeMismatch`] for a continuous request,
    /// [`SyncError::CursorMoved`] when an exchange row belongs to another chain
    /// than its scope names, any admission refusal the registry raises,
    /// [`SyncError::Unknown`] when a stored chain or marker cannot be decoded,
    /// or [`SyncError::Db`] when a row is missing or a write fails.
    pub fn acquire(
        conn: &mut Connection,
        registry: &RunRegistry,
        guard: ProjectionWriterGuard,
        request: &RunStart,
    ) -> Result<Self, SyncError> {
        let (chain_id, projections) = pool_scopes(&guard)?;
        let Some(announced) = projections.first() else {
            return Err(SyncError::NoScopes);
        };
        if request.mode != Mode::Backfill {
            return Err(refused(announced, ChunkRefusal::ModeMismatch));
        }
        let now_ms = request.now_ms;
        let transaction = conn.transaction()?;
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
        Ok(Self {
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
    /// exactly once, and [`SyncError::Refused`] carrying the typed
    /// [`ChunkRefusal`]: an `Unknown` origin refuses toward a reset, a
    /// `Continuous` origin reports a mode mismatch, a malformed marker/origin
    /// pair names the origin that contradicts it, a whole chunk at or below the
    /// stored marker is [`ChunkRefusal::AlreadyAdvanced`], a partial overlap is
    /// [`ChunkRefusal::NotForward`], a height gap is [`ChunkRefusal::Gap`], and a
    /// scope whose first block sits above the common terminal is
    /// [`ChunkRefusal::TerminalBelowFirst`].
    pub fn chunk(
        &mut self,
        evidence: PoolChunkEvidence,
    ) -> Result<PoolBackfillChunkTx<'_>, SyncError> {
        let expected: Vec<PoolResume> = self
            .scopes
            .iter()
            .map(resumable)
            .collect::<Result<_, _>>()?;
        let starts = chunk_starts(&self.scopes, &evidence)?;
        for ((scope, expected), first) in self.scopes.iter().zip(&expected).zip(&starts) {
            validate_start(scope, *expected, *first, evidence.terminal())?;
        }
        Ok(PoolBackfillChunkTx {
            writer: self,
            evidence,
            expected,
        })
    }

    /// Record the run's terminal outcome on every scoped record in one
    /// transaction. Consuming the writer releases every held fence after the
    /// outcome lands.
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

/// One uncommitted pool chunk: the evidence it names, the authoritative cursor
/// each scope continues from, and the capability that can commit it.
///
/// The type has no other constructor and no other operation, so the driver's
/// relational apply is only reachable through [`Self::commit`].
#[derive(Debug)]
pub struct PoolBackfillChunkTx<'writer> {
    writer: &'writer mut PoolBackfillWriter,
    evidence: PoolChunkEvidence,
    expected: Vec<PoolResume>,
}

impl PoolBackfillChunkTx<'_> {
    /// Commit the chunk in one transaction, in this order: reconcile every fence,
    /// validate every scope's expected exchange row, preflight every scope's
    /// registry identity/epoch and mirror **without writing**, run the driver's
    /// relational apply, reconcile every fence again, write every exchange's
    /// marker/`forward` origin through its own expected-marker
    /// compare-and-swap, then write every registry mirror (cursor, origin,
    /// lifecycle, heartbeat) as the last statements before the commit.
    ///
    /// The registry writes come last on purpose: a closure that moves a mirror or
    /// a run identity during the apply would otherwise be overwritten by a status
    /// record already written before it ran. Every refusal rolls the whole chunk
    /// back, so one exchange's failed compare-and-swap leaves every other
    /// exchange and record exactly where it was.
    ///
    /// The apply is the driver's, so this form flattens a failed apply into
    /// [`SyncError::Db`]: a caller whose apply has its own typed failure uses
    /// [`Self::commit_with`] instead.
    ///
    /// # Errors
    ///
    /// [`SyncError::FenceCompromised`] when a held fence was replaced or removed
    /// before or during the apply, [`SyncError::CursorMoved`] when an exchange
    /// row or a registry mirror no longer carries the cursor the chunk named,
    /// [`SyncError::StaleWriter`] when a successor superseded the run,
    /// [`SyncError::Db`] when the apply or a write fails, and
    /// [`SyncError::Unknown`] when a height or chain does not fit its column.
    pub fn commit<F>(
        self,
        conn: &mut Connection,
        apply: F,
        now_ms: i64,
    ) -> Result<PoolCommittedChunk, SyncError>
    where
        F: FnOnce(&Connection) -> Result<(), DbError>,
    {
        self.commit_with(conn, apply, now_ms)
            .map_err(BackfillCommitError::into_sync)
    }

    /// The typed sibling of [`Self::commit`]: the same transaction, the same
    /// order, the same rollback, with the driver's own apply failure preserved as
    /// [`BackfillCommitError::Apply`].
    ///
    /// # Errors
    ///
    /// [`BackfillCommitError::Sync`] for every condition [`Self::commit`]
    /// reports about the capability itself, and [`BackfillCommitError::Apply`]
    /// when the closure refuses.
    pub fn commit_with<F, E>(
        self,
        conn: &mut Connection,
        apply: F,
        now_ms: i64,
    ) -> Result<PoolCommittedChunk, BackfillCommitError<E>>
    where
        F: FnOnce(&Connection) -> Result<(), E>,
    {
        let Self {
            writer,
            evidence,
            expected,
        } = self;
        let terminal = evidence.terminal();
        let transaction = conn
            .transaction()
            .map_err(|error| BackfillCommitError::Sync(SyncError::from(error)))?;
        writer
            .guard
            .reconcile()
            .map_err(BackfillCommitError::Sync)?;
        let status = chunk_status(terminal).map_err(BackfillCommitError::Sync)?;
        let mut mirrors = Vec::with_capacity(writer.scopes.len());
        let mut updates = Vec::with_capacity(writer.scopes.len());
        for (scope, expected) in writer.scopes.iter().zip(&expected) {
            let current = read_pool_cursor(&transaction, scope.projection())
                .map_err(BackfillCommitError::Sync)?;
            if !current.continues(*expected) {
                return Err(BackfillCommitError::Sync(cursor_moved(
                    scope.projection(),
                    *expected,
                    &current,
                )));
            }
            let key = scope.projection().key();
            mirrors.push((key.clone(), expected.mirror_claim()));
            updates.push((key, status.clone()));
        }
        RunRegistry::scope_preflight_on(&transaction, &writer.run, &mirrors)
            .map_err(BackfillCommitError::Sync)?;
        apply(&transaction).map_err(BackfillCommitError::Apply)?;
        writer
            .guard
            .reconcile()
            .map_err(BackfillCommitError::Sync)?;
        for (scope, expected) in writer.scopes.iter().zip(&expected) {
            write_exchange_cursor(&transaction, scope.projection(), *expected, terminal)
                .map_err(BackfillCommitError::Sync)?;
        }
        let records = RunRegistry::scope_chunk_status_on(
            &transaction,
            &writer.run,
            &mirrors,
            &updates,
            now_ms,
        )
        .map_err(BackfillCommitError::Sync)?;
        transaction
            .commit()
            .map_err(|error| BackfillCommitError::Sync(SyncError::from(error)))?;
        for scope in &mut writer.scopes {
            scope.cursor = scope.cursor.advanced(terminal);
        }
        Ok(PoolCommittedChunk {
            scopes: writer.scopes.clone(),
            records,
        })
    }
}

/// The authoritative position a pool chunk continues from, once the stored claim
/// proves it can resume at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolResume {
    ColdBoot { chain: u64 },
    Forward { chain: u64, height: u64 },
}

impl PoolResume {
    const fn chain(self) -> u64 {
        match self {
            Self::ColdBoot { chain } | Self::Forward { chain, .. } => chain,
        }
    }

    const fn origin(self) -> CursorOrigin {
        match self {
            Self::ColdBoot { .. } => CursorOrigin::ColdBoot,
            Self::Forward { .. } => CursorOrigin::Forward,
        }
    }

    const fn height(self) -> Option<u64> {
        match self {
            Self::ColdBoot { .. } => None,
            Self::Forward { height, .. } => Some(height),
        }
    }

    /// The claim a scope is expected to still hold: the chain, the marker, and
    /// the origin the chunk continues.
    fn claim(self) -> CursorClaim {
        CursorClaim {
            chain: Some(self.chain()),
            height: self.height().and_then(display_column),
            hash: None,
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

/// The claim a scope's own family makes about its exchange row before any marker
/// is read: this chain, and nothing about a position.
fn scope_claim(chain: u64) -> CursorClaim {
    CursorClaim {
        chain: Some(chain),
        height: None,
        hash: None,
        origin: None,
    }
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

fn chunk_status(terminal: u64) -> Result<StatusUpdate, SyncError> {
    Ok(StatusUpdate {
        lifecycle: Some(Lifecycle::CatchingUp),
        cursor: Some(stored_column(terminal, "exchanges.last_update_block")?),
        clear_cursor: true,
        cursor_origin: Some(CursorOrigin::Forward),
        ..StatusUpdate::default()
    })
}

fn write_exchange_cursor(
    conn: &Connection,
    projection: &ProjectionId,
    expected: PoolResume,
    terminal: u64,
) -> Result<(), SyncError> {
    let (_, exchange_id) = pool_family(projection)?;
    let written = conn.execute(
        EXCHANGE_CURSOR_WRITE,
        named_params! {
            ":exchange": exchange_id,
            ":height": stored_column(terminal, "exchanges.last_update_block")?,
            ":expected_chain": stored_column(expected.chain(), "exchanges.chain_id")?,
            ":expected_height": expected.height().and_then(display_column),
            ":expected_origin": expected.origin().as_str(),
        },
    )?;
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
        (CursorOrigin::Continuous, _) => Err(refused(projection, ChunkRefusal::ModeMismatch)),
        (CursorOrigin::ColdBoot, Some(marker)) => Err(refused(
            projection,
            ChunkRefusal::PoolMarkerStamped { marker },
        )),
        (CursorOrigin::Forward, None) => Err(refused(projection, ChunkRefusal::PoolMarkerMissing)),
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

fn validate_start(
    scope: &PoolScope,
    expected: PoolResume,
    first: u64,
    terminal: u64,
) -> Result<(), SyncError> {
    if let PoolResume::Forward { height, .. } = expected {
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
    i64::try_from(value).map_err(|_| SyncError::Unknown {
        field,
        value: value.to_string(),
    })
}

fn display_column(value: u64) -> Option<i64> {
    i64::try_from(value).ok()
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
