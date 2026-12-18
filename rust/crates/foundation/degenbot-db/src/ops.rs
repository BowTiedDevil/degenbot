//! `SQLite` **file operations**: create / backup / compact / upgrade.
//!
//! These are write/admin operations — unlike the read handle
//! [`DegenbotDb`][crate::connection::DegenbotDb], whose connections are
//! `PRAGMA query_only=on`, these open their own raw [`Connection`]s, run the
//! full file lifecycle a standalone Rust consumer (`cargo add degenbot-db`)
//! needs, and never set `query_only`. The surface is [`create_new_database`],
//! [`backup_database`], [`compact_database`], [`inspect_schema_state`],
//! [`convert_alembic_to_rust_owned`], and [`upgrade_database`].
//!
//! # Guarded, fenced file operations (ADR-112 D9/D11)
//!
//! Every mutation here takes the exclusive maintenance hold by type:
//! [`compact_database`], [`convert_alembic_to_rust_owned`],
//! [`upgrade_database`], and [`crate::heal::heal_database`] all accept a
//! [`MaintenanceGuard`] and read its [`MaintenanceGuard::database`] as the
//! only path they touch, so no path-first spelling of them compiles and no
//! caller can reach one without holding the fence.
//!
//! [`upgrade_database`] is the only operation that applies forward schema
//! steps. An ordinary open refuses an unmigrated file with
//! `DbError::MigrationRequired` and writes nothing, so no consumer migrates
//! by merely opening.
//!
//! [`inspect_schema_state`] is the read-only dry-run companion: it writes
//! nothing, so it stays path-first and outside the guard.
//!
//! # Rust-owned from birth
//!
//! [`create_new_database`] stamps the private `_degenbot_db_schema_version`
//! table directly, so a Rust-created DB opens as
//! [`SchemaState::RustOwned`] and never masquerades as a legacy
//! `alembic_version`-marked file it did not create.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

pub use crate::backup::{backup_database, BackupGuard, BackupProgress, BackupReport};
pub use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::migrate::{
    apply_fresh_standalone, classify_schema, convert_alembic_to_rust_owned as run_cutover_on_conn,
    preflight_rust_owned_shape, stamp_rust_schema_version, validate_legacy_shape, RustOwnedShape,
    SchemaState,
};
use crate::migrations::{apply_rust_migrations, MigrationOutcome};
use crate::pragma::apply_open_pragmas;
pub use crate::restore::{
    has_unresolved_restore_manifest, read_restore_manifest, recover_interrupted_restore,
    restore_database, restore_manifest_path, RecoverOutcome, RestoreManifest, RestorePhase,
    RestoreReport, RestoreRequest, RowProbe,
};
use crate::schema::{RUST_SCHEMA_VERSION, SCHEMA_HEAD};

/// The outcome [`upgrade_database`] reports so the caller (CLI) can log
/// whether the DB was already current, freshly created, or healed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeOutcome {
    /// The DB was already stamped at the current Rust schema — no-op.
    AlreadyCurrent,
    /// The file was empty — the full head DDL was applied and the Rust stamp
    /// written.
    CreatedFresh,
    /// A legacy `alembic_version`-marked DB was healed out-of-place to Rust
    /// ownership (ADR-011).
    HealedLegacy,

    /// A Rust-owned DB stamped behind the binary was brought forward under the
    /// ADR-052 D2 forward version-lock.
    Migrated {
        /// The stamp before the run.
        from: u32,
        /// The stamp after the run (`== RUST_SCHEMA_VERSION`).
        to: u32,
    },
}

/// Create a fresh degenbot `SQLite` DB at `path`.
///
/// Runs, in order: WAL mode + concurrency PRAGMAs; `PRAGMA auto_vacuum=FULL`
/// (before any tables — only effective on a fresh DB, mirroring Python); the
/// full head DDL ([`SCHEMA_HEAD`]); `VACUUM`; then the private
/// `_degenbot_db_schema_version` Rust stamp. The result opens as
/// [`SchemaState::RustOwned`] — Rust-owned from birth.
///
/// # Errors
///
/// [`DbError::Sqlite`] on any connection/PRAGMA/DDL/stamp failure.
pub fn create_new_database(path: &Path) -> Result<(), DbError> {
    crate::migrate::ensure_parent_dir(path)?;
    let conn = open_raw(path)?;
    apply_open_pragmas(&conn)?;
    // auto_vacuum must be set before any tables are created; FULL only takes
    // effect on a fresh DB (`SQLite` ignores it otherwise — same as Python).
    conn.execute_batch("PRAGMA auto_vacuum=FULL;")?;
    conn.execute_batch(SCHEMA_HEAD)?;
    conn.execute_batch("VACUUM;")?;
    stamp_rust_schema_version(&conn)?;
    Ok(())
}

/// Compact `maintenance`'s database via `VACUUM`. A no-op (returns `Ok`) for
/// the in-memory hold, matching the Python `compact_sqlite_database` skip.
///
/// # Errors
///
/// [`DbError::Sqlite`] if the connection or `VACUUM` fails.
pub fn compact_database(maintenance: &MaintenanceGuard) -> Result<(), DbError> {
    let path = maintenance.database();
    if path == Path::new(MaintenanceGuard::IN_MEMORY) {
        return Ok(());
    }
    let conn = open_raw(path)?;
    conn.execute_batch("VACUUM;")?;
    Ok(())
}

/// The cutover disposition a shape preflight gives a database before any
/// ownership marker is trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutoverDisposition {
    /// Verified current v24 target `RustOwned` — a true no-op.
    AlreadyRustOwned,
    /// Legacy Alembic input (or a recognized legacy-shaped `RustOwned` mismatch)
    /// routes through the shared full target transformation.
    ConvertLegacy,
    /// A recognized pre-v24 `RustOwned` shape whose stamp cannot be trusted;
    /// transform it to the v24 target in place.
    RepairShapeMismatch {
        /// The unusable pre-v24 stamp the shape was claimed under.
        from: u32,
    },
    /// Fresh standalone/empty file — cutover has nothing to convert.
    NothingToDo,
}

