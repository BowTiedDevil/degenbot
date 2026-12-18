//! The legacy-migration storage half (card B8-SC1): durable cursor writes, a
//! derived resume position, and a streaming reader for a registry too large to
//! hold in memory.
//!
//! The migration POLICY lives in `degenbot-pool-updater` (`MigrationSink`,
//! `plan`, `apply`). The database lane owns cursor storage, so this module is the
//! production implementation of that port's storage side; the updater's sink
//! adapter maps its own `CursorWrite`/`LegacyRow` onto the types here, field for
//! field, with no reshaping of the policy.
//!
//! # Durability contract
//!
//! - One `write_cursor` is ONE transaction: a subject is either at its new
//!   coordinates/state or at its old ones, never between.
//! - Writes are idempotent. Re-writing the state a subject already holds changes
//!   nothing, so a repeated or resumed pass converges.
//! - **Resume is DERIVED, never read from the checkpoint.** [`PoolSyncMigrationStore::resume`]
//!   re-streams the registry and reports which subjects a plan still needs;
//!   the durable checkpoint row is progress telemetry (how far the last pass
//!   believed it got). This is deliberate: a checkpoint persisted while its write
//!   failed would otherwise let the next pass skip a pool forever. Because resume
//!   ignores it, a lying checkpoint cannot lose work — the worst it can do is
//!   misreport progress, and the next pass corrects the row it names.
//! - The checkpoint row is written in its own transaction, so it is never
//!   observed partially.
//!
//! # What the stream answers
//!
//! `for_each_legacy_row` enumerates the SUBJECTS an exchange holds — from `pools`
//! and `managed_pools` — LEFT JOINed to their cursor row. It is deliberately not a
//! scan of `pool_sync_cursors`: the stopped-bootstrap registry is full of pools
//! with no cursor row at all, and a cursor-only stream made them invisible, so
//! derived resume could report every subject complete while those pools had never
//! been migrated (B8R4-C1). A missing cursor row yields `state: None` and no
//! coordinates, which classifies as `Pending` and keeps the pool in the work
//! set until it is actually written.
//!
//! # Completeness is derived, never asserted
//!
//! The only authoritative statement that a migration is finished is
//! `ResumePosition::remaining.is_empty()`. The checkpoint row is PROGRESS
//! TELEMETRY: it is read only to be reported, never to decide what to write, so a
//! "migration N% done" surface is quoting telemetry and must not be presented as
//! completion.
//!
//! # Exchange attribution: read it, never invent it
//!
//! Every migration row states its exchange, and the schema makes that
//! unrepresentable to omit: `pool_sync_cursors.exchange_id` is `NOT NULL`, so
//! [`MigrationLegacyRow::exchange_id`] and [`MigrationCursor::exchange_id`] are
//! plain `i64`s and the write persists the row's own value.
//!
//! **The reader must never synthesise one.** A reader that stamped an
//! unattributable row with the bound store's exchange would recreate the exact
//! failure the row-carried field exists to remove — exchange B's pool written
//! under exchange A — and it would look well-typed while doing it. Therefore
//! `for_each_legacy_row` reads `exchange_id` from the row and REFUSES a row whose
//! stored exchange disagrees with its binding, and there is no `unwrap_or`, no
//! `COALESCE`, no column default anywhere in the attribution path. A future
//! reader must keep that shape: attributing by convenience is the bug, not the
//! shortcut.
//!
//! # Memory
//!
//! [`PoolSyncMigrationStore::for_each_legacy_row`] reads bounded PAGES (keyset
//! pagination by `(subject_kind, subject_id)`) and calls back per row: the
//! 3.6M-row registry never materialises a `Vec`. The callback may stop early,
//! which is how a cancelled or interrupted pass ends without finishing the scan.
//! Paging rather than one long cursor is deliberate: the handle's connection lock
//! is not reentrant, so a visitor that writes (the apply pass does) would deadlock
//! against an open read cursor.

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::DbError;
use crate::sync::pool_sync::{BlockCoordinate, PoolSyncState};

/// The migration progress marker's DDL: the schema head's copy and the v20 step's
/// copy are one source.
pub const MIGRATION_CHECKPOINTS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS pool_sync_migration_checkpoints (\n\
\texchange_id INTEGER NOT NULL,\n\
\tcompleted INTEGER NOT NULL,\n\
\ttarget INTEGER NOT NULL,\n\
\tupdated_at_ms INTEGER NOT NULL,\n\
\tPRIMARY KEY (exchange_id),\n\
\tFOREIGN KEY(exchange_id) REFERENCES exchanges (id),\n\
\tCHECK (completed >= 0 AND target >= 0)\n\
);\n\
";

/// One pool the migration can write: the `pools` row or the `managed_pools` row
/// (the updater's `Subject`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MigrationSubject {
    /// A V2/V3 pool, by `pools.id`.
    Pool(i64),
    /// A V4 managed pool, by `managed_pools.id`.
    ManagedPool(i64),
}

impl MigrationSubject {
    /// The stored `subject_kind` word.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::Pool(_) => "pool",
            Self::ManagedPool(_) => "managed_pool",
        }
    }

    /// The stored `subject_id`.
    #[must_use]
    pub const fn id(self) -> i64 {
        match self {
            Self::Pool(id) | Self::ManagedPool(id) => id,
        }
    }
}

/// One cursor row the migration would write (the port's `CursorWrite`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationCursor {
    /// The exchange the evidence came from.
    ///
    /// The row CARRIES its exchange (PM decision, reversed in daylight from the
    /// earlier subject-resolves-it design): a cursor is attributed to the exchange
    /// its evidence names, and a caller cannot silently mis-partition a plan
    /// because `write_cursor` persists THIS value and refuses disagreement with
    /// both the store it was opened for and the subject's own row.
    pub exchange_id: i64,
    /// The pool the row is about.
    pub subject: MigrationSubject,
    /// The sync state to store.
    pub state: PoolSyncState,
    /// The snapshot coordinate, when the migration has one.
    pub snapshot: Option<BlockCoordinate>,
    /// The coverage coordinate, when the migration has one.
    pub synced_through: Option<BlockCoordinate>,
}

