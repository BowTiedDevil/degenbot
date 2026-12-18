//! The schema-gate migration runner.
//!
//! The requirement: open an existing
//! Alembic-stamped degenbot `SQLite` DB, read the `alembic_version` table head,
//! and treat a stamped DB as current WITHOUT re-running DDL or clobbering its
//! revision. Both [`sqlx::migrate!`] and [`refinery`] fail this — each writes
//! its own migration-tracking table and would replay DDL against a DB it does
//! not recognize. This module is the small custom alternative.
//!
//! Algorithm ([`ensure_schema`]):
//! 1. If the `alembic_version` table exists the DB is LEGACY (ADR-052 D6: a
//!    pure presence detector — the revision is never inspected). It opens as
//!    [`SchemaState::LegacyAlembic`], read-only and unhealed; the out-of-place
//!    rebuild that lands `RustOwned` runs only when the caller passes
//!    `auto_heal = true` to [`ensure_schema_at_open`] (ADR-052 D1);
//! 2. If `alembic_version` is absent but the file already has tables (a foreign
//!    `SQLite` file passed by mistake) → [`SchemaState::Unrecognized`], refuse;
//! 3. If `alembic_version` is absent AND the file is empty (a fresh standalone
//!    DB with no legacy history) → apply the embedded DDL
//!    ([`SCHEMA_HEAD`]) + stamp the private [`SCHEMA_VERSION_TABLE`], return
//!    [`SchemaState::FreshStandalone`].

//! # The schema gate: opens refuse an unmigrated file (ADR-112 D11)
//!
//! An ordinary open never migrates. Once the heal decision is made, a genuine
//! [`SchemaState::RustOwned`] DB is gated on its stamp: at current it proceeds,
//! ahead of the binary it refuses [`DbError::SchemaAhead`] (ADR-052 D2's exact
//! text, preserved), and behind the binary it refuses
//! [`DbError::MigrationRequired`] carrying both versions — writing nothing.
//! Schema application belongs to the explicit, maintenance-fenced
//! [`crate::ops::upgrade_database`] (ADR-112 D5/D9), which runs the same
//! [`crate::migrations`] registry. A freshly-healed DB is stamped at
//! [`RUST_SCHEMA_VERSION`], so the gate passes on the same code path.

use std::path::Path;

use degenbot_core::{op_info, op_warn};
use rusqlite::{Connection, OptionalExtension};

use crate::error::DbError;
use crate::heal::{heal_database, HealReport};
use crate::maintenance::MaintenanceGuard;
use crate::schema::{RUST_SCHEMA_VERSION, SCHEMA_HEAD, SCHEMA_VERSION_TABLE};

/// The schema disposition [`ensure_schema`] reports for an opened DB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaState {
    /// A LEGACY DB: the `alembic_version` marker table is present. The
    /// revision is never inspected (ADR-052 D6 — presence detection only). The
    /// Rust core wrote nothing and the handle is read-only: only an explicit
    /// `auto_heal = true` open heals this disposition.
    LegacyAlembic,
    /// A fresh standalone DB (no Alembic history) — the embedded DDL was applied
    /// and [`SCHEMA_VERSION_TABLE`] was stamped with [`RUST_SCHEMA_VERSION`].
    FreshStandalone {
        /// The Rust-owned schema version written to [`SCHEMA_VERSION_TABLE`].
        schema_version: u32,
    },
    /// A Rust-owned DB (post-cutover, or a re-opened `FreshStandalone`) —
    /// tables present, no `alembic_version`, and [`SCHEMA_VERSION_TABLE`]
    /// stamped. The Rust core may write schema here through future Rust-owned
    /// migrations. `FreshStandalone` is the one-shot "I just created this"
    /// report; `RustOwned` is the steady state for any Rust-owned DB
    /// thereafter (ADR-010 §2).
    RustOwned {
        /// The value stamped in [`SCHEMA_VERSION_TABLE`].
        schema_version: u32,
    },
    /// `alembic_version` is absent but the file already holds tables — a foreign
    /// `SQLite` file passed by mistake. [`ensure_schema`] refuses; [`crate::connection::DegenbotDb::open`]
    /// maps this to [`crate::error::DbError::UnrecognizedSchema`].
    Unrecognized,
}

/// The result of [`convert_alembic_to_rust_owned`] — the DB is now Rust-owned
/// at [`RUST_SCHEMA_VERSION`]. A struct (vs. a bare `u32`), matching the
/// crate's struct-return idiom (see [`crate::rows::ExchangeRow`] /
/// [`crate::rows::PoolManagerRow`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustOwnedInfo {
    /// The value now stamped in [`SCHEMA_VERSION_TABLE`].
    pub schema_version: u32,
}

/// Inspect `conn`'s schema and bring a fresh-standalone DB up to the embedded
/// head, WITHOUT touching an Alembic-stamped DB.
///
/// # Writes
///
/// Writes ONLY on the [`SchemaState::FreshStandalone`] path (applies the DDL +
/// stamps [`SCHEMA_VERSION_TABLE`]). The caller is expected to have set
/// `PRAGMA query_only=on` only AFTER this returns on the fresh-standalone path
/// (see [`crate::connection::DegenbotDb::open`]); the other branches write
/// nothing and tolerate `query_only=on` being already set.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query/DDL failure.
pub(crate) fn ensure_schema(conn: &Connection) -> Result<SchemaState, DbError> {
    let state = classify_schema(conn)?;
    if matches!(state, SchemaState::FreshStandalone { .. }) {
        apply_fresh_standalone(conn)?;
    }
    Ok(state)
}