/// Read-only shape preflight for `database cutover` / [`convert_alembic_to_rust_owned`].
///
/// # Errors
///
/// [`DbError::MigrationRequired`] for a well-formed Rust-owned DB stamped
/// behind the binary (run `database upgrade`), [`DbError::SchemaShapeMismatch`]
/// for a malformed/unrecognized shape, or [`DbError::UnrecognizedSchema`] for
/// a foreign file. Nothing is written.
pub fn cutover_disposition(path: &Path) -> Result<CutoverDisposition, DbError> {
    let conn = open_inspect(path)?;
    match classify_schema(&conn)? {
        SchemaState::LegacyAlembic => {
            validate_legacy_shape(&conn)
                .map_err(|detail| DbError::SchemaShapeMismatch { detail })?;
            Ok(CutoverDisposition::ConvertLegacy)
        }
        SchemaState::FreshStandalone { .. } => Ok(CutoverDisposition::NothingToDo),
        SchemaState::Unrecognized => Err(DbError::UnrecognizedSchema),
        SchemaState::RustOwned { schema_version } => {
            match preflight_rust_owned_shape(&conn, schema_version)? {
                RustOwnedShape::CurrentTarget => Ok(CutoverDisposition::AlreadyRustOwned),
                RustOwnedShape::WellFormedBehind => Err(DbError::MigrationRequired {
                    current: schema_version,
                    required: RUST_SCHEMA_VERSION,
                }),
                RustOwnedShape::LegacyRepair => Ok(CutoverDisposition::RepairShapeMismatch {
                    from: schema_version,
                }),
                RustOwnedShape::Malformed(detail) => Err(DbError::SchemaShapeMismatch { detail }),
            }
        }
    }
}

/// Ensure `maintenance`'s database is at the current Rust schema — the ONE
/// operation that applies schema steps (ADR-112 D11/D13: an ordinary open
/// refuses an unmigrated file instead of mutating it).
///
/// The exclusive sibling `.maintenance.lock` [`MaintenanceGuard`] the caller
/// holds IS the operation's right to run: a concurrent maintenance holder can
/// never be constructed, so two operations never interleave on one file.
///
/// Shape preflight runs before trusting any stamp:
/// - A verified current-target Rust-owned DB is a true no-op
///   ([`UpgradeOutcome::AlreadyCurrent`], no writes/re-stamp).
/// - A well-formed Rust-owned DB stamped *behind* the binary applies the
///   pending steps in order under the ADR-052 D2 forward version-lock
///   ([`UpgradeOutcome::Migrated`]).
/// - A recognized legacy/pre-v24 shape mismatch (for example a baseline
///   bare-stamped v23 over a v22 shape missing `exchange_scan_frontiers`)
///   routes through the shared full target transformation and reports
///   [`UpgradeOutcome::Migrated`] from the unusable stamp.
/// - An empty file (no tables, no legacy history) → applies the full head DDL
///   + the Rust stamp ([`UpgradeOutcome::CreatedFresh`]).
/// - A legacy `alembic_version`-marked DB → healed out-of-place to Rust
///   ownership via [`crate::heal::heal_database`] under the SAME hold
///   ([`UpgradeOutcome::HealedLegacy`]) — no recursive fence acquisition.
/// - A foreign file → [`DbError::UnrecognizedSchema`]; a malformed shape →
///   [`DbError::SchemaShapeMismatch`], writing nothing.
///
/// # Errors
///
/// See above; [`DbError::Sqlite`] on any I/O / SQL failure.
pub fn upgrade_database(maintenance: &MaintenanceGuard) -> Result<UpgradeOutcome, DbError> {
    let path = maintenance.database();
    crate::migrate::ensure_parent_dir(path)?;

    let (state, shape) = {
        let inspect = open_inspect(path)?;
        let state = classify_schema(&inspect)?;
        let shape = match &state {
            SchemaState::RustOwned { schema_version } => {
                Some(preflight_rust_owned_shape(&inspect, *schema_version)?)
            }
            SchemaState::LegacyAlembic => {
                validate_legacy_shape(&inspect)
                    .map_err(|detail| DbError::SchemaShapeMismatch { detail })?;
                None
            }
            SchemaState::FreshStandalone { .. } | SchemaState::Unrecognized => None,
        };
        (state, shape)
    };

    match state {
        SchemaState::FreshStandalone { .. } => {
            // The atomic DDL + stamp (one transaction) — a peer racing this
            // same fresh path either sees the empty file or the complete
            // schema, never the half-built middle that reads as Unrecognized.
            let conn = open_raw(path)?;
            apply_open_pragmas(&conn)?;
            apply_fresh_standalone(&conn)?;
            Ok(UpgradeOutcome::CreatedFresh)
        }
        SchemaState::Unrecognized => Err(DbError::UnrecognizedSchema),
        SchemaState::LegacyAlembic => {
            heal_database(maintenance)?;
            Ok(UpgradeOutcome::HealedLegacy)
        }
        SchemaState::RustOwned { schema_version } => match shape.unwrap_or(
            RustOwnedShape::Malformed(String::from("missing shape preflight outcome")),
        ) {
            RustOwnedShape::CurrentTarget => Ok(UpgradeOutcome::AlreadyCurrent),
            RustOwnedShape::WellFormedBehind => {
                let conn = open_raw(path)?;
                apply_open_pragmas(&conn)?;
                match apply_rust_migrations(&conn)? {
                    MigrationOutcome::AlreadyCurrent { .. } => Ok(UpgradeOutcome::AlreadyCurrent),
                    MigrationOutcome::Applied { from, to } => {
                        Ok(UpgradeOutcome::Migrated { from, to })
                    }
                }
            }
            RustOwnedShape::LegacyRepair => {
                let conn = open_raw(path)?;
                apply_open_pragmas(&conn)?;
                run_cutover_on_conn(&conn)?;
                Ok(UpgradeOutcome::Migrated {
                    from: schema_version,
                    to: RUST_SCHEMA_VERSION,
                })
            }
            RustOwnedShape::Malformed(detail) => Err(DbError::SchemaShapeMismatch { detail }),
        },
    }
}