/// One legacy row as the database holds it (the port's `LegacyRow`): the stored
/// state word VERBATIM and the stored coordinates. Interpreting legacy family
/// markers or the retired exchange pin is the policy's job, not this reader's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationLegacyRow {
    /// The exchange the row belongs to, read from its own cursor row (the column is
    /// `NOT NULL`, so a streamed row always states one). Carrying it lets the
    /// migration policy refuse a plan whose rows disagree with its sink before any
    /// write.
    pub exchange_id: i64,
    /// The pool the row is about.
    pub subject: MigrationSubject,
    /// The stored state word, absent when the pool has no cursor row.
    pub state: Option<String>,
    /// The stored snapshot coordinate, absent when the row states none.
    pub snapshot: Option<BlockCoordinate>,
    /// The stored coverage coordinate, absent when the row states none.
    pub synced_through: Option<BlockCoordinate>,
}

/// Why a caller stopped a streaming scan early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanControl {
    /// Keep streaming.
    Continue,
    /// Stop: the caller has what it needs (a cancelled or interrupted pass).
    Stop,
}

/// What a resume pass may still need, and where the durable marker says the last
/// pass got to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct ResumePosition {
    /// The durable marker's `completed` value, when the exchange has one. PROGRESS
    /// TELEMETRY ONLY — never used to skip a subject.
    pub checkpoint_completed: Option<u64>,
    /// The durable marker's `target`, when present.
    pub checkpoint_target: Option<u64>,
    /// Every subject the registry holds, streamed (not materialised before the
    /// caller asks for it) and answered as needing a write when its stored state
    /// is not the one the caller named.
    pub remaining: Vec<MigrationSubject>,
}

/// The migration's storage capability over one exchange's cursor rows.
#[derive(Debug)]
pub struct PoolSyncMigrationStore<'db> {
    db: &'db crate::pool_updater::PoolUpdaterDb<'db>,
    exchange_id: i64,
}

impl<'db> PoolSyncMigrationStore<'db> {
    /// A store over `db` for one exchange.
    #[must_use]
    pub const fn new(db: &'db crate::pool_updater::PoolUpdaterDb<'db>, exchange_id: i64) -> Self {
        Self { db, exchange_id }
    }

    /// Read one subject's stored cursor, or `None` when it has no row.
    ///
    /// # Errors
    ///
    /// [`DbError`] when the stored row does not decode.
    pub fn cursor(&self, subject: MigrationSubject) -> Result<Option<MigrationCursor>, DbError> {
        let conn = self.db.read_connection();
        read_cursor(&conn, subject)
    }

