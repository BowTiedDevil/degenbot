//! Durable V4 archive-delta replay sidecar (CJVB5O lane B).
//!
//! A separate SQLite database (never the main degenbot DB), WAL +
//! `synchronous=FULL`, identity-bound to one `(chain, manager, topic0,
//! deploy_block, from_block, pin_block, pin_hash)` replay. Opening with a
//! mismatched identity refuses; there is no auto-reset path — a wrong-identity
//! or unrecognized file is never mutated into a fresh sidecar.
//!
//! Storage shape is deliberately per-range: each committed range stores its
//! checkpoint AND its already-aggregated per-(manager, pool, tick) deltas in
//! ONE `BEGIN IMMEDIATE` transaction, so a checkpoint exists iff its deltas
//! exist. There is no global tick-totals table and no read-modify-write merge:
//! final verification streams these per-range rows ordered by
//! `(manager, pool_id, tick, range_start, range_end)` and accumulates them
//! itself. `net`/`gross` are canonical signed-decimal `I256` text; per-range
//! `gross` is a signed accumulation and may legitimately be negative inside a
//! single range (only the final summed gross is a non-negative liquidity).
//!
//! This module owns storage only: no RPC, no log decoding. Callers hand in
//! already-decoded, already-aggregated deltas; they are sorted before insert.
//!
//! The byte cap is a conservative bound, not an exact predictor. The
//! projection starts from current on-disk bytes — the main file plus its
//! `-wal` and `-shm` siblings (the main file length already equals
//! `page_count * page_size`, freelist pages included, so file sizes
//! subsume page accounting) — and charges each new delta row a fixed
//! overhead calibrated above the pilot's measured ~269 B/row of file
//! growth, plus its exact decimal-text lengths. Residual slack is
//! deliberate and one-sided: B-tree page fill/split waste and WAL frames
//! awaiting checkpoint vary with commit shape, so the projection may
//! refuse a commit whose actual growth would have fit under the cap,
//! but it is calibrated to refuse before the cap is exceeded in practice
//! instead of admitting well beyond the configured disk.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::primitives::{Address, B256, I256};
use rusqlite::{
    params, Connection, OptionalExtension, Params, Statement, Transaction, TransactionBehavior,
};

use crate::integer_column::integer_column;

/// The only sidecar schema version this build reads and writes.
pub const V4_REPLAY_SIDECAR_SCHEMA_VERSION: i64 = 1;

/// Suffix appended to a main database path to name its replay sidecar:
/// `<main>.v4replay.sidecar.db`.
pub const V4_REPLAY_SIDECAR_SUFFIX: &str = ".v4replay.sidecar.db";

const META_DDL: &str = "CREATE TABLE replay_meta (\n    id INTEGER PRIMARY KEY CHECK (id = 1),\n    schema_version INTEGER NOT NULL,\n    chain_id INTEGER NOT NULL,\n    manager BLOB NOT NULL CHECK (length(manager) = 20),\n    topic0 BLOB NOT NULL CHECK (length(topic0) = 32),\n    deploy_block INTEGER NOT NULL,\n    from_block INTEGER NOT NULL,\n    pin_block INTEGER NOT NULL,\n    pin_hash BLOB NOT NULL CHECK (length(pin_hash) = 32),\n    status TEXT NOT NULL CHECK (status IN ('scanning', 'complete', 'failed')),\n    total_logs INTEGER NOT NULL DEFAULT 0,\n    total_bytes INTEGER NOT NULL DEFAULT 0,\n    max_sidecar_bytes INTEGER NOT NULL,\n    created_at INTEGER NOT NULL,\n    completed_at INTEGER\n);";

const RANGES_DDL: &str = "CREATE TABLE ranges (\n    range_start INTEGER NOT NULL,\n    range_end INTEGER NOT NULL,\n    logs INTEGER NOT NULL,\n    digest BLOB NOT NULL CHECK (length(digest) = 32),\n    bytes INTEGER NOT NULL,\n    requests INTEGER NOT NULL,\n    retries INTEGER NOT NULL,\n    completed_at INTEGER NOT NULL,\n    PRIMARY KEY (range_start, range_end),\n    CHECK (range_start <= range_end)\n);";

const TICK_DELTAS_DDL: &str = "CREATE TABLE tick_deltas (\n    manager BLOB NOT NULL,\n    pool_id BLOB NOT NULL,\n    tick INTEGER NOT NULL,\n    range_start INTEGER NOT NULL,\n    range_end INTEGER NOT NULL,\n    net TEXT NOT NULL,\n    gross TEXT NOT NULL,\n    PRIMARY KEY (manager, pool_id, tick, range_start, range_end),\n    FOREIGN KEY (range_start, range_end) REFERENCES ranges (range_start, range_end)\n) WITHOUT ROWID;";

const META_COLUMNS: &str = "schema_version, chain_id, manager, topic0, deploy_block, from_block, pin_block, pin_hash, status, total_logs, total_bytes, max_sidecar_bytes, created_at, completed_at";

/// Errors from the V4 replay sidecar. Messages never carry endpoint URLs or
/// credentials — this module has no network surface at all.
#[derive(Debug)]
pub enum V4ReplayError {
    /// A SQLite failure.
    Sqlite(rusqlite::Error),
    /// A filesystem failure (size probe for the byte cap, existence checks).
    Io(std::io::Error),
    /// `create` named a path that already holds a sidecar. Never auto-reset.
    AlreadyExists(PathBuf),
    /// `open` named a path with no sidecar file.
    NotFound(PathBuf),
    /// The file holds no `replay_meta` row: not a sidecar this build created.
    MissingMeta,
    /// The stored schema version is not one this build supports.
    UnsupportedSchemaVersion {
        /// The version stored in the file.
        stored: i64,
        /// The version this build supports.
        supported: i64,
    },
    /// An identity field disagrees with the stored sidecar identity.
    IdentityMismatch {
        /// Which identity field mismatched.
        field: &'static str,
        /// The caller's expected rendering.
        expected: String,
        /// The stored rendering.
        actual: String,
    },
    /// The supplied identity is internally inconsistent (block ordering).
    InvalidIdentity(String),
    /// A stored/requested value cannot be represented canonically.
    Decode(String),
    /// A range overlaps an already-committed checkpoint.
    Overlap {
        /// The refused range start (inclusive).
        range_start: u64,
        /// The refused range end (inclusive).
        range_end: u64,
        /// The conflicting committed range start (inclusive).
        conflicting_start: u64,
        /// The conflicting committed range end (inclusive).
        conflicting_end: u64,
    },
    /// A range lies outside the identity's `[from_block, pin_block]` window.
    OutOfBounds {
        /// The refused range start (inclusive).
        range_start: u64,
        /// The refused range end (inclusive).
        range_end: u64,
    },
    /// A commit argument is malformed (inverted range, wrong manager,
    /// duplicate delta key within the range).
    InvalidCommit(String),
    /// The projected sidecar size would exceed the configured byte cap;
    /// nothing was written.
    ByteCapExceeded {
        /// Projected size in bytes: current main+WAL+SHM file bytes plus the
        /// conservative per-row estimate for the refused commit.
        projected_bytes: u64,
        /// The configured cap in bytes.
        max_sidecar_bytes: u64,
    },
    /// `mark_complete` was requested over a range window that still has gaps.
    NotGapless {
        /// The uncovered inclusive intervals within `[from_block, pin_block]`.
        gaps: Vec<BlockRange>,
    },
    /// The operation is not admitted in the sidecar's current status.
    InvalidStatus {
        /// The stored status rendering.
        status: String,
        /// What was attempted.
        operation: &'static str,
    },
    /// Test-only injected commit failure (see the module tests).
    InjectedFailure,
}