/// Open a read-only inspection connection for shape preflight; a missing file
/// keeps the historical create-on-open classification (`FreshStandalone`).
fn open_inspect(path: &Path) -> Result<Connection, DbError> {
    if path == Path::new(":memory:") {
        Connection::open_in_memory().map_err(Into::into)
    } else if path.exists() {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(Into::into)
    } else {
        // A missing path classifies as an empty fresh-standalone file without
        // creating it; a mutating arm (upgrade) opens the writable connection
        // only after deciding to create.
        Connection::open_in_memory().map_err(Into::into)
    }
}

/// Inspect `path`'s schema state WITHOUT writing (ADR-010 §2). The read-only
/// dry-run companion to [`upgrade_database`] / [`convert_alembic_to_rust_owned`]:
/// runs [`classify_schema`] (pure predicates, NO DDL — even the
/// `FreshStandalone` arm reports the would-be state without applying tables)
/// and returns the [`SchemaState`] for ALL cases, including
/// `LegacyAlembic` / `Unrecognized` (it never refuses — the
/// `database cutover --dry-run` command reports the state to the user rather
/// than raising).
///
/// # Errors
///
/// [`DbError::Sqlite`] on an open / query failure. Never refuses on schema
/// disposition.
pub fn inspect_schema_state(path: &Path) -> Result<SchemaState, DbError> {
    let conn = open_raw(path)?;
    apply_open_pragmas(&conn)?;
    classify_schema(&conn)
}

// Re-export the out-of-place heal (ADR-011) so consumers of `ops` find every
// admin file operation in one place. The implementation lives in [`crate::heal`].
pub use crate::heal::{heal_database, HealReport};

/// The opt-in one-way cutover (ADR-010 §1+§2): shape-preflighted, version-safe
/// ownership conversion under the maintenance hold.
///
/// - Already-current `RustOwned` with verified target shape is a true no-op
///   (no writes, no re-stamp).
/// - Well-formed RustOwned-behind refuses [`DbError::MigrationRequired`] and
///   leaves schema/stamp untouched (the operator runs `database upgrade`).
/// - `LegacyAlembic` and recognized legacy-shaped `RustOwned` mismatches route
///   through [`migrate::convert_alembic_to_rust_owned`]'s shared full target
///   transformation in one atomic transaction (target verified, v24 stamp
///   written last; failure rolls back to the original marker/schema).
/// - `FreshStandalone` is refused as [`DbError::NothingToCutOver`] and never
///   bare-restamped; malformed shapes refuse [`DbError::SchemaShapeMismatch`].
///
/// # Errors
///
/// See above, plus [`DbError::UnrecognizedSchema`] for a foreign file.
pub fn convert_alembic_to_rust_owned(
    maintenance: &MaintenanceGuard,
) -> Result<SchemaState, DbError> {
    match cutover_disposition(maintenance.database())? {
        CutoverDisposition::AlreadyRustOwned => Ok(SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }),
        CutoverDisposition::NothingToDo => Err(DbError::NothingToCutOver),
        CutoverDisposition::ConvertLegacy | CutoverDisposition::RepairShapeMismatch { .. } => {
            let conn = open_raw(maintenance.database())?;
            apply_open_pragmas(&conn)?;
            run_cutover_on_conn(&conn)?;
            classify_schema(&conn)
        }
    }
}

/// Open a writable raw [`Connection`] to `path` (`:memory:` supported), with no
/// `query_only` set. These admin ops must write.
fn open_raw(path: &Path) -> Result<Connection, DbError> {
    if path == Path::new(":memory:") {
        Connection::open_in_memory()
    } else {
        Connection::open(path)
    }
    .map_err(Into::into)
}

/// `true` if a table named `name` exists in `conn`'s `sqlite_master`
/// (mirrors the private helper in [`crate::migrate`]). Test-only: the
/// production `upgrade_database` path classifies via [`classify_schema`].
#[cfg(test)]
fn table_exists(conn: &Connection, name: &str) -> Result<bool, DbError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        rusqlite::params![name],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

/// An exclusive advisory `flock` on `path`, held for as long as the value
/// lives (ADR-070 D8's serialization idiom).
///
/// Callers are the file-level admin operations that must not interleave on one
/// DB (heal's build-and-swap, the backup's publish) and each backfill run's
/// [`crate::sync::ProjectionWriterGuard`], whose market scope fence serializes
/// one market's durable update. The
/// lock file is created if absent and never unlinked: unlinking a held `flock`
/// reopens the classic race where a waiter blocked on the unlinked inode and a
/// newcomer re-creating the path hold locks on two different inodes. The kernel
/// releases the lock with the holding process, so a crashed holder cannot wedge
/// the next one.
#[derive(Debug)]
pub struct AdvisoryLock {
    /// Holding the descriptor is what holds the lock; the lifetime IS the lock.
    _file: std::fs::File,
}

