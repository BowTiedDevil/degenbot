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

    /// A held read's frozen cut is closing or released, so the door refuses
    /// instead of reading live unfenced state.
    #[error("the held read is closed")]
    HeldReadClosed,

    /// A held-read seam refusal that is neither a database failure nor a closed
    /// cut (a session-policy or scope refusal), kept distinct from
    /// [`DbError::Decode`] so an operational refusal never reports corrupt rows.
    #[error("held-read refusal: {0}")]
    ReadSession(String),

    /// A fact that has no SQLite `INTEGER` representation, refused rather than
    /// stored as a stand-in number.
    #[error("integer column out of range: {0}")]
    IntegerColumn(#[from] crate::integer_column::IntegerColumnRange),

    /// The liquidity map refused a movement delta: the map's phase does not
    /// admit the caller's feeder, or the delta's position is not strictly after
    /// the map's stamp. Nothing was written.
    #[error("liquidity map refused the delta: {0}")]
    LiquidityMap(#[from] degenbot_math::concentrated_liquidity::liquidity_map::MapRefusal),

    /// A chunk's events do not follow the pool's committed liquidity stamp: the stored
    /// map is stamped at or after the first event the chunk carries, so the map may be
    /// bootstrap-staged ahead of the marker that claims it (a capped bootstrap rerun
    /// rebuilt it and stopped). The sync driver translates this into the typed
    /// `ChunkRefusal::BootstrapStaged` refusal that names the remedies.
    #[error(
        "pool {pool} holds a liquidity map stamped at block {stamp_block}:{stamp_log_index}, \
         but this chunk's first event is at {event_block}:{event_log_index} - the map may be \
         bootstrap-staged ahead of its marker"
    )]
    StagedLiquidityMap {
        /// The pool whose map the chunk's events do not follow (checksummed).
        pool: String,
        /// The block the stored map is stamped at.
        stamp_block: u64,
        /// The log index the stored map is stamped at.
        stamp_log_index: u64,
        /// The block of the chunk's first liquidity event.
        event_block: u64,
        /// The log index of the chunk's first liquidity event.
        event_log_index: u64,
    },

    /// A single-row lookup that expected exactly one row found none.
    #[error("required row not found: {0}")]
    MissingRow(String),

    /// A family liquidity write reached the composable seam without a marker.
    ///
    /// The event fold fences its outside-transaction base read by re-reading
    /// the pool's liquidity marker through the transaction connection and
    /// aborting when that marker moved. A write that replaces the map but
    /// stamps no marker leaves that comparison looking satisfied, so the fence
    /// cannot see it: the seam refuses instead of writing an unfenced map.
    #[error(
        "a family liquidity write for pool {pool_id} states no marker, so the fold marker fence cannot see it"
    )]
    UnfencedLiquidityWrite {
        /// The `pools.id` / `managed_pools.id` the refused write named.
        pool_id: i64,
    },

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

    /// The database's actual schema objects do not match the shape its schema
    /// stamp (or the v24 target) requires. Nothing was written: the stamp is
    /// never trusted over an incompatible shape. Restore a verified pre-upgrade
    /// backup or heal the database from a known legacy shape.
    #[error(
        "schema shape mismatch: {detail} (restore a verified pre-upgrade backup, then run \
         database upgrade or heal)"
    )]
    SchemaShapeMismatch {
        /// Which required table, column, view, or index shape disagreed.
        detail: String,
    },

    /// The cutover operation was asked to adopt a database that is not
    /// Alembic-stamped or shape-repairable (for example an empty fresh file).
    /// Nothing was written; in particular a fresh standalone file is never
    /// bare-restamped.
    #[error("the database has no legacy ownership to cut over")]
    NothingToCutOver,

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

    /// An unresolved restore manifest blocks a normal open or command. The
    /// operator must run recovery with the new binary before opening the
    /// destination (or invoking an old binary on it).
    #[error(
        "an interrupted database restore left {manifest_path}; run database restore --recover \
         with the new binary before opening the database"
    )]
    RecoveryRequired {
        /// Sibling restore manifest path.
        manifest_path: String,
    },

    /// The restore source or staged copy did not match the expected SHA-256.
    #[error("restore digest mismatch: expected {expected}, got {actual}")]
    RestoreDigestMismatch {
        /// Expected lowercase hex digest.
        expected: String,
        /// Actual lowercase hex digest.
        actual: String,
    },

    /// The restore image is stamped at a different schema version than the
    /// expected one.
    #[error("restore schema version mismatch: expected {expected}, got {actual}")]
    RestoreSchemaVersionMismatch {
        /// Expected schema version.
        expected: u32,
        /// Actual schema version stamped in the image.
        actual: i64,
    },

    /// The restore request itself is incomplete or invalid; nothing was
    /// mutated.
    #[error("invalid restore request: {detail}")]
    RestoreInvalidRequest {
        /// Why the request was refused.
        detail: String,
    },

    /// A restore validation stage failed. A Stage-A/Stage-B failure leaves the
    /// published image, manifest, and quarantine in the fail-closed PUBLISHED
    /// hold for `recover_interrupted_restore`.
    #[error("restore validation failed at {stage}: {detail}")]
    RestoreValidationFailed {
        /// Stage name (`staging`, `stage_a`, `stage_b`, ...).
        stage: String,
        /// Validation detail.
        detail: String,
    },

    /// An active run-record shape could not be normalized deterministically;
    /// the restore rejected before any staging or destination mutation.
    #[error("unsupported restore validation shape: {detail}")]
    RestoreUnsupportedValidation {
        /// Unsupported shape detail.
        detail: String,
    },

    /// The durable restore manifest exists but cannot be decoded.
    #[error("restore manifest {path} is corrupt: {detail}")]
    RestoreManifestCorrupt {
        /// Manifest path.
        path: String,
        /// Decode/validation detail.
        detail: String,
    },

    /// Interrupted-restore recovery or cleanup failed. The manifest and any
    /// recovery copy are retained so recovery can be retried.
    #[error(
        "restore recovery failed for manifest {manifest_path}: {detail}; manifest and recovery \
         files were retained"
    )]
    RestoreRecoveryFailed {
        /// Retained manifest path.
        manifest_path: String,
        /// Failure detail.
        detail: String,
    },
}