    /// Write one subject's cursor in ONE transaction (idempotent).
    ///
    /// # Errors
    ///
    /// [`DbError`] when the exchange does not own the subject, a coordinate does
    /// not fit its column, or the write fails.
    pub fn write_cursor(
        &self,
        fence: &crate::sync::ProjectionWriterGuard,
        cursor: &MigrationCursor,
    ) -> Result<(), DbError> {
        // The witness is held by the caller across the write: this door cannot be
        // reached without a projection writer fence.
        #[expect(
            clippy::no_effect_underscore_binding,
            reason = "RAII fence witness: the guard is held across the write and nothing reads it"
        )]
        let _fenced = fence;
        // The store is bound to one exchange and acts as the GUARD; the row states
        // the exchange that gets written, and disagreement is refused (see
        // `write_cursor_on`).
        self.db
            .pool_sync_migration_transaction(|conn| write_cursor_on(conn, self.exchange_id, cursor))
    }

    /// Persist the progress marker for this exchange, durably.
    ///
    /// Telemetry only: [`Self::resume`] never reads it to decide what to write.
    ///
    /// # Errors
    ///
    /// [`DbError`] on a write failure or an out-of-range count.
    pub fn checkpoint(&self, completed: usize, target: usize, now_ms: i64) -> Result<(), DbError> {
        let completed =
            crate::integer_column::integer_column(completed).map_err(DbError::IntegerColumn)?;
        let target =
            crate::integer_column::integer_column(target).map_err(DbError::IntegerColumn)?;
        self.db.pool_sync_migration_transaction(|conn| {
            conn.execute(
                "INSERT INTO pool_sync_migration_checkpoints \
                     (exchange_id, completed, target, updated_at_ms) VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(exchange_id) DO UPDATE SET completed = excluded.completed, \
                     target = excluded.target, updated_at_ms = excluded.updated_at_ms",
                params![self.exchange_id, completed, target, now_ms],
            )?;
            Ok(())
        })
    }

    /// The durable progress marker, when this exchange has one.
    ///
    /// # Errors
    ///
    /// [`DbError`] on a read failure.
    pub fn checkpoint_marker(&self) -> Result<Option<(u64, u64)>, DbError> {
        let conn = self.db.read_connection();
        let row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT completed, target FROM pool_sync_migration_checkpoints \
                 WHERE exchange_id = ?1",
                params![self.exchange_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(completed, target)| {
            Ok((
                u64::try_from(completed).map_err(|_| {
                    DbError::Decode(format!("checkpoint completed {completed} is negative"))
                })?,
                u64::try_from(target).map_err(|_| {
                    DbError::Decode(format!("checkpoint target {target} is negative"))
                })?,
            ))
        })
        .transpose()
    }

    /// The durable progress marker AND every subject still needing work.
    ///
    /// A subject counts as remaining when its stored state is not `wanted`. The
    /// answer is derived from the cursor rows on every call — the checkpoint is
    /// reported but never trusted — so an interrupted pass resumes at the first
    /// pool whose state still differs, and a checkpoint that outran its writes
    /// cannot skip one.
    ///
    /// # Errors
    ///
    /// [`DbError`] when a stored row does not decode or the scan fails.
    pub fn resume(&self, wanted: PoolSyncState) -> Result<ResumePosition, DbError> {
        let (checkpoint_completed, checkpoint_target) = {
            let (completed, target) = self
                .checkpoint_marker()?
                .map_or((None, None), |(completed, target)| {
                    (Some(completed), Some(target))
                });
            (completed, target)
        };
        let mut remaining = Vec::new();
        self.for_each_legacy_row(|row| {
            if row.state.as_deref() != Some(wanted.as_str()) {
                remaining.push(row.subject);
            }
            Ok(ScanControl::Continue)
        })?;
        Ok(ResumePosition {
            checkpoint_completed,
            checkpoint_target,
            remaining,
        })
    }

    /// Stream every subject of this exchange with its stored cursor evidence,
    /// calling `visit` once per row.
    ///
    /// The registry is iterated from a prepared statement, so memory stays O(1)
    /// in the pool count; `visit` may return [`ScanControl::Stop`] to end the scan
    /// early (a cancelled or interrupted pass).
    ///
    /// # Errors
    ///
    /// [`DbError`] when a stored row does not decode, or when `visit` fails.
    #[expect(clippy::too_many_lines)]
    #[expect(clippy::cast_possible_wrap)]
    pub fn for_each_legacy_row(
        &self,
        mut visit: impl FnMut(MigrationLegacyRow) -> Result<ScanControl, DbError>,
    ) -> Result<(), DbError> {
        // The scan is PAGED, not one long cursor: the handle's connection lock is
        // not reentrant, so a visitor that writes (the apply pass does) would
        // deadlock if the read cursor were still open. Each page is read under the
        // lock, then the lock is released and the page visited. Memory is bounded
        // by the page size, never by the registry's 3.6M rows.
        const PAGE: i64 = 512;
        let mut cursor: Option<(String, i64)> = None;
        loop {
            let page: Vec<MigrationLegacyRow> = {
                let conn = self.db.read_connection();
                // The stream answers "what subjects EXIST for this exchange", not
                // "what subjects have cursor rows". A pool with no cursor row is
                // exactly what a stopped bootstrap leaves behind, and streaming only
                // `pool_sync_cursors` made those pools invisible: derived resume could
                // report everything complete while they had never been migrated
                // (B8R4-C1). So the subject set comes from `pools` and
                // `managed_pools`, LEFT JOINed to the cursor row; a missing row
                // yields NULL state/coordinates and classifies as `Pending`.
                //
                // The exchange is taken from the SUBJECT side (`pm.exchange_id` /
                // `p.exchange_id`), which is a stored column — never invented, and
                // the only source available for a subject with no cursor row.
                #[expect(clippy::items_after_statements)]
                const SUBJECTS: &str = concat!(
                    "WITH subjects(kind, id, exchange_id) AS (",
                    " SELECT 'managed_pool', m.id, pm.exchange_id",
                    " FROM managed_pools m JOIN pool_managers pm ON pm.id = m.manager_id",
                    " WHERE pm.exchange_id = ?1",
                    " UNION ALL",
                    " SELECT 'pool', p.id, p.exchange_id FROM pools p WHERE p.exchange_id = ?1",
                    ") ",
                );
                let (sql, bound): (&str, Vec<Box<dyn rusqlite::ToSql>>) = match &cursor {
                    None => (
                        "SELECT s.kind, s.id, s.exchange_id, c.state, c.snapshot_block, \
                         c.snapshot_hash, c.synced_through_block, c.synced_through_hash \
                         FROM subjects s LEFT JOIN pool_sync_cursors c \
                           ON c.subject_kind = s.kind AND c.subject_id = s.id \
                         ORDER BY s.kind, s.id LIMIT ?2",
                        vec![Box::new(self.exchange_id), Box::new(PAGE)],
                    ),
                    Some((kind, id)) => (
                        "SELECT s.kind, s.id, s.exchange_id, c.state, c.snapshot_block, \
                         c.snapshot_hash, c.synced_through_block, c.synced_through_hash \
                         FROM subjects s LEFT JOIN pool_sync_cursors c \
                           ON c.subject_kind = s.kind AND c.subject_id = s.id \
                         WHERE (s.kind > ?3 OR (s.kind = ?3 AND s.id > ?4)) \
                         ORDER BY s.kind, s.id LIMIT ?2",
                        vec![
                            Box::new(self.exchange_id),
                            Box::new(PAGE),
                            Box::new(kind.clone()),
                            Box::new(*id),
                        ],
                    ),
                };
                let sql = format!("{SUBJECTS}{sql}");
                let mut statement = conn.prepare(&sql)?;
                let rows = statement
                    .query_map(rusqlite::params_from_iter(bound), |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<i64>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<i64>>(6)?,
                            row.get::<_, Option<String>>(7)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut page = Vec::with_capacity(rows.len());
                for (
                    kind,
                    id,
                    exchange_id,
                    state,
                    snap_block,
                    snap_hash,
                    through_block,
                    through_hash,
                ) in rows
                {
                    let subject = decode_subject(&kind, id)?;
                    // Attribution comes from the ROW, never from this store. The
                    // column is NOT NULL, so an unattributable row is
                    // unrepresentable; a row that somehow states another exchange
                    // is refused rather than re-stamped with the store bound — the
                    // failure this seam exists to prevent would be exchange B's
                    // pool written under exchange A, and defaulting here would
                    // recreate it while looking well-typed.
                    if exchange_id != self.exchange_id {
                        return Err(DbError::Decode(format!(
                            "{} is attributed to exchange {exchange_id}, but this reader is bound \
                             to exchange {}: an unattributable row is an error, never a default",
                            subject_label(subject),
                            self.exchange_id
                        )));
                    }
                    page.push(MigrationLegacyRow {
                        exchange_id,
                        subject,
                        state,
                        snapshot: decode_coordinate(snap_block, snap_hash, subject, "snapshot")?,
                        synced_through: decode_coordinate(
                            through_block,
                            through_hash,
                            subject,
                            "synced_through",
                        )?,
                    });
                }
                page
            };
            if page.is_empty() {
                return Ok(());
            }
            cursor = page
                .last()
                .map(|row| (row.subject.kind().to_string(), row.subject.id()));
            let full_page = page.len() as i64 == PAGE;
            for row in page {
                if visit(row)? == ScanControl::Stop {
                    return Ok(());
                }
            }
            if !full_page {
                return Ok(());
            }
        }
    }
}

fn decode_subject(kind: &str, id: i64) -> Result<MigrationSubject, DbError> {
    match kind {
        "pool" => Ok(MigrationSubject::Pool(id)),
        "managed_pool" => Ok(MigrationSubject::ManagedPool(id)),
        other => Err(DbError::Decode(format!(
            "unknown pool sync subject kind {other:?}"
        ))),
    }
}

fn encode_block(block: u64) -> Result<i64, DbError> {
    crate::integer_column::integer_column(block).map_err(DbError::IntegerColumn)
}