/// The path-aware open entry point (ADR-052 D1, ADR-112 D11): classify `path`
/// via [`ensure_schema`], and when it is Alembic-owned and `auto_heal` is
/// set, run the ADR-011 out-of-place heal ([`crate::heal::heal_database`]),
/// log the report, reopen, and re-classify. A Rust-owned DB (steadily
/// [`SchemaState::RustOwned`], or a freshly-healed one) is then gated on its
/// stamp by [`enforce_schema_gate`], so an unmigrated file is refused rather
/// than written at open. Returns the live [`Connection`] and its post-open
/// [`SchemaState`].
///
/// `open` is the caller's connection factory — it must return a connection to
/// `path` with the concurrency PRAGMAs already applied, because this function
/// owns the close/heal/reopen cycle. A connection held across the atomic swap
/// would pin the pre-heal inode: a reader already holding the file mid-heal
/// keeps seeing the OLD inode until its next open (deliberate — the swap is
/// crash-safe by ADR-011; the next open lands on the healed inode).
/// [`ensure_schema`] itself cannot heal: it is handed an already-open
/// `&Connection` and no path, so this path-aware wrapper is the helper every
/// open path shares, read and write alike. The heal decision is the caller's
/// `auto_heal` argument, and no open constructor here passes `true`.
///
/// Non-Rust-owned states (`FreshStandalone`, `Unrecognized`, and the
/// `LegacyAlembic` disposition an `auto_heal = false` open produces) pass
/// through the gate untouched; the caller applies its own refusal for
/// `Unrecognized`.
///
/// # Errors
///
/// [`DbError::Sqlite`] / [`DbError::Io`] / [`DbError::HealVerificationFailed`]
/// if the heal fails — the live DB is left untouched (ADR-011) and the
/// caller's dropped handle is not replaced. The schema gate's
/// [`DbError::SchemaAhead`] / [`DbError::MigrationRequired`] propagate from the
/// Rust-owned open.
pub(crate) fn ensure_schema_at_open<F>(
    path: &Path,
    auto_heal: bool,
    mut open: F,
) -> Result<(Connection, SchemaState), DbError>
where
    F: FnMut(&Path) -> Result<Connection, DbError>,
{
    crate::restore::ensure_no_unresolved_restore_manifest(path)?;
    ensure_parent_dir(path)?;
    let conn = open(path)?;
    let state = ensure_schema(&conn)?;

    // Heal only the legacy-marker disposition, and only when the caller opted
    // in; an `auto_heal = false` open leaves it read-only instead.
    if !auto_heal || !matches!(state, SchemaState::LegacyAlembic) {
        let state = enforce_schema_gate(state)?;
        return Ok((conn, state));
    }

    // The atomic swap below renames the source file: drop this handle first so
    // the rename has no reader pinning the old inode and the reopened
    // connection lands on the healed file.
    drop(conn);

    // This open is the caller's explicit `auto_heal` opt-in, so it takes the
    // exclusive maintenance fence itself: the heal is a maintenance operation,
    // never a read. An in-memory database is never legacy-marked and has no
    // file identity to fence.
    let maintenance = MaintenanceGuard::acquire(path)?;
    let report = heal_database(&maintenance)?;
    drop(maintenance);
    log_heal_report(&report);

    let reopened = open(path)?;
    let healed_state = ensure_schema(&reopened)?;
    // A freshly-healed DB is stamped at RUST_SCHEMA_VERSION by the heal's
    // cutover step, so the gate passes here — running it anyway is the "same
    // code path" guarantee that a heal never strands an unmigrated file.
    let healed_state = enforce_schema_gate(healed_state)?;
    Ok((reopened, healed_state))
}

/// Materialize `path`'s parent directory when it is a real filesystem path.
///
/// A boot resolves its database path through the operator cascade, which can
/// land several directories deep under a state root nothing has created yet
/// (`$XDG_STATE_HOME/degenbot/db/degenbot.db` on a cold machine). The open owns
/// creating that directory so the file can be born; an in-memory path and a
/// parentless relative path have no directory to make.
///
/// # Errors
///
/// [`DbError::Io`] when the directory cannot be created.
pub(crate) fn ensure_parent_dir(path: &Path) -> Result<(), DbError> {
    if path == Path::new(":memory:") {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(parent)?;
    Ok(())
}

/// Gate a post-classification [`SchemaState`] on the running binary's schema
/// version, writing nothing (ADR-112 D11).
///
/// Only a genuine [`SchemaState::RustOwned`] DB can be unmigrated: a stamp
/// ahead of [`RUST_SCHEMA_VERSION`] refuses [`DbError::SchemaAhead`] (ADR-052
/// D2's preserved text) and a stamp behind it refuses
/// [`DbError::MigrationRequired`]. Every other disposition passes through.
///
/// # Errors
///
/// See above; the refusing paths write nothing.
fn enforce_schema_gate(state: SchemaState) -> Result<SchemaState, DbError> {
    let SchemaState::RustOwned { schema_version } = state else {
        return Ok(state);
    };
    if schema_version > RUST_SCHEMA_VERSION {
        return Err(DbError::SchemaAhead {
            db: schema_version,
            binary: RUST_SCHEMA_VERSION,
        });
    }
    if schema_version < RUST_SCHEMA_VERSION {
        return Err(DbError::MigrationRequired {
            current: schema_version,
            required: RUST_SCHEMA_VERSION,
        });
    }
    Ok(state)
}

/// Emit the ADR-052 D1 heal report: one `op_info!` headline (detected
/// revision, tables/rows copied, warning count, `.bak` path) plus one
/// `op_warn!` per non-fatal heal warning.
///
/// Logged under the closed `state` telemetry domain: the domain set has no
/// dedicated DB domain, and a schema heal is a persistence-state lifecycle
/// event (the same domain the driver uses for its boot snapshot load).
fn log_heal_report(report: &HealReport) {
    let revision = match &report.old_state {
        SchemaState::LegacyAlembic => "legacy".to_string(),
        other => format!("{other:?}"),
    };
    let tables = report.rows_copied.len();
    let rows: u64 = report.rows_copied.values().copied().sum();
    op_info!(
        domain = state,
        revision = %revision,
        tables,
        rows,
        warnings = report.warnings.len(),
        backup = %report.bak_path.display(),
        "database auto-healed at open"
    );
    for warning in &report.warnings {
        op_warn!(domain = state, warning = %warning, "database auto-heal warning");
    }
}

/// The pure-predicate half of [`ensure_schema`]: inspect `conn`'s schema and
/// report the [`SchemaState`] WITHOUT applying any DDL. The
/// [`SchemaState::FreshStandalone`] arm here reports the *would-be* state
/// (an empty file) but does NOT create tables — so a read-only inspector (the
/// `database cutover --dry-run` path, [`crate::ops::inspect_schema_state`]) can
/// ask "what state is this DB in?" without the DDL side effect.
///
/// [`ensure_schema`] delegates here and applies DDL only when the classification
/// is `FreshStandalone`, preserving its byte-for-byte behavior.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure and [`DbError::Decode`] when
/// the stored schema stamp is outside the `u32` domain (a corrupt stamp is
/// refused, not reported as version 0).
pub(crate) fn classify_schema(conn: &Connection) -> Result<SchemaState, DbError> {
    if table_exists(conn, "alembic_version")? {
        // ADR-052 D6: presence of the legacy marker table is the whole test.
        Ok(SchemaState::LegacyAlembic)
    } else {
        // No Alembic history. Is the file empty (fresh standalone), a Rust-owned
        // DB (tables present + the private stamp table), or a foreign SQLite file?
        //
        // The private [`SCHEMA_VERSION_TABLE`] is filtered from the content-table
        // count (ADR-010 §2: "it is filtered, like `sqlite_%`") so a Rust-owned
        // DB whose only tables are the content tables + the stamp is not
        // miscounted.
        let table_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
             AND name NOT LIKE 'sqlite_%' AND name <> ?1",
            rusqlite::params![SCHEMA_VERSION_TABLE],
            |row| row.get(0),
        )?;
        if table_count > 0 {
            // Tables present, no Alembic. Is this a Rust-owned DB (post-cutover
            // or a re-opened FreshStandalone)? The stamp table is the tell.
            if table_exists(conn, SCHEMA_VERSION_TABLE)? {
                // Read the stamped version. A present stamp table with no row is
                // a corrupt cutover → refuse as Unrecognized.
                let row_exists: i64 = conn.query_row(
                    &format!("SELECT COUNT(*) FROM {SCHEMA_VERSION_TABLE}"),
                    [],
                    |row| row.get(0),
                )?;
                if row_exists == 0 {
                    return Ok(SchemaState::Unrecognized);
                }
                let v: i64 = conn.query_row(
                    &format!("SELECT schema_version FROM {SCHEMA_VERSION_TABLE}"),
                    [],
                    |row| row.get(0),
                )?;
                let schema_version = u32::try_from(v).map_err(|_| {
                    DbError::Decode(format!(
                        "schema version out of range in {SCHEMA_VERSION_TABLE}: {v}"
                    ))
                })?;
                Ok(SchemaState::RustOwned { schema_version })
            } else {
                Ok(SchemaState::Unrecognized)
            }
        } else {
            // Empty file: the would-be state is FreshStandalone. classify_schema
            // does NOT apply the DDL here (the caller — ensure_schema or a
            // read-only inspector — decides whether to).
            Ok(SchemaState::FreshStandalone {
                schema_version: RUST_SCHEMA_VERSION,
            })
        }
    }
}