impl fmt::Display for V4ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "v4 replay sidecar sqlite error: {e}"),
            Self::Io(e) => write!(f, "v4 replay sidecar io error: {e}"),
            Self::AlreadyExists(p) => write!(f, "v4 replay sidecar already exists at {} (refusing to reset)", p.display()),
            Self::NotFound(p) => write!(f, "v4 replay sidecar not found at {}", p.display()),
            Self::MissingMeta => write!(f, "v4 replay sidecar holds no replay_meta row"),
            Self::UnsupportedSchemaVersion { stored, supported } => write!(f, "v4 replay sidecar schema version {stored} is unsupported (this build supports {supported})"),
            Self::IdentityMismatch { field, expected, actual } => write!(f, "v4 replay sidecar identity mismatch on {field}: expected {expected}, stored {actual}"),
            Self::InvalidIdentity(m) => write!(f, "invalid v4 replay identity: {m}"),
            Self::Decode(m) => write!(f, "v4 replay sidecar decode error: {m}"),
            Self::Overlap { range_start, range_end, conflicting_start, conflicting_end } => write!(f, "v4 replay range [{range_start}, {range_end}] overlaps committed range [{conflicting_start}, {conflicting_end}]"),
            Self::OutOfBounds { range_start, range_end } => write!(f, "v4 replay range [{range_start}, {range_end}] lies outside the pinned [from_block, pin_block] window"),
            Self::InvalidCommit(m) => write!(f, "invalid v4 replay range commit: {m}"),
            Self::ByteCapExceeded { projected_bytes, max_sidecar_bytes } => write!(f, "v4 replay sidecar byte cap exceeded: projected {projected_bytes} bytes over cap {max_sidecar_bytes}"),
            Self::NotGapless { gaps } => write!(f, "v4 replay sidecar is not gapless over the pinned window ({} gap(s))", gaps.len()),
            Self::InvalidStatus { status, operation } => write!(f, "v4 replay sidecar in status {status} refuses {operation}"),
            Self::InjectedFailure => write!(f, "v4 replay sidecar injected commit failure (test hook)"),
        }
    }
}

impl std::error::Error for V4ReplayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for V4ReplayError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<std::io::Error> for V4ReplayError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<crate::integer_column::IntegerColumnRange> for V4ReplayError {
    fn from(error: crate::integer_column::IntegerColumnRange) -> Self {
        Self::Decode(format!("integer column out of range: {error}"))
    }
}

/// Convenience result alias for the sidecar surface.
pub type V4ReplayResult<T> = Result<T, V4ReplayError>;

/// The sidecar path for a main database path: `<main>.v4replay.sidecar.db`.
#[must_use]
pub fn v4_replay_sidecar_path(main_db: &Path) -> PathBuf {
    let mut s = main_db.as_os_str().to_owned();
    s.push(V4_REPLAY_SIDECAR_SUFFIX);
    PathBuf::from(s)
}

/// Lifecycle status of one replay sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayStatus {
    /// Ranges are still being committed; gaps may exist.
    Scanning,
    /// The pinned window is gapless; set only by `mark_complete` over a
    /// verified-gapless window.
    Complete,
    /// The scan was abandoned as failed; terminal for commits.
    Failed,
}

impl ReplayStatus {
    /// The stored `status` rendering.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scanning => "scanning",
            Self::Complete => "complete",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> V4ReplayResult<Self> {
        match s {
            "scanning" => Ok(Self::Scanning),
            "complete" => Ok(Self::Complete),
            "failed" => Ok(Self::Failed),
            other => Err(V4ReplayError::Decode(format!(
                "unknown replay status {other:?}"
            ))),
        }
    }
}

/// The identity a sidecar is bound to. Every field must match on open; a
/// mismatch refuses and nothing is reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayIdentity {
    /// Sidecar schema version; [`ReplayIdentity::new`] sets the supported one.
    pub schema_version: i64,
    /// EVM chain id.
    pub chain_id: u64,
    /// The PoolManager contract address.
    pub manager: Address,
    /// keccak256 of the ModifyLiquidity event signature (topic0).
    pub topic0: B256,
    /// The manager deployment block.
    pub deploy_block: u64,
    /// First block of the replay window (inclusive).
    pub from_block: u64,
    /// Last block of the replay window (inclusive), the pinned head.
    pub pin_block: u64,
    /// Block hash at `pin_block`.
    pub pin_hash: B256,
}

impl ReplayIdentity {
    /// Build an identity at the supported schema version, validating the
    /// block ordering `deploy_block <= from_block <= pin_block`.
    ///
    /// # Errors
    ///
    /// [`V4ReplayError::InvalidIdentity`] on inverted block bounds.
    pub fn new(
        chain_id: u64,
        manager: Address,
        topic0: B256,
        deploy_block: u64,
        from_block: u64,
        pin_block: u64,
        pin_hash: B256,
    ) -> V4ReplayResult<Self> {
        let identity = Self {
            schema_version: V4_REPLAY_SIDECAR_SCHEMA_VERSION,
            chain_id,
            manager,
            topic0,
            deploy_block,
            from_block,
            pin_block,
            pin_hash,
        };
        identity.validate()?;
        Ok(identity)
    }

    fn validate(&self) -> V4ReplayResult<()> {
        if self.schema_version != V4_REPLAY_SIDECAR_SCHEMA_VERSION {
            return Err(V4ReplayError::UnsupportedSchemaVersion {
                stored: self.schema_version,
                supported: V4_REPLAY_SIDECAR_SCHEMA_VERSION,
            });
        }
        if self.deploy_block > self.from_block {
            return Err(V4ReplayError::InvalidIdentity(format!(
                "deploy_block {} is after from_block {}",
                self.deploy_block, self.from_block
            )));
        }
        if self.from_block > self.pin_block {
            return Err(V4ReplayError::InvalidIdentity(format!(
                "from_block {} is after pin_block {}",
                self.from_block, self.pin_block
            )));
        }
        Ok(())
    }
}

/// The stored sidecar metadata row: identity, status, totals, byte cap, and
/// created/completed unix-second timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayMeta {
    /// Sidecar schema version.
    pub schema_version: i64,
    /// EVM chain id.
    pub chain_id: u64,
    /// The PoolManager contract address.
    pub manager: Address,
    /// ModifyLiquidity topic0.
    pub topic0: B256,
    /// The manager deployment block.
    pub deploy_block: u64,
    /// First replayed block (inclusive).
    pub from_block: u64,
    /// Pinned last replayed block (inclusive).
    pub pin_block: u64,
    /// Block hash at `pin_block`.
    pub pin_hash: B256,
    /// Lifecycle status.
    pub status: ReplayStatus,
    /// Sum of committed range log counts.
    pub total_logs: u64,
    /// Sum of committed range response byte counts.
    pub total_bytes: u64,
    /// The persisted on-disk byte cap enforced at every range commit.
    pub max_sidecar_bytes: u64,
    /// Creation time, unix seconds.
    pub created_at: i64,
    /// Completion time, unix seconds; set only when status becomes complete.
    pub completed_at: Option<i64>,
}

impl ReplayMeta {
    /// The identity this meta is bound to.
    #[must_use]
    pub fn identity(&self) -> ReplayIdentity {
        ReplayIdentity {
            schema_version: self.schema_version,
            chain_id: self.chain_id,
            manager: self.manager,
            topic0: self.topic0,
            deploy_block: self.deploy_block,
            from_block: self.from_block,
            pin_block: self.pin_block,
            pin_hash: self.pin_hash,
        }
    }
}

/// One already-aggregated per-range tick delta, as handed to
/// [`V4ReplaySidecar::commit_range`]. The range itself is implied by the
/// commit; rows are stored under that range's bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4ReplayDelta {
    /// The PoolManager the event came from; must equal the sidecar identity's manager.
    pub manager: Address,
    /// The V4 pool id (bytes32).
    pub pool_id: B256,
    /// The tick being credited/debited.
    pub tick: i32,
    /// Signed net liquidity delta for this range.
    pub net: I256,
    /// Signed gross accumulation for this range; may be negative within one
    /// range (meaningful only after summing across ranges).
    pub gross: I256,
}