fn decode_coordinate(
    block: Option<i64>,
    hash: Option<String>,
    subject: MigrationSubject,
    field: &str,
) -> Result<Option<BlockCoordinate>, DbError> {
    match (block, hash) {
        (None, None) => Ok(None),
        (Some(block), Some(hash)) => {
            let block_number = u64::try_from(block)
                .map_err(|_| DbError::Decode(format!("{field} block {block} is not a height")))?;
            let block_hash = hash.parse::<B256>().map_err(|_| {
                DbError::Decode(format!("{field} hash {hash:?} is not a block hash"))
            })?;
            Ok(Some(BlockCoordinate::new(block_number, block_hash)))
        }
        _ => Err(DbError::Decode(format!(
            "{} states only one of {field} block and hash",
            subject_label(subject)
        ))),
    }
}

fn subject_label(subject: MigrationSubject) -> String {
    match subject {
        MigrationSubject::Pool(id) => format!("pool:{id}"),
        MigrationSubject::ManagedPool(id) => format!("managed_pool:{id}"),
    }
}

fn exchange_of_subject(
    conn: &Connection,
    subject: MigrationSubject,
) -> Result<Option<i64>, DbError> {
    let exchange = match subject {
        MigrationSubject::Pool(id) => conn
            .query_row(
                "SELECT exchange_id FROM pools WHERE id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?,
        MigrationSubject::ManagedPool(id) => conn
            .query_row(
                "SELECT pm.exchange_id FROM managed_pools m \
                 JOIN pool_managers pm ON pm.id = m.manager_id WHERE m.id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?,
    };
    Ok(exchange)
}

#[expect(clippy::type_complexity)]
fn read_cursor(
    conn: &Connection,
    subject: MigrationSubject,
) -> Result<Option<MigrationCursor>, DbError> {
    let row: Option<(
        i64,
        String,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT exchange_id, state, snapshot_block, snapshot_hash, \
             synced_through_block, synced_through_hash FROM pool_sync_cursors \
             WHERE subject_kind = ?1 AND subject_id = ?2",
            params![subject.kind(), subject.id()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((exchange_id, state, snapshot_block, snapshot_hash, through_block, through_hash)) =
        row
    else {
        return Ok(None);
    };
    let state = PoolSyncState::parse(&state).ok_or_else(|| {
        DbError::Decode(format!(
            "{} states an unknown sync state {state:?}",
            subject_label(subject)
        ))
    })?;
    Ok(Some(MigrationCursor {
        exchange_id,
        subject,
        state,
        snapshot: decode_coordinate(snapshot_block, snapshot_hash, subject, "snapshot")?,
        synced_through: decode_coordinate(through_block, through_hash, subject, "synced_through")?,
    }))
}

fn write_cursor_on(
    conn: &Connection,
    bound_exchange: i64,
    cursor: &MigrationCursor,
) -> Result<(), DbError> {
    // THREE loud checks before any write, none of them a default:
    // 1. the row's own exchange must be the one this store was opened for (the
    //    guard: a sink cannot silently adopt a plan built for another exchange);
    // 2. the subject must resolve (an unknown pool id is not a skip);
    // 3. the subject's family row must agree with the row's exchange, so a cursor
    //    is attributed to the exchange its EVIDENCE came from — the write below
    //    persists `cursor.exchange_id`, never the bound id.
    if cursor.exchange_id != bound_exchange {
        return Err(DbError::Decode(format!(
            "{} states exchange {}, but this sink is bound to exchange {bound_exchange}",
            subject_label(cursor.subject),
            cursor.exchange_id
        )));
    }
    match exchange_of_subject(conn, cursor.subject)? {
        None => {
            return Err(DbError::MissingRow(format!(
                "{} has no registry row to migrate",
                subject_label(cursor.subject)
            )));
        }
        Some(actual) if actual != cursor.exchange_id => {
            return Err(DbError::Decode(format!(
                "{} belongs to exchange {actual}, not {}",
                subject_label(cursor.subject),
                cursor.exchange_id
            )));
        }
        Some(_) => {}
    }
    let snapshot_block = cursor
        .snapshot
        .map(|coordinate| encode_block(coordinate.block_number()))
        .transpose()?;
    let snapshot_hash = cursor
        .snapshot
        .map(|coordinate| coordinate.block_hash().to_string());
    let through_block = cursor
        .synced_through
        .map(|coordinate| encode_block(coordinate.block_number()))
        .transpose()?;
    let through_hash = cursor
        .synced_through
        .map(|coordinate| coordinate.block_hash().to_string());
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
         snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT(subject_kind, subject_id) DO UPDATE SET state = excluded.state, \
         snapshot_block = excluded.snapshot_block, snapshot_hash = excluded.snapshot_hash, \
         synced_through_block = excluded.synced_through_block, \
         synced_through_hash = excluded.synced_through_hash",
        params![
            cursor.subject.kind(),
            cursor.subject.id(),
            cursor.exchange_id,
            cursor.state.as_str(),
            snapshot_block,
            snapshot_hash,
            through_block,
            through_hash
        ],
    )?;
    Ok(())
}

/// One exchange identity as the legacy-adoption door resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionExchange {
    pub id: i64,
    pub chain_id: i64,
    pub name: String,
    pub active: bool,
}

/// The v25 durable legacy evidence staging row for one exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedLegacyEvidence {
    pub marker_block: Option<i64>,
    pub marker_hash: Option<String>,
    pub cursor_origin: Option<String>,
    pub scanned_block: Option<i64>,
    pub scanned_hash: Option<String>,
    pub scanned_origin: Option<String>,
    pub cursor_provenance: Option<String>,
    pub source: String,
    pub resolution_state: String,
}

/// The family class a registered subject belongs to for adoption admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionFamily {
    V2,
    V3,
    V4,
    NoPerSubjectStamp,
    Unknown,
}

/// One registered subject's family evidence read for adoption admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionSubject {
    pub kind: crate::discovery_coverage::LegacySubjectKind,
    pub id: i64,
    pub identity: String,
    pub family: AdoptionFamily,
    pub detail_present: bool,
    pub stamp_block: Option<i64>,
    pub stamp_log_index: Option<i64>,
    pub map_rows: i64,
    pub unreadable_reason: Option<String>,
}