/// The shape disposition of a Rust-owned database before an upgrade or
/// cutover trusts its stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RustOwnedShape {
    /// The actual objects match the current v24 target shape.
    CurrentTarget,
    /// A recognized earlier shape whose normal forward migrations can run.
    WellFormedBehind,
    /// A recognized legacy/pre-v24 shape whose stamp cannot be trusted (for
    /// example a baseline bare-stamped v23 over a v22 shape missing the scan
    /// frontier relation): route through the shared full target transform.
    LegacyRepair,
    /// Shape does not match any recognized claimed or target pattern.
    Malformed(String),
}

/// The target v24 tables a shape-verified database must carry.
const TARGET_CORE_TABLES: &[&str] = &[
    "exchanges",
    "exchange_discovery_state",
    "legacy_exchange_sync_evidence",
    "legacy_baseline_subjects",
    "pool_sync_cursors",
    "pools",
    "pool_managers",
    "managed_pools",
    "updater_run_registry",
    "pool_sync_event_receipts",
    "erc20_tokens",
    "liquidity_positions",
];

/// The minimal core relations any recognized legacy/pre-v24 database carries.
const LEGACY_CORE_TABLES: &[&str] = &["exchanges", "pools", "erc20_tokens"];

/// The target configuration-only exchange columns.
const TARGET_EXCHANGE_COLUMNS: &[&str] =
    &["id", "chain_id", "name", "active", "factory", "deployer"];

/// Legacy exchange columns a recognized pre-v24 shape may still carry.
const LEGACY_EXCHANGE_COLUMNS: &[&str] = &[
    "last_update_block",
    "last_update_block_hash",
    "cursor_origin",
    "discovered_from_genesis",
];

/// The complete v23 exchange column set (legacy progress/claim columns included).
const V23_EXCHANGE_COLUMNS: &[&str] = &[
    "id",
    "chain_id",
    "name",
    "active",
    "last_update_block",
    "factory",
    "deployer",
    "cursor_origin",
    "last_update_block_hash",
    "discovered_from_genesis",
];

/// Target discovery-state columns.
const TARGET_DISCOVERY_COLUMNS: &[&str] = &[
    "exchange_id",
    "covered_from_genesis",
    "scanned_block",
    "scanned_hash",
    "scanned_origin",
    "legacy_adopted_block",
    "legacy_adopted_hash",
    "legacy_adopted_source",
    "legacy_baseline_verification",
    "legacy_baseline_invalidated",
    "resolved_by_resnapshot",
];

/// Target legacy preservation staging columns.
const LEGACY_EVIDENCE_COLUMNS: &[&str] = &[
    "exchange_id",
    "marker_block",
    "marker_hash",
    "cursor_origin",
    "discovered_from_genesis",
    "scanned_block",
    "scanned_hash",
    "scanned_origin",
    "cursor_provenance",
    "captured_at_ms",
    "source",
    "resolution_state",
    "adopted_block",
    "adopted_hash",
];

/// Target legacy baseline adoption provenance membership columns.
const LEGACY_BASELINE_SUBJECT_COLUMNS: &[&str] = &[
    "subject_kind",
    "subject_id",
    "exchange_id",
    "adopted_block",
    "adopted_hash",
];

/// Target/legacy per-pool cursor columns.
const POOL_CURSOR_COLUMNS: &[&str] = &[
    "subject_kind",
    "subject_id",
    "exchange_id",
    "state",
    "snapshot_block",
    "snapshot_hash",
    "synced_through_block",
    "synced_through_hash",
];

/// Legacy scan-frontier columns.
const FRONTIER_COLUMNS: &[&str] = &[
    "exchange_id",
    "last_scanned_block",
    "last_scanned_hash",
    "origin",
];

/// Target cursor index shapes: the exchange/state cursor index plus the
/// benchmark-selected covering summary index (the redundant coverage index is
/// not part of the target shape).
const TARGET_CURSOR_INDEXES: &[(&str, &[&str])] = &[
    (
        "ix_pool_sync_cursors_exchange_state",
        &["exchange_id", "state", "subject_kind", "subject_id"],
    ),
    (
        "ix_pool_sync_cursors_exchange_summary",
        &[
            "exchange_id",
            "state",
            "snapshot_block",
            "synced_through_block",
        ],
    ),
];

/// Target subject-table exchange attribution indexes used by the restructured
/// `exchange_sync_status` view (managed pools keep `ix_managed_pools_manager_id`).
const TARGET_SUBJECT_INDEXES: &[(&str, &[&str])] = &[
    ("ix_pools_exchange_id", &["exchange_id"]),
    ("ix_pool_managers_exchange_id", &["exchange_id"]),
];