/// Open-or-create the lock file. Never `create_new`: a file surviving its
/// holder is the expected crash case, and the flock — not the file's existence
/// — is the exclusion.
pub(crate) fn open_lock_file(path: &Path) -> Result<std::fs::File, DbError> {
    Ok(std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

/// Record the holder's pid in the freshly-locked file and wrap the descriptor.
fn held(file: std::fs::File) -> AdvisoryLock {
    use std::io::Write as _;

    let mut file = file;
    let _ = file.set_len(0);
    let _ = writeln!(file, "{}", std::process::id());
    AdvisoryLock { _file: file }
}

impl AdvisoryLock {
    /// Take `path`'s lock, waiting for a current holder to release it.
    pub(crate) fn acquire(path: &Path) -> Result<Self, DbError> {
        let file = open_lock_file(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                tracing::info!(lock = %path.display(), "waiting for another database operation");
                file.lock()?;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(DbError::Io(error)),
        }
        Ok(held(file))
    }

    /// Take `path`'s lock, or report `None` when another holder has it — the
    /// fail-closed form a second writer of the same resource is refused with.
    ///
    /// # Errors
    ///
    /// [`DbError::Io`] when the lock file cannot be opened or the kernel
    /// refuses the lock for a reason other than a competing holder.
    pub fn try_acquire(path: &Path) -> Result<Option<Self>, DbError> {
        let file = open_lock_file(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(held(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(DbError::Io(error)),
        }
    }
}

/// Resolve a database's canonical identity, so every spelling of one file keys
/// one lock path: the resolved file when it exists (symlink aliases and `..`
/// segments included), and the resolved parent directory plus the file name
/// when the file is not there yet.
pub(crate) fn canonical_database_path(database: &Path) -> Result<PathBuf, DbError> {
    if let Ok(resolved) = std::fs::canonicalize(database) {
        return Ok(resolved);
    }
    let parent = match database.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let name = database.file_name().ok_or_else(|| {
        DbError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no file name to canonicalize", database.display()),
        ))
    })?;
    Ok(std::fs::canonicalize(parent)?.join(name))
}

/// `path` with `suffix` appended to its file name — a sibling in the same
/// directory, so a `rename` between the two stays atomic.
pub(crate) fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(OsString::new, ToOwned::to_owned);
    name.push(suffix);
    path.with_file_name(name)
}

/// Remove `path`'s `sidecar_suffix` file (`-wal`, `-shm`) when present.
pub(crate) fn remove_sidecar_if_present(path: &Path, sidecar_suffix: &str) {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push(sidecar_suffix);
    let _ = std::fs::remove_file(Path::new(&sidecar));
}

/// Rename `src`'s `sidecar_suffix` file to `dst`'s when present, so the two
/// travel together.
pub(crate) fn rename_sidecar_if_present(src: &Path, dst: &Path, sidecar_suffix: &str) {
    let mut src_name = src.as_os_str().to_owned();
    src_name.push(sidecar_suffix);
    if !Path::new(&src_name).exists() {
        return;
    }
    let mut dst_name = dst.as_os_str().to_owned();
    dst_name.push(sidecar_suffix);
    let _ = std::fs::rename(Path::new(&src_name), Path::new(&dst_name));
}

/// Build a `file:` read-only URI for `path`, percent-encoding the characters
/// that are special in a URI or in an SQL string literal. Opening through the
/// URI keeps a read-only handle read-only at the VFS level, so it cannot create
/// or extend `-wal`/`-shm` sidecars.
pub(crate) fn file_ro_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            // Reserved/special in a `file:` URI or an SQL single-quoted string.
            b' ' | b'%' | b'#' | b'?' | b'\'' => {
                uri.push('%');
                let hex = format!("{byte:02X}");
                uri.push_str(&hex);
            }
            _ => uri.push(byte as char),
        }
    }
    uri.push_str("?mode=ro");
    uri
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::connection::DegenbotDb;
    use crate::migrate::SchemaState;
    use crate::schema::RUST_SCHEMA_VERSION;

    /// The private Rust-owned schema stamp table (not re-exported as a constant).
    const RUST_STAMP_TABLE: &str = "_degenbot_db_schema_version";

    /// The exclusive maintenance hold over `path` — what every file operation
    /// in this module requires by type.
    fn maintenance(path: &Path) -> MaintenanceGuard {
        MaintenanceGuard::acquire(path).unwrap()
    }

    /// Flip a Rust-owned DB to the legacy `alembic_version`-marked shape.
    fn mark_legacy(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "DROP TABLE {RUST_STAMP_TABLE};\n\
             CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
             INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');"
        ))
        .unwrap();
    }

    #[test]
    fn advisory_lock_excludes_a_second_holder_until_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let held = AdvisoryLock::acquire(&path).unwrap();
        // A second acquisition in this process blocks on a separate open file
        // description, so it only completes once the first guard drops.
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&released);
        let waiter = std::thread::spawn(move || {
            let _guard = AdvisoryLock::acquire(&path).unwrap();
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!released.load(std::sync::atomic::Ordering::SeqCst));
        drop(held);
        waiter.join().unwrap();
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn try_acquire_reports_the_held_lock_instead_of_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let held = AdvisoryLock::try_acquire(&path).unwrap();
        assert!(held.is_some(), "an unheld path yields the lock");
        assert!(
            AdvisoryLock::try_acquire(&path).unwrap().is_none(),
            "a held lock is reported, never waited on"
        );
        drop(held);
        assert!(
            AdvisoryLock::try_acquire(&path).unwrap().is_some(),
            "the released lock is acquirable again, from the file the holder left behind"
        );
    }

    #[test]
    fn create_new_database_stamps_rust_schema_and_classifies_owned() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fresh.db");
        create_new_database(&db_path).unwrap();

        // wal mode set on the file
        let probe = Connection::open(&db_path).unwrap();
        let jm: String = probe
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(jm, "wal");

        // the private Rust stamp is written; no legacy marker exists
        let stamp: i64 = probe
            .query_row(
                &format!("SELECT schema_version FROM {RUST_STAMP_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, i64::from(RUST_SCHEMA_VERSION));
        assert!(!table_exists(&probe, "alembic_version").unwrap());

        // every core table present
        for t in ["exchanges", "erc20_tokens", "pools", "liquidity_positions"] {
            assert!(table_exists(&probe, t).unwrap(), "{t} missing");
        }

        assert_eq!(
            inspect_schema_state(&db_path).unwrap(),
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
    }

    #[test]
    fn compact_database_runs_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("compact.db");
        create_new_database(&db_path).unwrap();
        // compact is idempotent and must not error on a freshly-created DB
        compact_database(&maintenance(&db_path)).unwrap();
        // still classifies as Rust-owned
        assert!(matches!(
            inspect_schema_state(&db_path).unwrap(),
            SchemaState::RustOwned { .. }
        ));
    }

    /// The in-memory hold carries the compact no-op and lands no fence file: a
    /// `:memory:` database has no identity another process could reach.
    #[test]
    fn compact_memory_is_noop_and_leaves_no_maintenance_artifact() {
        compact_database(&MaintenanceGuard::in_memory()).unwrap();
        compact_database(&maintenance(Path::new(":memory:"))).unwrap();

        assert!(
            !std::env::current_dir()
                .unwrap()
                .join(":memory:.maintenance.lock")
                .exists(),
            "an in-memory maintenance hold creates no fence file"
        );
    }

    #[test]
    fn upgrade_already_current_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("current.db");
        create_new_database(&db_path).unwrap();
        let outcome = upgrade_database(&maintenance(&db_path)).unwrap();
        assert_eq!(outcome, UpgradeOutcome::AlreadyCurrent);
    }

    #[test]
    fn upgrade_on_empty_file_creates_fresh_rust_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("empty.db");
        // touch an empty file so the path exists but holds no tables
        std::fs::write(&db_path, b"").unwrap();
        let outcome = upgrade_database(&maintenance(&db_path)).unwrap();
        assert_eq!(outcome, UpgradeOutcome::CreatedFresh);
        // now at the current Rust schema
        let probe = Connection::open(&db_path).unwrap();
        let stamp: i64 = probe
            .query_row(
                &format!("SELECT schema_version FROM {RUST_STAMP_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, i64::from(RUST_SCHEMA_VERSION));
        assert!(!table_exists(&probe, "alembic_version").unwrap());
    }

    #[test]
    fn upgrade_heals_legacy_marker_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");
        create_new_database(&db_path).unwrap();
        mark_legacy(&db_path);
        assert_eq!(
            inspect_schema_state(&db_path).unwrap(),
            SchemaState::LegacyAlembic
        );

        let outcome = upgrade_database(&maintenance(&db_path)).unwrap();
        assert_eq!(outcome, UpgradeOutcome::HealedLegacy);
        assert!(matches!(
            inspect_schema_state(&db_path).unwrap(),
            SchemaState::RustOwned { .. }
        ));
    }

    #[test]
    fn upgrade_unrecognized_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("foreign.db");
        {
            let c = Connection::open(&db_path).unwrap();
            c.execute_batch("CREATE TABLE other (x INTEGER);").unwrap();
        }
        let err = upgrade_database(&maintenance(&db_path)).unwrap_err();
        assert!(matches!(err, DbError::UnrecognizedSchema));
    }

    // ── inspect_schema_state + convert_alembic_to_rust_owned (ADR-010 §2) ──

    #[test]
    fn inspect_on_legacy_marker_returns_legacy_alembic() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");
        create_new_database(&db_path).unwrap();
        mark_legacy(&db_path);
        assert_eq!(
            inspect_schema_state(&db_path).unwrap(),
            SchemaState::LegacyAlembic
        );
    }

    #[test]
    fn inspect_on_foreign_file_returns_unrecognized_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("foreign.db");
        {
            let c = Connection::open(&db_path).unwrap();
            c.execute_batch("CREATE TABLE other (x INTEGER);").unwrap();
        }
        let state = inspect_schema_state(&db_path).unwrap();
        assert_eq!(state, SchemaState::Unrecognized);
    }

    #[test]
    fn convert_legacy_marker_to_rust_owned_returns_rust_owned() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cutover.db");
        create_new_database(&db_path).unwrap();
        mark_legacy(&db_path);
        assert_eq!(
            inspect_schema_state(&db_path).unwrap(),
            SchemaState::LegacyAlembic
        );

        let state = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );

        // alembic_version is GONE; the Rust stamp table is stamped; re-open → RustOwned.
        let probe = Connection::open(&db_path).unwrap();
        assert!(!table_exists(&probe, "alembic_version").unwrap());
        let (_db, reopen) = DegenbotDb::open(&db_path).unwrap();
        assert_eq!(reopen, state);
    }

    #[test]
    fn convert_idempotent_on_rust_owned() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("already.db");
        create_new_database(&db_path).unwrap();
        convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap(); // first cutover

        // second cutover is an idempotent no-op → still RustOwned.
        let state = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap();
        assert_eq!(
            state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
    }
    /// The sibling maintenance fence: the hold the caller passes IS the
    /// upgrade's exclusion, the file survives its holder, and it is acquirable
    /// again once the operation returns.
    #[test]
    fn upgrade_takes_and_keeps_the_sibling_maintenance_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fenced.db");
        create_new_database(&db_path).unwrap();

        upgrade_database(&maintenance(&db_path)).unwrap();

        let lock_path = crate::maintenance::maintenance_lock_path(&db_path);
        assert!(lock_path.exists(), "the fence file survives its holder");
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        probe.try_lock().unwrap();
    }

    /// A concurrent maintenance holder is refused with the typed contention
    /// error instead of being waited out or raced: nothing is migrated.
    #[test]
    fn upgrade_refuses_while_another_holder_holds_the_maintenance_fence() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("held.db");
        create_new_database(&db_path).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            &format!("UPDATE {RUST_STAMP_TABLE} SET schema_version = 1"),
            [],
        )
        .unwrap();
        drop(conn);

        let lock_path = crate::maintenance::maintenance_lock_path(&db_path);
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.try_lock().unwrap();

        let err = MaintenanceGuard::acquire(&db_path).err();
        assert!(
            matches!(err, Some(DbError::MaintenanceHeld { ref lock_path }) if *lock_path == crate::maintenance::maintenance_lock_path(&db_path).display().to_string()),
            "a held fence refuses the upgrade's hold, got {err:?}"
        );

        let probe = Connection::open(&db_path).unwrap();
        let stamp: i64 = probe
            .query_row(
                &format!("SELECT schema_version FROM {RUST_STAMP_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, 1, "the refused upgrade migrated nothing");
    }

    /// A well-formed Rust-owned DB stamped BEHIND the binary is brought forward
    /// under the ADR-052 D2 forward version-lock: `upgrade_database` must not
    /// report `AlreadyCurrent` for a stale Rust-owned file and leave it behind
    /// the binary's schema.
    #[test]
    fn upgrade_database_migrates_a_stale_rust_owned_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("stale.db");
        build_v23_fixture(&db_path, true, Ownership::BareStamped23);

        assert_eq!(
            upgrade_database(&maintenance(&db_path)).unwrap(),
            UpgradeOutcome::Migrated {
                from: 23,
                to: RUST_SCHEMA_VERSION,
            }
        );

        // A second run is the idempotent no-op.
        assert_eq!(
            upgrade_database(&maintenance(&db_path)).unwrap(),
            UpgradeOutcome::AlreadyCurrent
        );

        let probe = Connection::open(&db_path).unwrap();
        let stamp: i64 = probe
            .query_row(
                &format!("SELECT schema_version FROM {RUST_STAMP_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, i64::from(RUST_SCHEMA_VERSION));
    }

    fn test_hash(byte: u8) -> String {
        let byte_hex = format!("{byte:02x}");
        format!("0x{}", byte_hex.repeat(32))
    }

    #[expect(clippy::uninlined_format_args)]
    fn test_address(n: u8) -> String {
        format!("0x{:040x}", n)
    }

    #[derive(Clone, Copy)]
    enum Ownership {
        LegacyMarker,
        BareStamped23,
    }

    /// Build a populated v23-shaped fixture (from the frozen baseline DDL),
    /// optionally missing the v23 frontier relation (the v22 shape a baseline
    /// bare-stamp left behind).
    #[expect(clippy::too_many_lines)]
    fn build_v23_fixture(path: &Path, with_frontier: bool, ownership: Ownership) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        conn.execute_batch(crate::migrations::V1_BASELINE_DDL)
            .unwrap();
        if !with_frontier {
            conn.execute_batch("DROP TABLE exchange_scan_frontiers;")
                .unwrap();
        }
        for id in [1_i64, 2_i64] {
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (?1, 1, ?2)",
                rusqlite::params![id, test_address(u8::try_from(id).unwrap())],
            )
            .unwrap();
        }
        for (id, name, factory, claim) in [
            (1_i64, "uniswap_v4", "0xf1", Some(1_i64)),
            (2_i64, "uniswap_v3", "0xf2", Some(1_i64)),
            (3_i64, "uniswap_v2", "0xf3", None),
        ] {
            conn.execute(
                "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
                 last_update_block_hash, cursor_origin, factory, deployer, discovered_from_genesis) \
                 VALUES (?1, 1, ?2, 1, 100, ?3, 'continuous', ?4, NULL, ?5)",
                rusqlite::params![id, name, test_hash(0x11), factory, claim],
            )
            .unwrap();
        }
        if with_frontier {
            conn.execute(
                "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, \
                 last_scanned_hash, origin) VALUES (1, 100, ?1, 'genesis')",
                rusqlite::params![test_hash(0x11)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, \
                 last_scanned_hash, origin) VALUES (3, 200, ?1, 'windowed')",
                rusqlite::params![test_hash(0x22)],
            )
            .unwrap();
        }
        for (id, exchange_id) in [(1_i64, 1_i64), (2_i64, 2_i64)] {
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, 1, 'uniswap_v2', 1, 2, ?3)",
                rusqlite::params![
                    id,
                    test_address(u8::try_from(10 + id).unwrap()),
                    exchange_id
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
                 VALUES (?1, 3000, 3000, 10000)",
                rusqlite::params![id],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) \
             VALUES (1, ?1, 1, 'uniswap_v4', NULL, 1)",
            rusqlite::params![test_address(30)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
             VALUES ('pool', 1, 1, 'discovered')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
             snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
             VALUES ('pool', 2, 2, 'ready', 100, ?1, 120, ?2)",
            rusqlite::params![test_hash(0x55), test_hash(0x66)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
             snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
             VALUES ('managed_pool', 1, 1, 'catching_up', 90, ?1, 110, ?2)",
            rusqlite::params![test_hash(0x33), test_hash(0x44)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_event_receipts (exchange_id, subject_kind, subject_id, \
             block_number, log_index) VALUES (1, 'pool', 1, 10, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_event_receipts (exchange_id, subject_kind, subject_id, \
             block_number, log_index) VALUES (1, 'managed_pool', 1, 11, 1)",
            [],
        )
        .unwrap();
        match ownership {
            Ownership::LegacyMarker => {
                conn.execute_batch(
                    "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\
                     INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
                )
                .unwrap();
            }
            Ownership::BareStamped23 => {
                conn.execute_batch(&format!(
                    "CREATE TABLE {RUST_STAMP_TABLE} (schema_version INTEGER NOT NULL);\
                     INSERT INTO {RUST_STAMP_TABLE} (schema_version) VALUES (23);"
                ))
                .unwrap();
            }
        }
    }

    #[expect(clippy::too_many_lines, clippy::type_complexity)]
    fn assert_target_conversion(path: &Path, with_frontier: bool) {
        let conn = Connection::open(path).unwrap();
        crate::migrate::validate_target_shape(&conn).unwrap_or_else(|error| {
            panic!("converted schema is not the v24 target: {error}");
        });
        assert!(!table_exists(&conn, "alembic_version").unwrap());
        assert!(!table_exists(&conn, "exchange_scan_frontiers").unwrap());
        let stamp: i64 = conn
            .query_row(
                &format!("SELECT schema_version FROM {RUST_STAMP_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, i64::from(RUST_SCHEMA_VERSION));
        let rows: Vec<(i64, i64, Option<i64>, Option<String>, Option<String>)> = conn
            .prepare(
                "SELECT exchange_id, covered_from_genesis, scanned_block, scanned_hash, \
                 scanned_origin FROM exchange_discovery_state ORDER BY exchange_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        if with_frontier {
            assert_eq!(
                rows,
                vec![
                    (
                        1,
                        1,
                        Some(100),
                        Some(test_hash(0x11)),
                        Some(String::from("genesis"))
                    ),
                    (2, 1, None, None, None),
                    (
                        3,
                        0,
                        Some(200),
                        Some(test_hash(0x22)),
                        Some(String::from("windowed"))
                    ),
                ]
            );
        } else {
            assert_eq!(
                rows,
                vec![(1, 1, None, None, None), (2, 1, None, None, None)],
                "absent frontier is treated as no frontier"
            );
        }
        let pending: String = conn
            .query_row(
                "SELECT state FROM pool_sync_cursors WHERE subject_kind='pool' AND subject_id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, "pending");
        let ready: (String, i64) = conn
            .query_row(
                "SELECT state, synced_through_block FROM pool_sync_cursors \
                 WHERE subject_kind='pool' AND subject_id=2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(ready, (String::from("ready"), 120));
        for (table, expected) in [
            ("erc20_tokens", 2_i64),
            ("exchanges", 3),
            ("pools", 2),
            ("pool_managers", 1),
            ("managed_pools", 1),
            ("pool_sync_cursors", 3),
            ("pool_sync_event_receipts", 2),
        ] {
            let actual: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(actual, expected, "row count for {table}");
        }
        let violations: Vec<(String, i64, String, i64)> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(violations.is_empty(), "FK violations: {violations:?}");
        let view_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM exchange_sync_status", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(view_rows, 3);
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        assert!(conn
            .execute(
                "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
                 VALUES ('pool', 99, 1, 'discovered')",
                [],
            )
            .is_err());
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute(
            "INSERT INTO pool_sync_event_receipts (exchange_id, subject_kind, subject_id, \
             block_number, log_index) VALUES (1, 'pool', 1, 12, 0)",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE pool_sync_cursors SET state='catching_up' \
             WHERE subject_kind='pool' AND subject_id=1",
            [],
        )
        .unwrap();
        tx.rollback().unwrap();
    }

    #[test]
    fn upgrade_already_current_verified_target_is_true_noop_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("current.db");
        create_new_database(&db_path).unwrap();
        let before = std::fs::read(&db_path).unwrap();
        assert_eq!(
            upgrade_database(&maintenance(&db_path)).unwrap(),
            UpgradeOutcome::AlreadyCurrent
        );
        assert_eq!(
            std::fs::read(&db_path).unwrap(),
            before,
            "verified current target upgrade writes nothing"
        );
    }

    #[test]
    fn upgrade_well_formed_v23_behind_migrates_to_v24() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v23.db");
        build_v23_fixture(&db_path, true, Ownership::BareStamped23);
        assert_eq!(
            upgrade_database(&maintenance(&db_path)).unwrap(),
            UpgradeOutcome::Migrated {
                from: 23,
                to: RUST_SCHEMA_VERSION,
            }
        );
        assert_target_conversion(&db_path, true);
    }

    #[test]
    fn upgrade_repairs_bare_stamped_v23_over_v22_shape_missing_frontier() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bare-stamped-v23.db");
        build_v23_fixture(&db_path, false, Ownership::BareStamped23);
        assert_eq!(
            upgrade_database(&maintenance(&db_path)).unwrap(),
            UpgradeOutcome::Migrated {
                from: 23,
                to: RUST_SCHEMA_VERSION,
            }
        );
        assert_target_conversion(&db_path, false);
    }

    #[test]
    fn upgrade_malformed_current_stamped_returns_shape_mismatch_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("malformed.db");
        create_new_database(&db_path).unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP VIEW exchange_sync_status;")
                .unwrap();
        }
        let before = std::fs::read(&db_path).unwrap();
        let err = upgrade_database(&maintenance(&db_path)).unwrap_err();
        assert!(
            matches!(err, DbError::SchemaShapeMismatch { .. }),
            "got {err:?}"
        );
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn convert_current_target_is_true_noop_without_writes_or_restamp() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("current.db");
        create_new_database(&db_path).unwrap();
        let before = std::fs::read(&db_path).unwrap();
        assert_eq!(
            convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap(),
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
        assert_eq!(
            std::fs::read(&db_path).unwrap(),
            before,
            "verified current target cutover must not re-stamp or write"
        );
    }

    #[test]
    fn convert_well_formed_v23_behind_returns_migration_required_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wellformed-v23.db");
        build_v23_fixture(&db_path, true, Ownership::BareStamped23);
        let before = std::fs::read(&db_path).unwrap();
        let err = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap_err();
        assert!(
            matches!(
                err,
                DbError::MigrationRequired {
                    current: 23,
                    required: RUST_SCHEMA_VERSION
                }
            ),
            "got {err:?}"
        );
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
        let conn = Connection::open(&db_path).unwrap();
        assert!(table_exists(&conn, "exchange_scan_frontiers").unwrap());
        let stamp: i64 = conn
            .query_row(
                &format!("SELECT schema_version FROM {RUST_STAMP_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, 23);
    }

    #[test]
    fn convert_legacy_v23_shape_transforms_target_and_stamps_last() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-v23.db");
        build_v23_fixture(&db_path, true, Ownership::LegacyMarker);
        assert_eq!(
            convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap(),
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
        assert_target_conversion(&db_path, true);
    }

    #[test]
    fn convert_bare_stamped_v23_v22_shape_repairs_to_target() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bare-stamped-v23.db");
        build_v23_fixture(&db_path, false, Ownership::BareStamped23);
        assert_eq!(
            convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap(),
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
        assert_target_conversion(&db_path, false);
    }

    #[test]
    fn convert_fresh_standalone_refuses_nothing_to_cut_over_without_restamp() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("empty.db");
        std::fs::write(&db_path, b"").unwrap();
        let err = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap_err();
        assert!(matches!(err, DbError::NothingToCutOver), "got {err:?}");
        assert_eq!(std::fs::metadata(&db_path).unwrap().len(), 0);
    }

    #[test]
    fn convert_malformed_current_stamped_returns_shape_mismatch_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("malformed-current.db");
        create_new_database(&db_path).unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TABLE exchange_discovery_state;")
                .unwrap();
        }
        let before = std::fs::read(&db_path).unwrap();
        let err = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap_err();
        assert!(
            matches!(err, DbError::SchemaShapeMismatch { .. }),
            "got {err:?}"
        );
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn convert_legacy_malformed_shape_returns_shape_mismatch_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("malformed-legacy.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\
                 INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');\
                 CREATE TABLE unrelated (x INTEGER);",
            )
            .unwrap();
        }
        let before = std::fs::read(&db_path).unwrap();
        let err = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap_err();
        assert!(
            matches!(err, DbError::SchemaShapeMismatch { .. }),
            "got {err:?}"
        );
        assert_eq!(std::fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn convert_failure_mid_transform_leaves_original_marker_and_schema_intact() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-failing-transform.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(crate::migrations::V1_BASELINE_DDL)
                .unwrap();
            conn.execute_batch(
                "DROP TABLE exchange_scan_frontiers;\
                 DROP TABLE pool_sync_cursors;\
                 CREATE TABLE pool_sync_cursors (\
                 subject_kind TEXT NOT NULL,\
                 subject_id INTEGER NOT NULL,\
                 exchange_id INTEGER NOT NULL,\
                 state TEXT NOT NULL,\
                 snapshot_block INTEGER,\
                 snapshot_hash VARCHAR(66),\
                 synced_through_block INTEGER,\
                 synced_through_hash VARCHAR(66),\
                 PRIMARY KEY (subject_kind, subject_id),\
                 FOREIGN KEY(exchange_id) REFERENCES exchanges (id)\
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, ?1)",
                rusqlite::params![test_address(1)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
                 factory, deployer, discovered_from_genesis) \
                 VALUES (1, 1, 'uniswap_v2', 1, 10, '0xf1', NULL, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v2', 1, 1, 1)",
                rusqlite::params![test_address(2)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
                 VALUES ('pool', 1, 1, 'bogus_state')",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\
                 INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
            )
            .unwrap();
        }
        let err = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap_err();
        assert!(
            matches!(err, DbError::SchemaShapeMismatch { .. }),
            "the raw transform must reject an invalid target shape: {err:?}"
        );
        let conn = Connection::open(&db_path).unwrap();
        assert!(table_exists(&conn, "alembic_version").unwrap());
        assert!(!table_exists(&conn, RUST_STAMP_TABLE).unwrap());
        assert!(!table_exists(&conn, "exchange_scan_frontiers").unwrap());
        let legacy_columns: Vec<String> = conn
            .prepare("PRAGMA table_info(exchanges)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(legacy_columns.iter().any(|c| c == "last_update_block"));
        let exchange_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM exchanges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(exchange_rows, 1);
        let state: String = conn
            .query_row("SELECT state FROM pool_sync_cursors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "bogus_state");
        let discovery: i64 = conn
            .query_row("SELECT COUNT(*) FROM exchange_discovery_state", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);
        assert_eq!(
            discovery, 0,
            "no partial discovery backfill survives rollback"
        );
    }

    #[test]
    fn convert_rust_owned_shape_repair_failure_keeps_stamp_and_schema_intact() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bare-stamped-failing.db");
        build_v23_fixture(&db_path, false, Ownership::BareStamped23);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys=OFF;\
                 DROP TABLE pool_sync_cursors;\
                 CREATE TABLE pool_sync_cursors (\
                 subject_kind TEXT NOT NULL,\
                 subject_id INTEGER NOT NULL,\
                 exchange_id INTEGER NOT NULL,\
                 state TEXT NOT NULL,\
                 snapshot_block INTEGER,\
                 snapshot_hash VARCHAR(66),\
                 synced_through_block INTEGER,\
                 synced_through_hash VARCHAR(66),\
                 PRIMARY KEY (subject_kind, subject_id),\
                 FOREIGN KEY(exchange_id) REFERENCES exchanges (id)\
                 );",
            )
            .unwrap();
        }
        let err = convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap_err();
        assert!(
            matches!(err, DbError::SchemaShapeMismatch { .. }),
            "got {err:?}"
        );
        let conn = Connection::open(&db_path).unwrap();
        let stamp: i64 = conn
            .query_row(
                &format!("SELECT schema_version FROM {RUST_STAMP_TABLE}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, 23, "failed repair leaves the original stamp");
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(exchanges)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(columns.iter().any(|c| c == "last_update_block"));
        let exchanges: i64 = conn
            .query_row("SELECT COUNT(*) FROM exchanges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(exchanges, 3);
        let discovery_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type='table' AND name='exchange_discovery_state'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(discovery_exists, 0);
    }

    #[test]
    fn convert_legacy_alembic_fixture_reaches_verified_target() {
        let dir = tempfile::tempdir().unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/alembic_revs/e0aaad8ad486.db");
        let db_path = dir.path().join("legacy-fixture.db");
        std::fs::copy(&src, &db_path).unwrap();
        let before = {
            let conn = Connection::open(&db_path).unwrap();
            assert_eq!(classify_schema(&conn).unwrap(), SchemaState::LegacyAlembic);
            let mut violations = crate::migrate::foreign_key_violations(&conn).unwrap();
            violations.sort();
            violations
        };
        assert_eq!(
            convert_alembic_to_rust_owned(&maintenance(&db_path)).unwrap(),
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
        let conn = Connection::open(&db_path).unwrap();
        crate::migrate::validate_target_shape(&conn).unwrap();
        assert!(!table_exists(&conn, "alembic_version").unwrap());
        let mut after = crate::migrate::foreign_key_violations(&conn).unwrap();
        after.sort();
        assert_eq!(
            after, before,
            "pre-existing legacy FK state is preserved without new violations"
        );
    }
}
