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

use std::collections::BTreeSet;

use alloy::primitives::B256;
use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;

use crate::error::DbError;
use crate::sync::error::SyncError;
use crate::sync::pool_continuous::PoolSubject;

/// The frozen v17 historical relation DDL. The v17 step creates and backfills
/// this `discovered`-state shape; the v24 cutover rebuilds the table to the
/// target `pending` CHECK. The fresh head carries the v24 shape in
/// `schema_head.sql`, so historical replay and fresh creation never share a
/// mutable definition. The live runtime never reads or writes this spelling.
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

/// The durable per-exchange scan-frontier relation: last successfully scanned
/// discovery/event coordinate and the origin its verified interval is anchored
/// to (ADR-119 amendment U4). This relation is NOT a completeness stamp — the
/// per-pool cursors remain the only liquidity truth and
/// `exchange_discovery_state.covered_from_genesis` remains the historical discovery fact.
pub const EXCHANGE_SCAN_FRONTIERS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS exchange_scan_frontiers (\n\
\texchange_id INTEGER NOT NULL,\n\
\tlast_scanned_block INTEGER NOT NULL,\n\
\tlast_scanned_hash VARCHAR(66) NOT NULL,\n\
\torigin TEXT NOT NULL CHECK (origin IN ('genesis', 'windowed')),\n\
\tPRIMARY KEY (exchange_id),\n\
\tFOREIGN KEY(exchange_id) REFERENCES exchanges (id),\n\
\tCHECK (last_scanned_block >= 0),\n\
\tCHECK (substr(last_scanned_hash, 1, 2) = '0x' AND length(last_scanned_hash) = 66)\n\
);\n";

/// Apply the frozen v17 step inside the caller's transaction: create the
/// historical relation and indexes, then register every pool the registry
/// already holds as legacy `discovered` with no coordinates. A legacy pool
/// carries no per-pool cursor evidence yet (ADR-119: legacy fixed-pin rows are
/// a migration, not an assumption), so classification beyond the initial state
/// is the later migration card's explicit work — this step invents none. The
/// v24 cutover rewrites these rows to `pending`.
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
    Pending,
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
        Self::Pending,
        Self::Snapshotting,
        Self::CatchingUp,
        Self::Ready,
        Self::ResnapshotRequired,
    ];

    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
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

/// How a durable scan frontier's verified interval is anchored (ADR-119
/// amendment U4). This is provenance for the scan high-water mark, never a
/// liquidity or completeness stamp: `exchange_discovery_state.covered_from_genesis`
/// remains the durable historical discovery-coverage fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScanFrontierOrigin {
    /// A verified successful scan whose actual lower bound was block 0.
    Genesis,
    /// A frontier established or advanced only by a scan starting above genesis.
    Windowed,
}

impl ScanFrontierOrigin {
    /// Every stored origin.
    pub const ALL: &'static [Self] = &[Self::Genesis, Self::Windowed];

    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Genesis => "genesis",
            Self::Windowed => "windowed",
        }
    }

    /// The inverse of [`Self::as_str`]; `None` for a spelling the schema refuses.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|origin| origin.as_str() == text)
    }
}

impl std::fmt::Display for ScanFrontierOrigin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One exchange's durable discovery/event scan frontier: the last canonical
/// coordinate a verified scan covered, plus that frontier's origin provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanFrontier {
    coordinate: BlockCoordinate,
    origin: ScanFrontierOrigin,
}

impl ScanFrontier {
    /// A frontier at `coordinate` with `origin`.
    #[must_use]
    pub const fn new(coordinate: BlockCoordinate, origin: ScanFrontierOrigin) -> Self {
        Self { coordinate, origin }
    }

    /// The last verified scanned coordinate.
    #[must_use]
    pub const fn coordinate(&self) -> BlockCoordinate {
        self.coordinate
    }

    /// The origin provenance of the frontier's interval.
    #[must_use]
    pub const fn origin(&self) -> ScanFrontierOrigin {
        self.origin
    }
}