/// Tables whose rows must survive a full target transform unchanged.
const PRESERVED_TABLES: &[&str] = &[
    "exchanges",
    "erc20_tokens",
    "pools",
    "pool_managers",
    "managed_pools",
    "managed_pool_identities",
    "pool_sync_cursors",
    "pool_sync_event_receipts",
    "pool_sync_migration_checkpoints",
    "liquidity_positions",
    "updater_run_registry",
    "liquidity_verification_passes",
];

fn table_columns_on(conn: &Connection, table: &str) -> Result<Vec<String>, DbError> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info(\"{table}\");"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

fn object_sql_on(conn: &Connection, kind: &str, name: &str) -> Result<Option<String>, DbError> {
    let row: Option<Option<String>> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = ?1 AND name = ?2",
            rusqlite::params![kind, name],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?;
    Ok(row.flatten())
}

fn normalized_ddl(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn require_columns(conn: &Connection, table: &str, required: &[&str]) -> Result<(), String> {
    let columns = table_columns_on(conn, table).map_err(|error| error.to_string())?;
    for column in required {
        if !columns.iter().any(|found| found == column) {
            return Err(format!("table {table} is missing column {column}"));
        }
    }
    Ok(())
}

fn require_exact_columns(conn: &Connection, table: &str, expected: &[&str]) -> Result<(), String> {
    let mut columns = table_columns_on(conn, table).map_err(|error| error.to_string())?;
    columns.sort();
    let mut expected_sorted = expected
        .iter()
        .map(|c| (*c).to_string())
        .collect::<Vec<_>>();
    expected_sorted.sort();
    if columns != expected_sorted {
        return Err(format!(
            "table {table} has columns {columns:?}, expected {expected_sorted:?}"
        ));
    }
    Ok(())
}

fn require_index_shape(conn: &Connection, index: &str, expected: &[&str]) -> Result<(), String> {
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
            rusqlite::params![index],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if exists == 0 {
        return Err(format!("required index {index} is missing"));
    }
    let mut statement = conn
        .prepare(&format!("PRAGMA index_info(\"{index}\");"))
        .map_err(|error| error.to_string())?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(2))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    if columns
        != expected
            .iter()
            .map(|c| (*c).to_string())
            .collect::<Vec<_>>()
    {
        return Err(format!(
            "index {index} has columns {columns:?}, expected {expected:?}"
        ));
    }
    Ok(())
}

/// Verify that `conn` carries the complete v24 target shape: configuration-only
/// `exchanges`, `exchange_discovery_state`, pending-state
/// `pool_sync_cursors`, the target cursor indexes, the `exchange_sync_status`
/// view (and its query compiles), and no legacy frontier table.
///
/// # Errors
///
/// A human-readable detail naming the first missing or incompatible object.
pub(crate) fn validate_target_shape(conn: &Connection) -> Result<(), String> {
    for table in TARGET_CORE_TABLES {
        let exists = table_exists(conn, table).map_err(|error| error.to_string())?;
        if !exists {
            return Err(format!("missing required table {table}"));
        }
    }

    require_exact_columns(conn, "exchanges", TARGET_EXCHANGE_COLUMNS)?;
    let exchange_columns =
        table_columns_on(conn, "exchanges").map_err(|error| error.to_string())?;
    if let Some(column) = LEGACY_EXCHANGE_COLUMNS
        .iter()
        .find(|legacy| exchange_columns.iter().any(|found| found == *legacy))
    {
        return Err(format!("exchanges still carries legacy column {column}"));
    }

    require_exact_columns(conn, "exchange_discovery_state", TARGET_DISCOVERY_COLUMNS)?;
    let discovery_ddl = object_sql_on(conn, "table", "exchange_discovery_state")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| String::from("exchange_discovery_state has no stored DDL"))?;
    let discovery_ddl = normalized_ddl(&discovery_ddl);
    for fragment in [
        "default 0",
        "covered_from_genesis in (0, 1)",
        "scanned_origin in ('genesis', 'windowed')",
        "legacy_adopted_source in ('v25_staging', 'legacy_backup', 'operator_attestation')",
        "legacy_baseline_verification in ('verified', 'mismatch', 'unavailable', 'missing_hash', 'malformed_hash', 'wrong_chain')",
        "resolved_by_resnapshot",
        "references exchanges",
    ] {
        if !discovery_ddl.contains(fragment) {
            return Err(format!(
                "exchange_discovery_state DDL is missing {fragment:?}"
            ));
        }
    }
    require_exact_columns(
        conn,
        "legacy_exchange_sync_evidence",
        LEGACY_EVIDENCE_COLUMNS,
    )?;
    require_exact_columns(
        conn,
        "legacy_baseline_subjects",
        LEGACY_BASELINE_SUBJECT_COLUMNS,
    )?;

    require_exact_columns(conn, "pool_sync_cursors", POOL_CURSOR_COLUMNS)?;
    let cursor_ddl = object_sql_on(conn, "table", "pool_sync_cursors")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| String::from("pool_sync_cursors has no stored DDL"))?;
    let cursor_ddl = normalized_ddl(&cursor_ddl);
    if cursor_ddl.contains("'discovered'") {
        return Err(String::from(
            "pool_sync_cursors still carries the legacy discovered CHECK",
        ));
    }
    if !cursor_ddl.contains(
        "state in ('pending', 'snapshotting', 'catching_up', 'ready', 'resnapshot_required')",
    ) {
        return Err(String::from(
            "pool_sync_cursors does not carry the target pending state CHECK",
        ));
    }
    for (index, columns) in TARGET_CURSOR_INDEXES {
        require_index_shape(conn, index, columns)?;
    }
    for (index, columns) in TARGET_SUBJECT_INDEXES {
        require_index_shape(conn, index, columns)?;
    }

    let view_sql = object_sql_on(conn, "view", "exchange_sync_status")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| String::from("missing required view exchange_sync_status"))?;
    let view_ddl = normalized_ddl(&view_sql);
    for fragment in [
        "exchange_discovery_state",
        "legacy_exchange_sync_evidence",
        "pool_sync_cursors",
        "updater_run_registry",
        "legacy_baseline_block",
        "legacy_adoption_required",
    ] {
        if !view_ddl.contains(fragment) {
            return Err(format!(
                "exchange_sync_status view does not reference {fragment}"
            ));
        }
    }
    conn.query_row("SELECT COUNT(*) FROM exchange_sync_status", [], |row| {
        row.get::<_, i64>(0)
    })
    .map_err(|error| format!("exchange_sync_status view does not compile: {error}"))?;

    let has_frontier =
        table_exists(conn, "exchange_scan_frontiers").map_err(|error| error.to_string())?;
    if has_frontier {
        return Err(String::from(
            "legacy table exchange_scan_frontiers is still present",
        ));
    }
    Ok(())
}