/// One committed range, as stored. `completed_at` is assigned by the sidecar
/// at commit time (unix seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeCheckpoint {
    /// First block (inclusive).
    pub range_start: u64,
    /// Last block (inclusive).
    pub range_end: u64,
    /// ModifyLiquidity logs seen in the range.
    pub logs: u64,
    /// Canonical per-range digest supplied by the scanner.
    pub digest: B256,
    /// Response bytes fetched for the range.
    pub bytes: u64,
    /// Requests issued for the range (including hint probes).
    pub requests: u64,
    /// Retries consumed by the range.
    pub retries: u64,
    /// Commit time, unix seconds.
    pub completed_at: i64,
}

/// The input to one range commit: a checkpoint (minus its sidecar-assigned
/// `completed_at`) plus that range's aggregated deltas. Deltas may arrive in
/// any order; they are sorted by `(manager, pool_id, tick)` before insert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeCommit {
    /// First block (inclusive).
    pub range_start: u64,
    /// Last block (inclusive).
    pub range_end: u64,
    /// ModifyLiquidity logs seen in the range.
    pub logs: u64,
    /// Canonical per-range digest supplied by the scanner.
    pub digest: B256,
    /// Response bytes fetched for the range.
    pub bytes: u64,
    /// Requests issued for the range (including hint probes).
    pub requests: u64,
    /// Retries consumed by the range.
    pub retries: u64,
    /// The range's aggregated deltas; empty is a legitimate empty range.
    pub deltas: Vec<V4ReplayDelta>,
}

/// A stored per-range delta row, as streamed back by the visitation doors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4ReplayDeltaRecord {
    /// The PoolManager the event came from.
    pub manager: Address,
    /// The V4 pool id (bytes32).
    pub pool_id: B256,
    /// The tick.
    pub tick: i32,
    /// Range first block (inclusive) this delta was committed under.
    pub range_start: u64,
    /// Range last block (inclusive) this delta was committed under.
    pub range_end: u64,
    /// Signed net liquidity for that range.
    pub net: I256,
    /// Signed gross accumulation for that range.
    pub gross: I256,
}

/// An inclusive block interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BlockRange {
    /// First block (inclusive).
    pub start: u64,
    /// Last block (inclusive).
    pub end: u64,
}

/// Coverage of the pinned `[from_block, pin_block]` window: the committed
/// ranges and the still-uncovered gaps between them (the resume claim set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    /// Window first block (inclusive).
    pub from_block: u64,
    /// Window last block (inclusive).
    pub pin_block: u64,
    /// Committed ranges, ordered by start.
    pub ranges: Vec<BlockRange>,
    /// Uncovered inclusive intervals, ordered by start.
    pub gaps: Vec<BlockRange>,
}

impl Coverage {
    /// Whether the window is fully covered by committed ranges.
    #[must_use]
    pub fn is_gapless(&self) -> bool {
        self.gaps.is_empty()
    }
}

fn now_unix_seconds() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => match integer_column(elapsed.as_secs()) {
            Ok(seconds) => seconds,
            Err(_) => i64::MAX,
        },
        Err(_) => i64::MAX,
    }
}

fn apply_sidecar_pragmas(conn: &Connection) -> V4ReplayResult<()> {
    conn.pragma_update(None, "busy_timeout", "30000")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.query_row("PRAGMA journal_mode=WAL;", [], |row| {
        row.get::<_, String>(0)
    })?;
    Ok(())
}

fn address_from_blob(bytes: &[u8]) -> V4ReplayResult<Address> {
    if bytes.len() != 20 {
        return Err(V4ReplayError::Decode(format!(
            "manager blob has {} bytes, expected 20",
            bytes.len()
        )));
    }
    Ok(Address::from_slice(bytes))
}

fn b256_from_blob(bytes: &[u8], field: &str) -> V4ReplayResult<B256> {
    if bytes.len() != 32 {
        return Err(V4ReplayError::Decode(format!(
            "{field} blob has {} bytes, expected 32",
            bytes.len()
        )));
    }
    Ok(B256::from_slice(bytes))
}

fn i256_from_canonical(text: &str, field: &str) -> V4ReplayResult<I256> {
    let value = I256::from_dec_str(text).map_err(|e| {
        V4ReplayError::Decode(format!(
            "{field} value {text:?} is not a signed decimal: {e}"
        ))
    })?;
    if value.to_string() != text {
        return Err(V4ReplayError::Decode(format!(
            "{field} value {text:?} is not canonical decimal"
        )));
    }
    Ok(value)
}

fn u64_from_i64(value: i64, field: &str) -> V4ReplayResult<u64> {
    u64::try_from(value)
        .map_err(|_| V4ReplayError::Decode(format!("{field} value {value} is negative")))
}

fn meta_from_row(row: &rusqlite::Row<'_>) -> V4ReplayResult<ReplayMeta> {
    Ok(ReplayMeta {
        schema_version: row.get(0)?,
        chain_id: u64_from_i64(row.get(1)?, "chain_id")?,
        manager: address_from_blob(&row.get::<_, Vec<u8>>(2)?)?,
        topic0: b256_from_blob(&row.get::<_, Vec<u8>>(3)?, "topic0")?,
        deploy_block: u64_from_i64(row.get(4)?, "deploy_block")?,
        from_block: u64_from_i64(row.get(5)?, "from_block")?,
        pin_block: u64_from_i64(row.get(6)?, "pin_block")?,
        pin_hash: b256_from_blob(&row.get::<_, Vec<u8>>(7)?, "pin_hash")?,
        status: ReplayStatus::parse(&row.get::<_, String>(8)?)?,
        total_logs: u64_from_i64(row.get(9)?, "total_logs")?,
        total_bytes: u64_from_i64(row.get(10)?, "total_bytes")?,
        max_sidecar_bytes: u64_from_i64(row.get(11)?, "max_sidecar_bytes")?,
        created_at: row.get(12)?,
        completed_at: row.get(13)?,
    })
}

fn read_meta(conn: &Connection) -> V4ReplayResult<Option<ReplayMeta>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {META_COLUMNS} FROM replay_meta WHERE id = 1"
    ))?;
    let mut rows = stmt.query([])?;
    match rows.next()? {
        Some(row) => Ok(Some(meta_from_row(row)?)),
        None => Ok(None),
    }
}