/// What one already-canonical-verified scan writes to the frontier. A plain
/// advance is monotonic; a rewind is the explicit door a reorg or a stale
/// stored frontier needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanFrontierAdvance {
    coordinate: BlockCoordinate,
    origin: ScanFrontierOrigin,
    rewind: bool,
}

impl ScanFrontierAdvance {
    /// A monotonic advance to a canonical-verified coordinate. Refuses a
    /// regression or a same-block hash conflict.
    #[must_use]
    pub const fn advance(coordinate: BlockCoordinate, origin: ScanFrontierOrigin) -> Self {
        Self {
            coordinate,
            origin,
            rewind: false,
        }
    }

    /// An explicit rewrite after canonical verification of a stale frontier
    /// (reorg, above-head, or noncanonical stored hash).
    #[must_use]
    pub const fn rewind(coordinate: BlockCoordinate, origin: ScanFrontierOrigin) -> Self {
        Self {
            coordinate,
            origin,
            rewind: true,
        }
    }

    /// The verified coordinate this scan proves through.
    #[must_use]
    pub const fn coordinate(&self) -> BlockCoordinate {
        self.coordinate
    }

    /// The origin provenance the scan offers.
    #[must_use]
    pub const fn origin(&self) -> ScanFrontierOrigin {
        self.origin
    }

    /// Whether this is an explicit rewind.
    #[must_use]
    pub const fn rewinds(&self) -> bool {
        self.rewind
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
/// minimum coverage read from the registered subject union
/// (`pools` ∪ managed V4 pools) LEFT JOIN `pool_sync_cursors` on every call.
/// A registered subject with no cursor row is synthesized as `pending`,
/// increments `missing_cursor`, and counts as `incomplete`. No exchange-wide
/// stamp is ever written, so this derivation cannot drift from the view or
/// cursors it summarizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSyncReport {
    exchange_id: i64,
    total: u64,
    pending: u64,
    missing_cursor: u64,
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

    /// Every registered pool subject for the exchange.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.total
    }

    /// Pools in the initial `Pending` state, including cursor-less registered
    /// subjects.
    #[must_use]
    pub const fn pending(&self) -> u64 {
        self.pending
    }

    /// Registered subjects with no `pool_sync_cursors` row (also counted in
    /// `pending` and `incomplete`).
    #[must_use]
    pub const fn missing_cursor(&self) -> u64 {
        self.missing_cursor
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

    /// Pools that still block completeness: every registered subject that is
    /// not `Ready` (including cursor-less subjects).
    #[must_use]
    pub const fn incomplete_count(&self) -> u64 {
        self.total - self.ready
    }

    /// The smallest synced-through coordinate over the exchange, or
    /// `None` when any registered subject is not live or states no coverage
    /// yet (or the exchange registers no pool): unknown coverage is never
    /// reported as a number.
    #[must_use]
    pub const fn min_synced_through(&self) -> Option<BlockCoordinate> {
        self.min_synced_through
    }

    /// Whether the exchange is complete for `target`'s height (ADR-119 D8):
    /// no incomplete pool remains and the minimum coverage reaches the target
    /// height. The target's hash is not part of the completeness claim.
    #[must_use]
    pub fn is_complete_for(&self, target: BlockCoordinate) -> bool {
        self.incomplete_count() == 0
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
    /// A scan frontier was offered a coordinate behind the stored one without
    /// an explicit rewind.
    #[error(
        "exchange {exchange_id} scan frontier at {current} cannot regress to {attempted} without an explicit rewind"
    )]
    ScanFrontierRegression {
        /// The exchange the frontier belongs to.
        exchange_id: i64,
        /// The stored frontier coordinate.
        current: BlockCoordinate,
        /// The refused coordinate.
        attempted: BlockCoordinate,
    },
    /// A scan frontier was offered the stored block with a different hash
    /// without an explicit rewind: the stored interval is noncanonical and
    /// must be rewritten through the rewind door.
    #[error(
        "exchange {exchange_id} scan frontier conflict at block {block}: stored {current}, offered {attempted}"
    )]
    ScanFrontierConflict {
        /// The exchange the frontier belongs to.
        exchange_id: i64,
        /// The block both coordinates name.
        block: u64,
        /// The stored frontier coordinate.
        current: BlockCoordinate,
        /// The refused coordinate.
        attempted: BlockCoordinate,
    },
    /// An explicit frontier rewind was asked for an exchange with no stored
    /// frontier row.
    #[error("exchange {exchange_id} has no scan frontier row to rewind")]
    ScanFrontierMissing {
        /// The exchange that carries no frontier row.
        exchange_id: i64,
    },
    /// A stored value does not decode under the schema's own rules.
    #[error("pool sync decode error: {0}")]
    Decode(String),
    /// The coordinator's held projection fence or run record refused.
    #[error(transparent)]
    Fence(#[from] Box<SyncError>),
}