/// Verify that a LegacyAlembic database carries the minimal recognizable
/// degenbot schema (and any legacy optional relations have their known shape)
/// before its marker is trusted.
///
/// # Errors
///
/// A human-readable detail naming the unrecognized/malformed object.
pub(crate) fn validate_legacy_shape(conn: &Connection) -> Result<(), String> {
    for table in LEGACY_CORE_TABLES {
        let exists = table_exists(conn, table).map_err(|error| error.to_string())?;
        if !exists {
            return Err(format!("legacy database is missing required table {table}"));
        }
    }
    require_columns(conn, "exchanges", TARGET_EXCHANGE_COLUMNS)?;
    let has_frontier =
        table_exists(conn, "exchange_scan_frontiers").map_err(|error| error.to_string())?;
    if has_frontier {
        require_columns(conn, "exchange_scan_frontiers", FRONTIER_COLUMNS)?;
    }
    let has_cursors = table_exists(conn, "pool_sync_cursors").map_err(|error| error.to_string())?;
    if has_cursors {
        require_columns(conn, "pool_sync_cursors", POOL_CURSOR_COLUMNS)?;
    }
    let has_discovery =
        table_exists(conn, "exchange_discovery_state").map_err(|error| error.to_string())?;
    if has_discovery {
        require_columns(
            conn,
            "exchange_discovery_state",
            &[
                "exchange_id",
                "covered_from_genesis",
                "scanned_block",
                "scanned_hash",
                "scanned_origin",
            ],
        )?;
    }
    Ok(())
}

/// Preflight a Rust-owned database's actual shape before trusting its stamp.
///
/// # Errors
///
/// [`DbError::SchemaAhead`] when the stamp is newer than this binary; SQL
/// inspection failures propagate as [`DbError::Sqlite`].
pub(crate) fn preflight_rust_owned_shape(
    conn: &Connection,
    schema_version: u32,
) -> Result<RustOwnedShape, DbError> {
    if schema_version > RUST_SCHEMA_VERSION {
        return Err(DbError::SchemaAhead {
            db: schema_version,
            binary: RUST_SCHEMA_VERSION,
        });
    }

    let target = validate_target_shape(conn);
    if schema_version == RUST_SCHEMA_VERSION {
        return Ok(match target {
            Ok(()) => RustOwnedShape::CurrentTarget,
            Err(detail) => RustOwnedShape::Malformed(detail),
        });
    }
    if target.is_ok() {
        return Ok(RustOwnedShape::WellFormedBehind);
    }

    for table in LEGACY_CORE_TABLES {
        if !table_exists(conn, table)? {
            return Ok(RustOwnedShape::Malformed(format!(
                "missing required table {table}"
            )));
        }
    }
    let exchange_columns = table_columns_on(conn, "exchanges")?;
    for column in TARGET_EXCHANGE_COLUMNS {
        if !exchange_columns.iter().any(|found| found == column) {
            return Ok(RustOwnedShape::Malformed(format!(
                "exchanges is missing base column {column}"
            )));
        }
    }
    let has_legacy = exchange_columns
        .iter()
        .any(|column| LEGACY_EXCHANGE_COLUMNS.contains(&column.as_str()));
    if !has_legacy {
        // A late-shaped database stamped behind the binary (for example a
        // single rewound target relation in an upgrade test) still has the
        // configuration-only exchanges table and the core relations; let the
        // pending historical steps run rather than misclassifying it as foreign
        // when its stamp is behind.
        return Ok(RustOwnedShape::WellFormedBehind);
    }

    let has_frontier = table_exists(conn, "exchange_scan_frontiers")?;
    if has_frontier {
        let frontier_columns = table_columns_on(conn, "exchange_scan_frontiers")?;
        for column in FRONTIER_COLUMNS {
            if !frontier_columns.iter().any(|found| found == column) {
                return Ok(RustOwnedShape::Malformed(format!(
                    "exchange_scan_frontiers is missing column {column}"
                )));
            }
        }
    }
    let has_cursors = table_exists(conn, "pool_sync_cursors")?;
    let cursors_discovered = if has_cursors {
        let cursor_columns = table_columns_on(conn, "pool_sync_cursors")?;
        for column in POOL_CURSOR_COLUMNS {
            if !cursor_columns.iter().any(|found| found == column) {
                return Ok(RustOwnedShape::Malformed(format!(
                    "pool_sync_cursors is missing column {column}"
                )));
            }
        }
        object_sql_on(conn, "table", "pool_sync_cursors")?
            .map(|sql| normalized_ddl(&sql).contains("'discovered'"))
            .unwrap_or(false)
    } else {
        false
    };

    if schema_version == 23 {
        let v23_columns_present = V23_EXCHANGE_COLUMNS
            .iter()
            .all(|required| exchange_columns.iter().any(|found| found == required));
        if has_frontier && v23_columns_present && cursors_discovered {
            Ok(RustOwnedShape::WellFormedBehind)
        } else {
            Ok(RustOwnedShape::LegacyRepair)
        }
    } else {
        Ok(RustOwnedShape::WellFormedBehind)
    }
}

fn preserved_table_counts(conn: &Connection) -> Result<Vec<(String, i64)>, DbError> {
    let mut counts = Vec::new();
    for table in PRESERVED_TABLES {
        if table_exists(conn, table)? {
            let count: i64 =
                conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
                    row.get(0)
                })?;
            counts.push(((*table).to_string(), count));
        }
    }
    Ok(counts)
}

fn verify_preserved_counts(conn: &Connection, before: &[(String, i64)]) -> Result<(), DbError> {
    for (table, old_count) in before {
        if !table_exists(conn, table)? {
            return Err(DbError::HealVerificationFailed {
                table: table.clone(),
                old_count: *old_count,
                new_count: 0,
            });
        }
        let new_count: i64 =
            conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
                row.get(0)
            })?;
        if new_count != *old_count {
            return Err(DbError::HealVerificationFailed {
                table: table.clone(),
                old_count: *old_count,
                new_count,
            });
        }
    }
    Ok(())
}

/// The rows `PRAGMA foreign_key_check` reports for `conn`.
pub(crate) fn foreign_key_violations(
    conn: &Connection,
) -> Result<Vec<(String, i64, String, i64)>, DbError> {
    let mut statement = conn.prepare("PRAGMA foreign_key_check;")?;
    let violations = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(violations)
}