fn check_identity(expected: &ReplayIdentity, stored: &ReplayMeta) -> V4ReplayResult<()> {
    if stored.schema_version != V4_REPLAY_SIDECAR_SCHEMA_VERSION {
        return Err(V4ReplayError::UnsupportedSchemaVersion {
            stored: stored.schema_version,
            supported: V4_REPLAY_SIDECAR_SCHEMA_VERSION,
        });
    }
    if expected.schema_version != V4_REPLAY_SIDECAR_SCHEMA_VERSION {
        return Err(V4ReplayError::UnsupportedSchemaVersion {
            stored: expected.schema_version,
            supported: V4_REPLAY_SIDECAR_SCHEMA_VERSION,
        });
    }
    let mismatches: [(&'static str, String, String); 7] = [
        (
            "chain_id",
            expected.chain_id.to_string(),
            stored.chain_id.to_string(),
        ),
        (
            "manager",
            expected.manager.to_string(),
            stored.manager.to_string(),
        ),
        (
            "topic0",
            expected.topic0.to_string(),
            stored.topic0.to_string(),
        ),
        (
            "deploy_block",
            expected.deploy_block.to_string(),
            stored.deploy_block.to_string(),
        ),
        (
            "from_block",
            expected.from_block.to_string(),
            stored.from_block.to_string(),
        ),
        (
            "pin_block",
            expected.pin_block.to_string(),
            stored.pin_block.to_string(),
        ),
        (
            "pin_hash",
            expected.pin_hash.to_string(),
            stored.pin_hash.to_string(),
        ),
    ];
    for (field, expected_s, actual_s) in mismatches {
        if expected_s != actual_s {
            return Err(V4ReplayError::IdentityMismatch {
                field,
                expected: expected_s,
                actual: actual_s,
            });
        }
    }
    Ok(())
}

fn checkpoint_from_row(row: &rusqlite::Row<'_>) -> V4ReplayResult<RangeCheckpoint> {
    Ok(RangeCheckpoint {
        range_start: u64_from_i64(row.get(0)?, "range_start")?,
        range_end: u64_from_i64(row.get(1)?, "range_end")?,
        logs: u64_from_i64(row.get(2)?, "logs")?,
        digest: b256_from_blob(&row.get::<_, Vec<u8>>(3)?, "digest")?,
        bytes: u64_from_i64(row.get(4)?, "bytes")?,
        requests: u64_from_i64(row.get(5)?, "requests")?,
        retries: u64_from_i64(row.get(6)?, "retries")?,
        completed_at: row.get(7)?,
    })
}

fn delta_record_from_row(row: &rusqlite::Row<'_>) -> V4ReplayResult<V4ReplayDeltaRecord> {
    Ok(V4ReplayDeltaRecord {
        manager: address_from_blob(&row.get::<_, Vec<u8>>(0)?)?,
        pool_id: b256_from_blob(&row.get::<_, Vec<u8>>(1)?, "pool_id")?,
        tick: row.get(2)?,
        range_start: u64_from_i64(row.get(3)?, "range_start")?,
        range_end: u64_from_i64(row.get(4)?, "range_end")?,
        net: i256_from_canonical(&row.get::<_, String>(5)?, "net")?,
        gross: i256_from_canonical(&row.get::<_, String>(6)?, "gross")?,
    })
}

/// Fixed per-row overhead charged by the byte-cap projection, before the
/// exact `net`/`gross` text lengths. The row's fixed keys
/// (20 B manager + 32 B pool id), record header, and cell overhead are
/// ~90 B; the remainder is calibrated slack for B-tree page fill/split
/// waste, freelist pages, and WAL dirty-page frames between checkpoints.
/// The pilot measured ~269 B/row of total file growth for representative
/// rows (text included); the previous 108 B fixed term estimated only
/// ~116-184 B/row and systematically understated growth, so a 200 GiB cap
/// admitted roughly 1.5-2.3x that much disk before refusing. At 320 B
/// fixed, even the shortest-text row's estimate sits above the pilot
/// mean, with the actual text lengths charged on top byte-for-byte.
const DELTA_ROW_FIXED_OVERHEAD_BYTES: u64 = 320;

/// Fixed charge per committed range (checkpoint row plus the meta totals
/// update): one database page. Conservative for small ranges and
/// negligible for the large ranges a full-history scan commits.
const RANGE_COMMIT_OVERHEAD_BYTES: u64 = 4096;

/// Conservative on-disk bytes one encoded delta row will occupy (fixed
/// overhead plus exact decimal-text lengths). Used only for the projected
/// byte-cap check; see [`DELTA_ROW_FIXED_OVERHEAD_BYTES`] for calibration.
fn estimated_delta_bytes(net: &str, gross: &str) -> u64 {
    DELTA_ROW_FIXED_OVERHEAD_BYTES + net.len() as u64 + gross.len() as u64
}

fn gaps_over(from_block: u64, pin_block: u64, ranges: &[BlockRange]) -> Vec<BlockRange> {
    let mut gaps = Vec::new();
    let mut cursor = from_block;
    for range in ranges {
        if range.start > cursor {
            gaps.push(BlockRange {
                start: cursor,
                end: range.start - 1,
            });
        }
        cursor = cursor.max(range.end.saturating_add(1));
        if cursor > pin_block {
            break;
        }
    }
    if cursor <= pin_block {
        gaps.push(BlockRange {
            start: cursor,
            end: pin_block,
        });
    }
    gaps
}

fn stream_deltas<P: Params>(
    stmt: &mut Statement<'_>,
    bind: P,
    visitor: &mut dyn FnMut(&V4ReplayDeltaRecord) -> V4ReplayResult<()>,
) -> V4ReplayResult<u64> {
    let mut rows = stmt.query(bind)?;
    let mut visited = 0u64;
    while let Some(row) = rows.next()? {
        let record = delta_record_from_row(row)?;
        visitor(&record)?;
        visited += 1;
    }
    Ok(visited)
}

/// A durable V4 replay sidecar handle: one connection, one pinned identity,
/// single writer. Reads re-query the stored meta row; writes are the typed
/// doors below, each committing its checkpoint and deltas atomically.
pub struct V4ReplaySidecar {
    conn: Connection,
    path: Option<PathBuf>,
    identity: ReplayIdentity,
    max_sidecar_bytes: u64,
}

impl fmt::Debug for V4ReplaySidecar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V4ReplaySidecar")
            .field("path", &self.path)
            .field("identity", &self.identity)
            .field("max_sidecar_bytes", &self.max_sidecar_bytes)
            .finish_non_exhaustive()
    }
}

impl V4ReplaySidecar {
    /// Create a fresh sidecar at `path` bound to `identity`, enforcing the
    /// persisted `max_sidecar_bytes` cap at every commit. Refuses if `path`
    /// already holds a non-empty file — a sidecar is never auto-reset; use
    /// [`V4ReplaySidecar::open`] to resume one.
    ///
    /// # Errors
    ///
    /// [`V4ReplayError::AlreadyExists`] on an occupied path,
    /// [`V4ReplayError::InvalidIdentity`] on inverted bounds, otherwise the
    /// underlying SQLite/io failure.
    pub fn create(
        path: &Path,
        identity: ReplayIdentity,
        max_sidecar_bytes: u64,
    ) -> V4ReplayResult<Self> {
        identity.validate()?;
        if let Ok(metadata) = std::fs::metadata(path) {
            if metadata.len() > 0 {
                return Err(V4ReplayError::AlreadyExists(path.to_path_buf()));
            }
        }
        let conn = Connection::open(path)?;
        Self::init(conn, Some(path.to_path_buf()), identity, max_sidecar_bytes)
    }

