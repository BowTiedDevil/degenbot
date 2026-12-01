//! Error type for the degenbot-db substrate.

use thiserror::Error;

use crate::sync::StopReason;

/// Errors returned by the degenbot-db read substrate.
#[derive(Debug, Error)]
pub enum DbError {
    /// A [`rusqlite::Error`] surfaced from the `SQLite` layer.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The statement-ledger capture session is already armed (one per
    /// process — the `rusqlite` trace hook routes through a process-global
    /// session slot; see [`crate::sql_ledger`]).
    #[error("sql-ledger capture session already armed")]
    LedgerArmed,

    /// A filesystem I/O error from a file-level admin operation (rename, remove,
    /// sidecar cleanup) — distinct from [`DbError::Sqlite`] (a connection/query
    /// failure). Used by the out-of-place heal (ADR-011) for the atomic-swap step.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A typed-row decode failure (e.g. a malformed `VARCHAR(78)` big-int, an
    /// address that fails EIP-55 checksum, an unrecognized `kind` discriminator).
    #[error("decode error: {0}")]
    Decode(String),

    /// A single-row lookup that expected exactly one row found none.
    #[error("required row not found: {0}")]
    MissingRow(String),

    /// An exchange's stored cursor is ambiguous or inconsistent, so activation
    /// would have to guess a position or erase recorded progress. The pair is
    /// named in `state` (`last_update_block=… cursor_origin=…`) and nothing was
    /// written: only an administrative reset may resolve it (ADR-111 D3).
    #[error("exchange {exchange_id} requires an administrative cursor reset ({state})")]
    CursorResetRequired {
        /// The `exchanges.id` whose resume claim cannot be accepted.
        exchange_id: i64,
        /// The stored pair, rendered for the operator.
        state: String,
    },