/// One stored pool-sync cursor read for adoption admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionCursor {
    pub kind: crate::discovery_coverage::LegacySubjectKind,
    pub id: i64,
    pub state: PoolSyncState,
    pub snapshot: Option<(u64, String)>,
    pub synced_through: Option<(u64, String)>,
}

/// Everything the adoption policy reads for one exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionSnapshot {
    pub exchange: AdoptionExchange,
    pub staged_evidence: Option<StagedLegacyEvidence>,
    pub adoption_state: crate::discovery_coverage::LegacyAdoptionState,
    pub baseline_subjects: Vec<(crate::discovery_coverage::LegacySubjectKind, i64)>,
    pub subjects: Vec<AdoptionSubject>,
    pub cursors: Vec<AdoptionCursor>,
}

/// A preview of the --resnapshot-unresolved disposition, without writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools)]
pub struct ResolutionPreview {
    pub preserved_count: i64,
    pub reset_count: i64,
    pub cleared_staged_evidence: bool,
    pub cleared_baseline: bool,
    pub pending_count: u64,
    pub resnapshot_required_count: u64,
    /// Whether the exchange carries any legacy adoption state at all (staged
    /// evidence, baseline/provenance, invalidation, or a prior resolution).
    pub has_legacy_state: bool,
    /// Whether the exchange is already durably resolved with nothing left to
    /// clear (a rerun is a zero-write idempotent success).
    pub already_resolved: bool,
}

/// A migration-pool-sync refusal caused by legacy adoption state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyAdoptionMigrationRefusal {
    pub exchange: i64,
    pub name: String,
    pub resolution_command: bool,
    pub reason: String,
}

/// Look up an exchange by its chain-qualified name.
///
/// # Errors
///
/// The underlying SQLite failure.
pub fn read_exchange_by_name_on_conn(
    conn: &Connection,
    chain_id: i64,
    name: &str,
) -> Result<Option<AdoptionExchange>, DbError> {
    conn.query_row(
        "SELECT id, chain_id, name, active FROM exchanges WHERE chain_id = ?1 AND name = ?2",
        params![chain_id, name],
        |row| {
            Ok(AdoptionExchange {
                id: row.get(0)?,
                chain_id: row.get(1)?,
                name: row.get(2)?,
                active: row.get::<_, i64>(3)? != 0,
            })
        },
    )
    .optional()
    .map_err(DbError::from)
}

/// Look up an exchange by chain and id.
///
/// # Errors
///
/// The underlying SQLite failure.
pub fn read_exchange_by_id_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<AdoptionExchange>, DbError> {
    conn.query_row(
        "SELECT id, chain_id, name, active FROM exchanges WHERE id = ?1 AND chain_id = ?2",
        params![exchange_id, chain_id],
        |row| {
            Ok(AdoptionExchange {
                id: row.get(0)?,
                chain_id: row.get(1)?,
                name: row.get(2)?,
                active: row.get::<_, i64>(3)? != 0,
            })
        },
    )
    .optional()
    .map_err(DbError::from)
}