/// Verify a transform introduced no foreign-key violation that the source did
/// not already carry. Pre-existing legacy violations are preserved as data
/// (healing never invents or silently deletes rows); any NEW violation fails
/// the transform. Both lists are compared as multisets.
fn verify_no_new_foreign_keys(
    before: &[(String, i64, String, i64)],
    after: Vec<(String, i64, String, i64)>,
) -> Result<(), DbError> {
    let mut remaining = before.to_vec();
    let mut new_violations = Vec::new();
    for violation in after {
        if let Some(index) = remaining.iter().position(|old| old == &violation) {
            remaining.swap_remove(index);
        } else {
            new_violations.push(violation);
        }
    }
    if !new_violations.is_empty() {
        return Err(DbError::IntegrityCheckFailed(format!(
            "foreign key check found new violations after schema transform: {new_violations:?}"
        )));
    }
    Ok(())
}

fn verify_status_view(conn: &Connection) -> Result<(), DbError> {
    let view_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM exchange_sync_status", [], |row| {
            row.get(0)
        })?;
    let exchange_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM exchanges", [], |row| row.get(0))?;
    if view_count != exchange_count {
        return Err(DbError::HealVerificationFailed {
            table: String::from("exchange_sync_status"),
            old_count: exchange_count,
            new_count: view_count,
        });
    }
    Ok(())
}

/// Shared maintenance-fenced full target conversion: apply the versioned v24
/// cutover body (discovery backfill, pending rewrite, contraction, view/index),
/// drop an Alembic marker when converting legacy ownership, verify the target
/// shape, preserved row counts, FKs and status view, and write the v24 stamp
/// LAST inside the same transaction. Any failure rolls the whole transform back
/// to the original marker/schema/stamp.
///
/// # Errors
///
/// [`DbError::SchemaShapeMismatch`] if the transformed shape is not the target,
/// [`DbError::HealVerificationFailed`] on count/view mismatch,
/// [`DbError::IntegrityCheckFailed`] on FK violations, or SQLite errors.
pub(crate) fn in_place_target_transform(
    conn: &Connection,
    drop_alembic_marker: bool,
) -> Result<RustOwnedInfo, DbError> {
    let enforced = conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))? != 0;
    if enforced {
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    }
    let result = (|| -> Result<RustOwnedInfo, DbError> {
        let tx = conn.unchecked_transaction()?;
        let before = preserved_table_counts(&tx)?;
        let before_violations = foreign_key_violations(&tx)?;
        crate::migrations::apply_v24_cutover(&tx)?;
        crate::migrations::apply_v25_legacy_adoption(&tx)?;
        // Ensure every target relation/index the v24 cutover body does not
        // itself create exists on a legacy source (the idempotent target head
        // only adds missing objects; it never rewrites existing rows).
        tx.execute_batch(SCHEMA_HEAD)?;
        if drop_alembic_marker {
            tx.execute_batch("DROP TABLE IF EXISTS alembic_version;")?;
        }
        validate_target_shape(&tx).map_err(|detail| DbError::SchemaShapeMismatch { detail })?;
        verify_preserved_counts(&tx, &before)?;
        verify_no_new_foreign_keys(&before_violations, foreign_key_violations(&tx)?)?;
        verify_status_view(&tx)?;
        stamp_rust_schema_version(&tx)?;
        tx.commit()?;
        Ok(RustOwnedInfo {
            schema_version: RUST_SCHEMA_VERSION,
        })
    })();
    let restore = if enforced {
        conn.execute_batch("PRAGMA foreign_keys = ON;")
    } else {
        Ok(())
    };
    match (result, restore) {
        (Ok(info), Ok(())) => Ok(info),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(DbError::Sqlite(error)),
    }
}

/// The opt-in cutover operation (ADR-010 §2): flip a legacy
/// `alembic_version`-marked DB into Rust ownership. Shape-preflights the file
/// rather than trusting a stamp: a verified current target Rust-owned DB is a
/// true no-op (no write/re-stamp), a well-formed Rust-owned DB stamped behind
/// refuses [`DbError::MigrationRequired`] (the operator runs upgrade), a
/// recognized legacy/pre-v24 shape routes through the shared full target
/// transform (which verifies and writes the v24 stamp last in one transaction),
/// a malformed shape refuses [`DbError::SchemaShapeMismatch`], and a fresh
/// standalone file is never bare-restamped.
///
/// # Errors
///
/// See above, plus [`DbError::UnrecognizedSchema`] for a foreign file and
/// [`DbError::NothingToCutOver`] for a fresh standalone file.
pub(crate) fn convert_alembic_to_rust_owned(conn: &Connection) -> Result<RustOwnedInfo, DbError> {
    let state = classify_schema(conn)?;
    match state {
        SchemaState::LegacyAlembic => {
            validate_legacy_shape(conn)
                .map_err(|detail| DbError::SchemaShapeMismatch { detail })?;
            in_place_target_transform(conn, true)
        }
        SchemaState::Unrecognized => Err(DbError::UnrecognizedSchema),
        SchemaState::FreshStandalone { .. } => Err(DbError::NothingToCutOver),
        SchemaState::RustOwned { schema_version } => {
            match preflight_rust_owned_shape(conn, schema_version)? {
                RustOwnedShape::CurrentTarget => Ok(RustOwnedInfo {
                    schema_version: RUST_SCHEMA_VERSION,
                }),
                RustOwnedShape::WellFormedBehind => Err(DbError::MigrationRequired {
                    current: schema_version,
                    required: RUST_SCHEMA_VERSION,
                }),
                RustOwnedShape::LegacyRepair => in_place_target_transform(conn, false),
                RustOwnedShape::Malformed(detail) => Err(DbError::SchemaShapeMismatch { detail }),
            }
        }
    }
}

/// Returns `true` if a table named `name` exists in `conn`'s `sqlite_master`.
fn table_exists(conn: &Connection, name: &str) -> Result<bool, DbError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        rusqlite::params![name],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

