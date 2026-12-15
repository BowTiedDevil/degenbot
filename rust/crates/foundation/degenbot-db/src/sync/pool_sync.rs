//! The family-neutral managed-pool sync store (ADR-119, epic ITMPEG): one
//! durable cursor row per managed pool, keyed by the pool identity its own
//! family already uses ([`PoolSubject`] — a `pools` row for the V2/V3 families,
//! a `managed_pools` row for V4).
//!
//! Two coordinates per pool, kept separate by construction and never
//! overloaded onto a family table's last-liquidity-event stamp (ADR-119 D3):
//! the snapshot coordinate states where the pool's committed state was read,
//! and the synced-through coordinate is coverage evidence — every event at
//! or before it has been applied or proven absent. A snapshot commit sets
//! both to the batch pin (state read at block H already includes every
//! event in blocks `<= H`); catch-up then advances synced-through alone,
//! including for pools no event touched.
//!
//! This module owns storage only. The coordinator owns the transitions
//! (ADR-119 D1): these doors refuse a transition the state machine does not
//! admit, so an adapter cannot move a pool on its own authority even by
//! accident. Every multi-subject door is one transaction: a failed subject
//! rolls the whole batch back, which is what makes a crashed batch leave
//! no new cursor evidence behind (ADR-119 D9).

use std::collections::{BTreeSet, HashSet};

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;

use crate::error::DbError;
use crate::sync::pool_continuous::PoolSubject;

/// The relation's DDL: the schema head's copy and the v17 migration step's
/// copy are one source (this constant), so a fresh file and an upgraded
/// file cannot state different tables.
pub const POOL_SYNC_DDL: &str = "\
CREATE TABLE IF NOT EXISTS pool_sync_cursors (\n\
\tsubject_kind TEXT NOT NULL CHECK (subject_kind IN ('pool', 'managed_pool')),\n\
\tsubject_id INTEGER NOT NULL,\n\
\texchange_id INTEGER NOT NULL,\n\
\tstate TEXT NOT NULL CHECK (state IN ('discovered', 'snapshotting', 'catching_up', 'ready', 'resnapshot_required')),\n\
\tsnapshot_block INTEGER,\n\
\tsnapshot_hash VARCHAR(66),\n\
\tsynced_through_block INTEGER,\n\
\tsynced_through_hash VARCHAR(66),\n\
\tPRIMARY KEY (subject_kind, subject_id),\n\
\tFOREIGN KEY(exchange_id) REFERENCES exchanges (id),\n\
\tCHECK ((snapshot_block IS NULL) = (snapshot_hash IS NULL)),\n\
\tCHECK ((synced_through_block IS NULL) = (synced_through_hash IS NULL)),\n\
\tCHECK (snapshot_block IS NULL OR snapshot_block >= 0),\n\
\tCHECK (synced_through_block IS NULL OR synced_through_block >= 0),\n\
\tCHECK (snapshot_hash IS NULL OR (substr(snapshot_hash, 1, 2) = '0x' AND length(snapshot_hash) = 66)),\n\
\tCHECK (synced_through_hash IS NULL OR (substr(synced_through_hash, 1, 2) = '0x' AND length(synced_through_hash) = 66))\n\
);\n\
CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_state ON pool_sync_cursors (exchange_id, state, subject_kind, subject_id);\n\
CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_coverage ON pool_sync_cursors (exchange_id, synced_through_block, subject_kind, subject_id);\n\
CREATE TABLE IF NOT EXISTS pool_sync_event_receipts (\n\
\texchange_id INTEGER NOT NULL,\n\
\tsubject_kind TEXT NOT NULL CHECK (subject_kind IN ('pool', 'managed_pool')),\n\
\tsubject_id INTEGER NOT NULL,\n\
\tblock_number INTEGER NOT NULL,\n\
\tlog_index INTEGER NOT NULL,\n\
\tPRIMARY KEY (subject_kind, subject_id, block_number, log_index),\n\
\tFOREIGN KEY(exchange_id) REFERENCES exchanges (id),\n\
\tCHECK (block_number >= 0 AND log_index >= 0)\n\
);\n\
CREATE INDEX IF NOT EXISTS ix_pool_sync_event_receipts_exchange ON pool_sync_event_receipts (exchange_id, subject_kind, subject_id, block_number, log_index);\n\
";

/// Apply the v17 step inside the caller's transaction: create the relation
/// and indexes, then register every pool the registry already holds as
/// `Discovered` with no coordinates. A legacy pool carries no per-pool
/// cursor evidence yet (ADR-119: legacy fixed-pin rows are a migration,
/// not an assumption), so classification beyond `Discovered` is the later
/// migration card's explicit work — this step invents none.
///
/// # Errors
///
/// The step's `SQLite` failure; the caller rolls the step's transaction
/// back and states this in its failure context.
pub(crate) fn apply_pool_sync_step(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(POOL_SYNC_DDL)?;
    conn.execute_batch(
        "INSERT OR IGNORE INTO pool_sync_cursors \
         (subject_kind, subject_id, exchange_id, state) \
         SELECT 'pool', p.id, p.exchange_id, 'discovered' FROM pools p;",
    )?;
    conn.execute_batch(
        "INSERT OR IGNORE INTO pool_sync_cursors \
         (subject_kind, subject_id, exchange_id, state) \
         SELECT 'managed_pool', m.id, pm.exchange_id, 'discovered' \
         FROM managed_pools m JOIN pool_managers pm ON pm.id = m.manager_id;",
    )?;
    Ok(())
}

/// One pool's sync state (ADR-119 D1). The coordinator is the only owner
/// of transitions between these states; the store refuses any other edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PoolSyncState {
    /// Identity known; no snapshot committed. Pending.
    Discovered,
    /// A bounded batch containing this pool is being read at one fresh
    /// pin; nothing from the batch is visible until the atomic commit.
    Snapshotting,
    /// Snapshot committed; event coverage is being advanced toward the
    /// current target.
    CatchingUp,
    /// Snapshot committed and coverage reaches the current target.
    Ready,
    /// Committed evidence is no longer usable; the pool needs a fresh
    /// snapshot before it can be `Ready` again.
    ResnapshotRequired,
}

impl PoolSyncState {
    /// Every sync state, in lifecycle order.
    pub const ALL: &'static [Self] = &[
        Self::Discovered,
        Self::Snapshotting,
        Self::CatchingUp,
        Self::Ready,
        Self::ResnapshotRequired,
    ];

    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Snapshotting => "snapshotting",
            Self::CatchingUp => "catching_up",
            Self::Ready => "ready",
            Self::ResnapshotRequired => "resnapshot_required",
        }
    }

    /// The inverse of [`Self::as_str`]; `None` for a spelling the schema
    /// refuses.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|state| state.as_str() == text)
    }
}

impl std::fmt::Display for PoolSyncState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One canonical `(block_number, block_hash)` coordinate: a snapshot pin
/// or a synced-through coverage position (ADR-119 D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockCoordinate {
    block_number: u64,
    block_hash: B256,
}

impl BlockCoordinate {
    /// The coordinate stating `block_hash` is canonical at `block_number`.
    #[must_use]
    pub const fn new(block_number: u64, block_hash: B256) -> Self {
        Self {
            block_number,
            block_hash,
        }
    }

    /// The block number.
    #[must_use]
    pub const fn block_number(self) -> u64 {
        self.block_number
    }

    /// The block hash observed when this coordinate was set.
    #[must_use]
    pub const fn block_hash(self) -> B256 {
        self.block_hash
    }