/// Read the v25 staged legacy evidence row for an exchange.
///
/// # Errors
///
/// The underlying SQLite failure.
pub fn read_staged_legacy_evidence_on_conn(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Option<StagedLegacyEvidence>, DbError> {
    conn.query_row(
        "SELECT marker_block, marker_hash, cursor_origin, scanned_block, scanned_hash, \
                scanned_origin, cursor_provenance, source, resolution_state \
         FROM legacy_exchange_sync_evidence WHERE exchange_id = ?1",
        params![exchange_id],
        |row| {
            Ok(StagedLegacyEvidence {
                marker_block: row.get(0)?,
                marker_hash: row.get(1)?,
                cursor_origin: row.get(2)?,
                scanned_block: row.get(3)?,
                scanned_hash: row.get(4)?,
                scanned_origin: row.get(5)?,
                cursor_provenance: row.get(6)?,
                source: row.get(7)?,
                resolution_state: row.get(8)?,
            })
        },
    )
    .optional()
    .map_err(DbError::from)
}

/// Read every registered subject's family evidence for adoption admission.
///
/// # Errors
///
/// A decode or SQLite failure.
#[expect(clippy::too_many_lines)]
pub fn read_adoption_subjects_on_conn(
    conn: &Connection,
    exchange_id: i64,
    exchange_name: &str,
) -> Result<Vec<AdoptionSubject>, DbError> {
    use std::collections::HashMap;
    let manifest = crate::species::manifest();
    let mut out = Vec::new();
    let mut pools_by_kind: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    {
        let mut statement = conn
            .prepare("SELECT id, address, kind FROM pools WHERE exchange_id = ?1 ORDER BY id")
            .map_err(DbError::Sqlite)?;
        let rows = statement
            .query_map(params![exchange_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(DbError::Sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(DbError::Sqlite)?;
        for (id, address, kind) in rows {
            pools_by_kind.entry(kind).or_default().push((id, address));
        }
    }
    let mut kinds: Vec<String> = pools_by_kind.keys().cloned().collect();
    kinds.sort();
    for kind in kinds {
        let Some(entries) = pools_by_kind.get(&kind) else {
            continue;
        };
        let species = manifest.get(&kind);
        match species.map(|s| (s.family, s.table.clone())) {
            Some((crate::species::Family::V2, _)) => {
                for (id, address) in entries {
                    out.push(AdoptionSubject {
                        kind: crate::discovery_coverage::LegacySubjectKind::Pool,
                        id: *id,
                        identity: format!("{exchange_name}:{address}"),
                        family: AdoptionFamily::V2,
                        detail_present: true,
                        stamp_block: None,
                        stamp_log_index: None,
                        map_rows: 0,
                        unreadable_reason: None,
                    });
                }
            }
            Some((crate::species::Family::Lfj, _)) => {
                for (id, address) in entries {
                    out.push(AdoptionSubject {
                        kind: crate::discovery_coverage::LegacySubjectKind::Pool,
                        id: *id,
                        identity: format!("{exchange_name}:{address}"),
                        family: AdoptionFamily::NoPerSubjectStamp,
                        detail_present: true,
                        stamp_block: None,
                        stamp_log_index: None,
                        map_rows: 0,
                        unreadable_reason: None,
                    });
                }
            }
            Some((crate::species::Family::V3, table)) => {
                if !table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    for (id, address) in entries {
                        out.push(AdoptionSubject {
                            kind: crate::discovery_coverage::LegacySubjectKind::Pool,
                            id: *id,
                            identity: format!("{exchange_name}:{address}"),
                            family: AdoptionFamily::V3,
                            detail_present: false,
                            stamp_block: None,
                            stamp_log_index: None,
                            map_rows: 0,
                            unreadable_reason: Some(format!("invalid family table {table:?}")),
                        });
                    }
                    continue;
                }
                let sql = format!(
                    "SELECT p.id, t.pool_id IS NOT NULL, t.liquidity_update_block, \
                            t.liquidity_update_log_index, \
                            (SELECT COUNT(*) FROM liquidity_positions lp WHERE lp.pool_id = p.id) \
                     FROM pools p LEFT JOIN \"{table}\" t ON t.pool_id = p.id \
                     WHERE p.exchange_id = ?1 AND p.kind = ?2 ORDER BY p.id"
                );
                let rows = conn
                    .prepare(&sql)
                    .map_err(DbError::Sqlite)?
                    .query_map(params![exchange_id, kind], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)? != 0,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    })
                    .map_err(DbError::Sqlite)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(DbError::Sqlite)?;
                let addresses: HashMap<i64, String> =
                    entries.iter().map(|(id, a)| (*id, a.clone())).collect();
                for (id, detail_present, block, log_index, map_rows) in rows {
                    let address = addresses
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| format!("pool:{id}"));
                    out.push(AdoptionSubject {
                        kind: crate::discovery_coverage::LegacySubjectKind::Pool,
                        id,
                        identity: format!("{exchange_name}:{address}"),
                        family: AdoptionFamily::V3,
                        detail_present,
                        stamp_block: block,
                        stamp_log_index: log_index,
                        map_rows: map_rows.max(0),
                        unreadable_reason: None,
                    });
                }
            }
            Some((crate::species::Family::V4, _)) | None => {
                let reason = species.map_or_else(
                    || format!("unknown species kind {kind:?}"),
                    |_| format!("V4 species {kind:?} is not a pools-row subject"),
                );
                for (id, address) in entries {
                    out.push(AdoptionSubject {
                        kind: crate::discovery_coverage::LegacySubjectKind::Pool,
                        id: *id,
                        identity: format!("{exchange_name}:{address}"),
                        family: AdoptionFamily::Unknown,
                        detail_present: false,
                        stamp_block: None,
                        stamp_log_index: None,
                        map_rows: 0,
                        unreadable_reason: Some(reason.clone()),
                    });
                }
            }
        }
    }
    {
        let mut statement = conn
            .prepare(
                "SELECT mp.id, v.pool_hash, v.managed_pool_id IS NOT NULL, \
                        v.liquidity_update_block, v.liquidity_update_log_index, \
                        (SELECT COUNT(*) FROM managed_pool_liquidity_positions ml \
                         WHERE ml.managed_pool_id = mp.id) \
                 FROM managed_pools mp \
                 JOIN pool_managers pm ON pm.id = mp.manager_id \
                 LEFT JOIN uniswap_v4_pools v ON v.managed_pool_id = mp.id \
                 WHERE pm.exchange_id = ?1 ORDER BY mp.id",
            )
            .map_err(DbError::Sqlite)?;
        let rows = statement
            .query_map(params![exchange_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(DbError::Sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(DbError::Sqlite)?;
        for (id, pool_hash, detail_present, block, log_index, map_rows) in rows {
            let identity = pool_hash.as_ref().map_or_else(
                || format!("{exchange_name}:managed_pool:{id}"),
                |hash| format!("{exchange_name}:{hash}"),
            );
            out.push(AdoptionSubject {
                kind: crate::discovery_coverage::LegacySubjectKind::ManagedPool,
                id,
                identity,
                family: AdoptionFamily::V4,
                detail_present,
                stamp_block: block,
                stamp_log_index: log_index,
                map_rows: map_rows.max(0),
                unreadable_reason: None,
            });
        }
    }
    out.sort_by(|a, b| {
        a.identity
            .cmp(&b.identity)
            .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(out)
}

fn decode_optional_coordinate(
    block: Option<i64>,
    hash: Option<String>,
    label: &str,
) -> Result<Option<(u64, String)>, DbError> {
    match (block, hash) {
        (None, None) => Ok(None),
        (Some(block), Some(hash)) => {
            let block = u64::try_from(block)
                .map_err(|_| DbError::Decode(format!("{label} block {block} is negative")))?;
            Ok(Some((block, hash)))
        }
        _ => Err(DbError::Decode(format!("{label} has a partial coordinate"))),
    }
}

/// Read every stored cursor row of an exchange for adoption admission.
///
/// # Errors
///
/// A decode or SQLite failure.
pub fn read_adoption_cursors_on_conn(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Vec<AdoptionCursor>, DbError> {
    let mut statement = conn
        .prepare(
            "SELECT subject_kind, subject_id, state, snapshot_block, snapshot_hash, \
                    synced_through_block, synced_through_hash \
             FROM pool_sync_cursors WHERE exchange_id = ?1 ORDER BY subject_kind, subject_id",
        )
        .map_err(DbError::Sqlite)?;
    let rows = statement
        .query_map(params![exchange_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })
        .map_err(DbError::Sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(DbError::Sqlite)?;
    let mut out = Vec::with_capacity(rows.len());
    for (kind, id, state, sb, sh, tb, th) in rows {
        let kind = crate::discovery_coverage::LegacySubjectKind::parse(&kind)
            .ok_or_else(|| DbError::Decode(format!("unknown cursor subject kind {kind:?}")))?;
        let state = PoolSyncState::parse(&state)
            .ok_or_else(|| DbError::Decode(format!("unknown cursor state {state:?}")))?;
        let snapshot = decode_optional_coordinate(sb, sh, "snapshot")?;
        let synced_through = decode_optional_coordinate(tb, th, "synced_through")?;
        out.push(AdoptionCursor {
            kind,
            id,
            state,
            snapshot,
            synced_through,
        });
    }
    Ok(out)
}

/// Count post-state pending and `resnapshot_required` subjects for an exchange.
///
/// # Errors
///
/// The underlying SQLite failure.
pub fn registered_subject_state_counts_on_conn(
    conn: &Connection,
    exchange_id: i64,
) -> Result<(u64, u64), DbError> {
    let (pending, resnapshot): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(CASE WHEN c.state IS NULL OR c.state = 'pending' THEN 1 ELSE 0 END), 0), \
                COALESCE(SUM(CASE WHEN c.state = 'resnapshot_required' THEN 1 ELSE 0 END), 0) \
         FROM ( \
             SELECT 'pool' AS subject_kind, p.id AS subject_id FROM pools p WHERE p.exchange_id = ?1 \
             UNION ALL \
             SELECT 'managed_pool', mp.id FROM managed_pools mp \
             JOIN pool_managers pm ON pm.id = mp.manager_id WHERE pm.exchange_id = ?1 \
         ) s \
         LEFT JOIN pool_sync_cursors c \
           ON c.subject_kind = s.subject_kind AND c.subject_id = s.subject_id AND c.exchange_id = ?1",
        params![exchange_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let pending = u64::try_from(pending)
        .map_err(|_| DbError::Decode(format!("negative pending subject count {pending}")))?;
    let resnapshot = u64::try_from(resnapshot).map_err(|_| {
        DbError::Decode(format!(
            "negative resnapshot_required subject count {resnapshot}"
        ))
    })?;
    Ok((pending, resnapshot))
}

/// Load every input the adoption policy needs for one exchange.
///
/// # Errors
///
/// A decode or SQLite failure.
pub fn load_adoption_snapshot_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<AdoptionSnapshot>, DbError> {
    let Some(exchange) = read_exchange_by_id_on_conn(conn, chain_id, exchange_id)? else {
        return Ok(None);
    };
    let staged_evidence = read_staged_legacy_evidence_on_conn(conn, exchange_id)?;
    let adoption_state =
        crate::discovery_coverage::legacy_adoption_state_on_conn(conn, chain_id, exchange_id)?;
    let baseline_subjects =
        crate::discovery_coverage::legacy_baseline_subjects_on_conn(conn, chain_id, exchange_id)?;
    let subjects = read_adoption_subjects_on_conn(conn, exchange_id, &exchange.name)?;
    let cursors = read_adoption_cursors_on_conn(conn, exchange_id)?;
    Ok(Some(AdoptionSnapshot {
        exchange,
        staged_evidence,
        adoption_state,
        baseline_subjects,
        subjects,
        cursors,
    }))
}

/// Apply an admitted adoption plan in the caller's transaction.
///
/// # Errors
///
/// [`DbError`] when a write is refused or fails; the caller's transaction rolls
/// the whole plan back.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per typed adoption write set keeps the atomic call explicit"
)]
pub fn apply_adoption_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    baseline_block: u64,
    baseline_hash: B256,
    source: crate::discovery_coverage::LegacyBaselineSource,
    already_present: bool,
    new_membership: &[(crate::discovery_coverage::LegacySubjectKind, i64)],
    insert_cursors: &[(crate::discovery_coverage::LegacySubjectKind, i64)],
    reseed_cursors: &[(crate::discovery_coverage::LegacySubjectKind, i64)],
    evidence_behind_live: &[(crate::discovery_coverage::LegacySubjectKind, i64)],
) -> Result<(), DbError> {
    if already_present {
        let state =
            crate::discovery_coverage::legacy_adoption_state_on_conn(conn, chain_id, exchange_id)?;
        let Some(baseline) = state.baseline else {
            return Err(DbError::MissingRow(format!(
                "exchange id={exchange_id} has no stored legacy baseline to reconcile"
            )));
        };
        if !baseline.is_valid_stored()
            || baseline.block() != baseline_block
            || baseline.hash() != baseline_hash
        {
            return Err(DbError::Decode(format!(
                "exchange id={exchange_id} legacy baseline diverged from the fenced marker"
            )));
        }
    } else {
        crate::discovery_coverage::record_adopted_baseline_on_conn(
            conn,
            chain_id,
            exchange_id,
            baseline_block,
            baseline_hash,
            source,
            crate::discovery_coverage::CanonicalVerification::Verified,
        )?;
    }
    if !new_membership.is_empty() {
        crate::discovery_coverage::record_legacy_baseline_subjects_on_conn(
            conn,
            chain_id,
            exchange_id,
            new_membership,
        )?;
    }
    let block_column = crate::integer_column::integer_column(baseline_block)?;
    let hash_text = baseline_hash.to_string();
    for (kind, id) in insert_cursors {
        conn.execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES (?1, ?2, ?3, 'catching_up', ?4, ?5, ?4, ?5)",
            params![kind.as_str(), id, exchange_id, block_column, hash_text],
        )?;
    }
    for (kind, id) in reseed_cursors {
        let changed = conn.execute(
            "UPDATE pool_sync_cursors \
             SET state = 'catching_up', snapshot_block = ?4, snapshot_hash = ?5, \
                 synced_through_block = ?4, synced_through_hash = ?5 \
             WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3",
            params![kind.as_str(), id, exchange_id, block_column, hash_text],
        )?;
        if changed == 0 {
            return Err(DbError::MissingRow(format!(
                "cursor {}:{id} of exchange {exchange_id} was not found for reseeding",
                kind.as_str()
            )));
        }
    }
    for (kind, id) in evidence_behind_live {
        conn.execute(
            "DELETE FROM pool_sync_event_receipts \
             WHERE subject_kind = ?1 AND subject_id = ?2",
            params![kind.as_str(), id],
        )?;
        let changed = conn.execute(
            "UPDATE pool_sync_cursors SET state = 'resnapshot_required' \
             WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3 \
               AND state IN ('catching_up', 'ready', 'snapshotting')",
            params![kind.as_str(), id, exchange_id],
        )?;
        if changed == 0 {
            return Err(DbError::MissingRow(format!(
                "live cursor {}:{id} of exchange {exchange_id} was not found for evidence_behind transition",
                kind.as_str()
            )));
        }
    }
    Ok(())
}

/// Preview the --resnapshot-unresolved disposition without writing.
///
/// # Errors
///
/// [`DbError::MissingRow`] for an absent/wrong-chain exchange, or a SQLite/decode
/// failure.
pub fn preview_resnapshot_resolution_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<ResolutionPreview, DbError> {
    let state =
        crate::discovery_coverage::legacy_adoption_state_on_conn(conn, chain_id, exchange_id)?;
    let had_unresolved_staged: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM legacy_exchange_sync_evidence ev \
         WHERE ev.exchange_id = ?1 AND ev.resolution_state = 'unresolved')",
        params![exchange_id],
        |row| row.get::<_, i64>(0),
    )? != 0;
    let has_any_staging: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM legacy_exchange_sync_evidence WHERE exchange_id = ?1)",
        params![exchange_id],
        |row| row.get::<_, i64>(0),
    )? != 0;
    let baseline_present = state.baseline.is_some();
    let invalidated = state.baseline_invalidated();
    let registered: i64 = conn.query_row(
        "SELECT COALESCE((SELECT COUNT(*) FROM pools p WHERE p.exchange_id = ?1), 0) + \
                COALESCE((SELECT COUNT(*) FROM managed_pools mp \
                    JOIN pool_managers pm ON pm.id = mp.manager_id \
                    WHERE pm.exchange_id = ?1), 0)",
        params![exchange_id],
        |row| row.get(0),
    )?;
    let membership_len: i64 = conn.query_row(
        "SELECT COUNT(*) FROM legacy_baseline_subjects WHERE exchange_id = ?1",
        params![exchange_id],
        |row| row.get(0),
    )?;
    let movable: i64 = conn.query_row(
        "SELECT COUNT(*) FROM legacy_baseline_subjects ls \
         JOIN pool_sync_cursors c ON c.subject_kind = ls.subject_kind \
           AND c.subject_id = ls.subject_id AND c.exchange_id = ls.exchange_id \
         WHERE ls.exchange_id = ?1 AND c.state IN ('catching_up', 'ready', 'snapshotting')",
        params![exchange_id],
        |row| row.get(0),
    )?;
    let reset_count = membership_len.max(movable).min(registered);
    let preserved_count = (registered - reset_count).max(0);
    let (current_pending, current_resnapshot) =
        registered_subject_state_counts_on_conn(conn, exchange_id)?;
    let movable_u64 = u64::try_from(movable)
        .map_err(|_| DbError::Decode(format!("negative movable count {movable}")))?;
    let has_clearable_state =
        has_any_staging || baseline_present || membership_len > 0 || invalidated;
    let has_legacy_state = has_clearable_state || state.resolved_by_resnapshot;
    let already_resolved = state.resolved_by_resnapshot && !has_clearable_state;
    Ok(ResolutionPreview {
        preserved_count,
        reset_count,
        cleared_staged_evidence: had_unresolved_staged,
        cleared_baseline: baseline_present,
        pending_count: current_pending,
        resnapshot_required_count: current_resnapshot.saturating_add(movable_u64),
        has_legacy_state,
        already_resolved,
    })
}