    /// Open an existing sidecar, refusing unless every identity field matches
    /// the stored meta. Never creates tables and never resets: a missing file
    /// is [`V4ReplayError::NotFound`] and a file without `replay_meta` is
    /// [`V4ReplayError::MissingMeta`].
    ///
    /// # Errors
    ///
    /// [`V4ReplayError::IdentityMismatch`] /
    /// [`V4ReplayError::UnsupportedSchemaVersion`] on identity drift,
    /// otherwise the underlying SQLite/io failure.
    pub fn open(path: &Path, expected: &ReplayIdentity) -> V4ReplayResult<Self> {
        expected.validate()?;
        match std::fs::metadata(path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(V4ReplayError::NotFound(path.to_path_buf()))
            }
            Err(e) => return Err(e.into()),
        }
        let conn = Connection::open(path)?;
        apply_sidecar_pragmas(&conn)?;
        let stored = read_meta(&conn)?.ok_or(V4ReplayError::MissingMeta)?;
        check_identity(expected, &stored)?;
        Ok(Self {
            conn,
            path: Some(path.to_path_buf()),
            identity: expected.clone(),
            max_sidecar_bytes: stored.max_sidecar_bytes,
        })
    }

    /// Create an in-memory sidecar (unit tests and ephemeral scanner tests).
    /// Same schema and commit discipline; the byte-cap projection counts only
    /// the conservative estimated new row bytes (no files exist to measure).
    ///
    /// # Errors
    ///
    /// As [`V4ReplaySidecar::create`].
    pub fn open_in_memory(
        identity: ReplayIdentity,
        max_sidecar_bytes: u64,
    ) -> V4ReplayResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn, None, identity, max_sidecar_bytes)
    }

    fn init(
        mut conn: Connection,
        path: Option<PathBuf>,
        identity: ReplayIdentity,
        max_sidecar_bytes: u64,
    ) -> V4ReplayResult<Self> {
        identity.validate()?;
        apply_sidecar_pragmas(&conn)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(META_DDL)?;
        tx.execute_batch(RANGES_DDL)?;
        tx.execute_batch(TICK_DELTAS_DDL)?;
        tx.execute(
            "INSERT INTO replay_meta (id, schema_version, chain_id, manager, topic0, deploy_block, from_block, pin_block, pin_hash, status, total_logs, total_bytes, max_sidecar_bytes, created_at, completed_at) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'scanning', 0, 0, ?9, ?10, NULL)",
            params![identity.schema_version, integer_column(identity.chain_id)?, identity.manager.as_slice(), identity.topic0.as_slice(), integer_column(identity.deploy_block)?, integer_column(identity.from_block)?, integer_column(identity.pin_block)?, identity.pin_hash.as_slice(), integer_column(max_sidecar_bytes)?, now_unix_seconds()],
        )?;
        tx.commit()?;
        Ok(Self {
            conn,
            path,
            identity,
            max_sidecar_bytes,
        })
    }

    /// The file path this sidecar is bound to, if file-backed.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The identity this handle was opened/created with (already verified
    /// against the stored meta).
    #[must_use]
    pub fn identity(&self) -> &ReplayIdentity {
        &self.identity
    }

    /// The persisted byte cap enforced at every commit.
    #[must_use]
    pub fn max_sidecar_bytes(&self) -> u64 {
        self.max_sidecar_bytes
    }

    /// The current stored meta row (status and totals are always re-read).
    ///
    /// # Errors
    ///
    /// [`V4ReplayError::MissingMeta`] if the row vanished, else SQLite/decode failures.
    pub fn meta(&self) -> V4ReplayResult<ReplayMeta> {
        read_meta(&self.conn)?.ok_or(V4ReplayError::MissingMeta)
    }

    /// Committed range checkpoints, ordered by `range_start`.
    ///
    /// # Errors
    ///
    /// SQLite/decode failures.
    pub fn ranges(&self) -> V4ReplayResult<Vec<RangeCheckpoint>> {
        let mut stmt = self.conn.prepare("SELECT range_start, range_end, logs, digest, bytes, requests, retries, completed_at FROM ranges ORDER BY range_start ASC, range_end ASC")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(checkpoint_from_row(row)?);
        }
        Ok(out)
    }

    /// The checkpoint for one exact committed range, if present.
    ///
    /// # Errors
    ///
    /// SQLite/decode failures.
    pub fn range_checkpoint(
        &self,
        range_start: u64,
        range_end: u64,
    ) -> V4ReplayResult<Option<RangeCheckpoint>> {
        let mut stmt = self.conn.prepare("SELECT range_start, range_end, logs, digest, bytes, requests, retries, completed_at FROM ranges WHERE range_start = ?1 AND range_end = ?2")?;
        let mut rows = stmt.query(params![
            integer_column(range_start)?,
            integer_column(range_end)?
        ])?;
        match rows.next()? {
            Some(row) => Ok(Some(checkpoint_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Coverage of `[from_block, pin_block]`: committed ranges plus the
    /// uncovered gaps a resumed scanner must claim.
    ///
    /// # Errors
    ///
    /// SQLite/decode failures.
    pub fn coverage(&self) -> V4ReplayResult<Coverage> {
        let meta = self.meta()?;
        let ranges: Vec<BlockRange> = self
            .ranges()?
            .iter()
            .map(|c| BlockRange {
                start: c.range_start,
                end: c.range_end,
            })
            .collect();
        let gaps = gaps_over(meta.from_block, meta.pin_block, &ranges);
        Ok(Coverage {
            from_block: meta.from_block,
            pin_block: meta.pin_block,
            ranges,
            gaps,
        })
    }

    /// Just the uncovered gaps of [`V4ReplaySidecar::coverage`], in order.
    ///
    /// # Errors
    ///
    /// SQLite/decode failures.
    pub fn gaps(&self) -> V4ReplayResult<Vec<BlockRange>> {
        Ok(self.coverage()?.gaps)
    }

    /// Current on-disk bytes: the main file plus its `-wal` and `-shm`
    /// siblings. The main file length subsumes SQLite page accounting —
    /// it equals `page_count * page_size`, freelist pages included — and
    /// omitting `-shm` (a fixed 32 KiB once WAL mode is active) would
    /// understate the projection base.
    fn current_file_bytes(&self) -> u64 {
        let Some(path) = &self.path else { return 0 };
        let mut total = std::fs::metadata(path).map_or(0, |m| m.len());
        total += std::fs::metadata(format!("{}-wal", path.display())).map_or(0, |m| m.len());
        total += std::fs::metadata(format!("{}-shm", path.display())).map_or(0, |m| m.len());
        total
    }

    /// Commit one range atomically: overlap refusal, checkpoint insert, all
    /// (sorted) deltas, and the meta totals update in ONE `BEGIN IMMEDIATE`
    /// transaction. Any refusal or failure rolls the whole range back — a
    /// checkpoint exists iff its deltas do. Empty `deltas` commits an empty
    /// range. Ranges must lie inside `[from_block, pin_block]`; a repeated
    /// commit of the same range is an overlap refusal, never a double apply.
    ///
    /// The byte cap is checked before the transaction opens: on overflow
    /// nothing is written and there is no transaction to roll back. The
    /// projection is current main+WAL+SHM file bytes plus the conservative
    /// per-row estimate; it is a bound with residual slack, so it may
    /// refuse a commit whose actual file growth would have fit.
    ///
    /// # Errors
    ///
    /// See [`V4ReplayError`]: overlap, out-of-bounds, invalid commit, byte
    /// cap, invalid status, or the underlying SQLite failure.
    pub fn commit_range(&mut self, commit: RangeCommit) -> V4ReplayResult<RangeCheckpoint> {
        self.commit_range_inner(commit, None)
    }

    fn commit_range_inner(
        &mut self,
        mut commit: RangeCommit,
        fail_after_deltas: Option<usize>,
    ) -> V4ReplayResult<RangeCheckpoint> {
        if commit.range_start > commit.range_end {
            return Err(V4ReplayError::InvalidCommit(format!(
                "range_start {} is after range_end {}",
                commit.range_start, commit.range_end
            )));
        }
        if commit.range_start < self.identity.from_block
            || commit.range_end > self.identity.pin_block
        {
            return Err(V4ReplayError::OutOfBounds {
                range_start: commit.range_start,
                range_end: commit.range_end,
            });
        }
        commit.deltas.sort_by(|a, b| {
            a.manager
                .cmp(&b.manager)
                .then_with(|| a.pool_id.cmp(&b.pool_id))
                .then_with(|| a.tick.cmp(&b.tick))
        });
        for delta in &commit.deltas {
            if delta.manager != self.identity.manager {
                return Err(V4ReplayError::InvalidCommit(format!(
                    "delta manager {} does not match the sidecar identity manager {}",
                    delta.manager, self.identity.manager
                )));
            }
        }
        for pair in commit.deltas.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if a.manager == b.manager && a.pool_id == b.pool_id && a.tick == b.tick {
                return Err(V4ReplayError::InvalidCommit(format!(
                    "duplicate delta for (manager, pool_id {}, tick {}) within one range",
                    a.pool_id, a.tick
                )));
            }
        }
        let encoded: Vec<(String, String)> = commit
            .deltas
            .iter()
            .map(|d| (d.net.to_string(), d.gross.to_string()))
            .collect();
        let estimated_new: u64 = encoded
            .iter()
            .map(|(n, g)| estimated_delta_bytes(n, g))
            .sum::<u64>()
            + RANGE_COMMIT_OVERHEAD_BYTES;
        let projected = self.current_file_bytes().saturating_add(estimated_new);
        if projected > self.max_sidecar_bytes {
            return Err(V4ReplayError::ByteCapExceeded {
                projected_bytes: projected,
                max_sidecar_bytes: self.max_sidecar_bytes,
            });
        }
        let completed_at = now_unix_seconds();
        let checkpoint = RangeCheckpoint {
            range_start: commit.range_start,
            range_end: commit.range_end,
            logs: commit.logs,
            digest: commit.digest,
            bytes: commit.bytes,
            requests: commit.requests,
            retries: commit.retries,
            completed_at,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = commit_range_in_tx(&tx, &commit, &encoded, &checkpoint, fail_after_deltas);
        match outcome {
            Ok(()) => {
                tx.commit()?;
                Ok(checkpoint)
            }
            Err(error) => {
                let _ = tx.rollback();
                Err(error)
            }
        }
    }

    /// Mark the sidecar complete. Succeeds only when the pinned window is
    /// gapless; otherwise [`V4ReplayError::NotGapless`] and the status is
    /// unchanged. Idempotent once complete.
    ///
    /// # Errors
    ///
    /// Gap, invalid-status (failed), or SQLite/decode failures.
    pub fn mark_complete(&mut self) -> V4ReplayResult<ReplayMeta> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = mark_complete_in_tx(&tx);
        match outcome {
            Ok(meta) => {
                tx.commit()?;
                Ok(meta)
            }
            Err(error) => {
                let _ = tx.rollback();
                Err(error)
            }
        }
    }

    /// Mark the sidecar failed (terminal for commits). Idempotent once
    /// failed; refuses once complete.
    ///
    /// # Errors
    ///
    /// Invalid-status (complete) or SQLite failures.
    pub fn mark_failed(&mut self) -> V4ReplayResult<ReplayMeta> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = (|| {
            let meta = read_meta(&tx)?.ok_or(V4ReplayError::MissingMeta)?;
            match meta.status {
                ReplayStatus::Complete => Err(V4ReplayError::InvalidStatus {
                    status: meta.status.as_str().to_owned(),
                    operation: "mark_failed",
                }),
                ReplayStatus::Failed => Ok(meta),
                ReplayStatus::Scanning => {
                    tx.execute("UPDATE replay_meta SET status = 'failed' WHERE id = 1", [])?;
                    read_meta(&tx)?.ok_or(V4ReplayError::MissingMeta)
                }
            }
        })();
        match outcome {
            Ok(meta) => {
                tx.commit()?;
                Ok(meta)
            }
            Err(error) => {
                let _ = tx.rollback();
                Err(error)
            }
        }
    }

    /// Stream every stored delta in `(manager, pool_id, tick, range_start,
    /// range_end)` order without loading them all: the visitor is called per
    /// row as the statement cursor advances, and its error stops the stream.
    /// Returns the number of rows visited.
    ///
    /// # Errors
    ///
    /// The visitor's error, or SQLite/decode failures.
    pub fn visit_deltas(
        &self,
        visitor: &mut dyn FnMut(&V4ReplayDeltaRecord) -> V4ReplayResult<()>,
    ) -> V4ReplayResult<u64> {
        let mut stmt = self.conn.prepare("SELECT manager, pool_id, tick, range_start, range_end, net, gross FROM tick_deltas ORDER BY manager ASC, pool_id ASC, tick ASC, range_start ASC, range_end ASC")?;
        stream_deltas(&mut stmt, [], visitor)
    }

    /// Stream one pool's deltas in `(tick, range_start, range_end)` order.
    /// Returns the number of rows visited.
    ///
    /// # Errors
    ///
    /// The visitor's error, or SQLite/decode failures.
    pub fn visit_deltas_for_pool(
        &self,
        manager: Address,
        pool_id: B256,
        visitor: &mut dyn FnMut(&V4ReplayDeltaRecord) -> V4ReplayResult<()>,
    ) -> V4ReplayResult<u64> {
        let mut stmt = self.conn.prepare("SELECT manager, pool_id, tick, range_start, range_end, net, gross FROM tick_deltas WHERE manager = ?1 AND pool_id = ?2 ORDER BY manager ASC, pool_id ASC, tick ASC, range_start ASC, range_end ASC")?;
        stream_deltas(
            &mut stmt,
            params![manager.as_slice(), pool_id.as_slice()],
            visitor,
        )
    }
}

fn commit_range_in_tx(
    tx: &Transaction<'_>,
    commit: &RangeCommit,
    encoded: &[(String, String)],
    checkpoint: &RangeCheckpoint,
    fail_after_deltas: Option<usize>,
) -> V4ReplayResult<()> {
    let meta = read_meta(tx)?.ok_or(V4ReplayError::MissingMeta)?;
    if meta.status != ReplayStatus::Scanning {
        return Err(V4ReplayError::InvalidStatus {
            status: meta.status.as_str().to_owned(),
            operation: "commit_range",
        });
    }
    let conflict: Option<(i64, i64)> = tx.query_row("SELECT range_start, range_end FROM ranges WHERE range_start <= ?1 AND range_end >= ?2 ORDER BY range_start ASC LIMIT 1", params![integer_column(commit.range_end)?, integer_column(commit.range_start)?], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    if let Some((conflict_start, conflict_end)) = conflict {
        return Err(V4ReplayError::Overlap {
            range_start: commit.range_start,
            range_end: commit.range_end,
            conflicting_start: u64_from_i64(conflict_start, "range_start")?,
            conflicting_end: u64_from_i64(conflict_end, "range_end")?,
        });
    }
    tx.execute("INSERT INTO ranges (range_start, range_end, logs, digest, bytes, requests, retries, completed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)", params![integer_column(checkpoint.range_start)?, integer_column(checkpoint.range_end)?, integer_column(checkpoint.logs)?, checkpoint.digest.as_slice(), integer_column(checkpoint.bytes)?, integer_column(checkpoint.requests)?, integer_column(checkpoint.retries)?, checkpoint.completed_at])?;
    if fail_after_deltas == Some(0) {
        return Err(V4ReplayError::InjectedFailure);
    }
    {
        let mut stmt = tx.prepare("INSERT INTO tick_deltas (manager, pool_id, tick, range_start, range_end, net, gross) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?;
        for (index, (delta, (net, gross))) in commit.deltas.iter().zip(encoded.iter()).enumerate() {
            stmt.execute(params![
                delta.manager.as_slice(),
                delta.pool_id.as_slice(),
                delta.tick,
                integer_column(commit.range_start)?,
                integer_column(commit.range_end)?,
                net,
                gross
            ])?;
            if fail_after_deltas == Some(index + 1) {
                return Err(V4ReplayError::InjectedFailure);
            }
        }
    }
    tx.execute("UPDATE replay_meta SET total_logs = total_logs + ?1, total_bytes = total_bytes + ?2 WHERE id = 1", params![integer_column(commit.logs)?, integer_column(commit.bytes)?])?;
    Ok(())
}

fn mark_complete_in_tx(tx: &Transaction<'_>) -> V4ReplayResult<ReplayMeta> {
    let meta = read_meta(tx)?.ok_or(V4ReplayError::MissingMeta)?;
    match meta.status {
        ReplayStatus::Complete => return Ok(meta),
        ReplayStatus::Failed => {
            return Err(V4ReplayError::InvalidStatus {
                status: meta.status.as_str().to_owned(),
                operation: "mark_complete",
            })
        }
        ReplayStatus::Scanning => {}
    }
    let ranges = {
        let mut stmt = tx.prepare(
            "SELECT range_start, range_end FROM ranges ORDER BY range_start ASC, range_end ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut ranges = Vec::new();
        while let Some(row) = rows.next()? {
            ranges.push(BlockRange {
                start: u64_from_i64(row.get(0)?, "range_start")?,
                end: u64_from_i64(row.get(1)?, "range_end")?,
            });
        }
        ranges
    };
    let gaps = gaps_over(meta.from_block, meta.pin_block, &ranges);
    if !gaps.is_empty() {
        return Err(V4ReplayError::NotGapless { gaps });
    }
    tx.execute(
        "UPDATE replay_meta SET status = 'complete', completed_at = ?1 WHERE id = 1",
        params![now_unix_seconds()],
    )?;
    read_meta(tx)?.ok_or(V4ReplayError::MissingMeta)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests assert on known-valid inputs")]
mod tests {
    use super::*;

    fn manager() -> Address {
        Address::from_slice(&[0xAA; 20])
    }
    fn other_manager() -> Address {
        Address::from_slice(&[0xBB; 20])
    }
    fn topic0() -> B256 {
        B256::from_slice(&[0x11; 32])
    }
    fn pin_hash() -> B256 {
        B256::from_slice(&[0x22; 32])
    }
    const CAP: u64 = 1 << 30;

    fn identity() -> ReplayIdentity {
        ReplayIdentity::new(8453, manager(), topic0(), 100, 100, 399, pin_hash()).unwrap()
    }
    fn pool(byte: u8) -> B256 {
        B256::from_slice(&[byte; 32])
    }

    fn delta(pool_id: B256, tick: i32, net: i64, gross: i64) -> V4ReplayDelta {
        V4ReplayDelta {
            manager: manager(),
            pool_id,
            tick,
            net: I256::try_from(net).unwrap(),
            gross: I256::try_from(gross).unwrap(),
        }
    }

    fn commit(
        start: u64,
        end: u64,
        logs: u64,
        bytes: u64,
        deltas: Vec<V4ReplayDelta>,
    ) -> RangeCommit {
        RangeCommit {
            range_start: start,
            range_end: end,
            logs,
            digest: pool(0xDD),
            bytes,
            requests: 1,
            retries: 0,
            deltas,
        }
    }

    fn collect(sidecar: &V4ReplaySidecar) -> Vec<V4ReplayDeltaRecord> {
        let mut out = Vec::new();
        sidecar
            .visit_deltas(&mut |rec| {
                out.push(rec.clone());
                Ok(())
            })
            .unwrap();
        out
    }

    fn temp_sidecar(dir: &tempfile::TempDir) -> (PathBuf, V4ReplaySidecar) {
        let path = dir.path().join("replay.db");
        let sidecar = V4ReplaySidecar::create(&path, identity(), CAP).unwrap();
        (path, sidecar)
    }

    #[test]
    fn pragmas_are_wal_and_synchronous_full() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, sidecar) = temp_sidecar(&dir);
        let journal: String = sidecar
            .conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal.to_ascii_lowercase(), "wal");
        let sync: i64 = sidecar
            .conn
            .query_row("PRAGMA synchronous;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2, "synchronous=FULL");
    }

    #[test]
    fn open_refuses_identity_mismatch_and_never_resets() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut sidecar) = temp_sidecar(&dir);
        sidecar
            .commit_range(commit(100, 199, 3, 30, vec![delta(pool(1), -10, 5, 5)]))
            .unwrap();
        drop(sidecar);
        let mut wrong_pin = identity();
        wrong_pin.pin_hash = pool(9);
        let err = V4ReplaySidecar::open(&path, &wrong_pin).unwrap_err();
        assert!(
            matches!(
                err,
                V4ReplayError::IdentityMismatch {
                    field: "pin_hash",
                    ..
                }
            ),
            "{err:?}"
        );
        let mut wrong_manager = identity();
        wrong_manager.manager = other_manager();
        let err = V4ReplaySidecar::open(&path, &wrong_manager).unwrap_err();
        assert!(
            matches!(
                err,
                V4ReplayError::IdentityMismatch {
                    field: "manager",
                    ..
                }
            ),
            "{err:?}"
        );
        let reopened = V4ReplaySidecar::open(&path, &identity()).unwrap();
        assert_eq!(reopened.meta().unwrap().total_logs, 3);
        assert_eq!(collect(&reopened).len(), 1);
        let err = V4ReplaySidecar::create(&path, identity(), CAP).unwrap_err();
        assert!(matches!(err, V4ReplayError::AlreadyExists(_)), "{err:?}");
    }

    #[test]
    fn overlap_refusal_and_repeated_commit_cannot_double_apply() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, mut sidecar) = temp_sidecar(&dir);
        sidecar
            .commit_range(commit(100, 199, 2, 20, vec![delta(pool(1), 0, 7, 7)]))
            .unwrap();
        let err = sidecar
            .commit_range(commit(150, 250, 1, 10, vec![delta(pool(1), 5, 1, 1)]))
            .unwrap_err();
        assert!(
            matches!(
                err,
                V4ReplayError::Overlap {
                    conflicting_start: 100,
                    conflicting_end: 199,
                    ..
                }
            ),
            "{err:?}"
        );
        let err = sidecar
            .commit_range(commit(100, 199, 2, 20, vec![delta(pool(1), 0, 7, 7)]))
            .unwrap_err();
        assert!(matches!(err, V4ReplayError::Overlap { .. }), "{err:?}");
        assert_eq!(sidecar.ranges().unwrap().len(), 1);
        assert_eq!(collect(&sidecar).len(), 1);
        let meta = sidecar.meta().unwrap();
        assert_eq!((meta.total_logs, meta.total_bytes), (2, 20));
    }

    #[test]
    fn injected_failure_rolls_back_checkpoint_and_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, mut sidecar) = temp_sidecar(&dir);
        let failing = commit(
            100,
            199,
            2,
            20,
            vec![delta(pool(1), 0, 7, 7), delta(pool(1), 10, -7, 7)],
        );
        let err = sidecar.commit_range_inner(failing, Some(1)).unwrap_err();
        assert!(matches!(err, V4ReplayError::InjectedFailure), "{err:?}");
        assert!(sidecar.ranges().unwrap().is_empty());
        assert!(collect(&sidecar).is_empty());
        let meta = sidecar.meta().unwrap();
        assert_eq!((meta.total_logs, meta.total_bytes), (0, 0));
        assert_eq!(
            sidecar.gaps().unwrap(),
            vec![BlockRange {
                start: 100,
                end: 399
            }]
        );
        sidecar
            .commit_range(commit(
                100,
                199,
                2,
                20,
                vec![delta(pool(1), 0, 7, 7), delta(pool(1), 10, -7, 7)],
            ))
            .unwrap();
        assert_eq!(collect(&sidecar).len(), 2);
    }

    #[test]
    fn crash_resume_shape_in_flight_range_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut sidecar) = temp_sidecar(&dir);
        sidecar
            .commit_range(commit(100, 199, 3, 30, vec![delta(pool(1), -10, 5, 5)]))
            .unwrap();
        let _ = sidecar
            .commit_range_inner(
                commit(200, 299, 1, 10, vec![delta(pool(1), 0, 1, 1)]),
                Some(1),
            )
            .unwrap_err();
        drop(sidecar);
        let reopened = V4ReplaySidecar::open(&path, &identity()).unwrap();
        assert_eq!(reopened.ranges().unwrap().len(), 1);
        assert_eq!(
            collect(&reopened).len(),
            1,
            "no orphan delta from the in-flight range"
        );
        assert_eq!(
            reopened.gaps().unwrap(),
            vec![BlockRange {
                start: 200,
                end: 399
            }],
            "resume claims exactly the uncovered hole"
        );
        assert_eq!(reopened.meta().unwrap().status, ReplayStatus::Scanning);
    }

    #[test]
    fn negative_intermediate_gross_is_preserved_per_range() {
        let mut sidecar = V4ReplaySidecar::open_in_memory(identity(), CAP).unwrap();
        sidecar
            .commit_range(commit(100, 199, 1, 10, vec![delta(pool(1), 0, -50, -50)]))
            .unwrap();
        let rows = collect(&sidecar);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].gross, I256::try_from(-50).unwrap());
        assert_eq!(rows[0].net, I256::try_from(-50).unwrap());
    }

    #[test]
    fn ordered_visitation_across_pools_ticks_and_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, mut sidecar) = temp_sidecar(&dir);
        sidecar
            .commit_range(commit(
                200,
                299,
                3,
                30,
                vec![
                    delta(pool(2), -5, 2, 2),
                    delta(pool(1), 10, 3, 3),
                    delta(pool(1), -10, 1, 1),
                ],
            ))
            .unwrap();
        sidecar
            .commit_range(commit(
                100,
                199,
                2,
                20,
                vec![delta(pool(1), 10, -3, -3), delta(pool(1), -10, -1, -1)],
            ))
            .unwrap();
        let rows = collect(&sidecar);
        let keyed: Vec<(B256, i32, u64)> = rows
            .iter()
            .map(|r| (r.pool_id, r.tick, r.range_start))
            .collect();
        assert_eq!(
            keyed,
            vec![
                (pool(1), -10, 100),
                (pool(1), -10, 200),
                (pool(1), 10, 100),
                (pool(1), 10, 200),
                (pool(2), -5, 200)
            ]
        );
        let mut ticks = Vec::new();
        let visited = sidecar
            .visit_deltas_for_pool(manager(), pool(1), &mut |rec| {
                ticks.push((rec.tick, rec.range_start));
                Ok(())
            })
            .unwrap();
        assert_eq!(visited, 4);
        assert_eq!(ticks, vec![(-10, 100), (-10, 200), (10, 100), (10, 200)]);
    }

    #[test]
    fn empty_range_coverage_and_completion_gating() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, mut sidecar) = temp_sidecar(&dir);
        sidecar
            .commit_range(commit(100, 199, 0, 0, vec![]))
            .unwrap();
        assert_eq!(
            sidecar.gaps().unwrap(),
            vec![BlockRange {
                start: 200,
                end: 399
            }]
        );
        let err = sidecar.mark_complete().unwrap_err();
        assert!(
            matches!(err, V4ReplayError::NotGapless { ref gaps } if gaps.len() == 1),
            "{err:?}"
        );
        assert_eq!(sidecar.meta().unwrap().status, ReplayStatus::Scanning);
        sidecar
            .commit_range(commit(200, 399, 1, 5, vec![delta(pool(3), 0, 9, 9)]))
            .unwrap();
        let coverage = sidecar.coverage().unwrap();
        assert!(coverage.is_gapless());
        assert_eq!(coverage.ranges.len(), 2);
        let meta = sidecar.mark_complete().unwrap();
        assert_eq!(meta.status, ReplayStatus::Complete);
        assert!(meta.completed_at.is_some());
        assert_eq!(
            sidecar.mark_complete().unwrap().status,
            ReplayStatus::Complete
        );
        let err = sidecar
            .commit_range(commit(100, 199, 0, 0, vec![]))
            .unwrap_err();
        assert!(
            matches!(err, V4ReplayError::InvalidStatus { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn byte_cap_refusal_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiny.db");
        let mut sidecar = V4ReplaySidecar::create(&path, identity(), 1024).unwrap();
        let err = sidecar
            .commit_range(commit(100, 199, 1, 10, vec![delta(pool(1), 0, 5, 5)]))
            .unwrap_err();
        assert!(
            matches!(
                err,
                V4ReplayError::ByteCapExceeded {
                    max_sidecar_bytes: 1024,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(sidecar.ranges().unwrap().is_empty());
        assert!(collect(&sidecar).is_empty());
        assert_eq!(sidecar.meta().unwrap().total_logs, 0);
    }

    #[test]
    fn byte_cap_projection_covers_measured_file_growth() {
        fn total_file_bytes(path: &Path) -> u64 {
            ["", "-wal", "-shm"]
                .into_iter()
                .map(|suffix| {
                    std::fs::metadata(format!("{}{suffix}", path.display())).map_or(0, |m| m.len())
                })
                .sum()
        }

        let dir = tempfile::tempdir().unwrap();
        let (path, mut sidecar) = temp_sidecar(&dir);
        // Warm up so schema pages and the -shm file exist, then truncate
        // the WAL so the baseline is the steady-state file set.
        sidecar
            .commit_range(commit(100, 199, 0, 0, vec![]))
            .unwrap();
        let _: (i64, i64, i64) = sidecar
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        let before = total_file_bytes(&path);
        assert_eq!(
            sidecar.current_file_bytes(),
            before,
            "projection base must include main + WAL + SHM files"
        );
        assert!(
            estimated_delta_bytes("0", "0") >= 269,
            "per-row estimate floor must sit at or above the pilot's ~269 B/row"
        );

        let net = I256::from_dec_str("-123456789012345678901234567890").unwrap();
        let gross = I256::from_dec_str("987654321098765432109876543210").unwrap();
        let deltas: Vec<V4ReplayDelta> = (0..512u32)
            .map(|i| {
                let mut pool_bytes = [0u8; 32];
                pool_bytes[28..].copy_from_slice(&i.to_be_bytes());
                V4ReplayDelta {
                    manager: manager(),
                    pool_id: B256::from_slice(&pool_bytes),
                    tick: 0,
                    net,
                    gross,
                }
            })
            .collect();
        let estimated_new: u64 = deltas
            .iter()
            .map(|d| estimated_delta_bytes(&d.net.to_string(), &d.gross.to_string()))
            .sum::<u64>()
            + RANGE_COMMIT_OVERHEAD_BYTES;
        sidecar
            .commit_range(commit(200, 399, 512, 512_000, deltas))
            .unwrap();
        let measured_growth = total_file_bytes(&path).saturating_sub(before);
        assert!(
            estimated_new >= measured_growth,
            "projection {estimated_new} B under measured file growth {measured_growth} B              for 512 representative rows"
        );
    }

    #[test]
    fn out_of_bounds_wrong_manager_and_duplicate_delta_refuse() {
        let mut sidecar = V4ReplaySidecar::open_in_memory(identity(), CAP).unwrap();
        let err = sidecar
            .commit_range(commit(50, 150, 0, 0, vec![]))
            .unwrap_err();
        assert!(matches!(err, V4ReplayError::OutOfBounds { .. }), "{err:?}");
        let err = sidecar
            .commit_range(commit(300, 400, 0, 0, vec![]))
            .unwrap_err();
        assert!(matches!(err, V4ReplayError::OutOfBounds { .. }), "{err:?}");
        let err = sidecar
            .commit_range(commit(200, 100, 0, 0, vec![]))
            .unwrap_err();
        assert!(matches!(err, V4ReplayError::InvalidCommit(_)), "{err:?}");
        let mut foreign = delta(pool(1), 0, 1, 1);
        foreign.manager = other_manager();
        let err = sidecar
            .commit_range(commit(100, 199, 1, 10, vec![foreign]))
            .unwrap_err();
        assert!(matches!(err, V4ReplayError::InvalidCommit(_)), "{err:?}");
        let dup = vec![delta(pool(1), 0, 1, 1), delta(pool(1), 0, 2, 2)];
        let err = sidecar
            .commit_range(commit(100, 199, 2, 20, dup))
            .unwrap_err();
        assert!(matches!(err, V4ReplayError::InvalidCommit(_)), "{err:?}");
        assert!(sidecar.ranges().unwrap().is_empty());
    }

    #[test]
    fn totals_accumulate_across_ranges_and_failure_is_terminal() {
        let mut sidecar = V4ReplaySidecar::open_in_memory(identity(), CAP).unwrap();
        sidecar
            .commit_range(commit(100, 199, 10, 1000, vec![]))
            .unwrap();
        sidecar
            .commit_range(commit(200, 399, 5, 500, vec![]))
            .unwrap();
        let meta = sidecar.meta().unwrap();
        assert_eq!((meta.total_logs, meta.total_bytes), (15, 1500));
        assert_eq!(meta.max_sidecar_bytes, CAP);
        assert!(meta.completed_at.is_none());
        let meta = sidecar.mark_failed().unwrap();
        assert_eq!(meta.status, ReplayStatus::Failed);
        let err = sidecar
            .commit_range(commit(100, 100, 0, 0, vec![]))
            .unwrap_err();
        assert!(
            matches!(err, V4ReplayError::InvalidStatus { .. }),
            "{err:?}"
        );
        let err = sidecar.mark_complete().unwrap_err();
        assert!(
            matches!(err, V4ReplayError::InvalidStatus { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn noncanonical_stored_decimal_refuses_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut sidecar) = temp_sidecar(&dir);
        sidecar
            .commit_range(commit(100, 199, 1, 10, vec![delta(pool(1), 0, 5, 5)]))
            .unwrap();
        drop(sidecar);
        let raw = Connection::open(&path).unwrap();
        raw.execute("UPDATE tick_deltas SET gross = '005'", [])
            .unwrap();
        drop(raw);
        let reopened = V4ReplaySidecar::open(&path, &identity()).unwrap();
        let err = reopened.visit_deltas(&mut |_| Ok(())).unwrap_err();
        assert!(matches!(err, V4ReplayError::Decode(_)), "{err:?}");
    }

    #[test]
    fn sidecar_path_suffix_appends_to_full_main_path() {
        assert_eq!(
            v4_replay_sidecar_path(Path::new("/tmp/main.db")),
            PathBuf::from("/tmp/main.db.v4replay.sidecar.db")
        );
    }
}
