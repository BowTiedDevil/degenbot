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
//! coordinates, which classifies as `Discovered` and keeps the pool in the work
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
                // yields NULL state/coordinates and classifies as `Discovered`.
                //
                // The exchange is taken from the SUBJECT side (`pm.exchange_id` /
                // `p.exchange_id`), which is a stored column — never invented, and
                // the only source available for a subject with no cursor row.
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
    crate::integer_column::integer_column(block).map_err(|range| DbError::IntegerColumn(range))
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