/// Apply the --resnapshot-unresolved disposition in the caller's transaction.
///
/// # Errors
///
/// [`DbError::MissingRow`] for an absent/wrong-chain exchange, or a SQLite failure.
pub fn apply_resnapshot_resolution_on_conn(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<(crate::discovery_coverage::LegacyResolutionCounts, u64, u64), DbError> {
    let counts = crate::discovery_coverage::record_resnapshot_resolution_on_conn(
        conn,
        chain_id,
        exchange_id,
    )?;
    let (pending_count, resnapshot_required_count) =
        registered_subject_state_counts_on_conn(conn, exchange_id)?;
    Ok((counts, pending_count, resnapshot_required_count))
}

impl PoolSyncMigrationStore<'_> {
    /// The typed migration-pool-sync refusal when this exchange carries any
    /// legacy adoption staging, baseline, provenance, invalidation, or
    /// resolution state (ADR-119 W5).
    ///
    /// # Errors
    ///
    /// The underlying SQLite failure.
    pub fn legacy_adoption_refusal(
        &self,
    ) -> Result<Option<LegacyAdoptionMigrationRefusal>, DbError> {
        let conn = self.db.read_connection();
        let exchange_row: Option<(String, i64)> = conn
            .query_row(
                "SELECT name, chain_id FROM exchanges WHERE id = ?1",
                params![self.exchange_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((name, _chain_id)) = exchange_row else {
            return Ok(None);
        };
        let has_staging: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM legacy_exchange_sync_evidence WHERE exchange_id = ?1)",
            params![self.exchange_id],
            |row| row.get::<_, i64>(0),
        )? != 0;
        let has_membership: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM legacy_baseline_subjects WHERE exchange_id = ?1)",
            params![self.exchange_id],
            |row| row.get::<_, i64>(0),
        )? != 0;
        let discovery_row: Option<(Option<i64>, i64, i64)> = conn
            .query_row(
                "SELECT legacy_adopted_block, legacy_baseline_invalidated, resolved_by_resnapshot \
                 FROM exchange_discovery_state WHERE exchange_id = ?1",
                params![self.exchange_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (baseline_present, invalidated, resolved) = discovery_row
            .map_or((false, false, false), |(block, invalidated, resolved)| {
                (block.is_some(), invalidated != 0, resolved != 0)
            });
        if !(has_staging || has_membership || baseline_present || invalidated || resolved) {
            return Ok(None);
        }
        let resolution_command = baseline_present || has_membership || invalidated || resolved;
        let reason = if resolution_command {
            format!(
                "exchange {} ({name}) carries legacy adoption {} state; run 'degenbot pool adopt-legacy --resnapshot-unresolved' (or 'degenbot pool adopt-legacy' for unadopted staged evidence) with zero cursors written here",
                self.exchange_id,
                if invalidated {
                    "invalidated baseline"
                } else if baseline_present {
                    "baseline/provenance"
                } else if resolved {
                    "resolved"
                } else {
                    "provenance"
                }
            )
        } else {
            format!(
                "exchange {} ({name}) carries unadopted legacy adoption staging evidence; run 'degenbot pool adopt-legacy' or 'degenbot pool adopt-legacy --resnapshot-unresolved' with zero cursors written here",
                self.exchange_id
            )
        };
        Ok(Some(LegacyAdoptionMigrationRefusal {
            exchange: self.exchange_id,
            name,
            resolution_command,
            reason,
        }))
    }
}