    /// Whether this coordinate reaches the target HEIGHT: at or past
    /// `target.block_number`. A target is a height goal, not a pin, so its
    /// hash is not compared — a provisional/synthetic target hash cannot turn
    /// equality at the target block into inequality. Hash evidence stays on
    /// coordinate equality (`PartialEq` compares hashes) and on pin/conflict
    /// checks, never on target reach.
    #[must_use]
    pub const fn reaches(self, target: Self) -> bool {
        self.block_number >= target.block_number
    }
}

impl std::fmt::Display for BlockCoordinate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.block_number, self.block_hash)
    }
}

/// One managed pool's durable sync cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSyncCursor {
    subject: PoolSubject,
    exchange_id: i64,
    state: PoolSyncState,
    snapshot: Option<BlockCoordinate>,
    synced_through: Option<BlockCoordinate>,
}

impl PoolSyncCursor {
    /// The pool this cursor belongs to.
    #[must_use]
    pub const fn subject(&self) -> PoolSubject {
        self.subject
    }

    /// The `exchanges.id` the pool belongs to.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The pool's sync state.
    #[must_use]
    pub const fn state(&self) -> PoolSyncState {
        self.state
    }

    /// Where the pool's committed state was read, when a snapshot has
    /// committed.
    #[must_use]
    pub const fn snapshot(&self) -> Option<BlockCoordinate> {
        self.snapshot
    }

    /// The coverage position: every event at or before it has been
    /// applied or proven absent, when catch-up has stated one.
    #[must_use]
    pub const fn synced_through(&self) -> Option<BlockCoordinate> {
        self.synced_through
    }
}

/// The derived sync report for one exchange (ADR-119 D8): counts and
/// minimum coverage read from the per-pool rows on every call. No
/// exchange-wide stamp is ever written, so this derivation cannot drift
/// from the cursors it summarizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSyncReport {
    exchange_id: i64,
    total: u64,
    discovered: u64,
    snapshotting: u64,
    catching_up: u64,
    ready: u64,
    resnapshot_required: u64,
    min_synced_through: Option<BlockCoordinate>,
}

impl PoolSyncReport {
    /// The `exchanges.id` this report summarizes.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// Every managed pool registered for the exchange.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.total
    }

    /// Pools with no snapshot committed (`Discovered`).
    #[must_use]
    pub const fn discovered(&self) -> u64 {
        self.discovered
    }

    /// Pools inside an in-flight snapshot batch (`Snapshotting`).
    #[must_use]
    pub const fn snapshotting(&self) -> u64 {
        self.snapshotting
    }

    /// Pools committed but not yet caught up to the current target
    /// (`CatchingUp`).
    #[must_use]
    pub const fn catching_up(&self) -> u64 {
        self.catching_up
    }

    /// Pools snapshot-committed at the current target (`Ready`).
    #[must_use]
    pub const fn ready(&self) -> u64 {
        self.ready
    }

    /// Pools whose committed evidence is no longer usable
    /// (`ResnapshotRequired`).
    #[must_use]
    pub const fn resnapshot_required(&self) -> u64 {
        self.resnapshot_required
    }

    /// Pools that still block completeness: every registered pool that
    /// is not `Ready`.
    #[must_use]
    pub const fn pending_count(&self) -> u64 {
        self.total - self.ready
    }

    /// The smallest synced-through coordinate over the exchange, or
    /// `None` when any pool states no coverage yet (or the exchange
    /// registers no pool): unknown coverage is never reported as a
    /// number.
    #[must_use]
    pub const fn min_synced_through(&self) -> Option<BlockCoordinate> {
        self.min_synced_through
    }

    /// Whether the exchange is complete for `target`'s height (ADR-119 D8):
    /// no pending pool remains and the minimum coverage reaches the target
    /// height. The target's hash is not part of the completeness claim.
    #[must_use]
    pub fn is_complete_for(&self, target: BlockCoordinate) -> bool {
        self.pending_count() == 0
            && self
                .min_synced_through
                .is_some_and(|minimum| minimum.reaches(target))
    }
}

/// Why a pool-sync door refused. Every refusal names the subject it
/// refused, and every multi-subject refusal leaves the caller's
/// transaction to roll the whole batch back.
#[derive(Debug, Error)]
pub enum PoolSyncError {
    /// The underlying `SQLite` failure.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The underlying substrate failure.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The named pool does not exist in its family's table.
    #[error("unknown pool subject {subject}")]
    UnknownSubject {
        /// The subject, rendered as `kind:id`.
        subject: String,
    },
    /// The pool exists but belongs to another exchange.
    #[error("pool subject {subject} belongs to exchange {actual_exchange_id}, not {exchange_id}")]
    WrongExchange {
        /// The subject, rendered as `kind:id`.
        subject: String,
        /// The exchange the caller named.
        exchange_id: i64,
        /// The exchange the pool actually belongs to.
        actual_exchange_id: i64,
    },
    /// The pool exists but no sync cursor row registers it yet.
    #[error("pool subject {subject} has no sync cursor")]
    CursorMissing {
        /// The subject, rendered as `kind:id`.
        subject: String,
    },
    /// The state machine does not admit this edge for the pool.
    #[error("pool subject {subject} in state {from} cannot become {to}")]
    IllegalTransition {
        /// The subject, rendered as `kind:id`.
        subject: String,
        /// The state the stored row is in.
        from: PoolSyncState,
        /// The state the refused door would have moved it to.
        to: &'static str,
    },
    /// A batch door was handed no subjects.
    #[error("pool sync batch names no subjects")]
    EmptyBatch,
    /// A bounded selection was handed a zero limit.
    #[error("pool sync batch selection limit is zero")]
    ZeroLimit,
    /// Coverage was offered a coordinate behind the stored one.
    #[error("pool subject {subject} coverage at {current} cannot regress to {attempted}")]
    CoverageRegression {
        /// The subject, rendered as `kind:id`.
        subject: String,
        /// The stored synced-through coordinate.
        current: BlockCoordinate,
        /// The refused coordinate.
        attempted: BlockCoordinate,
    },
    /// Coverage was offered the stored block with a different hash: the
    /// stored evidence and the offered evidence disagree about that
    /// block, so neither may silently overwrite the other.
    #[error(
        "pool subject {subject} coverage conflict at block {block}: stored {current}, offered {attempted}"
    )]
    CoverageConflict {
        /// The subject, rendered as `kind:id`.
        subject: String,
        /// The block both coordinates name.
        block: u64,
        /// The stored synced-through coordinate.
        current: BlockCoordinate,
        /// The refused coordinate.
        attempted: BlockCoordinate,
    },
    /// A stored row is partial in a way a write door cannot advance: it
    /// states a state that requires coordinates it does not hold.
    #[error("pool subject {subject} cursor is inconsistent: {detail}")]
    InconsistentCursor {
        /// The subject, rendered as `kind:id`.
        subject: String,
        /// What the row fails to state.
        detail: String,
    },
    /// A stored value does not decode under the schema's own rules.
    #[error("pool sync decode error: {0}")]
    Decode(String),
}

fn subject_label(subject: PoolSubject) -> String {
    match subject {
        PoolSubject::Pool { id } => format!("pool:{id}"),
        PoolSubject::ManagedPool { id } => format!("managed_pool:{id}"),
    }
}

fn subject_kind(subject: PoolSubject) -> &'static str {
    match subject {
        PoolSubject::Pool { .. } => "pool",
        PoolSubject::ManagedPool { .. } => "managed_pool",
    }
}