/// Apply the embedded DDL and stamp the private Rust-owned schema-version
/// table (fresh-standalone path only) in ONE transaction.
///
/// The transaction is load-bearing against a concurrent fresh-open: the DDL
/// creates the content tables first and the stamp table LAST, so applying it in
/// autocommit opens a window where a second opener's [`classify_schema`] sees
/// content tables without the stamp — and refuses the file as foreign
/// ([`SchemaState::Unrecognized`]) even though its peer is mid-create. Wrapping
/// both in a single transaction (WAL keeps uncommitted writes invisible to
/// readers) means a peer observes either an empty file (still
/// `FreshStandalone`) or the complete schema + stamp (`RustOwned`) — never the
/// half-built middle.
///
/// The DDL (`CREATE ... IF NOT EXISTS`, including every `CREATE [UNIQUE] INDEX`)
/// and the stamp (`DELETE` + `INSERT` of the same version) are both idempotent,
/// so a lost race that re-runs the whole batch converges on the same file this
/// function alone would have produced.
pub(crate) fn apply_fresh_standalone(conn: &Connection) -> Result<(), DbError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(SCHEMA_HEAD)?;
    stamp_rust_schema_version(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Create (if absent) and stamp the private Rust-owned schema-version table
/// with [`RUST_SCHEMA_VERSION`] (`CREATE TABLE IF NOT EXISTS` + `DELETE` +
/// `INSERT`). Idempotent — safe to re-assert on an already-stamped DB. Shared
/// by [`apply_fresh_standalone`] (fresh-standalone first open) and
/// [`convert_alembic_to_rust_owned`] (the cutover op).
pub(crate) fn stamp_rust_schema_version(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {SCHEMA_VERSION_TABLE} (schema_version INTEGER NOT NULL);\n\
         DELETE FROM {SCHEMA_VERSION_TABLE};"
    ))?;
    conn.execute(
        &format!("INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (?1)"),
        rusqlite::params![i64::from(RUST_SCHEMA_VERSION)],
    )?;
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::schema::table;

    #[test]
    fn fresh_in_memory_applies_ddl_and_stamps_version() {
        let conn = Connection::open_in_memory().unwrap();
        let state = ensure_schema(&conn).unwrap();
        assert_eq!(
            state,
            SchemaState::FreshStandalone {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
        // every core table is present
        for t in [
            table::EXCHANGES,
            table::ERC20_TOKENS,
            table::POOLS,
            table::LIQUIDITY_POSITIONS,
            table::POOL_MANAGERS,
            table::MANAGED_POOLS,
            table::UNISWAP_V4_POOLS,
            table::MANAGED_POOL_LIQUIDITY_POSITIONS,
        ] {
            assert!(
                table_exists(&conn, t).unwrap(),
                "{t} should exist after ensure_schema"
            );
        }
        // the private stamp table holds the version
        let v: i64 = conn
            .query_row(
                &format!("SELECT schema_version FROM {SCHEMA_VERSION_TABLE}"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(v, i64::from(RUST_SCHEMA_VERSION));
    }

    #[test]
    fn legacy_marker_writes_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        // Any `alembic_version` row marks the DB legacy; the revision is never
        // inspected (ADR-052 D6).
        conn.execute_batch(
            "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
             INSERT INTO alembic_version (version_num) VALUES ('whatever');",
        )
        .unwrap();
        let state = ensure_schema(&conn).unwrap();
        assert_eq!(state, SchemaState::LegacyAlembic);
        // no degenbot tables should have been created
        assert!(!table_exists(&conn, table::POOLS).unwrap());
        assert!(!table_exists(&conn, SCHEMA_VERSION_TABLE).unwrap());
    }

    #[test]
    fn unrecognized_foreign_db_refuses() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE other_table (x INTEGER);")
            .unwrap();
        let state = ensure_schema(&conn).unwrap();
        assert_eq!(state, SchemaState::Unrecognized);
    }

    // ── RustOwned + the cutover (ADR-010 §2) ──────────────────────────────

    #[test]
    fn rustowned_on_reopen_after_fresh_standalone() {
        // apply_fresh_standalone applies DDL + stamps the version table.
        let conn = Connection::open_in_memory().unwrap();
        let first = ensure_schema(&conn).unwrap();
        assert_eq!(
            first,
            SchemaState::FreshStandalone {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );

        // re-open the SAME conn — tables now present, no alembic, stamp table
        // stamped → RustOwned (the re-open bug the cutover closes).
        let second = ensure_schema(&conn).unwrap();
        assert_eq!(
            second,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
    }

    #[test]
    fn convert_legacy_marker_to_rust_owned() {
        // Start from a Rust-owned DB (apply DDL + stamp), then flip it back to
        // the legacy-marker shape: drop the Rust stamp table, create +
        // populate alembic_version.
        let conn = Connection::open_in_memory().unwrap();
        ensure_schema(&conn).unwrap(); // FreshStandalone applies the full schema
        conn.execute_batch(&format!(
            "DROP TABLE {SCHEMA_VERSION_TABLE};\n\
             CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
             INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');"
        ))
        .unwrap();
        assert_eq!(ensure_schema(&conn).unwrap(), SchemaState::LegacyAlembic);

        // Cutover.
        let info = convert_alembic_to_rust_owned(&conn).unwrap();
        assert_eq!(
            info,
            RustOwnedInfo {
                schema_version: RUST_SCHEMA_VERSION
            }
        );

        // alembic_version is GONE, the Rust stamp table is stamped.
        assert!(!table_exists(&conn, "alembic_version").unwrap());
        assert!(table_exists(&conn, SCHEMA_VERSION_TABLE).unwrap());
        let v: i64 = conn
            .query_row(
                &format!("SELECT schema_version FROM {SCHEMA_VERSION_TABLE}"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(v, i64::from(RUST_SCHEMA_VERSION));

        // re-open → RustOwned.
        assert_eq!(
            ensure_schema(&conn).unwrap(),
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
    }

    #[test]
    fn convert_refuses_unrecognized() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE other_table (x INTEGER);")
            .unwrap();
        match convert_alembic_to_rust_owned(&conn) {
            Err(DbError::UnrecognizedSchema) => {}
            other => panic!("expected UnrecognizedSchema, got {other:?}"),
        }
    }

    #[test]
    fn convert_idempotent_on_rustowned() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_schema(&conn).unwrap(); // FreshStandalone → tables + stamp
        assert!(matches!(
            ensure_schema(&conn).unwrap(),
            SchemaState::RustOwned { .. }
        ));

        // Convert an already-Rust-owned DB → succeeds, re-stamps, still RustOwned.
        let info = convert_alembic_to_rust_owned(&conn).unwrap();
        assert_eq!(
            info,
            RustOwnedInfo {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(
            ensure_schema(&conn).unwrap(),
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
    }

    #[test]
    fn classify_schema_on_empty_returns_fresh_standalone_without_creating_tables() {
        // classify_schema is the pure-predicate half of ensure_schema: it must
        // report the would-be state (FreshStandalone) WITHOUT applying DDL.
        let conn = Connection::open_in_memory().unwrap();
        let state = classify_schema(&conn).unwrap();
        assert_eq!(
            state,
            SchemaState::FreshStandalone {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
        // no tables were created — the file is still empty.
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "classify_schema must not apply DDL");
    }
}

/// ADR-052 D1 heal-at-open tests: the path-aware open cycle (head + stale
/// auto-heal), the `auto_heal` policy, idempotence,
/// the D2 forward-lock no-op, and the ADR-011 failure guarantee.
#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod open_tests {
    use super::*;
    use crate::migrations::{apply_rust_migrations, MigrationOutcome};
    use crate::ops::create_new_database;
    use crate::schema::SCHEMA_VERSION_TABLE;

    /// The connection factory the open paths pass: a connection with the
    /// concurrency PRAGMAs (mirrors `pragma::apply_open_pragmas`).
    fn primed(path: &Path) -> Result<Connection, DbError> {
        let conn = Connection::open(path)?;
        crate::pragma::apply_open_pragmas(&conn)?;
        Ok(conn)
    }

    fn has_table(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            rusqlite::params![name],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    }

    fn bak_path(path: &Path) -> std::path::PathBuf {
        let mut s = path.file_name().unwrap().to_owned();
        s.push(".bak");
        path.with_file_name(s)
    }

    /// A head-schema DB carrying the legacy `alembic_version` marker (the
    /// ADR-052 D1 heal input): build the Rust schema, then flip it to the
    /// legacy shape by dropping the Rust stamp and creating the marker table.
    fn build_legacy_fixture(path: &Path) {
        create_new_database(path).unwrap();
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "DROP TABLE {SCHEMA_VERSION_TABLE};\n\
             CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
             INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');"
        ))
        .unwrap();
    }

    #[test]
    fn head_stamped_db_auto_heals_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("head.db");
        build_legacy_fixture(&db_path);

        let (conn, state) = ensure_schema_at_open(&db_path, true, primed).unwrap();
        assert!(
            matches!(state, SchemaState::RustOwned { .. }),
            "auto-heal must land RustOwned, got {state:?}"
        );
        assert!(!has_table(&conn, "alembic_version"));
        assert!(has_table(&conn, SCHEMA_VERSION_TABLE));
        drop(conn);
        // `.bak` preserves the original legacy-marked file.
        let bak = Connection::open(bak_path(&db_path)).unwrap();
        assert!(has_table(&bak, "alembic_version"));
    }

    #[test]
    fn legacy_marker_db_auto_heals_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");
        build_legacy_fixture(&db_path);
        assert_eq!(
            classify_schema(&Connection::open(&db_path).unwrap()).unwrap(),
            SchemaState::LegacyAlembic
        );

        let (_conn, state) = ensure_schema_at_open(&db_path, true, primed).unwrap();
        assert!(
            matches!(state, SchemaState::RustOwned { .. }),
            "got {state:?}"
        );
    }

    #[test]
    fn killswitch_disabled_leaves_legacy_db_untouched() {
        // `auto_heal=false` is the explicit no-heal path.
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.db");
        build_legacy_fixture(&legacy);
        let (conn, disposition) = ensure_schema_at_open(&legacy, false, primed).unwrap();
        assert_eq!(disposition, SchemaState::LegacyAlembic);
        assert!(has_table(&conn, "alembic_version"));
        drop(conn);
        assert!(!bak_path(&legacy).exists());

        // A Rust-owned DB still opens RustOwned under an `auto_heal = false`
        // open — ownership is orthogonal to heal policy.
        let owned = dir.path().join("owned.db");
        create_new_database(&owned).unwrap();
        let (_conn, disposition) = ensure_schema_at_open(&owned, false, primed).unwrap();
        assert_eq!(
            disposition,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
        assert!(!bak_path(&owned).exists());
    }

    #[test]
    fn subsequent_open_lands_rust_owned_without_re_healing() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("idem.db");
        build_legacy_fixture(&db_path);

        let (_c1, first) = ensure_schema_at_open(&db_path, true, primed).unwrap();
        assert!(matches!(first, SchemaState::RustOwned { .. }));
        let bak_before = std::fs::read(bak_path(&db_path)).unwrap();

        let (c2, second) = ensure_schema_at_open(&db_path, true, primed).unwrap();
        assert_eq!(second, first, "second open is already RustOwned");
        assert!(!has_table(&c2, "alembic_version"));
        assert_eq!(
            std::fs::read(bak_path(&db_path)).unwrap(),
            bak_before,
            "no second heal may rewrite the `.bak`"
        );
    }

    #[test]
    fn healed_db_passes_apply_rust_migrations_as_noop() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("lock.db");
        create_new_database(&db_path).unwrap();
        let (_conn, state) = ensure_schema_at_open(&db_path, true, primed).unwrap();
        assert!(matches!(state, SchemaState::RustOwned { .. }));

        let probe = Connection::open(&db_path).unwrap();
        let outcome = apply_rust_migrations(&probe).unwrap();
        assert_eq!(
            outcome,
            MigrationOutcome::AlreadyCurrent {
                schema_version: RUST_SCHEMA_VERSION
            },
            "heal leaves the file at the forward-lock's current stamp"
        );
    }

    #[test]
    fn heal_failure_leaves_original_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("poison.db");
        create_new_database(&db_path).unwrap();
        {
            let c = Connection::open(&db_path).unwrap();
            c.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, '0xabc')",
                [],
            )
            .unwrap();
            // Drop the old DB's UNIQUE index so a duplicate can sneak in; the
            // fresh head-schema DB still enforces it -> the copy fails mid-table.
            c.execute("DROP INDEX ix_erc20_tokens_address_chain", [])
                .unwrap();
            c.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (2, 1, '0xabc')",
                [],
            )
            .unwrap();
            // Flip to the legacy-marker shape so the open path attempts a heal.
            c.execute_batch(&format!(
                "DROP TABLE {SCHEMA_VERSION_TABLE};\n\
                 CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
                 INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');"
            ))
            .unwrap();
        }
        let before = std::fs::read(&db_path).unwrap();

        let err = ensure_schema_at_open(&db_path, true, primed).unwrap_err();
        assert!(matches!(err, DbError::Sqlite(_)), "got {err:?}");

        // ADR-011: live DB untouched (same bytes), no `.bak`, no temp file.
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
        assert!(!bak_path(&db_path).exists());
        assert!(!db_path.with_file_name("poison.db.heal-tmp").exists());
        let probe = Connection::open(&db_path).unwrap();
        assert!(has_table(&probe, "alembic_version"));
        let n: i64 = probe
            .query_row("SELECT COUNT(*) FROM erc20_tokens", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn a_corrupt_schema_stamp_is_refused_not_reported_as_version_zero() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE dummy (id INTEGER);\n\
             CREATE TABLE {SCHEMA_VERSION_TABLE} (schema_version INTEGER NOT NULL);\n\
             INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (-1);"
        ))
        .unwrap();
        let err = classify_schema(&conn).unwrap_err();
        assert!(matches!(err, DbError::Decode(_)), "got {err:?}");
    }
}