impl DbError {
    /// The terminal stop reason this database refusal records: a fault that
    /// reached no row — the connection, the file, a held maintenance fence — is
    /// retryable, an ambiguous stored identity or cursor is the
    /// administrative-reset class, and a structural refusal (a decode, a
    /// missing row, a schema disagreement, a configuration gap) is the rows
    /// themselves, so a retry re-reads the same answer.
    ///
    /// Total over every variant: a new database refusal does not compile until
    /// this method names the class it records.
    #[must_use]
    pub const fn stop_reason(&self) -> StopReason {
        match self {
            Self::Sqlite(_) | Self::Io(_) | Self::MaintenanceHeld { .. } | Self::HeldReadClosed => {
                StopReason::AnchorUnavailable
            }
            Self::CursorResetRequired { .. } | Self::IdentityAmbiguity { .. } => {
                StopReason::ResetRequired
            }
            Self::StagedLiquidityMap { .. } => StopReason::ModeMismatch,
            Self::LedgerArmed
            | Self::IntegerColumn(_)
            | Self::Decode(_)
            | Self::ReadSession(_)
            | Self::LiquidityMap(_)
            | Self::MissingRow(_)
            | Self::UnfencedLiquidityWrite { .. }
            | Self::ExchangeChainMismatch { .. }
            | Self::UnknownPoolKind { .. }
            | Self::UnknownExchange { .. }
            | Self::UnrecognizedSchema
            | Self::IntegrityCheckFailed(_)
            | Self::InsufficientDisk { .. }
            | Self::BackupAborted
            | Self::SourceUnopenable { .. }
            | Self::HealVerificationFailed { .. }
            | Self::SchemaShapeMismatch { .. }
            | Self::NothingToCutOver
            | Self::SchemaAhead { .. }
            | Self::MigrationRequired { .. }
            | Self::MissingMigrationStep { .. }
            | Self::MigrationStepFailed { .. }
            | Self::RecoveryRequired { .. }
            | Self::RestoreDigestMismatch { .. }
            | Self::RestoreSchemaVersionMismatch { .. }
            | Self::RestoreInvalidRequest { .. }
            | Self::RestoreValidationFailed { .. }
            | Self::RestoreUnsupportedValidation { .. }
            | Self::RestoreManifestCorrupt { .. }
            | Self::RestoreRecoveryFailed { .. } => StopReason::InternalFailure,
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

#[cfg(test)]
mod tests {
    //! The variant-by-variant disposition table: every current parameter of the
    //! database refusal states the stop reason it records and the supervisor
    //! disposition that reason derives. The exhaustive match in
    //! [`DbError::stop_reason`] is the compile-time guard; this table is the
    //! reviewed answer for each variant it guards.

    use super::*;
    use crate::sync::lifecycle::TerminalDisposition;

    /// The environment class: every refusal that reached no row, so a retry
    /// after the environment recovers is the whole remedy.
    fn environment_refusals() -> Vec<(DbError, StopReason, TerminalDisposition)> {
        use TerminalDisposition::Retryable;
        vec![
            (
                DbError::Sqlite(rusqlite::Error::InvalidQuery),
                StopReason::AnchorUnavailable,
                Retryable,
            ),
            (
                DbError::Io(std::io::Error::other("read-only filesystem")),
                StopReason::AnchorUnavailable,
                Retryable,
            ),
            (
                DbError::MaintenanceHeld {
                    lock_path: String::from("/tmp/degenbot.db.maintenance.lock"),
                },
                StopReason::AnchorUnavailable,
                Retryable,
            ),
            (
                DbError::HeldReadClosed,
                StopReason::AnchorUnavailable,
                Retryable,
            ),
        ]
    }

    /// The stored-state class: the refusal names state only an administrative
    /// reset or a person resolves.
    fn stored_state_refusals() -> Vec<(DbError, StopReason, TerminalDisposition)> {
        use TerminalDisposition::InterventionRequired;
        vec![
            (
                DbError::CursorResetRequired {
                    exchange_id: 4,
                    state: String::from("last_update_block=100 cursor_origin=unknown"),
                },
                StopReason::ResetRequired,
                InterventionRequired,
            ),
            (
                DbError::IdentityAmbiguity {
                    table: String::from("pools"),
                    id: 5,
                    detail: String::from("id 5 is a uniswap_v2 row, the evidence a v3 row"),
                },
                StopReason::ResetRequired,
                InterventionRequired,
            ),
        ]
    }

    /// The stored-row class: the refusal names rows this binary cannot place.
    fn stored_row_refusals() -> Vec<(DbError, StopReason, TerminalDisposition)> {
        use TerminalDisposition::InterventionRequired;
        vec![
            (
                DbError::LedgerArmed,
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::Decode(String::from("malformed VARCHAR(78) big-int")),
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::ReadSession(String::from("a read-session policy refusal")),
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::MissingRow(String::from("aave_v3_markets 3")),
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::ExchangeChainMismatch {
                    address: String::from("0x0000000000000000000000000000000000000001"),
                    chain: 1,
                    exchange_id: 7,
                    exchange_chain: 8453,
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::UnknownPoolKind {
                    kind: String::from("uniswap_v5"),
                    pool_id: 11,
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::UnknownExchange {
                    name: String::from("curve_v3"),
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
        ]
    }

    /// The schema and file-operation class: the refusal names the database's own
    /// stamp, shape, or capacity.
    fn schema_refusals() -> Vec<(DbError, StopReason, TerminalDisposition)> {
        use TerminalDisposition::InterventionRequired;
        vec![
            (
                DbError::UnrecognizedSchema,
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::IntegrityCheckFailed(String::from("database disk image is malformed")),
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::InsufficientDisk {
                    available_bytes: 1,
                    required_bytes: 2,
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::BackupAborted,
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::SourceUnopenable {
                    path: String::from("/tmp/degenbot.db"),
                    reason: String::from("unable to open database file"),
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::HealVerificationFailed {
                    table: String::from("pools"),
                    old_count: 1,
                    new_count: 2,
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::SchemaShapeMismatch {
                    detail: String::from("exchanges still carries last_update_block"),
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::NothingToCutOver,
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::SchemaAhead { db: 20, binary: 19 },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::MigrationRequired {
                    current: 18,
                    required: 19,
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::MissingMigrationStep { version: 20 },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
            (
                DbError::MigrationStepFailed {
                    version: 20,
                    name: "add_continuous_evidence",
                    at: 19,
                    cause: rusqlite::Error::InvalidQuery,
                },
                StopReason::InternalFailure,
                InterventionRequired,
            ),
        ]
    }

    /// Every current database refusal, its recorded stop reason, and the
    /// disposition that reason derives.
    fn every_refusal() -> Vec<(DbError, StopReason, TerminalDisposition)> {
        let mut refusals = environment_refusals();
        refusals.extend(stored_state_refusals());
        refusals.extend(stored_row_refusals());
        refusals.extend(schema_refusals());
        refusals
    }

    #[test]
    fn every_database_refusal_states_its_stop_reason_and_disposition() {
        for (error, reason, disposition) in every_refusal() {
            assert_eq!(error.stop_reason(), reason, "{error}");
            assert_eq!(
                error.stop_reason().disposition(),
                disposition,
                "the disposition derives from the recorded reason: {error}"
            );
        }
    }
}