fn decode_subject(kind: &str, id: i64) -> Result<PoolSubject, PoolSyncError> {
    match kind {
        "pool" => Ok(PoolSubject::Pool { id }),
        "managed_pool" => Ok(PoolSubject::ManagedPool { id }),
        other => Err(PoolSyncError::Decode(format!(
            "unknown pool sync subject kind {other:?}"
        ))),
    }
}

fn encode_block(block: u64) -> Result<i64, PoolSyncError> {
    crate::integer_column::integer_column(block)
        .map_err(|range| PoolSyncError::Db(DbError::IntegerColumn(range)))
}

fn decode_coordinate(
    block: Option<i64>,
    hash: Option<String>,
    subject: PoolSubject,
    field: &str,
) -> Result<Option<BlockCoordinate>, PoolSyncError> {
    match (block, hash) {
        (None, None) => Ok(None),
        (Some(block), Some(hash)) => {
            let block_number = u64::try_from(block).map_err(|_| {
                PoolSyncError::Decode(format!(
                    "{field} block {block} for {label} is not a block number",
                    label = subject_label(subject)
                ))
            })?;
            let block_hash = hash.parse::<B256>().map_err(|_| {
                PoolSyncError::Decode(format!(
                    "{field} hash {hash:?} for {label} is not a block hash",
                    label = subject_label(subject)
                ))
            })?;
            Ok(Some(BlockCoordinate::new(block_number, block_hash)))
        }
        _ => Err(PoolSyncError::InconsistentCursor {
            subject: subject_label(subject),
            detail: format!("{field} states only one of block and hash"),
        }),
    }
}