impl From<SyncError> for PoolSyncError {
    fn from(error: SyncError) -> Self {
        Self::Fence(Box::new(error))
    }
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

fn exchange_chain_id_on_conn(conn: &Connection, exchange_id: i64) -> Result<i64, PoolSyncError> {
    conn.query_row(
        "SELECT chain_id FROM exchanges WHERE id = ?1",
        params![exchange_id],
        |row| row.get(0),
    )
    .map_err(|error| match error {
        rusqlite::Error::QueryReturnedNoRows => PoolSyncError::Db(DbError::MissingRow(format!(
            "exchanges row for exchange {exchange_id}"
        ))),
        other => PoolSyncError::Sqlite(other),
    })
}

fn read_scan_frontier_row(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<ScanFrontier>, PoolSyncError> {
    crate::discovery_coverage::read_frontier_on_conn(conn, chain_id, exchange_id).map_err(|error| {
        match error {
            DbError::Decode(detail) => PoolSyncError::Decode(detail),
            other => PoolSyncError::Db(other),
        }
    })
}

fn merged_scan_frontier_origin(
    existing: Option<ScanFrontierOrigin>,
    requested: ScanFrontierOrigin,
) -> ScanFrontierOrigin {
    if existing == Some(ScanFrontierOrigin::Genesis) || requested == ScanFrontierOrigin::Genesis {
        ScanFrontierOrigin::Genesis
    } else {
        ScanFrontierOrigin::Windowed
    }
}

fn write_scan_frontier_row_on(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    through: BlockCoordinate,
    origin: ScanFrontierOrigin,
) -> Result<ScanFrontier, PoolSyncError> {
    let frontier = ScanFrontier::new(through, origin);
    crate::discovery_coverage::write_frontier_on_conn(conn, chain_id, exchange_id, frontier)
        .map_err(PoolSyncError::Db)?;
    Ok(frontier)
}

/// Read one exchange's durable scan frontier on `chain_id`, or `None` when
/// no verified scan has recorded one yet.
///
/// # Errors
///
/// [`PoolSyncError::Db`] when the exchange row does not exist on `chain_id`, or
/// [`PoolSyncError::Decode`] when a stored row does not decode.
pub(crate) fn scan_frontier_for_chain_on(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
) -> Result<Option<ScanFrontier>, PoolSyncError> {
    read_scan_frontier_row(conn, chain_id, exchange_id)
}

/// Data-derived chain lookup used only by the legacy exchange-id-only
/// `PoolUpdaterDb` wrapper; production coordinator doors pass `chain_id`.
pub(crate) fn scan_frontier_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Option<ScanFrontier>, PoolSyncError> {
    let chain_id = exchange_chain_id_on_conn(conn, exchange_id)?;
    scan_frontier_for_chain_on(conn, chain_id, exchange_id)
}

/// Advance one exchange's scan frontier to a canonical-verified coordinate.
/// Monotonic: a lower block or a same-block different hash is refused and the
/// caller must state an explicit rewind when the stored frontier is stale.
/// A genesis origin is sticky once a verified scan covered block 0.
///
/// # Errors
///
/// [`PoolSyncError::Db`] for a missing exchange, or
/// [`PoolSyncError::ScanFrontierRegression`] /
/// [`PoolSyncError::ScanFrontierConflict`] for a non-monotonic coordinate.
pub(crate) fn advance_scan_frontier_for_chain_on(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    through: BlockCoordinate,
    origin: ScanFrontierOrigin,
) -> Result<ScanFrontier, PoolSyncError> {
    let Some(current) = read_scan_frontier_row(conn, chain_id, exchange_id)? else {
        return write_scan_frontier_row_on(conn, chain_id, exchange_id, through, origin);
    };
    let current_coordinate = current.coordinate();
    if through.block_number() == current_coordinate.block_number() {
        if through.block_hash() != current_coordinate.block_hash() {
            return Err(PoolSyncError::ScanFrontierConflict {
                exchange_id,
                block: through.block_number(),
                current: current_coordinate,
                attempted: through,
            });
        }
        let merged = merged_scan_frontier_origin(Some(current.origin()), origin);
        if merged == current.origin() {
            return Ok(current);
        }
        return write_scan_frontier_row_on(conn, chain_id, exchange_id, through, merged);
    }
    if through.block_number() < current_coordinate.block_number() {
        return Err(PoolSyncError::ScanFrontierRegression {
            exchange_id,
            current: current_coordinate,
            attempted: through,
        });
    }
    let merged = merged_scan_frontier_origin(Some(current.origin()), origin);
    write_scan_frontier_row_on(conn, chain_id, exchange_id, through, merged)
}

/// Explicitly rewrite an exchange's scan frontier after canonical verification
/// of a reorg, an above-head stored frontier, or a noncanonical stored hash.
/// The stored genesis origin stays sticky.
///
/// # Errors
///
/// [`PoolSyncError::Db`] for a missing exchange,
/// [`PoolSyncError::ScanFrontierMissing`] when no frontier row exists, or a
/// decode failure.
pub(crate) fn rewind_scan_frontier_for_chain_on(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    through: BlockCoordinate,
    origin: ScanFrontierOrigin,
) -> Result<ScanFrontier, PoolSyncError> {
    let current = read_scan_frontier_row(conn, chain_id, exchange_id)?
        .ok_or(PoolSyncError::ScanFrontierMissing { exchange_id })?;
    let merged = merged_scan_frontier_origin(Some(current.origin()), origin);
    write_scan_frontier_row_on(conn, chain_id, exchange_id, through, merged)
}

/// Apply one caller-verified frontier update, choosing the monotonic advance
/// or the explicit rewind door the update states.
///
/// # Errors
///
/// The door's `PoolSyncError`.
pub(crate) fn apply_scan_frontier_advance_for_chain_on(
    conn: &Connection,
    chain_id: i64,
    exchange_id: i64,
    advance: &ScanFrontierAdvance,
) -> Result<ScanFrontier, PoolSyncError> {
    if advance.rewinds() {
        rewind_scan_frontier_for_chain_on(
            conn,
            chain_id,
            exchange_id,
            advance.coordinate(),
            advance.origin(),
        )
    } else {
        advance_scan_frontier_for_chain_on(
            conn,
            chain_id,
            exchange_id,
            advance.coordinate(),
            advance.origin(),
        )
    }
}

/// Data-derived chain lookup for the legacy exchange-id-only `PoolUpdaterDb`
/// wrapper; the chain-qualified door above is the production path.
pub(crate) fn apply_scan_frontier_advance_on(
    conn: &Connection,
    exchange_id: i64,
    advance: &ScanFrontierAdvance,
) -> Result<ScanFrontier, PoolSyncError> {
    let chain_id = exchange_chain_id_on_conn(conn, exchange_id)?;
    apply_scan_frontier_advance_for_chain_on(conn, chain_id, exchange_id, advance)
}

impl crate::sync::pool_sync_tx::PoolSyncTransaction<'_> {
    /// Read this exchange's durable scan frontier inside the transaction.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a missing exchange or a stored row that does not decode.
    pub fn scan_frontier(&self, chain_id: i64) -> Result<Option<ScanFrontier>, PoolSyncError> {
        scan_frontier_for_chain_on(self.connection(), chain_id, self.exchange_id())
    }

    /// Record this exchange's canonical-verified scan frontier inside the
    /// transaction, using the monotonic advance or explicit rewind the update names.
    ///
    /// # Errors
    ///
    /// [`PoolSyncError`] for a refused frontier transition.
    pub fn advance_scan_frontier(
        &self,
        chain_id: i64,
        advance: &ScanFrontierAdvance,
    ) -> Result<ScanFrontier, PoolSyncError> {
        apply_scan_frontier_advance_for_chain_on(
            self.connection(),
            chain_id,
            self.exchange_id(),
            advance,
        )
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

/// Register subjects as `Pending` for `exchange_id`, returning how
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
             VALUES (?1, ?2, ?3, 'pending')",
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

/// Move a batch from `Pending` / `ResnapshotRequired` into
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
            PoolSyncState::Pending | PoolSyncState::ResnapshotRequired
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
             AND state IN ('pending', 'resnapshot_required')",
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
        crate::discovery_coverage::retire_baseline_provenance_on_conn(
            conn,
            subject_kind(*subject),
            subject.id(),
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
/// idempotent no-op; a `Pending` pool has nothing committed to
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
            PoolSyncState::Pending => {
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
/// `Pending` or `ResnapshotRequired`, in stable `(subject_kind,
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
         WHERE exchange_id = ?1 AND state IN ('pending', 'resnapshot_required') \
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
    let mut wanted: Vec<PoolSubject> = subjects.to_vec();
    wanted.sort_by_key(subject_sort_key);
    wanted.dedup();
    let mut cursors = Vec::new();
    for chunk in wanted.chunks(900) {
        let mut pools: Vec<i64> = Vec::new();
        let mut managed: Vec<i64> = Vec::new();
        for subject in chunk {
            match subject {
                PoolSubject::Pool { id } => pools.push(*id),
                PoolSubject::ManagedPool { id } => managed.push(*id),
            }
        }
        let mut clauses: Vec<String> = Vec::new();
        if !pools.is_empty() {
            let placeholders = vec!["?"; pools.len()].join(",");
            clauses.push(format!(
                "(subject_kind = 'pool' AND subject_id IN ({placeholders}))"
            ));
        }
        if !managed.is_empty() {
            let placeholders = vec!["?"; managed.len()].join(",");
            clauses.push(format!(
                "(subject_kind = 'managed_pool' AND subject_id IN ({placeholders}))"
            ));
        }
        let sql = format!(
            "{SELECT_CURSOR} WHERE exchange_id = ?1 AND ({}) \
             ORDER BY subject_kind, subject_id",
            clauses.join(" OR ")
        );
        let mut statement = conn.prepare(sql.as_str())?;
        let params: Vec<i64> = std::iter::once(exchange_id)
            .chain(pools.iter().copied())
            .chain(managed.iter().copied())
            .collect();
        let rows = statement
            .query_map(rusqlite::params_from_iter(params), |row| {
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
        for row in rows {
            cursors.push(decode_cursor(row)?);
        }
    }
    cursors.sort_by_key(|cursor| subject_sort_key(&cursor.subject()));
    Ok(cursors)
}

pub(crate) fn live_cursors_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Vec<PoolSyncCursor>, PoolSyncError> {
    let sql = format!(
        "{SELECT_CURSOR} WHERE exchange_id = ?1 AND state IN ('catching_up', 'ready') \
         ORDER BY subject_kind, subject_id"
    );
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

pub(crate) fn stale_snapshotting_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<Vec<PoolSubject>, PoolSyncError> {
    let mut statement = conn.prepare(
        "SELECT subject_kind, subject_id FROM pool_sync_cursors \
         WHERE exchange_id = ?1 AND state = 'snapshotting' ORDER BY subject_kind, subject_id",
    )?;
    let rows = statement
        .query_map(params![exchange_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(kind, id)| decode_subject(&kind, id))
        .collect()
}

pub(crate) fn cursor_exists_on(
    conn: &Connection,
    exchange_id: i64,
    subject: PoolSubject,
) -> Result<bool, PoolSyncError> {
    let present: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM pool_sync_cursors \
             WHERE exchange_id = ?1 AND subject_kind = ?2 AND subject_id = ?3 LIMIT 1",
            params![exchange_id, subject_kind(subject), subject.id()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(present.is_some())
}

fn subject_sort_key(subject: &PoolSubject) -> (u8, i64) {
    match subject {
        PoolSubject::ManagedPool { id } => (0, *id),
        PoolSubject::Pool { id } => (1, *id),
    }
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

/// The shared subject-union enumeration used by every Rust report and resume
/// read: every registered `pools` row plus every managed V4 pool attributed
/// through its manager's `exchange_id`. Mirrors the SQL view's `subjects` CTE
/// so cursor-less registered subjects are never invisible.
pub(crate) const SUBJECT_UNION_SQL: &str = "SELECT 'pool' AS subject_kind, p.id AS subject_id, \
    p.exchange_id AS exchange_id FROM pools p \
    UNION ALL \
    SELECT 'managed_pool' AS subject_kind, m.id AS subject_id, pm.exchange_id AS exchange_id \
    FROM managed_pools m JOIN pool_managers pm ON pm.id = m.manager_id";

fn decode_report_count(value: i64, name: &str, exchange_id: i64) -> Result<u64, PoolSyncError> {
    u64::try_from(value).map_err(|_| {
        PoolSyncError::Decode(format!(
            "pool sync {name} count {value} for exchange {exchange_id} is negative"
        ))
    })
}

/// The derived report for one exchange, read from the shared
/// `exchange_sync_status` subject-union view plus the minimum coverage
/// coordinate it names.
///
/// # Errors
///
/// A decode failure on a stored coordinate the report reads, or the underlying
/// SQLite failure.
pub(crate) fn report_on(
    conn: &Connection,
    exchange_id: i64,
) -> Result<PoolSyncReport, PoolSyncError> {
    let row = conn
        .query_row(
            "SELECT total_pools, pending_pools, missing_cursor_pools, \
                    snapshotting_pools, catching_up_pools, ready_pools, \
                    resnapshot_required_pools, liquidity_coverage_floor \
             FROM exchange_sync_status WHERE exchange_id = ?1",
            params![exchange_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((
        total,
        pending,
        missing_cursor,
        snapshotting,
        catching_up,
        ready,
        resnapshot_required,
        liquidity_coverage_floor,
    )) = row
    else {
        return Ok(PoolSyncReport {
            exchange_id,
            total: 0,
            pending: 0,
            missing_cursor: 0,
            snapshotting: 0,
            catching_up: 0,
            ready: 0,
            resnapshot_required: 0,
            min_synced_through: None,
        });
    };
    let total = decode_report_count(total, "total", exchange_id)?;
    let pending = decode_report_count(pending, "pending", exchange_id)?;
    let missing_cursor = decode_report_count(missing_cursor, "missing cursor", exchange_id)?;
    let snapshotting = decode_report_count(snapshotting, "snapshotting", exchange_id)?;
    let catching_up = decode_report_count(catching_up, "catching up", exchange_id)?;
    let ready = decode_report_count(ready, "ready", exchange_id)?;
    let resnapshot_required =
        decode_report_count(resnapshot_required, "resnapshot required", exchange_id)?;
    let min_synced_through = match liquidity_coverage_floor {
        None => None,
        Some(floor_block) => {
            let sql = format!(
                "WITH subjects AS ({SUBJECT_UNION_SQL}) \
                 SELECT c.subject_kind, c.subject_id, c.synced_through_block, c.synced_through_hash \
                 FROM subjects s \
                 JOIN pool_sync_cursors c \
                   ON c.subject_kind = s.subject_kind AND c.subject_id = s.subject_id \
                  AND c.exchange_id = s.exchange_id \
                 WHERE s.exchange_id = ?1 AND c.state IN ('catching_up', 'ready') \
                   AND c.synced_through_block IS NOT NULL \
                 ORDER BY c.synced_through_block ASC, c.synced_through_hash ASC LIMIT 1"
            );
            let coordinate = conn
                .query_row(&sql, params![exchange_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .optional()?;
            let Some((kind, id, block, hash)) = coordinate else {
                return Err(PoolSyncError::Decode(format!(
                    "exchange {exchange_id} reports a coverage floor at {floor_block} with no live coordinate"
                )));
            };
            let subject = decode_subject(&kind, id)?;
            decode_coordinate(block, hash, subject, "synced_through")?
        }
    };
    Ok(PoolSyncReport {
        exchange_id,
        total,
        pending,
        missing_cursor,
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
    fn the_frozen_v17_step_registers_existing_pools_as_legacy_discovered_without_evidence() {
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
        // The historical step is frozen on its released `discovered` shape; the
        // v24 fresh-head pending CHECK must be removed before replaying it.
        conn.execute_batch("DROP VIEW exchange_sync_status; DROP TABLE pool_sync_cursors;")
            .unwrap();
        apply_pool_sync_step(&conn).unwrap();
        let count = |state: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM pool_sync_cursors WHERE state = ?1",
                params![state],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(count("discovered"), 2);
        assert_eq!(count("pending"), 0);
        // Replaying the step invents and overwrites nothing.
        apply_pool_sync_step(&conn).unwrap();
        assert_eq!(count("discovered"), 2);
    }

    fn frontier_coord(block: u64, seed: u8) -> BlockCoordinate {
        BlockCoordinate::new(block, hash(seed))
    }

    fn frontier_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::schema::SCHEMA_HEAD).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; \
             INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (1, 1, 'uniswap_v3', 1, '0xf1'), \
                    (2, 1, 'sushiswap_v3', 1, '0xf2');",
        )
        .unwrap();
        conn
    }

    #[test]
    #[expect(clippy::too_many_lines)]
    fn scan_frontier_round_trips_and_enforces_its_column_contract() {
        let conn = frontier_conn();
        assert_eq!(scan_frontier_for_chain_on(&conn, 1, 1).unwrap(), None);

        let at_100 = ScanFrontier::new(frontier_coord(100, 0xAA), ScanFrontierOrigin::Windowed);
        assert_eq!(
            advance_scan_frontier_for_chain_on(
                &conn,
                1,
                1,
                at_100.coordinate(),
                ScanFrontierOrigin::Windowed
            )
            .unwrap(),
            at_100
        );
        assert_eq!(
            scan_frontier_for_chain_on(&conn, 1, 1).unwrap(),
            Some(at_100)
        );

        let at_110 = ScanFrontier::new(frontier_coord(110, 0xBB), ScanFrontierOrigin::Windowed);
        assert_eq!(
            advance_scan_frontier_for_chain_on(
                &conn,
                1,
                1,
                at_110.coordinate(),
                ScanFrontierOrigin::Windowed
            )
            .unwrap(),
            at_110,
            "a monotonic advance replaces the coordinate"
        );
        assert_eq!(
            advance_scan_frontier_for_chain_on(
                &conn,
                1,
                1,
                at_110.coordinate(),
                ScanFrontierOrigin::Windowed
            )
            .unwrap(),
            at_110,
            "re-delivery of the identical coordinate is idempotent"
        );
        assert!(matches!(
            advance_scan_frontier_for_chain_on(
                &conn,
                1,
                1,
                frontier_coord(110, 0xCC),
                ScanFrontierOrigin::Windowed
            ),
            Err(PoolSyncError::ScanFrontierConflict {
                exchange_id: 1,
                block: 110,
                ..
            })
        ));
        assert!(matches!(
            advance_scan_frontier_for_chain_on(
                &conn,
                1,
                1,
                frontier_coord(105, 0xDD),
                ScanFrontierOrigin::Windowed
            ),
            Err(PoolSyncError::ScanFrontierRegression { exchange_id: 1, .. })
        ));

        let declared_genesis = advance_scan_frontier_for_chain_on(
            &conn,
            1,
            1,
            frontier_coord(120, 0xEE),
            ScanFrontierOrigin::Genesis,
        )
        .unwrap();
        assert_eq!(declared_genesis.origin(), ScanFrontierOrigin::Genesis);
        let still_genesis = advance_scan_frontier_for_chain_on(
            &conn,
            1,
            1,
            frontier_coord(130, 0x11),
            ScanFrontierOrigin::Windowed,
        )
        .unwrap();
        assert_eq!(
            still_genesis.origin(),
            ScanFrontierOrigin::Genesis,
            "a genesis-anchored frontier never downgrades on advance"
        );
        let rewound = rewind_scan_frontier_for_chain_on(
            &conn,
            1,
            1,
            frontier_coord(115, 0x22),
            ScanFrontierOrigin::Windowed,
        )
        .unwrap();
        assert_eq!(rewound.coordinate(), frontier_coord(115, 0x22));
        assert_eq!(rewound.origin(), ScanFrontierOrigin::Genesis);
        assert!(matches!(
            rewind_scan_frontier_for_chain_on(
                &conn,
                1,
                2,
                frontier_coord(10, 0x33),
                ScanFrontierOrigin::Windowed
            ),
            Err(PoolSyncError::ScanFrontierMissing { exchange_id: 2 })
        ));
        assert!(matches!(
            scan_frontier_for_chain_on(&conn, 1, 999),
            Err(PoolSyncError::Db(DbError::MissingRow(_)))
        ));

        for bad in [
            "UPDATE exchange_discovery_state SET scanned_block = -1 WHERE exchange_id = 1",
            "UPDATE exchange_discovery_state SET scanned_hash = '0x1234' WHERE exchange_id = 1",
            "UPDATE exchange_discovery_state SET scanned_origin = 'cold_boot' WHERE exchange_id = 1",
            "INSERT INTO exchange_discovery_state \
             (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (999, 1, '0x01', 'windowed')",
        ] {
            assert!(
                conn.execute_batch(bad).is_err(),
                "schema check must refuse: {bad}"
            );
        }
    }

    #[test]
    fn pool_sync_transaction_rolls_back_frontier_with_scan_evidence() {
        let mut conn = frontier_conn();
        let start = advance_scan_frontier_for_chain_on(
            &conn,
            1,
            1,
            frontier_coord(100, 0xAA),
            ScanFrontierOrigin::Windowed,
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, 1, '0x01', 'T0', 'T0', 18), (2, 1, '0x02', 'T1', 'T1', 18); \
             INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (7, '0xaa', 1, 'uniswap_v3', 1, 2, 1);",
        )
        .unwrap();
        let transaction = conn.transaction().unwrap();
        let scoped = crate::sync::pool_sync_tx::PoolSyncTransaction::new(&transaction, 1);
        let subject = PoolSubject::Pool { id: 7 };
        assert_eq!(scoped.register(&[subject]).unwrap(), 1);
        scoped
            .advance_scan_frontier(
                1,
                &ScanFrontierAdvance::advance(
                    frontier_coord(120, 0xCC),
                    ScanFrontierOrigin::Windowed,
                ),
            )
            .unwrap();
        assert!(matches!(
            scoped.advance_scan_frontier(
                1,
                &ScanFrontierAdvance::advance(
                    frontier_coord(110, 0xDD),
                    ScanFrontierOrigin::Windowed,
                ),
            ),
            Err(PoolSyncError::ScanFrontierRegression { .. })
        ));
        transaction.rollback().unwrap();

        assert_eq!(
            scan_frontier_for_chain_on(&conn, 1, 1).unwrap(),
            Some(start)
        );
        assert_eq!(cursor_on(&conn, subject).unwrap(), None);
    }
}