    /// A `pool_managers` write named an exchange on another chain. A manager row
    /// is a per-chain singleton, so this would join pools across chains; nothing
    /// was written.
    #[error(
        "pool manager {address} names exchange {exchange_id}, which belongs to chain \
         {exchange_chain}, not chain {chain}"
    )]
    ExchangeChainMismatch {
        /// The manager address as it would be stored (EIP-55 checksummed).
        address: String,
        /// The chain the manager row was being written for.
        chain: i64,
        /// The exchange the caller named.
        exchange_id: i64,
        /// The chain that exchange actually belongs to.
        exchange_chain: i64,
    },

    /// A `pools.kind` discriminator the unified-pools edge load cannot place —
    /// a V4 kind (V4 pools live in `managed_pools`, not `pools`), or a kind the
    /// pool-family taxonomy does not know. Refused instead of dropped so a
    /// forward-kind row cannot silently vanish from discovery.
    #[error("unknown pool kind {kind:?} for pool id {pool_id}")]
    UnknownPoolKind {
        /// The unrecognized `kind` discriminator.
        kind: String,
        /// The `pools.id` row carrying it.
        pool_id: i64,
    },

    /// An active `exchanges.name` with no static config in the pool updater —
    /// a DEX the updater does not know how to fetch. Refused instead of
    /// skipped so those pools cannot silently go un-updated.
    #[error("unknown exchange name {name:?} (not resolvable to an updater config)")]
    UnknownExchange {
        /// The unrecognized `exchanges.name`.
        name: String,
    },

    /// The opened file is neither an Alembic-stamped degenbot DB nor an empty
    /// fresh-standalone file — likely a foreign `SQLite` file passed by mistake.
    #[error(
        "unrecognized database schema (not a degenbot Alembic DB and not a fresh standalone DB)"
    )]
    UnrecognizedSchema,

    /// `PRAGMA integrity_check` returned a value other than `"ok"` — mirrors the
    /// Python `backup_sqlite_database` post-backup assertion. The inner string is
    /// the verbatim `SQLite` message.
    #[error("sqlite integrity check failed: {0}")]
    IntegrityCheckFailed(String),

    /// The backup preflight refused: the destination filesystem cannot hold the
    /// copy plus its WAL-growth headroom. Nothing was created.
    #[error(
        "insufficient free space for the backup: {available_bytes} bytes available, \
         {required_bytes} required"
    )]
    InsufficientDisk {
        /// Free bytes on the destination filesystem.
        available_bytes: u64,
        /// Bytes the backup preflight requires.
        required_bytes: u64,
    },

    /// The caller's progress callback aborted the copy; the temp copy was
    /// removed and any existing backup left untouched.
    #[error("backup aborted by the caller")]
    BackupAborted,

    /// The source could not be opened read-only. The usual cause is a WAL
    /// database in a directory the process cannot write: SQLite needs write
    /// access to the `-shm` file even for a read-only open.
    #[error(
        "cannot open {path} read-only for the backup: {reason} (a WAL database needs \
         write access to its directory even for a read-only open)"
    )]
    SourceUnopenable {
        /// The source path as given.
        path: String,
        /// The underlying SQLite refusal.
        reason: String,
    },

    /// The post-copy row-count verification (ADR-011 step 6) found a mismatch —
    /// the heal refused the swap and left the live DB untouched. `old_count`
    /// is the source row count; `new_count` is the freshly-copied count.
    #[error("heal verification failed for table {table:?}: old={old_count} new={new_count}")]
    HealVerificationFailed {
        /// The table whose row count mismatched.
        table: String,
        /// Row count on the source (old, read-only).
        old_count: i64,
        /// Row count on the freshly-copied new DB.
        new_count: i64,
    },

    /// The DB is stamped at a schema version NEWER than this binary's
    /// [`crate::schema::RUST_SCHEMA_VERSION`] — the binary is older than the
    /// database. ADR-052 D2 forward-lock: a hard halt (never a warning), and
    /// nothing is written ahead of the running binary.
    #[error("the binary is older than the database (schema {db} > binary {binary})")]
    SchemaAhead {
        /// The schema version stamped in the DB.
        db: u32,
        /// The schema version this binary understands.
        binary: u32,
    },

    /// The DB is stamped BEHIND this binary's
    /// [`crate::schema::RUST_SCHEMA_VERSION`] — an ordinary open refuses
    /// rather than migrating (ADR-112 D11): schema application belongs to the
    /// explicit, maintenance-fenced `upgrade` operation, so nothing is written
    /// at open.
    #[error("the database schema requires migration (current {current}, required {required})")]
    MigrationRequired {
        /// The schema version stamped in the DB.
        current: u32,
        /// The schema version this binary requires.
        required: u32,
    },

    /// Another process holds the database's `.maintenance.lock` fence, so the
    /// maintenance operation refuses instead of queueing behind it (ADR-112
    /// D9/D10: a second maintenance holder is refused, not waited out).
    #[error("another maintenance operation holds {lock_path}")]
    MaintenanceHeld {
        /// The held fence path.
        lock_path: String,
    },

    /// The Rust-owned forward-migration registry has no step producing
    /// `version`, yet the DB's stamp is behind the binary — the registry has a
    /// gap (a build-time defect). The run refuses rather than skip the gap.
    #[error("no Rust-owned migration step registered for schema version {version}")]
    MissingMigrationStep {
        /// The missing step's schema version.
        version: u32,
    },

    /// A journaled identity creation disagrees with the state it is being
    /// replayed into: its natural key is occupied by another surrogate id, or
    /// its id exists as another logical row. The evidence cannot name one
    /// logical row, so the replay refuses rather than write the wrong one — an
    /// administrative reset, never a guess (card LPRXIO).
    #[error("identity creation {table} id={id} is ambiguous against the replayed state: {detail}")]
    IdentityAmbiguity {
        /// The relation whose row cannot be placed.
        table: String,
        /// The surrogate id the evidence names.
        id: i64,
        /// The two identities the state and the evidence name.
        detail: String,
    },

    /// A forward-migration step failed; its own transaction rolled back
    /// (ADR-052 D2) and the DB's stamp remains at the last-good `at`, with the
    /// step named so the failure "refuses loudly".
    #[error(
        "migration step {version} ({name}) failed with the schema stamp at {at}; \
         the step rolled back and the DB was left at {at}"
    )]
    MigrationStepFailed {
        /// The version the step would have produced.
        version: u32,
        /// The step's stable name.
        name: &'static str,
        /// The last-good schema stamp the DB was left at.
        at: u32,
        /// The underlying SQLite failure.
        #[source]
        cause: rusqlite::Error,
    },
}

impl DbError {
    /// The terminal stop reason this database refusal records: a fault that
    /// reached no row — the connection, the file, a held maintenance fence — is
    /// retryable, while a decode or a missing required row is the rows
    /// themselves, so a retry re-reads the same answer.
    #[must_use]
    pub const fn stop_reason(&self) -> StopReason {
        match self {
            Self::Sqlite(_) | Self::Io(_) | Self::MaintenanceHeld { .. } => {
                StopReason::AnchorUnavailable
            }
            Self::IdentityAmbiguity { .. } => StopReason::ResetRequired,
            _ => StopReason::InternalFailure,
        }
    }
}

/// Convert a [`DbError`] into a [`rusqlite::Error`] so row-decode closures
/// (which must return `Result<_, rusqlite::Error>` for `query_map`) can reuse
/// the typed `from_row` decoders. The round-trip back through
/// [`DbError::Sqlite`][crate::error::DbError::Sqlite] (on `collect`) preserves
/// the original cause text.
impl From<DbError> for rusqlite::Error {
    fn from(e: DbError) -> Self {
        // `FromSqlConversionFailure` semantically fits: the typed row decoder
        // rejected a column value (bad U256 string, bad address checksum, …).
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    }
}