type StoredCursor = (
    String,
    i64,
    i64,
    String,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

fn decode_cursor(row: StoredCursor) -> Result<PoolSyncCursor, PoolSyncError> {
    let (kind, subject_id, exchange_id, state, snap_block, snap_hash, sync_block, sync_hash) = row;
    let subject = decode_subject(&kind, subject_id)?;
    let state = PoolSyncState::parse(&state).ok_or_else(|| {
        PoolSyncError::Decode(format!(
            "unknown pool sync state {state:?} for {}",
            subject_label(subject)
        ))
    })?;
    Ok(PoolSyncCursor {
        subject,
        exchange_id,
        state,
        snapshot: decode_coordinate(snap_block, snap_hash, subject, "snapshot")?,
        synced_through: decode_coordinate(sync_block, sync_hash, subject, "synced_through")?,
    })
}

const SELECT_CURSOR: &str = "SELECT subject_kind, subject_id, exchange_id, state, \
    snapshot_block, snapshot_hash, synced_through_block, synced_through_hash \
    FROM pool_sync_cursors";

/// The exchange a subject actually belongs to, read from its family's own
/// table — never from the cursor row, which is the claim being checked.
fn actual_exchange_on(
    conn: &Connection,
    subject: PoolSubject,
) -> Result<Option<i64>, PoolSyncError> {
    let exchange_id = match subject {
        PoolSubject::Pool { id } => conn
            .query_row(
                "SELECT exchange_id FROM pools WHERE id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?,
        PoolSubject::ManagedPool { id } => conn
            .query_row(
                "SELECT pm.exchange_id FROM managed_pools m \
                 JOIN pool_managers pm ON pm.id = m.manager_id WHERE m.id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?,
    };
    Ok(exchange_id)
}

fn validate_subject_on(
    conn: &Connection,
    exchange_id: i64,
    subject: PoolSubject,
) -> Result<(), PoolSyncError> {
    match actual_exchange_on(conn, subject)? {
        None => Err(PoolSyncError::UnknownSubject {
            subject: subject_label(subject),
        }),
        Some(actual) if actual != exchange_id => Err(PoolSyncError::WrongExchange {
            subject: subject_label(subject),
            exchange_id,
            actual_exchange_id: actual,
        }),
        Some(_) => Ok(()),
    }
}

fn dedupe(subjects: &[PoolSubject]) -> Vec<PoolSubject> {
    subjects
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn read_cursor_on(
    conn: &Connection,
    subject: PoolSubject,
) -> Result<Option<PoolSyncCursor>, PoolSyncError> {
    let sql = format!("{SELECT_CURSOR} WHERE subject_kind = ?1 AND subject_id = ?2");
    let row = conn
        .query_row(
            sql.as_str(),
            params![subject_kind(subject), subject.id()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()?;
    row.map(decode_cursor).transpose()
}

fn require_cursor_on(
    conn: &Connection,
    exchange_id: i64,
    subject: PoolSubject,
) -> Result<PoolSyncCursor, PoolSyncError> {
    validate_subject_on(conn, exchange_id, subject)?;
    read_cursor_on(conn, subject)?.ok_or_else(|| PoolSyncError::CursorMissing {
        subject: subject_label(subject),
    })
}

/// Register subjects as `Discovered` for `exchange_id`, returning how
/// many rows were newly inserted. Registration is idempotent: a subject
/// that already carries a cursor keeps it untouched, so a duplicate
/// discovery delivery changes no state.
///
/// Runs on the caller's connection (the door's transaction owns
/// atomicity): every subject is validated against its family's table
/// before any row is written.
///
/// # Errors
///
/// [`PoolSyncError::UnknownSubject`] / [`PoolSyncError::WrongExchange`]
/// for a subject the exchange does not own, and the underlying SQLite
/// failure.
pub(crate) fn register_on(
    conn: &Connection,
    exchange_id: i64,
    subjects: &[PoolSubject],
) -> Result<u64, PoolSyncError> {
    let subjects = dedupe(subjects);
    for subject in &subjects {
        validate_subject_on(conn, exchange_id, *subject)?;
    }
    let mut inserted = 0u64;
    for subject in &subjects {
        let changed = conn.execute(
            "INSERT OR IGNORE INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
             VALUES (?1, ?2, ?3, 'discovered')",
            params![subject_kind(*subject), subject.id(), exchange_id],
        )?;
        inserted += u64::try_from(changed).unwrap_or(0);
    }
    Ok(inserted)
}

/// Read one pool's cursor, or `None` when no row registers it.
///
/// # Errors
///
/// [`PoolSyncError::Decode`] / [`PoolSyncError::InconsistentCursor`] when
/// the stored row does not decode under the schema's rules, and the
/// underlying SQLite failure.
pub(crate) fn cursor_on(
    conn: &Connection,
    subject: PoolSubject,
) -> Result<Option<PoolSyncCursor>, PoolSyncError> {
    read_cursor_on(conn, subject)
}

/// Move a batch from `Discovered` / `ResnapshotRequired` into
/// `Snapshotting`, returning how many pools moved. The whole batch is
/// validated before any row moves, so a refused pool leaves every
/// subject in the batch untouched.
///
/// # Errors
///
/// The refused subject's [`PoolSyncError`]: unknown, wrong-exchange,
/// unregistered, or in a state the edge does not admit.
pub(crate) fn begin_snapshot_on(
    conn: &Connection,
    exchange_id: i64,
    subjects: &[PoolSubject],
) -> Result<u64, PoolSyncError> {
    let subjects = dedupe(subjects);
    if subjects.is_empty() {
        return Err(PoolSyncError::EmptyBatch);
    }
    for subject in &subjects {
        let cursor = require_cursor_on(conn, exchange_id, *subject)?;
        if !matches!(
            cursor.state,
            PoolSyncState::Discovered | PoolSyncState::ResnapshotRequired
        ) {
            return Err(PoolSyncError::IllegalTransition {
                subject: subject_label(*subject),
                from: cursor.state,
                to: "snapshotting",
            });
        }
    }
    let mut moved = 0u64;
    for subject in &subjects {
        let changed = conn.execute(
            "UPDATE pool_sync_cursors SET state = 'snapshotting' \
             WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3 \
             AND state IN ('discovered', 'resnapshot_required')",
            params![subject_kind(*subject), subject.id(), exchange_id],
        )?;
        moved += u64::try_from(changed).unwrap_or(0);
    }
    Ok(moved)
}

/// Commit one snapshot batch at `pin`: every subject's snapshot and
/// synced-through coordinates become `pin` and its state becomes
/// `CatchingUp` (ADR-119 D3: state read at the pin already includes
/// every event at or before it). Re-committing the identical batch at
/// the identical pin is an idempotent no-op (duplicate delivery), so a
/// retried commit after a crash between commit and acknowledgement
/// converges on the same rows.
///
/// Every subject is validated before any row is written; the caller's
/// transaction makes the batch atomic.
///
/// # Errors
///
/// The refused subject's [`PoolSyncError`]: unknown, wrong-exchange,
/// unregistered, or not `Snapshotting` (and not the identical
/// already-committed batch).
pub(crate) fn commit_snapshot_on(
    conn: &Connection,
    exchange_id: i64,
    pin: BlockCoordinate,
    subjects: &[PoolSubject],
) -> Result<u64, PoolSyncError> {
    let subjects = dedupe(subjects);
    if subjects.is_empty() {
        return Err(PoolSyncError::EmptyBatch);
    }
    let mut pending: Vec<PoolSubject> = Vec::new();
    for subject in &subjects {
        let cursor = require_cursor_on(conn, exchange_id, *subject)?;
        match cursor.state {
            PoolSyncState::Snapshotting => pending.push(*subject),
            PoolSyncState::CatchingUp | PoolSyncState::Ready
                if cursor.snapshot == Some(pin) && cursor.synced_through == Some(pin) =>
            {
                // Duplicate delivery of the identical commit: already
                // stated, changes nothing.
            }
            other => {
                return Err(PoolSyncError::IllegalTransition {
                    subject: subject_label(*subject),
                    from: other,
                    to: "catching_up",
                });
            }
        }
    }
    let block = encode_block(pin.block_number)?;
    let hash = pin.block_hash.to_string();
    let mut committed = 0u64;
    for subject in &pending {
        let changed = conn.execute(
            "UPDATE pool_sync_cursors \
             SET state = 'catching_up', snapshot_block = ?1, snapshot_hash = ?2, \
                 synced_through_block = ?1, synced_through_hash = ?2 \
             WHERE subject_kind = ?3 AND subject_id = ?4 AND exchange_id = ?5 \
             AND state = 'snapshotting'",
            params![
                block,
                hash,
                subject_kind(*subject),
                subject.id(),
                exchange_id
            ],
        )?;
        committed += u64::try_from(changed).unwrap_or(0);
        // EVERY receipt for a committed subject goes, at every height — not
        // only the ones at or below the pin. A resnapshot may legitimately
        // land at a LOWER canonical height than the previous one (the reorg
        // moved the branch down), and a surviving above-pin receipt would
        // then make the coordinator skip a genuine canonical event at that
        // position as a duplicate (B2-C2). Full invalidation is what makes a
        // lower pin safe, so a lower pin is allowed rather than refused:
        // refusing would force an administrative reset for exactly the state
        // ADR-119 D7/D9 routes through a resnapshot.
        conn.execute(
            "DELETE FROM pool_sync_event_receipts \
             WHERE subject_kind = ?1 AND subject_id = ?2",
            params![subject_kind(*subject), subject.id()],
        )?;
    }
    Ok(committed)
}

/// Advance synced-through coverage for a batch to `through`, returning
/// how many pools actually moved. This is the no-event doorway too: a
/// pool the shared scan touched not at all is advanced by this call
/// alone, and its last-event stamp does not move (ADR-119 D3). A pool
/// whose coverage reaches `target` becomes `Ready`; otherwise it stays
/// (or returns to) `CatchingUp`. Re-delivering the stored coordinate is
/// an idempotent no-op.
///
/// # Errors
///
/// The refused subject's [`PoolSyncError`]: unknown, wrong-exchange,
/// unregistered, not yet snapshot-committed, an inconsistent partial
/// row, a coverage regression, or a same-block hash conflict.
/// The moving outcome of one coverage cursor, or `None` when the cursor is
/// already at the desired state and coordinate. Shared by the per-subject and
/// bulk doors so both preserve the same validation and error vocabulary.
fn classify_advance_cursor(
    cursor: &PoolSyncCursor,
    through: BlockCoordinate,
    to: PoolSyncState,
) -> Result<Option<bool>, PoolSyncError> {
    let subject = cursor.subject;
    if !matches!(
        cursor.state,
        PoolSyncState::CatchingUp | PoolSyncState::Ready
    ) {
        return Err(PoolSyncError::IllegalTransition {
            subject: subject_label(subject),
            from: cursor.state,
            to: "advance_coverage",
        });
    }
    let Some(current) = cursor.synced_through else {
        return Err(PoolSyncError::InconsistentCursor {
            subject: subject_label(subject),
            detail: format!("state {} states no synced_through coordinate", cursor.state),
        });
    };
    if through == current {
        // Same coordinate: the coordinate write is redundant, but the
        // readiness judgment is not — record the move only when the state
        // actually changes.
        return Ok((cursor.state != to).then_some(false));
    }
    if through.block_number == current.block_number {
        return Err(PoolSyncError::CoverageConflict {
            subject: subject_label(subject),
            block: through.block_number,
            current,
            attempted: through,
        });
    }
    if through < current {
        return Err(PoolSyncError::CoverageRegression {
            subject: subject_label(subject),
            current,
            attempted: through,
        });
    }
    if cursor.snapshot.is_none() {
        return Err(PoolSyncError::InconsistentCursor {
            subject: subject_label(subject),
            detail: format!("state {} states no snapshot coordinate", cursor.state),
        });
    }
    Ok(Some(true))
}

/// A bulk path for a live exchange cohort: when `subjects` is exactly the
/// exchange's live (`catching_up` / `ready`) set, one set-based validation and
/// one UPDATE advance the whole cohort in a statement count independent of its
/// cardinality. Any other requested set returns `None` for the caller to run
/// the exact per-subject validation path.
#[expect(clippy::too_many_lines)]
fn try_advance_all_live_coverage(
    conn: &Connection,
    exchange_id: i64,
    subjects: &[PoolSubject],
    through: BlockCoordinate,
    to: PoolSyncState,
) -> Result<Option<u64>, PoolSyncError> {
    let requested = dedupe(subjects);
    if requested.is_empty() {
        return Ok(None);
    }
    // Prove the requested set is exactly the exchange's complete live cohort
    // by comparing ordered IDs per subject kind against one ordered live-ID
    // scan per kind. A count-and-sum fingerprint is not set equality: a
    // duplicate plus an equal-sum omission can preserve both aggregates while
    // leaving an unknown subject unseen. Any mismatch falls back to the exact
    // per-subject path.
    let requested_pools: Vec<i64> = requested
        .iter()
        .filter_map(|subject| match *subject {
            PoolSubject::Pool { id } => Some(id),
            PoolSubject::ManagedPool { .. } => None,
        })
        .collect();
    let requested_managed: Vec<i64> = requested
        .iter()
        .filter_map(|subject| match *subject {
            PoolSubject::ManagedPool { id } => Some(id),
            PoolSubject::Pool { .. } => None,
        })
        .collect();
    let live_ids = |kind: &str| -> Result<Vec<i64>, PoolSyncError> {
        let mut statement = conn.prepare(
            "SELECT subject_id FROM pool_sync_cursors \
             WHERE exchange_id = ?1 AND state IN ('catching_up', 'ready') \
               AND subject_kind = ?2 \
             ORDER BY subject_id",
        )?;
        let rows = statement
            .query_map(params![exchange_id, kind], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    };
    let live_pools = live_ids("pool")?;
    let live_managed = live_ids("managed_pool")?;
    if requested_pools != live_pools || requested_managed != live_managed {
        return Ok(None);
    }
    let live_pool_count = crate::integer_column::integer_column(live_pools.len())
        .map_err(|range| PoolSyncError::Db(DbError::IntegerColumn(range)))?;
    let live_managed_count = crate::integer_column::integer_column(live_managed.len())
        .map_err(|range| PoolSyncError::Db(DbError::IntegerColumn(range)))?;
    // Healthy live-path probes. Each is an index-friendly existence check;
    // any hit falls through to the exact ordered validation query below so the
    // typed error and subject precedence match the per-subject door.
    let mut validation_needed = false;
    if live_pool_count > 0 {
        let owned: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors c \
             JOIN pools p ON p.id = c.subject_id \
             WHERE c.exchange_id = ?1 AND c.state IN ('catching_up', 'ready') \
               AND c.subject_kind = 'pool' AND p.exchange_id = ?1",
            params![exchange_id],
            |row| row.get(0),
        )?;
        if owned != live_pool_count {
            validation_needed = true;
        }
    }
    if live_managed_count > 0 {
        let owned: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors c \
             JOIN managed_pools m ON m.id = c.subject_id \
             JOIN pool_managers pm ON pm.id = m.manager_id \
             WHERE c.exchange_id = ?1 AND c.state IN ('catching_up', 'ready') \
               AND c.subject_kind = 'managed_pool' AND pm.exchange_id = ?1",
            params![exchange_id],
            |row| row.get(0),
        )?;
        if owned != live_managed_count {
            validation_needed = true;
        }
    }
    let block = encode_block(through.block_number)?;
    let hash = through.block_hash.to_string();
    let probe = |predicate: &str, args: &[&dyn rusqlite::ToSql]| -> Result<bool, PoolSyncError> {
        let sql = format!(
            "SELECT 1 FROM pool_sync_cursors \
             WHERE exchange_id = ?1 AND state IN ('catching_up', 'ready') \
               AND ({predicate}) LIMIT 1"
        );
        Ok(conn
            .query_row(sql.as_str(), args, |_row| Ok(()))
            .optional()?
            .is_some())
    };
    if probe(
        "synced_through_block IS NULL OR synced_through_hash IS NULL",
        &[&exchange_id],
    )? || probe("synced_through_block > ?2", &[&exchange_id, &block])?
        || probe(
            "synced_through_block = ?2 AND lower(synced_through_hash) != ?3",
            &[&exchange_id, &block, &hash],
        )?
        || probe(
            "snapshot_block IS NULL AND (synced_through_block != ?2 OR lower(synced_through_hash) != ?3)",
            &[&exchange_id, &block, &hash],
        )?
        || probe(
            "synced_through_block < 0 OR snapshot_block < 0",
            &[&exchange_id],
        )?
    {
        validation_needed = true;
    }
    if validation_needed {
        let ordered_sql = "SELECT c.subject_kind, c.subject_id \
             FROM pool_sync_cursors c \
             LEFT JOIN pools p ON c.subject_kind = 'pool' AND p.id = c.subject_id \
             LEFT JOIN managed_pools m \
                 ON c.subject_kind = 'managed_pool' AND m.id = c.subject_id \
             LEFT JOIN pool_managers pm ON pm.id = m.manager_id \
             WHERE c.exchange_id = ?1 AND c.state IN ('catching_up', 'ready') \
               AND ((c.subject_kind = 'pool' \
                     AND (p.id IS NULL OR p.exchange_id != ?1)) \
                 OR (c.subject_kind = 'managed_pool' \
                     AND (m.id IS NULL OR pm.exchange_id IS NULL OR pm.exchange_id != ?1)) \
                 OR c.synced_through_block IS NULL OR c.synced_through_hash IS NULL \
                 OR c.synced_through_block < 0 OR c.snapshot_block < 0 \
                 OR length(c.synced_through_hash) != 66 \
                 OR substr(c.synced_through_hash, 1, 2) != '0x' \
                 OR substr(c.synced_through_hash, 3) GLOB '*[^0-9a-fA-F]*' \
                 OR length(c.snapshot_hash) != 66 \
                 OR substr(c.snapshot_hash, 1, 2) != '0x' \
                 OR substr(c.snapshot_hash, 3) GLOB '*[^0-9a-fA-F]*' \
                 OR (?2 = c.synced_through_block \
                     AND lower(c.synced_through_hash) != ?3) \
                 OR ?2 < c.synced_through_block \
                 OR (c.snapshot_block IS NULL \
                     AND (c.synced_through_block != ?2 \
                          OR lower(c.synced_through_hash) != ?3)))\
             ORDER BY CASE c.subject_kind WHEN 'pool' THEN 0 ELSE 1 END, c.subject_id \
             LIMIT 1";
        let mut ordered = conn.prepare(ordered_sql)?;
        if let Some((kind, id)) = ordered
            .query_row(params![exchange_id, block, hash], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .optional()?
        {
            let subject = decode_subject(&kind, id)?;
            validate_subject_on(conn, exchange_id, subject)?;
            let cursor =
                read_cursor_on(conn, subject)?.ok_or_else(|| PoolSyncError::CursorMissing {
                    subject: subject_label(subject),
                })?;
            let _checked = classify_advance_cursor(&cursor, through, to)?;
            return Ok(None);
        }
        return Ok(None);
    }
    let floor = encode_block(receipt_retention_floor(through.block_number))?;
    // Bounded retention: receipts older than the horizon are dropped for the
    // rows whose coordinate actually advances (a state-only move keeps them,
    // matching the per-subject door). One statement covers the cohort.
    conn.execute(
        "DELETE FROM pool_sync_event_receipts \
         WHERE block_number < ?1 \
           AND EXISTS ( \
             SELECT 1 FROM pool_sync_cursors c \
             WHERE c.exchange_id = ?2 \
               AND c.state IN ('catching_up', 'ready') \
               AND c.subject_kind = pool_sync_event_receipts.subject_kind \
               AND c.subject_id = pool_sync_event_receipts.subject_id \
               AND (c.synced_through_block != ?3 \
                    OR lower(c.synced_through_hash) != ?4) \
           )",
        params![floor, exchange_id, block, hash],
    )?;
    // One UPDATE advances every moving row; rows already at the target state
    // and coordinate are excluded so changes() is the exact moved count.
    conn.execute(
        "UPDATE pool_sync_cursors \
         SET state = ?1, \
             synced_through_block = CASE \
                 WHEN synced_through_block = ?2 \
                      AND lower(synced_through_hash) = ?3 \
                 THEN synced_through_block ELSE ?2 END, \
             synced_through_hash = CASE \
                 WHEN synced_through_block = ?2 \
                      AND lower(synced_through_hash) = ?3 \
                 THEN synced_through_hash ELSE ?3 END \
         WHERE exchange_id = ?4 AND state IN ('catching_up', 'ready') \
           AND (state != ?1 \
                OR synced_through_block != ?2 \
                OR lower(synced_through_hash) != ?3)",
        params![to.as_str(), block, hash, exchange_id],
    )?;
    Ok(Some(conn.changes()))
}

/// Minimum cohort size for the all-live set-based coverage path.
const BULK_COVERAGE_THRESHOLD: usize = 64;

pub(crate) fn advance_coverage_on(
    conn: &Connection,
    exchange_id: i64,
    subjects: &[PoolSubject],
    through: BlockCoordinate,
    target: BlockCoordinate,
) -> Result<u64, PoolSyncError> {
    if subjects.is_empty() {
        return Err(PoolSyncError::EmptyBatch);
    }
    // The target-dependent state is decided once per call: a subject whose
    // stored coordinate already equals `through` still re-evaluates readiness,
    // so an idle head turns `CatchingUp` into `Ready` instead of reporting no
    // work forever.
    let to = if through.reaches(target) {
        PoolSyncState::Ready
    } else {
        PoolSyncState::CatchingUp
    };
    if subjects.len() >= BULK_COVERAGE_THRESHOLD {
        if let Some(advanced) =
            try_advance_all_live_coverage(conn, exchange_id, subjects, through, to)?
        {
            return Ok(advanced);
        }
    }
    let subjects = dedupe(subjects);
    // (subject, whether the coordinate itself advances)
    let mut moving: Vec<(PoolSubject, bool)> = Vec::new();
    for subject in &subjects {
        let cursor = require_cursor_on(conn, exchange_id, *subject)?;
        if let Some(advances_coordinate) = classify_advance_cursor(&cursor, through, to)? {
            moving.push((*subject, advances_coordinate));
        }
    }
    let block = encode_block(through.block_number)?;
    let hash = through.block_hash.to_string();
    let mut advanced = 0u64;
    for (subject, advances_coordinate) in &moving {
        let changed = if *advances_coordinate {
            conn.execute(
                "UPDATE pool_sync_cursors \
                 SET state = ?1, synced_through_block = ?2, synced_through_hash = ?3 \
                 WHERE subject_kind = ?4 AND subject_id = ?5 AND exchange_id = ?6",
                params![
                    to.as_str(),
                    block,
                    hash,
                    subject_kind(*subject),
                    subject.id(),
                    exchange_id
                ],
            )?
        } else {
            conn.execute(
                "UPDATE pool_sync_cursors SET state = ?1 \
                 WHERE subject_kind = ?2 AND subject_id = ?3 AND exchange_id = ?4",
                params![
                    to.as_str(),
                    subject_kind(*subject),
                    subject.id(),
                    exchange_id
                ],
            )?
        };
        advanced += u64::try_from(changed).unwrap_or(0);
        if *advances_coordinate {
            // Bounded retention (B2-C3): evidence older than the horizon can
            // no longer prove anything, so it is dropped as coverage advances —
            // a Ready/CatchingUp pool stops accumulating one permanent row per
            // applied event, and no later snapshot is needed to trigger this.
            let floor = encode_block(receipt_retention_floor(through.block_number))?;
            conn.execute(
                "DELETE FROM pool_sync_event_receipts \
                 WHERE subject_kind = ?1 AND subject_id = ?2 AND block_number < ?3",
                params![subject_kind(*subject), subject.id(), floor],
            )?;
        }
    }
    Ok(advanced)
}

/// Mark pools `ResnapshotRequired`: their committed evidence is no
/// longer usable (orphaned hashes, unavailable event range — ADR-119
/// D7/D9). The stored coordinates stay as evidence until a fresh
/// snapshot overwrites them. Marking an already-marked pool is an
/// idempotent no-op; a `Discovered` pool has nothing committed to
/// invalidate and is refused.
///
/// # Errors
///
/// The refused subject's [`PoolSyncError`].
pub(crate) fn mark_resnapshot_on(
    conn: &Connection,
    exchange_id: i64,
    subjects: &[PoolSubject],
) -> Result<u64, PoolSyncError> {
    let subjects = dedupe(subjects);
    if subjects.is_empty() {
        return Err(PoolSyncError::EmptyBatch);
    }
    for subject in &subjects {
        let cursor = require_cursor_on(conn, exchange_id, *subject)?;
        match cursor.state {
            PoolSyncState::Discovered => {
                return Err(PoolSyncError::IllegalTransition {
                    subject: subject_label(*subject),
                    from: cursor.state,
                    to: "resnapshot_required",
                });
            }
            PoolSyncState::Snapshotting
            | PoolSyncState::CatchingUp
            | PoolSyncState::Ready
            | PoolSyncState::ResnapshotRequired => {}
        }
    }
    let mut marked = 0u64;
    for subject in &subjects {
        // Invalidation is complete at marking time: a pool whose committed
        // evidence just became unusable must not keep receipts from the
        // orphaned branch, even if it is never re-snapshotted (B2-C2).
        conn.execute(
            "DELETE FROM pool_sync_event_receipts \
             WHERE subject_kind = ?1 AND subject_id = ?2",
            params![subject_kind(*subject), subject.id()],
        )?;
        let changed = conn.execute(
            "UPDATE pool_sync_cursors SET state = 'resnapshot_required' \
             WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3 \
             AND state != 'resnapshot_required'",
            params![subject_kind(*subject), subject.id(), exchange_id],
        )?;
        marked += u64::try_from(changed).unwrap_or(0);
    }
    Ok(marked)
}

/// The next snapshot batch to read: at most `limit` subjects in
/// `Discovered` or `ResnapshotRequired`, in stable `(subject_kind,
/// subject_id)` order, served by the `(exchange_id, state, ...)` index
/// rather than a whole-table scan.
///
/// # Errors
///
/// [`PoolSyncError::ZeroLimit`] for a zero limit, a decode failure on a
/// stored row the selection reads, or the underlying SQLite failure.
pub(crate) fn pending_batch_on(
    conn: &Connection,
    exchange_id: i64,
    limit: usize,
) -> Result<Vec<PoolSubject>, PoolSyncError> {
    if limit == 0 {
        return Err(PoolSyncError::ZeroLimit);
    }
    let limit = crate::integer_column::integer_column(limit).map_err(|_| {
        PoolSyncError::Decode(format!("pool sync batch limit {limit} has no column value"))
    })?;
    let mut statement = conn.prepare(
        "SELECT subject_kind, subject_id FROM pool_sync_cursors \
         WHERE exchange_id = ?1 AND state IN ('discovered', 'resnapshot_required') \
         ORDER BY subject_kind, subject_id LIMIT ?2",
    )?;
    let rows = statement
        .query_map(params![exchange_id, limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(kind, id)| decode_subject(&kind, id))
        .collect()
}

/// One event's canonical position `(block_number, log_index)`: the identity a
/// durable receipt proves was applied (ADR-119 D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventPosition {
    block_number: u64,
    log_index: u64,
}

impl EventPosition {
    /// The position `log_index` inside `block_number`.
    #[must_use]
    pub const fn new(block_number: u64, log_index: u64) -> Self {
        Self {
            block_number,
            log_index,
        }
    }

    /// The block the event sits in.
    #[must_use]
    pub const fn block_number(self) -> u64 {
        self.block_number
    }

    /// The event's index inside its block.
    #[must_use]
    pub const fn log_index(self) -> u64 {
        self.log_index
    }
}

impl std::fmt::Display for EventPosition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.block_number, self.log_index)
    }
}

fn encode_position(position: EventPosition) -> Result<(i64, i64), PoolSyncError> {
    let block = encode_block(position.block_number)?;
    let log_index = crate::integer_column::integer_column(position.log_index)
        .map_err(|range| PoolSyncError::Db(DbError::IntegerColumn(range)))?;
    Ok((block, log_index))
}

/// The named duplicate-replay retention horizon, in blocks behind a pool's
/// `synced_through` coordinate.
///
/// A receipt is INSIDE the window while its position is at or after
/// `synced_through.block_number - RECEIPT_RETENTION_BLOCKS`; older receipts are
/// unverifiable and are pruned on coverage advance. This is what keeps the
/// receipt set bounded during ordinary catch-up (B2-C3) instead of growing one
/// permanent row per applied event: without it the only prune was a snapshot,
/// which a `Ready` pool never takes again.
pub const RECEIPT_RETENTION_BLOCKS: u64 = 4096;

/// How a position at or before a pool's coverage is classified against its
/// durable receipts (ADR-119 D4, narrowed to the retention window).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReceiptVerdict {
    /// A receipt exists: the event was applied, so a re-delivery is a
    /// duplicate. Skip it; no state change.
    Present,
    /// No receipt, and the position is inside the retention window: coverage
    /// passed a position this pool never applied, so the delivery is a genuine
    /// late arrival. The pool goes to `ResnapshotRequired`.
    Absent,
    /// No receipt, and the position is older than the retention window: the
    /// evidence aged out, so the pool cannot prove either way. Treated as a
    /// duplicate skip — never as a late arrival — and reported distinctly so an
    /// operator can see the narrowing.
    Pruned,
}

/// The oldest block a pool's receipts can still prove, given its coverage.
#[must_use]
pub const fn receipt_retention_floor(synced_through: u64) -> u64 {
    synced_through.saturating_sub(RECEIPT_RETENTION_BLOCKS)
}

/// Record that `positions` were applied for `subject` (ADR-119 D4 idempotency
/// evidence). Recording is idempotent, so a replayed apply rewrites nothing.
///
/// The receipt set is bounded: a snapshot commit or resnapshot marking deletes
/// every receipt for the subject, and coverage advance prunes receipts older
/// than [`RECEIPT_RETENTION_BLOCKS`] behind the new coverage. What remains is
/// evidence about a bounded recent window, not an event journal.
///
/// # Errors
///
/// [`PoolSyncError`] for an unknown or wrong-exchange subject, an
/// unregistered pool, or a position with no column representation.
pub(crate) fn record_receipts_on(
    conn: &Connection,
    exchange_id: i64,
    subject: PoolSubject,
    positions: &[EventPosition],
) -> Result<u64, PoolSyncError> {
    require_cursor_on(conn, exchange_id, subject)?;
    let mut recorded = 0u64;
    for position in positions {
        let (block, log_index) = encode_position(*position)?;
        let changed = conn.execute(
            "INSERT OR IGNORE INTO pool_sync_event_receipts \
             (exchange_id, subject_kind, subject_id, block_number, log_index) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                exchange_id,
                subject_kind(subject),
                subject.id(),
                block,
                log_index
            ],
        )?;
        recorded += u64::try_from(changed).unwrap_or(0);
    }
    Ok(recorded)
}

/// The positions at or before `through` this subject has a receipt for, in
/// canonical order.
///
/// # Errors
///
/// [`PoolSyncError`] when a stored position does not decode, or the
/// underlying SQLite failure.
pub(crate) fn receipts_on(
    conn: &Connection,
    exchange_id: i64,
    subject: PoolSubject,
    through: BlockCoordinate,
) -> Result<Vec<EventPosition>, PoolSyncError> {
    validate_subject_on(conn, exchange_id, subject)?;
    let through = encode_block(through.block_number)?;
    let mut statement = conn.prepare(
        "SELECT block_number, log_index FROM pool_sync_event_receipts \
         WHERE exchange_id = ?1 AND subject_kind = ?2 AND subject_id = ?3 \
         AND block_number <= ?4 ORDER BY block_number, log_index",
    )?;
    let rows = statement
        .query_map(
            params![exchange_id, subject_kind(subject), subject.id(), through],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(block, log_index)| {
            let block_number = u64::try_from(block).map_err(|_| {
                PoolSyncError::Decode(format!("receipt block {block} is not a height"))
            })?;
            let log_index = u64::try_from(log_index).map_err(|_| {
                PoolSyncError::Decode(format!("receipt log index {log_index} is negative"))
            })?;
            Ok(EventPosition::new(block_number, log_index))
        })
        .collect()
}

/// Classify `position` against this subject's durable receipts, given the
/// subject's own `synced_through` coverage (ADR-119 D4, bounded).
///
/// A caller passes the coordinate its cursor reports: the retention window is
/// per pool, so two pools at different heights judge the same position
/// differently, which is the point.
///
/// # Errors
///
/// [`PoolSyncError`] for an unknown or wrong-exchange subject, a position with
/// no column representation, or the underlying SQLite failure.
pub(crate) fn receipt_verdict_on(
    conn: &Connection,
    exchange_id: i64,
    subject: PoolSubject,
    position: EventPosition,
    synced_through: BlockCoordinate,
) -> Result<ReceiptVerdict, PoolSyncError> {
    validate_subject_on(conn, exchange_id, subject)?;
    let (block, log_index) = encode_position(position)?;
    let found: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pool_sync_event_receipts \
         WHERE exchange_id = ?1 AND subject_kind = ?2 AND subject_id = ?3 \
         AND block_number = ?4 AND log_index = ?5",
        params![
            exchange_id,
            subject_kind(subject),
            subject.id(),
            block,
            log_index
        ],
        |row| row.get(0),
    )?;
    if found > 0 {
        return Ok(ReceiptVerdict::Present);
    }
    if position.block_number >= receipt_retention_floor(synced_through.block_number) {
        Ok(ReceiptVerdict::Absent)
    } else {
        Ok(ReceiptVerdict::Pruned)
    }
}

/// Every stored cursor row for `exchange_id`, ordered by
/// `(subject_kind, subject_id)`.
///
/// This is the durable enumeration a restart needs: a pool discovered in an
/// earlier process lifetime is recovered from its own row, not from a caller's
/// remembered subject list (ADR-119 D1: the store states what it holds).
///
/// # Errors
///
/// [`PoolSyncError`] when a stored row does not decode, or the underlying
/// SQLite failure.
pub(crate) fn all_cursors_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Vec<PoolSyncCursor>, PoolSyncError> {
    let sql = format!("{SELECT_CURSOR} WHERE exchange_id = ?1 ORDER BY subject_kind, subject_id");
    let mut statement = conn.prepare(sql.as_str())?;
    let rows = statement
        .query_map(params![exchange_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(decode_cursor).collect()
}

/// Read the cursors of the named subjects that are registered for
/// `exchange_id`, in one exchange-scoped scan rather than one point query
/// per subject. The result is ordered by `(subject_kind, subject_id)` as
/// stored, which is stable across calls.
///
/// # Errors
///
/// [`PoolSyncError`] when a stored row does not decode, or the underlying
/// SQLite failure.
pub(crate) fn cursors_among_on(
    conn: &Connection,
    exchange_id: i64,
    subjects: &[PoolSubject],
) -> Result<Vec<PoolSyncCursor>, PoolSyncError> {
    if subjects.is_empty() {
        return Ok(Vec::new());
    }
    let wanted: HashSet<PoolSubject> = subjects.iter().copied().collect();
    let cursors = all_cursors_on(conn, exchange_id)?;
    Ok(cursors
        .into_iter()
        .filter(|cursor| wanted.contains(&cursor.subject()))
        .collect())
}

/// Every durable receipt position for one exchange, ordered by subject and
/// position. Used by the coordinator's receipt cache so one scan's duplicate
/// checks do not become one point query per event.
///
/// # Errors
///
/// [`PoolSyncError`] when a stored row does not decode, or the underlying
/// SQLite failure.
pub(crate) fn all_receipt_positions_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Vec<(PoolSubject, u64, u64)>, PoolSyncError> {
    let mut statement = conn.prepare(
        "SELECT subject_kind, subject_id, block_number, log_index \
         FROM pool_sync_event_receipts WHERE exchange_id = ?1 \
         ORDER BY subject_kind, subject_id, block_number, log_index",
    )?;
    let rows = statement
        .query_map(params![exchange_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut positions = Vec::with_capacity(rows.len());
    for (kind, id, block, log_index) in rows {
        let subject = decode_subject(&kind, id)?;
        let block = u64::try_from(block)
            .map_err(|_| PoolSyncError::Decode(format!("receipt block {block} is not a height")))?;
        let log_index = u64::try_from(log_index).map_err(|_| {
            PoolSyncError::Decode(format!("receipt log index {log_index} is negative"))
        })?;
        positions.push((subject, block, log_index));
    }
    Ok(positions)
}

/// The family rows owned by `exchange_id`, split into `pools.id` and
/// `managed_pools.id` lists sorted ascending. Used by the coordinator's
/// receipt cache for O(log n) subject validation without storing a hash map of
/// millions of subjects.
///
/// # Errors
///
/// The underlying SQLite failure.
pub(crate) fn exchange_subject_ids_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<(Vec<i64>, Vec<i64>), PoolSyncError> {
    let mut pools_statement =
        conn.prepare("SELECT id FROM pools WHERE exchange_id = ?1 ORDER BY id")?;
    let pools = pools_statement
        .query_map(params![exchange_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut managed_statement = conn.prepare(
        "SELECT m.id FROM managed_pools m \
         JOIN pool_managers pm ON pm.id = m.manager_id \
         WHERE pm.exchange_id = ?1 ORDER BY m.id",
    )?;
    let managed = managed_statement
        .query_map(params![exchange_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((pools, managed))
}

/// The derived report for one exchange, read from its cursor rows in
/// two indexed statements (state counts, then minimum coverage).
///
/// # Errors
///
/// A decode failure on a stored row the report reads, or the underlying
/// SQLite failure.
pub(crate) fn report_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<PoolSyncReport, PoolSyncError> {
    let mut discovered = 0u64;
    let mut snapshotting = 0u64;
    let mut catching_up = 0u64;
    let mut ready = 0u64;
    let mut resnapshot_required = 0u64;
    {
        let mut statement = conn.prepare(
            "SELECT state, COUNT(*) FROM pool_sync_cursors \
             WHERE exchange_id = ?1 GROUP BY state",
        )?;
        let rows = statement
            .query_map(params![exchange_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (state, count) in rows {
            let count = u64::try_from(count).map_err(|_| {
                PoolSyncError::Decode(format!("pool sync count {count} is negative"))
            })?;
            match PoolSyncState::parse(&state) {
                Some(PoolSyncState::Discovered) => discovered = count,
                Some(PoolSyncState::Snapshotting) => snapshotting = count,
                Some(PoolSyncState::CatchingUp) => catching_up = count,
                Some(PoolSyncState::Ready) => ready = count,
                Some(PoolSyncState::ResnapshotRequired) => resnapshot_required = count,
                None => {
                    return Err(PoolSyncError::Decode(format!(
                        "unknown pool sync state {state:?} for exchange {exchange_id}"
                    )));
                }
            }
        }
    }
    let total = discovered + snapshotting + catching_up + ready + resnapshot_required;
    let uncovered: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pool_sync_cursors \
         WHERE exchange_id = ?1 AND synced_through_block IS NULL",
        params![exchange_id],
        |row| row.get(0),
    )?;
    let min_synced_through = if total == 0 || uncovered > 0 {
        None
    } else {
        let row = conn
            .query_row(
                "SELECT subject_kind, subject_id, synced_through_block, synced_through_hash \
                 FROM pool_sync_cursors WHERE exchange_id = ?1 \
                 ORDER BY synced_through_block ASC, synced_through_hash ASC LIMIT 1",
                params![exchange_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        match row {
            Some((kind, id, block, hash)) => {
                let subject = decode_subject(&kind, id)?;
                decode_coordinate(block, hash, subject, "synced_through")?
            }
            None => None,
        }
    };
    Ok(PoolSyncReport {
        exchange_id,
        total,
        discovered,
        snapshotting,
        catching_up,
        ready,
        resnapshot_required,
        min_synced_through,
    })
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn hash(seed: u8) -> B256 {
        B256::repeat_byte(seed)
    }

    #[test]
    fn state_spellings_round_trip_and_refuse_unknown() {
        for state in PoolSyncState::ALL {
            assert_eq!(PoolSyncState::parse(state.as_str()), Some(*state));
        }
        assert_eq!(PoolSyncState::parse("bogus"), None);
        assert_eq!(PoolSyncState::parse(""), None);
    }

    #[test]
    fn a_coordinate_reaches_by_target_height_and_hash_stays_coordinate_evidence() {
        let target = BlockCoordinate::new(120, hash(0xAA));
        assert!(BlockCoordinate::new(120, hash(0xAA)).reaches(target));
        assert!(
            BlockCoordinate::new(120, hash(0xBB)).reaches(target),
            "the target height decides reach, not the target coordinate's hash"
        );
        assert!(BlockCoordinate::new(121, hash(0xBB)).reaches(target));
        assert!(!BlockCoordinate::new(119, hash(0xAA)).reaches(target));

        let provisional = BlockCoordinate::new(120, B256::repeat_byte(0x01));
        assert!(
            BlockCoordinate::new(120, hash(0xAA)).reaches(provisional),
            "a provisional target hash still reaches at its block height"
        );
        assert_ne!(
            provisional,
            BlockCoordinate::new(120, hash(0xAA)),
            "a provisional hash is never coordinate equality"
        );
    }

    #[test]
    fn the_step_registers_existing_pools_as_discovered_without_evidence() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        conn.execute_batch(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (1, 1, 'uniswap_v3', 1, '0xf1'); \
             INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (11, '0xaa', 1, 'uniswap_v3', 1, 2, 1); \
             INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (5, '0xbb', 1, 'uniswap_v4', 1); \
             INSERT INTO managed_pools (id, kind, manager_id) VALUES (21, 'uniswap_v4', 5);",
        )
        .unwrap();
        // A fresh head already carries the relation, empty: the step's
        // backfill is what populates it for a file that predates it.
        assert_eq!(report_on(&conn, 1).unwrap().total(), 0);
        apply_pool_sync_step(&conn).unwrap();
        let report = report_on(&conn, 1).unwrap();
        assert_eq!(report.total(), 2);
        assert_eq!(report.discovered(), 2);
        assert_eq!(report.pending_count(), 2);
        assert_eq!(report.min_synced_through(), None);
        for subject in [
            PoolSubject::Pool { id: 11 },
            PoolSubject::ManagedPool { id: 21 },
        ] {
            let cursor = cursor_on(&conn, subject).unwrap().unwrap();
            assert_eq!(cursor.state(), PoolSyncState::Discovered);
            assert_eq!(cursor.snapshot(), None);
            assert_eq!(cursor.synced_through(), None);
        }
        // Replaying the step invents and overwrites nothing.
        apply_pool_sync_step(&conn).unwrap();
        assert_eq!(report_on(&conn, 1).unwrap().total(), 2);
    }
}
