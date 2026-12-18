//! Integration tests for the `database` command arms.
//!
//! Fixture conventions mirror `degenbot-db`'s own tests: temp dirs, never committed
//! fixtures. States exercised: Rust-owned (fresh create), legacy-marker,
//! empty/fresh-standalone, and foreign — plus the updater run records
//! `clear-updater` acknowledges (intact, missing, and foreign fences; run-owned
//! and diagnostic origins).
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use degenbot_cli_core::{
    database_backup_path, run, ClearUpdaterOutcome, CliContext, CliError, Command, CommandOutcome,
    CommandReport, DatabaseCommand, DatabaseReport, DryRunKind, ExchangeCommand, ExitCode,
    PromptPlan, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::ops::{self, UpgradeOutcome};
use degenbot_db::schema::RUST_SCHEMA_VERSION;
use degenbot_db::sync::{
    DeclaredClear, DiagnosticWrite, FenceIdentity, Mode, PreviewGuard, ProjectionId,
    ProjectionWriterGuard, RecordOrigin, RecordedMode, RunOutcome, RunRecord, RunRegistry,
    RunStart, StartedRun, StatusUpdate, StopReason, SyncError, SyncField, TerminalDisposition,
};
use degenbot_db::{DbError, MaintenanceGuard, ParticipantGuard, SchemaState};
use tempfile::TempDir;

/// A recording `Prompter`: returns `answer` and captures every ask.
struct RecordingPrompter {
    answer: bool,
    calls: RefCell<Vec<(String, bool)>>,
}

impl RecordingPrompter {
    fn new(answer: bool) -> Self {
        Self {
            answer,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, bool)> {
        self.calls.borrow().clone()
    }
}

impl Prompter for RecordingPrompter {
    fn confirm(&self, message: &str, default: bool) -> bool {
        self.calls.borrow_mut().push((message.to_string(), default));
        self.answer
    }
}

fn env() -> MapEnv {
    MapEnv::new(BTreeMap::new())
}

/// A Rust-owned DB (fresh create stamps the Rust schema).
fn rust_owned(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    ops::create_new_database(&path).unwrap();
    path
}

/// A legacy `alembic_version`-marked DB (the convertible/healable state).
fn legacy(dir: &Path) -> PathBuf {
    let path = rust_owned(dir);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE _degenbot_db_schema_version;\n\
         CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
         INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
    )
    .unwrap();
    drop(conn);
    path
}

fn test_hash(byte: u8) -> String {
    let byte_hex = format!("{byte:02x}");
    format!("0x{}", byte_hex.repeat(32))
}

/// A well-formed v23-shaped Rust-owned DB stamped 23: the explicit upgrade's
/// migration input, and the state an ordinary open refuses. The v24-only
/// discovery state/view are absent and the legacy exchange columns/frontier/
/// discovered cursor state are present.
fn v23_shape(dir: &Path, with_frontier: bool) -> PathBuf {
    let path = rust_owned(dir);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    conn.execute_batch(
        "DROP VIEW exchange_sync_status;\
         DROP TABLE exchange_discovery_state;\
         DROP TABLE exchanges;\
         CREATE TABLE exchanges (\
         id INTEGER NOT NULL,\
         chain_id INTEGER NOT NULL,\
         name TEXT NOT NULL,\
         active BOOLEAN NOT NULL,\
         last_update_block INTEGER,\
         factory VARCHAR(42) NOT NULL,\
         deployer VARCHAR(42),\
         cursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous')),\
         last_update_block_hash VARCHAR(66) CHECK (last_update_block_hash IS NULL OR (substr(last_update_block_hash, 1, 2) = '0x' AND length(last_update_block_hash) = 66)),\
         discovered_from_genesis BOOLEAN CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis = 1),\
         PRIMARY KEY (id)\
         );\
         DROP TABLE pool_sync_cursors;\
         CREATE TABLE pool_sync_cursors (\
         subject_kind TEXT NOT NULL CHECK (subject_kind IN ('pool', 'managed_pool')),\
         subject_id INTEGER NOT NULL,\
         exchange_id INTEGER NOT NULL,\
         state TEXT NOT NULL CHECK (state IN ('discovered', 'snapshotting', 'catching_up', 'ready', 'resnapshot_required')),\
         snapshot_block INTEGER,\
         snapshot_hash VARCHAR(66),\
         synced_through_block INTEGER,\
         synced_through_hash VARCHAR(66),\
         PRIMARY KEY (subject_kind, subject_id),\
         FOREIGN KEY(exchange_id) REFERENCES exchanges (id),\
         CHECK ((snapshot_block IS NULL) = (snapshot_hash IS NULL)),\
         CHECK ((synced_through_block IS NULL) = (synced_through_hash IS NULL)),\
         CHECK (snapshot_block IS NULL OR snapshot_block >= 0),\
         CHECK (synced_through_block IS NULL OR synced_through_block >= 0),\
         CHECK (snapshot_hash IS NULL OR (substr(snapshot_hash, 1, 2) = '0x' AND length(snapshot_hash) = 66)),\
         CHECK (synced_through_hash IS NULL OR (substr(synced_through_hash, 1, 2) = '0x' AND length(synced_through_hash) = 66))\
         );\
         CREATE INDEX ix_pool_sync_cursors_exchange_state ON pool_sync_cursors (exchange_id, state, subject_kind, subject_id);\
         CREATE INDEX ix_pool_sync_cursors_exchange_coverage ON pool_sync_cursors (exchange_id, synced_through_block, subject_kind, subject_id);",
    )
    .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
         last_update_block_hash, cursor_origin, factory, deployer, discovered_from_genesis) \
         VALUES (1, 1, 'uniswap_v3', 1, 100, '{}', 'continuous', '0xf1', NULL, 1);",
        test_hash(0x11)
    ))
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
         VALUES ('pool', 1, 1, 'discovered')",
        [],
    )
    .unwrap();
    if with_frontier {
        conn.execute_batch(
            "CREATE TABLE exchange_scan_frontiers (\
             exchange_id INTEGER NOT NULL,\
             last_scanned_block INTEGER NOT NULL,\
             last_scanned_hash VARCHAR(66) NOT NULL,\
             origin TEXT NOT NULL CHECK (origin IN ('genesis', 'windowed')),\
             PRIMARY KEY (exchange_id),\
             FOREIGN KEY(exchange_id) REFERENCES exchanges (id),\
             CHECK (last_scanned_block >= 0),\
             CHECK (substr(last_scanned_hash, 1, 2) = '0x' AND length(last_scanned_hash) = 66)\
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, \
             last_scanned_hash, origin) VALUES (1, 100, ?1, 'genesis')",
            rusqlite::params![test_hash(0x22)],
        )
        .unwrap();
    }
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    conn.execute(
        "UPDATE _degenbot_db_schema_version SET schema_version = 23",
        [],
    )
    .unwrap();
    drop(conn);
    path
}

/// A Rust-owned DB stamped behind the running binary: the explicit upgrade's
/// migration input, and the state an ordinary open refuses.
fn stale_rust_owned(dir: &Path) -> PathBuf {
    v23_shape(dir, true)
}

/// A foreign `SQLite` file (tables, no legacy history).
fn foreign(dir: &Path) -> PathBuf {
    let path = dir.join("foreign.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE unrelated (x INTEGER);")
        .unwrap();
    drop(conn);
    path
}

/// An empty file (no tables, no legacy history).
fn empty(dir: &Path) -> PathBuf {
    let path = dir.join("empty.db");
    std::fs::write(&path, b"").unwrap();
    path
}

fn run_db(
    command: DatabaseCommand,
    path: &Path,
    prompter: &RecordingPrompter,
    env: &MapEnv,
) -> CommandOutcome {
    let ctx = CliContext::new(env).with_database(path.display().to_string());
    run(&Command::Database(command), &ctx, prompter)
}

fn inspect(path: &Path) -> SchemaState {
    ops::inspect_schema_state(path).unwrap()
}

#[test]
fn backup_writes_bak_without_prompting_when_absent() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(DatabaseCommand::Backup, &db, &prompter, &env());

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(prompter.calls().is_empty(), "no prompt when target absent");
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::BackedUp {
        source,
        backup,
        report: backup_report,
    }) = report
    else {
        panic!("expected BackedUp, got {report:?}");
    };
    assert_eq!(source, &db);
    assert_eq!(backup, &database_backup_path(&db));
    assert!(backup.exists());
    assert!(matches!(inspect(backup), SchemaState::RustOwned { .. }));
    assert!(backup_report.pages > 0);
    assert_eq!(backup_report.restarts, 0);
}

#[test]
fn backup_prompts_and_replaces_when_target_exists() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let backup = database_backup_path(&db);
    std::fs::write(&backup, b"not a database").unwrap();

    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(DatabaseCommand::Backup, &db, &prompter, &env());

    assert_eq!(outcome.exit_code, ExitCode::Success);
    let calls = prompter.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].0.contains("An existing backup was found at"),
        "ported prompt text, got {}",
        calls[0].0
    );
    assert!(!calls[0].1, "default is false");
    assert!(matches!(inspect(&backup), SchemaState::RustOwned { .. }));
}

#[test]
fn backup_declined_aborts_and_leaves_target_untouched() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let backup = database_backup_path(&db);
    std::fs::write(&backup, b"keep me").unwrap();

    let prompter = RecordingPrompter::new(false);
    let outcome = run_db(DatabaseCommand::Backup, &db, &prompter, &env());

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    assert_eq!(std::fs::read(&backup).unwrap(), b"keep me");
}

#[test]
fn reset_prompts_unless_force() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());

    let declined = RecordingPrompter::new(false);
    let outcome = run_db(
        DatabaseCommand::Reset { force: false },
        &db,
        &declined,
        &env(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    assert_eq!(declined.calls().len(), 1);
    assert!(db.exists(), "the DB survives a declined reset");

    let forced = RecordingPrompter::new(false);
    let outcome = run_db(DatabaseCommand::Reset { force: true }, &db, &forced, &env());
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(forced.calls().is_empty(), "--force never prompts");
    assert!(matches!(
        outcome.report(),
        Some(CommandReport::Database(DatabaseReport::Reset { .. }))
    ));
    assert!(matches!(inspect(&db), SchemaState::RustOwned { .. }));
}

#[test]
fn reset_creates_missing_parent_directories() {
    // The default DB state home (~/.local/state/degenbot/db/) does not exist
    // on a fresh install; reset must bootstrap the chain, not fail on the
    // open.
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("missing/nested/dir/degenbot.db");

    let outcome = run_db(
        DatabaseCommand::Reset { force: true },
        &db,
        &RecordingPrompter::new(false),
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(matches!(inspect(&db), SchemaState::RustOwned { .. }));
}

#[test]
fn compact_succeeds_without_prompting() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(DatabaseCommand::Compact, &db, &prompter, &env());

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(prompter.calls(), [] as [(std::string::String, bool); 0]);
    assert!(matches!(
        outcome.report(),
        Some(CommandReport::Database(DatabaseReport::Compacted { .. }))
    ));
}

#[test]
fn inspect_reports_state_without_writing() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let before = std::fs::read(&db).unwrap();
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(DatabaseCommand::Inspect, &db, &prompter, &env());

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(prompter.calls(), [] as [(std::string::String, bool); 0]);
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::Inspected { state, .. }) = report else {
        panic!("expected Inspected, got {report:?}");
    };
    assert_eq!(*state, SchemaState::LegacyAlembic);
    assert_eq!(
        std::fs::read(&db).unwrap(),
        before,
        "inspect writes nothing"
    );
    assert_eq!(
        report.render_lines(),
        vec!["Schema state: legacy_alembic.".to_string()]
    );
}

#[test]
fn cutover_converts_legacy_marker() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(prompter.calls(), [] as [(std::string::String, bool); 0]);
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::Cutover {
        outcome: result, ..
    }) = report
    else {
        panic!("expected Cutover, got {report:?}");
    };
    assert_eq!(*result, degenbot_cli_core::CutoverOutcome::Converted);
    assert!(matches!(inspect(&db), SchemaState::RustOwned { .. }));

    let again = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );
    let report = again.report().unwrap();
    let CommandReport::Database(DatabaseReport::Cutover {
        outcome: result, ..
    }) = report
    else {
        panic!("expected Cutover, got {report:?}");
    };
    assert_eq!(*result, degenbot_cli_core::CutoverOutcome::AlreadyRustOwned);
}

#[test]
fn cutover_prompts_unless_force_and_declining_aborts() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: false,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    let calls = prompter.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].0.contains("ONE-WAY"), "ported prompt text");
    assert_eq!(inspect(&db), SchemaState::LegacyAlembic);
}

#[test]
fn cutover_dry_run_reports_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let before = std::fs::read(&db).unwrap();
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: true,
            force: false,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success, "dry-run exits 0");
    assert!(prompter.calls().is_empty(), "dry-run never prompts");
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::DryRun { kind, state, .. }) = report else {
        panic!("expected DryRun, got {report:?}");
    };
    assert_eq!(*kind, DryRunKind::Cutover);
    assert_eq!(*state, SchemaState::LegacyAlembic);
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(report.render_lines()[0].contains("Would cutover from Alembic to Rust ownership"));
}

#[test]
fn cutover_on_foreign_refuses() {
    let dir = TempDir::new().unwrap();
    let db = foreign(dir.path());
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::DatabaseForeign)));
    assert_eq!(prompter.calls(), [] as [(std::string::String, bool); 0]);
    assert_eq!(inspect(&db), SchemaState::Unrecognized);
}

#[test]
fn cutover_on_empty_refuses_nothing_to_do() {
    let dir = TempDir::new().unwrap();
    let db = empty(dir.path());
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::DatabaseNothingToDo)
    ));
    assert_eq!(prompter.calls(), [] as [(std::string::String, bool); 0]);
}

#[test]
fn heal_rebuilds_legacy_marker_to_rust_owned() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Heal {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(prompter.calls(), [] as [(std::string::String, bool); 0]);
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::Healed { report, .. }) = report else {
        panic!("expected Healed, got {report:?}");
    };
    assert_eq!(report.old_state, SchemaState::LegacyAlembic);
    assert!(matches!(report.new_state, SchemaState::RustOwned { .. }));
    assert!(report.bak_path.exists(), "the old DB is preserved as .bak");
    assert!(matches!(inspect(&db), SchemaState::RustOwned { .. }));
}

#[test]
fn heal_accepts_legacy_but_refuses_foreign() {
    let dir = TempDir::new().unwrap();
    let legacy_db = legacy(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Heal {
            dry_run: false,
            force: true,
        },
        &legacy_db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success, "heal accepts legacy");
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::Healed { report, .. }) = report else {
        panic!("expected Healed, got {report:?}");
    };
    assert_eq!(report.old_state, SchemaState::LegacyAlembic);
    assert!(matches!(report.new_state, SchemaState::RustOwned { .. }));

    let foreign_db = foreign(dir.path());
    let outcome = run_db(
        DatabaseCommand::Heal {
            dry_run: false,
            force: true,
        },
        &foreign_db,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::DatabaseForeign)));
}

#[test]
fn heal_dry_run_reports_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let before = std::fs::read(&db).unwrap();
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Heal {
            dry_run: true,
            force: false,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(prompter.calls(), [] as [(std::string::String, bool); 0]);
    let report = outcome.report().unwrap();
    let CommandReport::Database(DatabaseReport::DryRun { kind, .. }) = report else {
        panic!("expected DryRun, got {report:?}");
    };
    assert_eq!(*kind, DryRunKind::Heal);
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(report.render_lines()[0].contains("Would heal"));
}

#[test]
fn heal_prompts_unless_force() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Heal {
            dry_run: false,
            force: false,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    let calls = prompter.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].0.contains("out-of-place"));
    assert_eq!(inspect(&db), SchemaState::LegacyAlembic);
}

fn assert_cli_cutover_repair_result(db: &Path, with_frontier: bool) {
    assert_eq!(
        inspect(db),
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );
    let conn = rusqlite::Connection::open(db).unwrap();
    for (kind, name) in [
        ("table", "alembic_version"),
        ("table", "exchange_scan_frontiers"),
        ("view", "exchange_sync_status"),
    ] {
        let found: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type=?1 AND name=?2",
                rusqlite::params![kind, name],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            found,
            i64::from(kind == "view"),
            "{kind} {name} presence after cutover"
        );
    }
    let exchange_columns: Vec<String> = conn
        .prepare("PRAGMA table_info(exchanges)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for legacy in [
        "last_update_block",
        "last_update_block_hash",
        "cursor_origin",
        "discovered_from_genesis",
    ] {
        assert!(!exchange_columns.iter().any(|c| c == legacy));
    }
    let discovery: (i64, i64, Option<i64>) = conn
        .query_row(
            "SELECT discovery_state_present, discovery_from_genesis, discovery_scanned_block \
             FROM exchange_sync_status WHERE exchange_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        discovery,
        if with_frontier {
            (1, 1, Some(100))
        } else {
            (1, 1, None)
        }
    );
    let state: String = conn
        .query_row(
            "SELECT state FROM pool_sync_cursors WHERE subject_kind='pool' AND subject_id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "pending");
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    let violations: Vec<(String, i64, String, i64)> = conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn cutover_well_formed_v23_behind_returns_migration_required_without_mutation() {
    let dir = TempDir::new().unwrap();
    let db = v23_shape(dir.path(), true);
    let before = std::fs::read(&db).unwrap();
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Unavailable);
    assert!(matches!(
        outcome.error(),
        Some(CliError::MigrationRequired {
            current: 23,
            required
        }) if *required == RUST_SCHEMA_VERSION
    ));
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
fn cutover_bare_stamped_v23_over_v22_shape_repairs_and_stamps_target() {
    let dir = TempDir::new().unwrap();
    let db = v23_shape(dir.path(), false);
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    {
        let CommandReport::Database(DatabaseReport::Cutover {
            outcome: result, ..
        }) = outcome.report().unwrap()
        else {
            panic!("expected Cutover, got {:?}", outcome.report());
        };
        assert_eq!(
            *result,
            degenbot_cli_core::CutoverOutcome::RepairedShape {
                from: 23,
                to: RUST_SCHEMA_VERSION,
            }
        );
    }
    assert!(
        outcome.report().unwrap().render_lines()[0].contains("Repaired"),
        "{:?}",
        outcome.report().unwrap().render_lines()
    );
    assert_cli_cutover_repair_result(&db, false);
}

#[test]
fn cutover_malformed_current_stamped_returns_shape_mismatch_without_mutation() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("DROP VIEW exchange_sync_status;")
            .unwrap();
    }
    let before = std::fs::read(&db).unwrap();
    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: true,
        },
        &db,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::Database(DbError::SchemaShapeMismatch { .. }))
    ));
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
#[expect(clippy::assert_is_empty)]
fn cutover_dry_run_refuses_well_formed_behind_and_malformed_without_writing() {
    let dir = TempDir::new().unwrap();
    let behind = v23_shape(dir.path(), true);
    let before = std::fs::read(&behind).unwrap();
    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: true,
            force: false,
        },
        &behind,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Unavailable);
    assert!(matches!(
        outcome.error(),
        Some(CliError::MigrationRequired { .. })
    ));
    assert!(prompter.calls().is_empty());
    assert_eq!(std::fs::read(&behind).unwrap(), before);

    let malformed = dir.path().join("malformed.db");
    ops::create_new_database(&malformed).unwrap();
    {
        let conn = rusqlite::Connection::open(&malformed).unwrap();
        conn.execute_batch("DROP TABLE exchange_discovery_state;")
            .unwrap();
    }
    let before = std::fs::read(&malformed).unwrap();
    let outcome = run_db(
        DatabaseCommand::Cutover {
            dry_run: true,
            force: false,
        },
        &malformed,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::Database(DbError::SchemaShapeMismatch { .. }))
    ));
    assert_eq!(std::fs::read(&malformed).unwrap(), before);
}

#[test]
fn upgrade_malformed_current_stamped_returns_shape_mismatch_without_mutation() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("DROP TABLE exchange_discovery_state;")
            .unwrap();
    }
    let before = std::fs::read(&db).unwrap();
    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::Upgrade { force: true },
        &db,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::Database(DbError::SchemaShapeMismatch { .. }))
    ));
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
fn upgrade_repairs_bare_stamped_v23_over_v22_shape_missing_frontier() {
    let dir = TempDir::new().unwrap();
    let db = v23_shape(dir.path(), false);
    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::Upgrade { force: true },
        &db,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(
        upgrade_outcome(&outcome),
        &UpgradeOutcome::Migrated {
            from: 23,
            to: RUST_SCHEMA_VERSION,
        }
    );
    assert_cli_cutover_repair_result(&db, false);
}

fn upgrade_outcome(outcome: &CommandOutcome) -> &UpgradeOutcome {
    let CommandReport::Database(DatabaseReport::Upgraded { outcome, .. }) =
        outcome.report().unwrap()
    else {
        panic!("expected Upgraded, got {:?}", outcome.report());
    };
    outcome
}

#[test]
fn upgrade_migrates_a_stale_rust_owned_db() {
    let dir = TempDir::new().unwrap();
    let db = stale_rust_owned(dir.path());
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Upgrade { force: true },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(prompter.calls().is_empty(), "--force skips the prompt");
    assert_eq!(
        upgrade_outcome(&outcome),
        &UpgradeOutcome::Migrated {
            from: 23,
            to: RUST_SCHEMA_VERSION,
        }
    );
    assert_eq!(
        inspect(&db),
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );
    let lines = outcome.report().unwrap().render_lines();
    assert!(lines[0].contains("schema 23 to"), "{lines:?}");
}

#[test]
fn upgrade_on_a_current_schema_is_a_noop() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Upgrade { force: true },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(upgrade_outcome(&outcome), &UpgradeOutcome::AlreadyCurrent);
    assert!(outcome.report().unwrap().render_lines()[0].contains("already at the current"));
}

#[test]
fn upgrade_on_an_empty_file_creates_the_current_schema() {
    let dir = TempDir::new().unwrap();
    let db = empty(dir.path());
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Upgrade { force: true },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(upgrade_outcome(&outcome), &UpgradeOutcome::CreatedFresh);
    assert_eq!(
        inspect(&db),
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );
}

#[test]
fn upgrade_heals_a_legacy_marker_db() {
    let dir = TempDir::new().unwrap();
    let db = legacy(dir.path());
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Upgrade { force: true },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(upgrade_outcome(&outcome), &UpgradeOutcome::HealedLegacy);
    assert!(matches!(inspect(&db), SchemaState::RustOwned { .. }));
}

#[test]
fn upgrade_refuses_a_foreign_file() {
    let dir = TempDir::new().unwrap();
    let db = foreign(dir.path());
    let prompter = RecordingPrompter::new(true);

    let outcome = run_db(
        DatabaseCommand::Upgrade { force: true },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::DatabaseForeign)));
}

#[test]
fn upgrade_prompts_unless_force() {
    let dir = TempDir::new().unwrap();
    let db = stale_rust_owned(dir.path());
    let prompter = RecordingPrompter::new(false);

    let outcome = run_db(
        DatabaseCommand::Upgrade { force: false },
        &db,
        &prompter,
        &env(),
    );

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    let calls = prompter.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].0.contains("upgrade"), "{calls:?}");
    assert_eq!(inspect(&db), SchemaState::RustOwned { schema_version: 23 });
}

#[test]
fn open_of_an_unmigrated_db_exits_unavailable_69() {
    let dir = TempDir::new().unwrap();
    let db = stale_rust_owned(dir.path());
    let prompter = RecordingPrompter::new(true);
    let e = env();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());

    let outcome = run(
        &Command::Exchange(ExchangeCommand::List { chain: None }),
        &ctx,
        &prompter,
    );

    assert_eq!(outcome.exit_code, ExitCode::Unavailable);
    assert_eq!(outcome.exit_code.code(), 69);
    assert!(
        matches!(
            outcome.error(),
            Some(CliError::MigrationRequired { current: 23, required })
                if *required == RUST_SCHEMA_VERSION
        ),
        "got {:?}",
        outcome.error()
    );
    let message = outcome.error().unwrap().message();
    assert!(message.contains("degenbot database upgrade"), "{message}");
    assert_eq!(inspect(&db), SchemaState::RustOwned { schema_version: 23 });
}

#[test]
fn boot_refused_maps_to_ex_config_78() {
    let err = CliError::BootRefused("cannot host the fleet".to_string());
    assert_eq!(ExitCode::from(&err), ExitCode::Config);
    assert_eq!(ExitCode::from(&err).code(), 78);
    assert_eq!(ExitCode::Success.code(), 0);
    assert_eq!(ExitCode::Failure.code(), 1);
}

#[test]
fn prompt_plan_matches_ported_policy() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let e = env();
    let ctx = CliContext::new(&e).with_database(db.display().to_string());

    assert_eq!(DatabaseCommand::Inspect.prompt_plan(&ctx), PromptPlan::None);
    assert_eq!(DatabaseCommand::Compact.prompt_plan(&ctx), PromptPlan::None);
    assert_eq!(
        DatabaseCommand::Reset { force: false }.prompt_plan(&ctx),
        PromptPlan::UnlessForce
    );
    assert_eq!(
        DatabaseCommand::Cutover {
            dry_run: false,
            force: false
        }
        .prompt_plan(&ctx),
        PromptPlan::UnlessForce
    );
    assert_eq!(
        DatabaseCommand::Heal {
            dry_run: false,
            force: false
        }
        .prompt_plan(&ctx),
        PromptPlan::UnlessForce
    );
    assert_eq!(
        DatabaseCommand::Backup.prompt_plan(&ctx),
        PromptPlan::OnCondition(false),
        "no existing target"
    );

    std::fs::write(database_backup_path(&db), b"x").unwrap();
    assert_eq!(
        DatabaseCommand::Backup.prompt_plan(&ctx),
        PromptPlan::OnCondition(true),
        "existing target flips the condition"
    );

    assert!(PromptPlan::UnlessForce.asks(false));
    assert!(!PromptPlan::UnlessForce.asks(true));
    assert!(!PromptPlan::None.asks(false));
    assert!(PromptPlan::OnCondition(true).asks(true));
}

/// The four layers, in order: an explicit `--database` outranks
/// `DEGENBOT_DB_PATH`, which outranks `database.path` in the operator file,
/// which outranks the state-home default.
#[test]
fn cli_context_resolves_explicit_env_file_and_default() {
    let file = std::env::temp_dir().join(format!(
        "degenbot-cli-core-database-arms-{}.toml",
        std::process::id()
    ));
    std::fs::write(&file, "[database]\npath = \"/file.db\"\n").unwrap();

    let mut map = BTreeMap::new();
    map.insert("DEGENBOT_DB_PATH".to_string(), "/tmp/env.db".to_string());
    map.insert("DEGENBOT_CONFIG".to_string(), file.display().to_string());
    let env_map = MapEnv::new(map);

    let ctx = CliContext::new(&env_map);
    assert_eq!(
        ctx.database_path().unwrap().value,
        PathBuf::from("/tmp/env.db"),
        "env beats the file layer"
    );
    let cli = CliContext::new(&env_map).with_database("/tmp/cli.db");
    assert_eq!(
        cli.database_path().unwrap().value,
        PathBuf::from("/tmp/cli.db"),
        "the explicit layer beats the env"
    );

    let file_env = MapEnv::new(BTreeMap::from([(
        "DEGENBOT_CONFIG".to_string(),
        file.display().to_string(),
    )]));
    assert_eq!(
        CliContext::new(&file_env).database_path().unwrap().value,
        PathBuf::from("/file.db"),
        "with no env export the file layer supplies the path"
    );
    let _ = std::fs::remove_file(&file);

    let empty_env = env();
    let default_ctx = CliContext::new(&empty_env);
    assert!(default_ctx
        .database_path()
        .unwrap()
        .value
        .ends_with(".local/state/degenbot/db/degenbot.db"));
}

#[test]
fn rust_owned_fixture_prompt_and_cutover_noop() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    assert!(matches!(inspect(&db), SchemaState::RustOwned { .. }));
}

// ---------------------------------------------------------------------------
// `database clear-updater` (ADR-112 D10): one guarded execution path, all three
// fence cases through `RunRegistry::acknowledge`.
// ---------------------------------------------------------------------------

const RUN_MS: i64 = 1_000;
const STOP_MS: i64 = 2_000;

fn market(db: &Path) -> ProjectionId {
    ProjectionId::aave_market(db, 1).unwrap()
}

fn run_start() -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms: RUN_MS,
    }
}

fn load_record(db: &Path) -> RunRecord {
    let conn = rusqlite::Connection::open(db).unwrap();
    let registry = RunRegistry::new(db).unwrap();
    registry
        .load(&conn, &market(db))
        .unwrap()
        .expect("a run record")
}

/// A stopped run record on `aave-market:1`, written by a real acquisition.
fn stopped_run(db: &Path, reason: StopReason) -> (StartedRun, RunRecord) {
    let mut conn = rusqlite::Connection::open(db).unwrap();
    let registry = RunRegistry::new(db).unwrap();
    let projection = market(db);
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    let started = registry.start(&mut conn, &guard, run_start()).unwrap();
    registry
        .stop(
            &mut conn,
            &started,
            RunOutcome {
                reason,
                last_error: None,
            },
            STOP_MS,
        )
        .unwrap();
    drop(guard);
    (started, load_record(db))
}

fn lock_identity(db: &Path) -> Option<FenceIdentity> {
    FenceIdentity::stat(&market(db).lock_path()).unwrap()
}

fn clear_updater(db: &Path, projection: &str, reason: Option<&str>) -> CommandOutcome {
    run_db(
        DatabaseCommand::ClearUpdater {
            projection: projection.to_string(),
            reason: reason.map(str::to_string),
        },
        db,
        &RecordingPrompter::new(false),
        &env(),
    )
}

fn cleared(outcome: &CommandOutcome) -> &ClearUpdaterOutcome {
    let CommandReport::Database(DatabaseReport::ClearedUpdater { outcome, .. }) =
        outcome.report().unwrap()
    else {
        panic!("expected ClearedUpdater, got {:?}", outcome.report());
    };
    outcome
}

fn sync_error(outcome: &CommandOutcome) -> &SyncError {
    match outcome.error() {
        Some(CliError::Sync(err)) => err,
        other => panic!("expected a sync refusal, got {other:?}"),
    }
}

/// The next acquisition is refused while the record's pinned acknowledgement
/// does not describe its current version.
fn assert_acquisition_refused(db: &Path) {
    let mut conn = rusqlite::Connection::open(db).unwrap();
    let registry = RunRegistry::new(db).unwrap();
    let projection = market(db);
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    assert!(
        matches!(
            registry.start(&mut conn, &guard, run_start()),
            Err(SyncError::ClearRequired { .. })
        ),
        "the record still requires its declared clear"
    );
}

fn assert_acquisition_admitted(db: &Path) {
    let mut conn = rusqlite::Connection::open(db).unwrap();
    let registry = RunRegistry::new(db).unwrap();
    let projection = market(db);
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    registry
        .start(&mut conn, &guard, run_start())
        .expect("the acknowledgement admits the next acquisition");
}

#[test]
fn clear_updater_acknowledges_an_intact_fence_record() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (started, record) = stopped_run(&db, StopReason::FinalizedUnsupported);
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    let intact = lock_identity(&db).expect("the acquisition created the fence");
    assert_eq!(record.fence, Some(intact));
    assert_acquisition_refused(&db);

    let outcome = clear_updater(&db, "aave-market:1", None);

    assert_eq!(outcome.exit_code, ExitCode::Success);
    let cleared = cleared(&outcome);
    assert_eq!(cleared.projection, "aave-market:1");
    assert_eq!(
        cleared.acknowledgement.record_version,
        record.record_version + 1
    );
    assert_eq!(
        cleared.acknowledgement.record_origin,
        RecordOrigin::RunOwned
    );
    assert_eq!(
        cleared.acknowledgement.predecessor_run_id,
        Some(started.run_id().get())
    );
    assert_eq!(
        cleared.acknowledgement.reason, "operator cleared the updater record",
        "the console supplies the operator-visible default reason"
    );
    assert_eq!(
        cleared.fence, intact,
        "an intact fence is acknowledged, never replaced"
    );
    assert_eq!(
        lock_identity(&db),
        Some(intact),
        "the clear leaves the lock file's identity alone"
    );

    let stored = load_record(&db);
    assert_eq!(
        stored.record_version,
        cleared.acknowledgement.record_version
    );
    assert_eq!(
        stored.clear_ack.as_ref().map(|ack| ack.record_version),
        Some(stored.record_version),
        "the stored acknowledgement pins the version it produced"
    );
    assert!(stored.clear_satisfied());

    let lines = outcome.report().unwrap().render_lines();
    assert_eq!(
        lines[0],
        format!("Cleared aave-market:1 on {}.", db.display())
    );
    assert!(
        lines[1].contains("acknowledged record version"),
        "{lines:?}"
    );
    assert!(lines[1].contains("run_owned record"), "{lines:?}");
    assert!(lines[1].contains(&format!("runid-{:016x}", started.run_id().get())));
    assert!(lines[1].contains("fence device"), "{lines:?}");
    assert!(lines[1].contains(&intact.device.to_string()), "{lines:?}");
    assert!(lines[1].contains(&intact.inode.to_string()), "{lines:?}");
    assert_eq!(lines[2], "  reason: operator cleared the updater record");

    assert_acquisition_admitted(&db);
}

#[test]
fn clear_updater_recreates_a_missing_fence_after_the_failure_is_acknowledged() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (_, record) = stopped_run(&db, StopReason::ObservationUnavailable);
    assert!(record.fence.is_some(), "the run recorded its fence");
    let lock_path = market(&db).lock_path();
    std::fs::remove_file(&lock_path).unwrap();
    assert_eq!(lock_identity(&db), None, "the fence is gone");

    assert_acquisition_refused(&db);
    assert!(
        lock_identity(&db).is_some(),
        "the refused acquisition re-created the file and still refused"
    );

    std::fs::remove_file(&lock_path).unwrap();
    assert_eq!(lock_identity(&db), None);

    let outcome = clear_updater(&db, "aave-market:1", Some("stopped the old process"));

    assert_eq!(outcome.exit_code, ExitCode::Success);
    let recreated = lock_identity(&db).expect("the clear re-created the fence");
    let cleared = cleared(&outcome);
    assert_eq!(cleared.fence, recreated);
    assert_eq!(
        cleared.acknowledgement.reason, "stopped the old process",
        "the operator's reason is carried into the acknowledgement"
    );
    assert_eq!(load_record(&db).fence, Some(recreated));
    assert_acquisition_admitted(&db);
}

#[test]
fn clear_updater_records_a_foreign_inode_without_replacing_the_file() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (_, record) = stopped_run(&db, StopReason::InternalFailure);
    let recorded = record.fence.expect("the run recorded its fence");
    let lock_path = market(&db).lock_path();
    // The old inode stays allocated while the replacement is created, so the two
    // fences are provably different files rather than a possibly-reused number.
    let held = std::fs::File::open(&lock_path).unwrap();
    std::fs::remove_file(&lock_path).unwrap();
    std::fs::write(&lock_path, b"").unwrap();
    drop(held);
    let foreign = lock_identity(&db).expect("a foreign fence");
    assert_ne!(foreign, recorded);

    let outcome = clear_updater(&db, "aave-market:1", None);

    assert_eq!(outcome.exit_code, ExitCode::Success);
    let cleared = cleared(&outcome);
    assert_eq!(cleared.fence, foreign);
    assert_eq!(
        lock_identity(&db),
        Some(foreign),
        "the clear re-records the current identity instead of replacing the file again"
    );
    assert_eq!(load_record(&db).fence, Some(foreign));
    assert_acquisition_admitted(&db);
}

#[test]
fn clear_updater_acknowledges_a_diagnostic_record() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (started, clean) = stopped_run(&db, StopReason::TargetComplete);
    assert_eq!(clean.disposition, TerminalDisposition::Clean);

    let projection = market(&db);
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let diagnostic = registry
        .record_diagnostic(
            &mut conn,
            &preview,
            DiagnosticWrite {
                projection: projection.clone(),
                expected_version: Some(clean.record_version),
                reason: StopReason::FinalizedUnsupported,
                target_spec: "finalized".to_string(),
                family: "aave".to_string(),
                last_error: Some("the provider cannot answer finalized".to_string()),
                now_ms: STOP_MS + 1_000,
            },
        )
        .unwrap();
    drop(preview);
    assert_eq!(diagnostic.origin, RecordOrigin::Diagnostic);
    assert_eq!(
        diagnostic.disposition,
        TerminalDisposition::InterventionRequired
    );

    let outcome = clear_updater(&db, "aave-market:1", None);

    assert_eq!(outcome.exit_code, ExitCode::Success);
    let cleared = cleared(&outcome);
    assert_eq!(
        cleared.acknowledgement.record_origin,
        RecordOrigin::Diagnostic
    );
    assert_eq!(
        cleared.acknowledgement.predecessor_run_id,
        Some(started.run_id().get()),
        "a diagnostic acknowledgement names the run it inherited"
    );
    assert_eq!(
        cleared.acknowledgement.record_version,
        diagnostic.record_version + 1
    );
    let lines = outcome.report().unwrap().render_lines();
    assert!(lines[1].contains("diagnostic record"), "{lines:?}");
    assert_acquisition_admitted(&db);
}

#[test]
fn clear_updater_refuses_a_record_that_needs_no_clear() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (_, clean) = stopped_run(&db, StopReason::TargetComplete);

    let outcome = clear_updater(&db, "aave-market:1", None);

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        sync_error(&outcome),
        SyncError::NothingToClear {
            disposition: TerminalDisposition::Clean,
            ..
        }
    ));
    assert!(
        outcome
            .error()
            .unwrap()
            .message()
            .contains("no pending intervention"),
        "{:?}",
        outcome.error()
    );
    assert_eq!(load_record(&db), clean, "a refused clear writes nothing");
}

#[test]
fn clear_updater_refuses_an_aave_reset_record() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (_, record) = stopped_run(&db, StopReason::ResetRequired);
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );

    let outcome = clear_updater(&db, "aave-market:1", None);

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        sync_error(&outcome),
        SyncError::ClearMismatch {
            declared: DeclaredClear::ClearUpdater,
            expected: DeclaredClear::AaveReset,
            ..
        }
    ));
    assert!(
        outcome.error().unwrap().message().contains("aave reset"),
        "{:?}",
        outcome.error()
    );
    assert_eq!(load_record(&db), record, "a refused clear writes nothing");
}

#[test]
fn clear_updater_refuses_a_projection_without_a_record() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());

    for key in ["aave-market:1", "pool-exchange:8453:7"] {
        let outcome = clear_updater(&db, key, None);
        assert_eq!(outcome.exit_code, ExitCode::Failure);
        assert!(
            matches!(sync_error(&outcome), SyncError::RecordMissing { projection } if projection == key),
            "{:?}",
            outcome.error()
        );
    }
}

#[test]
fn clear_updater_refuses_a_malformed_projection_key() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());

    let outcome = clear_updater(&db, "degenbot.db", None);

    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::InvalidArgument(_))
    ));
    let message = outcome.error().unwrap().message();
    assert!(message.contains("aave-market:<id>"), "{message}");
    assert!(
        message.contains("pool-exchange:<chain>:<exchange>"),
        "{message}"
    );
}

#[test]
fn a_live_maintenance_holder_or_participant_refuses_the_clear() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (_, record) = stopped_run(&db, StopReason::FinalizedUnsupported);

    let held = MaintenanceGuard::acquire(&db).unwrap();
    let outcome = clear_updater(&db, "aave-market:1", None);
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(
            outcome.error(),
            Some(CliError::Database(DbError::MaintenanceHeld { .. }))
        ),
        "{:?}",
        outcome.error()
    );
    drop(held);

    let participant = ParticipantGuard::acquire(&db).unwrap();
    let outcome = clear_updater(&db, "aave-market:1", None);
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(
        matches!(
            outcome.error(),
            Some(CliError::Database(DbError::MaintenanceHeld { .. }))
        ),
        "{:?}",
        outcome.error()
    );
    drop(participant);
    assert_eq!(load_record(&db), record, "a refused clear writes nothing");

    let outcome = clear_updater(&db, "aave-market:1", None);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_acquisition_admitted(&db);
}

#[test]
fn a_record_write_after_the_clear_requires_the_clear_again() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let (started, _) = stopped_run(&db, StopReason::FinalizedUnsupported);

    let outcome = clear_updater(&db, "aave-market:1", None);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let cleared_version = cleared(&outcome).acknowledgement.record_version;

    let projection = market(&db);
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let rewritten = registry
        .record_status(&mut conn, &started, StatusUpdate::default(), STOP_MS + 1)
        .unwrap();
    assert_eq!(rewritten[0].record_version, cleared_version + 1);
    assert!(rewritten[0].clear_ack.is_none());
    assert!(
        !rewritten[0].clear_satisfied(),
        "a later record write invalidates the acknowledgement"
    );

    assert_acquisition_refused(&db);

    let again = clear_updater(&db, "aave-market:1", None);
    assert_eq!(again.exit_code, ExitCode::Success);
    assert_eq!(
        cleared(&again).acknowledgement.record_version,
        rewritten[0].record_version + 1,
        "the repeat clear acknowledges the version the record write produced"
    );

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let successor = registry.start(&mut conn, &guard, run_start()).unwrap();
    assert_ne!(successor.run_id(), started.run_id());
    assert!(
        matches!(
            registry.record_status(&mut conn, &started, StatusUpdate::default(), STOP_MS + 2),
            Err(SyncError::StaleWriter { .. })
        ),
        "an old epoch cannot write after the clear and the successor run"
    );
}

/// A registered Aave market row: a projection `database status` reports even
/// before any run has touched it.
fn registered_market(db: &Path, market_id: i64, name: &str, active: bool) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, 1, ?2, ?3)",
            rusqlite::params![market_id, name, active],
        )
        .unwrap();
}

fn market_projection(db: &Path, market_id: i64) -> ProjectionId {
    ProjectionId::aave_market(db, market_id).unwrap()
}

fn market_record(db: &Path, market_id: i64) -> RunRecord {
    let conn = rusqlite::Connection::open(db).unwrap();
    RunRegistry::new(db)
        .unwrap()
        .load(&conn, &market_projection(db, market_id))
        .unwrap()
        .expect("a stored run record")
}

/// A started-then-stopped run on `market_id`, with the fence released.
fn market_run(db: &Path, market_id: i64, reason: StopReason) -> (StartedRun, RunRecord) {
    let projection = market_projection(db, market_id);
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    let mut conn = rusqlite::Connection::open(db).unwrap();
    let registry = RunRegistry::new(db).unwrap();
    let started = registry.start(&mut conn, &guard, run_start()).unwrap();
    registry
        .stop(
            &mut conn,
            &started,
            RunOutcome {
                reason,
                last_error: None,
            },
            STOP_MS,
        )
        .unwrap();
    drop(guard);
    (started, market_record(db, market_id))
}

/// A registry row the legacy backfill mode wrote — the state a pre-cutover
/// restore carries. Only a historical rendering renders it; no run advances
/// under it until an operator clears it.
fn seed_pre_cutover_record(db: &Path, projection_key: &str, cursor: i64) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
             writer_epoch, process_id, mode, lifecycle, stop_reason, cursor, cursor_origin, \
             disposition, record_origin, record_version) \
             VALUES (?1, ?2, 7, 1, 4242, 'backfill', 'stopped', 'target_complete', ?3, \
             'forward', 'clean', 'run_owned', 3)",
            rusqlite::params![projection_key, db.display().to_string(), cursor],
        )
        .unwrap();
}

/// A registered pool exchange row: the pool family's `exchanges` identity.
fn registered_exchange(db: &Path, chain_id: i64, exchange_id: i64, name: &str) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (?1, ?2, ?3, 1, '0x1F98431c8aD98523631AE4a59f267346ea31F984')",
            rusqlite::params![exchange_id, chain_id, name],
        )
        .unwrap();
}

/// A started-then-stopped run on one pool exchange's projection.
fn exchange_run(db: &Path, chain_id: i64, exchange_id: i64, reason: StopReason) -> RunRecord {
    let projection = ProjectionId::pool_exchange(db, chain_id, exchange_id).unwrap();
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    let mut conn = rusqlite::Connection::open(db).unwrap();
    let registry = RunRegistry::new(db).unwrap();
    let started = registry.start(&mut conn, &guard, run_start()).unwrap();
    let stopped = registry
        .stop(
            &mut conn,
            &started,
            RunOutcome {
                reason,
                last_error: None,
            },
            STOP_MS,
        )
        .unwrap();
    drop(guard);
    stopped[0].clone()
}

fn status(db: &Path) -> CommandOutcome {
    run_db(
        DatabaseCommand::Status { json: false },
        db,
        &RecordingPrompter::new(false),
        &env(),
    )
}

fn status_json(db: &Path) -> CommandOutcome {
    run_db(
        DatabaseCommand::Status { json: true },
        db,
        &RecordingPrompter::new(false),
        &env(),
    )
}

fn status_lines(outcome: &CommandOutcome) -> Vec<String> {
    outcome.report().unwrap().render_lines()
}

fn line_starting_with<'a>(lines: &'a [String], prefix: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.starts_with(prefix))
        .map_or_else(
            || panic!("{prefix:?} missing from {lines:?}"),
            std::string::String::as_str,
        )
}

const READ_ONLY_NOTICE: &str = "Read-only: projection rows, registry records, and fence \
                                probes only; no chain observation, no maintenance hold.";

#[test]
fn status_reports_no_records_on_a_database_with_no_projections() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());

    let outcome = status(&db);

    assert_eq!(outcome.exit_code, ExitCode::Success);
    let lines = status_lines(&outcome);
    assert!(
        lines[0].starts_with(&format!(
            "Updater status for {}: 0 projection(s), 0 with a run record; snapshot at ",
            db.display()
        )),
        "{lines:?}"
    );
    assert!(lines[0].ends_with(" ms."), "{lines:?}");
    assert_eq!(lines[1], "No updater run records.");
    assert_eq!(lines[2], READ_ONLY_NOTICE);
    assert_eq!(lines.len(), 3, "nothing is invented for an empty database");
}

#[test]
fn status_renders_a_registered_projection_without_a_run() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);

    let outcome = status(&db);

    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert_eq!(
        status_lines(&outcome)[1..6],
        [
            "aave-market:1 (MockAave, chain 1, active)".to_string(),
            "  cursor: origin unknown, block none, hash none".to_string(),
            "  continuous eligibility: not_evaluated (no continuous evaluation recorded)"
                .to_string(),
            "  record: none".to_string(),
            "  health: not applicable (no run record)".to_string(),
        ],
        "a registered projection with no record reports its row and no health"
    );
    assert_eq!(status_lines(&outcome)[6], "No updater run records.");
}

#[test]
fn status_renders_every_disposition_class_and_exits_the_worst() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    for market_id in 1..=4 {
        registered_market(&db, market_id, "MockAave", true);
    }
    let cases = [
        (1, StopReason::TargetComplete),
        (2, StopReason::ObservationExhausted),
        (3, StopReason::TargetAboveAllowedCeiling),
        (4, StopReason::ResetRequired),
    ];
    for (market_id, reason) in cases {
        market_run(&db, market_id, reason);
    }

    let outcome = status(&db);

    assert_eq!(
        outcome.exit_code.code(),
        69,
        "the most severe outstanding disposition is the console's exit code"
    );
    let lines = status_lines(&outcome);
    for (market_id, reason) in cases {
        let record = market_record(&db, market_id);
        let expected = format!(
            "  record: lifecycle {}, disposition {}, stop reason {}, version {}, origin {}, \
             mode continuous",
            record.lifecycle.as_str(),
            record.disposition.as_str(),
            reason.as_str(),
            record.record_version,
            record.origin.as_str()
        );
        assert!(
            lines.iter().any(|line| line == &expected),
            "missing {expected:?} in {lines:?}"
        );
    }
    assert_eq!(
        lines.last().unwrap(),
        READ_ONLY_NOTICE,
        "the read-only contract closes every report"
    );
}

#[test]
fn status_exits_each_disposition_class() {
    for (reason, expected) in [
        (StopReason::TargetComplete, 0),
        (StopReason::ObservationExhausted, 75),
        (StopReason::TargetAboveAllowedCeiling, 64),
        (StopReason::ResetRequired, 69),
    ] {
        let dir = TempDir::new().unwrap();
        let db = rust_owned(dir.path());
        registered_market(&db, 1, "MockAave", true);
        market_run(&db, 1, reason);
        assert_eq!(
            status(&db).exit_code.code(),
            expected,
            "{reason} must exit {expected}"
        );
    }
}

#[test]
fn status_renders_continuous_eligibility_with_its_observation() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    for market_id in 1..=3 {
        registered_market(&db, market_id, "MockAave", true);
    }
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE aave_v3_markets SET cursor_origin = 'continuous', continuous_eligibility = \
         'eligible', continuous_observed_finalized = 1190, continuous_observed_at_ms = 900 \
         WHERE id = 1",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE aave_v3_markets SET cursor_origin = 'forward', continuous_eligibility = \
         'continuous_reset_required', continuous_observed_finalized = 1280, \
         continuous_observed_at_ms = 950 WHERE id = 2",
        [],
    )
    .unwrap();
    drop(conn);

    let lines = status_lines(&status(&db));

    assert_eq!(
        line_starting_with(&lines[1..], "  continuous eligibility: "),
        "  continuous eligibility: eligible (observed finalized 1190 at 900 ms)"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("  continuous eligibility: "))
            .map(std::string::String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "  continuous eligibility: eligible (observed finalized 1190 at 900 ms)",
            "  continuous eligibility: continuous_reset_required (observed finalized 1280 at \
             950 ms)",
            "  continuous eligibility: not_evaluated (no continuous evaluation recorded)",
        ],
        "a market no evaluation has touched is never rendered eligible"
    );
}

#[test]
fn status_never_renders_unavailable_evidence_as_eligible() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE aave_v3_markets SET cursor_origin = 'forward', continuous_eligibility = \
             'eligible', continuous_observed_finalized = NULL, continuous_observed_at_ms = NULL \
             WHERE id = 1",
            [],
        )
        .unwrap();

    let lines = status_lines(&status(&db));

    assert_eq!(
        line_starting_with(&lines, "  continuous eligibility: "),
        "  continuous eligibility: unavailable (the stored claim records no finalized \
         observation, so it proves nothing)",
        "a stored claim without its observation is never rendered eligible"
    );
}

#[test]
fn status_renders_a_refused_request_and_the_pending_action() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    market_run(&db, 1, StopReason::TargetAboveAllowedCeiling);

    let lines = status_lines(&status(&db));

    assert_eq!(
        line_starting_with(&lines, "  refused request: "),
        "  refused request: target \"finalized\", family \"aave\""
    );
    assert_eq!(
        line_starting_with(&lines, "  pending action: "),
        "  pending action: target"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("  declared clear: ")),
        "an operator action owes no administrative clear: {lines:?}"
    );
}

#[test]
fn status_names_each_family_s_own_reset_door() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    registered_exchange(&db, 1, 7, "uniswap_v3");
    market_run(&db, 1, StopReason::ResetRequired);
    let pool = exchange_run(&db, 1, 7, StopReason::ResetRequired);
    assert_eq!(pool.disposition, TerminalDisposition::InterventionRequired);

    let lines = status_lines(&status(&db));

    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("  declared clear: "))
            .map(std::string::String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "  declared clear: aave reset (degenbot aave reset)",
            "  declared clear: pool reset (degenbot pool reset)",
        ],
        "each family names its own reset door"
    );
}

#[test]
fn status_renders_a_mode_pending_action() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    market_run(&db, 1, StopReason::ModeMismatch);

    let lines = status_lines(&status(&db));

    assert_eq!(
        line_starting_with(&lines, "  pending action: "),
        "  pending action: mode"
    );
}

#[test]
fn status_renders_declared_clears_and_their_acknowledgements() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    registered_market(&db, 2, "MockAave", true);
    market_run(&db, 1, StopReason::ResetRequired);
    market_run(&db, 2, StopReason::FinalizedUnsupported);

    let lines = status_lines(&status(&db));

    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("  declared clear: "))
            .map(std::string::String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "  declared clear: aave reset (degenbot aave reset)",
            "  declared clear: clear-updater (degenbot database clear-updater --projection \
             aave-market:2)",
        ]
    );
    assert!(
        !lines.iter().any(|line| line.starts_with("  clear ack: ")),
        "a record nobody acknowledged carries no acknowledgement: {lines:?}"
    );

    let cleared_outcome = clear_updater(&db, "aave-market:2", None);
    assert_eq!(cleared_outcome.exit_code, ExitCode::Success);
    let cleared_version = cleared(&cleared_outcome).acknowledgement.record_version;
    let after = status(&db);
    let lines = status_lines(&after);
    let ack = line_starting_with(&lines, "  clear ack: ");
    assert!(
        ack.starts_with(&format!("  clear ack: version {cleared_version} at ")),
        "{ack}"
    );
    assert!(
        ack.ends_with(" ms, reason operator cleared the updater record (satisfied)"),
        "{ack}"
    );
    assert_eq!(
        after.exit_code.code(),
        69,
        "market 1's uncleared reset still owes an intervention"
    );
}

#[test]
fn a_cleared_record_alone_no_longer_exits_intervention() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    market_run(&db, 1, StopReason::FinalizedUnsupported);
    assert_eq!(status(&db).exit_code.code(), 69);

    let cleared = clear_updater(&db, "aave-market:1", None);
    assert_eq!(cleared.exit_code, ExitCode::Success);

    let after = status(&db);
    assert_eq!(
        after.exit_code,
        ExitCode::Success,
        "a cleared record admits the next acquisition, so it blocks nothing"
    );
    let lines = status_lines(&after);
    assert_eq!(
        line_starting_with(&lines, "Most severe outstanding disposition: "),
        "Most severe outstanding disposition: clean (1 record(s))."
    );
    assert!(
        line_starting_with(&lines, "  record: ").contains("disposition intervention_required"),
        "the record's own outcome is still reported"
    );
}

#[test]
fn status_renders_missing_and_replaced_fence_health() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    registered_market(&db, 2, "MockAave", true);

    let first = market_projection(&db, 1);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&first)).unwrap();
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .start(&mut conn, &guard, run_start())
        .unwrap();
    drop(guard);
    std::fs::remove_file(first.lock_path()).unwrap();

    let second = market_projection(&db, 2);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&second)).unwrap();
    let started = RunRegistry::new(&db)
        .unwrap()
        .start(&mut conn, &guard, run_start())
        .unwrap();
    std::fs::remove_file(second.lock_path()).unwrap();
    FenceIdentity::capture(&second.lock_path()).unwrap();
    drop(guard);

    let lines = status_lines(&status(&db));

    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("  health: "))
            .map(std::string::String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "  health: compromised (no fence file exists while the record says the run is \
             active)",
            "  health: compromised (the fence file is not the identity the record captured)",
        ],
        "an active record whose fence is gone or replaced is compromised"
    );
    assert!(
        started.run_id().get() > 0,
        "the second scope really started a run"
    );
}

#[test]
fn status_renders_stale_and_live_health() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    registered_market(&db, 2, "MockAave", true);

    let stale = market_projection(&db, 1);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&stale)).unwrap();
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .start(&mut conn, &guard, run_start())
        .unwrap();
    drop(guard);

    let live = market_projection(&db, 2);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&live)).unwrap();
    let started = RunRegistry::new(&db)
        .unwrap()
        .start(&mut conn, &guard, run_start())
        .unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .heartbeat(
            &mut conn,
            &started,
            i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX),
        )
        .unwrap();

    let lines = status_lines(&status(&db));

    let healths: Vec<&str> = lines
        .iter()
        .filter(|line| line.starts_with("  health: "))
        .map(std::string::String::as_str)
        .collect();
    assert_eq!(
        healths[0],
        "  health: stale (the fence is free under an active record)"
    );
    assert_eq!(
        healths[1], "  health: unknown (no cursor mirror or chain observation to judge liveness)",
        "{healths:?}"
    );
    drop(guard);
}

#[test]
fn status_takes_no_maintenance_hold_and_needs_no_rpc() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    market_run(&db, 1, StopReason::TargetComplete);

    let participant = ParticipantGuard::acquire(&db).unwrap();
    let outcome = status(&db);
    drop(participant);

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "an empty environment supplies no endpoint, and the read needs none"
    );
    let _maintenance =
        MaintenanceGuard::acquire(&db).expect("the status read left no maintenance hold behind");
}

#[test]
fn status_refuses_an_unmigrated_database_with_ex_unavailable() {
    let dir = TempDir::new().unwrap();
    let db = stale_rust_owned(dir.path());

    let outcome = status(&db);

    assert_eq!(outcome.exit_code.code(), 69);
    assert!(
        matches!(outcome.error(), Some(CliError::MigrationRequired { .. })),
        "an ordinary read refuses a schema behind the binary: {:?}",
        outcome.error()
    );
}

#[test]
fn status_refuses_a_foreign_file() {
    let dir = TempDir::new().unwrap();
    let db = foreign(dir.path());

    let outcome = status(&db);

    assert!(
        matches!(outcome.error(), Some(CliError::DatabaseForeign)),
        "a foreign SQLite file is refused, never adopted: {:?}",
        outcome.error()
    );
}

#[test]
fn status_renders_a_pre_cutover_registry_row() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    seed_pre_cutover_record(&db, "aave-market:1", 26_544_623);

    let outcome = status(&db);

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "one historical row never refuses the cross-family snapshot: {:?}",
        outcome.error()
    );
    let lines = status_lines(&outcome);
    assert!(
        lines[0].contains("1 with a run record"),
        "the historical record is counted: {lines:?}"
    );
    assert_eq!(
        line_starting_with(&lines, "  record: "),
        "  record: lifecycle stopped, disposition clean, stop reason target_complete, version \
         3, origin run_owned, mode backfill (historical)",
        "the row renders the mode it stores"
    );
}

#[test]
fn clear_updater_acknowledges_a_pre_cutover_record() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    seed_pre_cutover_record(&db, "aave-market:1", 26_544_623);

    let mut conn = rusqlite::Connection::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let refused = registry.start(&mut conn, &guard, run_start()).unwrap_err();
    drop(guard);
    assert!(
        matches!(&refused, SyncError::Unknown { field, .. } if *field == SyncField::Mode),
        "a run still refuses the record it cannot advance under, got {refused}"
    );

    let outcome = clear_updater(&db, "aave-market:1", Some("cleared the pre-cutover record"));

    assert_eq!(outcome.exit_code, ExitCode::Success);
    let cleared = cleared(&outcome);
    assert_eq!(cleared.projection, "aave-market:1");
    assert_eq!(
        cleared.acknowledgement.record_version, 4,
        "the acknowledgement pins the version the clear produced"
    );
    assert_eq!(
        cleared.acknowledgement.reason,
        "cleared the pre-cutover record"
    );
    assert_eq!(
        market_record(&db, 1)
            .mode
            .as_ref()
            .map(RecordedMode::as_str),
        Some("backfill"),
        "the clear acknowledges the dead record; it never rewrites its mode"
    );
    assert_acquisition_admitted(&db);
}

fn status_seed_discovery(
    db: &Path,
    exchange_id: i64,
    from_genesis: bool,
    scanned: Option<(i64, &str)>,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let hash = format!("0x{}", "aa".repeat(32));
    match scanned {
        Some((block, origin)) => conn
            .execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![exchange_id, i64::from(from_genesis), block, hash, origin],
            )
            .unwrap(),
        None => conn
            .execute(
                "INSERT INTO exchange_discovery_state \
                 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
                 VALUES (?1, ?2, NULL, NULL, NULL)",
                rusqlite::params![exchange_id, i64::from(from_genesis)],
            )
            .unwrap(),
    };
}

fn status_seed_pool(db: &Path, exchange_id: i64, chain_id: i64, pool_id: i64) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
         (1, 8453, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
         (2, 8453, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
    )
    .unwrap();
    let address = format!("0x{:040x}", 0xA000_u64 + u64::try_from(pool_id).unwrap());
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (?1, ?2, ?3, 'uniswap_v3', 1, 2, ?4)",
        rusqlite::params![pool_id, address, chain_id, exchange_id],
    )
    .unwrap();
    pool_id
}

fn status_seed_cursor(
    db: &Path,
    subject_id: i64,
    exchange_id: i64,
    state: &str,
    block: Option<i64>,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let hash = format!("0x{}", "bb".repeat(32));
    let (snapshot_block, snapshot_hash, synced_block, synced_hash) = match block {
        Some(block) => (Some(block), Some(hash.clone()), Some(block), Some(hash)),
        None => (None, None, None, None),
    };
    conn.execute(
        "INSERT INTO pool_sync_cursors \
         (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
          synced_through_block, synced_through_hash) \
         VALUES ('pool', ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            subject_id,
            exchange_id,
            state,
            snapshot_block,
            snapshot_hash,
            synced_block,
            synced_hash
        ],
    )
    .unwrap();
}

fn status_json_value(outcome: &CommandOutcome) -> serde_json::Value {
    let lines = status_lines(outcome);
    assert_eq!(lines.len(), 1, "JSON status renders one line: {lines:?}");
    serde_json::from_str(&lines[0]).unwrap()
}

#[test]
#[expect(clippy::too_many_lines)]
fn status_json_covers_configured_never_run_claim_only_orphan_and_exit_parity() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let chain = 8453;

    // Configured, scanned, with one ready cursor and no run record.
    registered_exchange(&db, chain, 100, "dex_configured");
    status_seed_discovery(&db, 100, true, Some((100, "genesis")));
    let pool = status_seed_pool(&db, 100, chain, 100);
    status_seed_cursor(&db, pool, 100, "ready", Some(100));

    // Configured, claim-only discovery, one cursor-less subject, no run record.
    registered_exchange(&db, chain, 101, "dex_claim");
    status_seed_discovery(&db, 101, true, None);
    status_seed_pool(&db, 101, chain, 101);

    // Orphan registry record: stopped ResetRequired, exchange row deleted.
    registered_exchange(&db, chain, 102, "dex_orphan");
    let orphan_record = exchange_run(&db, chain, 102, StopReason::ResetRequired);
    assert_eq!(
        orphan_record.disposition,
        TerminalDisposition::InterventionRequired
    );
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("DELETE FROM exchanges WHERE id = 102", [])
        .unwrap();

    // Aave projection stays in the same snapshot with cursor/continuous fields.
    registered_market(&db, 1, "MockAave", true);
    market_run(&db, 1, StopReason::TargetComplete);

    let json_outcome = status_json(&db);
    assert_eq!(
        json_outcome.exit_code.code(),
        69,
        "orphan intervention disposition drives exit"
    );
    let value = status_json_value(&json_outcome);
    assert_eq!(value["command"], "database status");
    assert_eq!(value["path"], db.display().to_string());
    assert_eq!(value["projections"], 4);
    assert_eq!(value["records"], 2);
    assert_eq!(value["disposition"], "intervention_required");
    let entries = value["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 4);

    let configured = entries
        .iter()
        .find(|e| e["projection_key"] == "pool-exchange:8453:100")
        .unwrap();
    assert_eq!(configured["orphan"], false);
    assert_eq!(configured["family"], "pool_exchange");
    assert_eq!(configured["chain_id"], chain);
    assert_eq!(configured["exchange_id"], 100);
    assert_eq!(configured["name"], "dex_configured");
    assert_eq!(configured["active"], true);
    assert_eq!(configured["discovery_state"], "scanned");
    assert_eq!(configured["discovery_state_present"], true);
    assert_eq!(configured["discovery_from_genesis"], true);
    assert_eq!(configured["discovery_scanned"], true);
    assert_eq!(configured["discovery_scanned_block"], 100);
    assert_eq!(configured["discovery_origin"], "genesis");
    assert!(configured["discovery_scanned_hash"].is_string());
    assert_eq!(configured["total_pools"], 1);
    assert_eq!(configured["ready_pools"], 1);
    assert_eq!(configured["incomplete_pools"], 0);
    assert_eq!(configured["liquidity_coverage_floor"], 100);
    assert_eq!(configured["snapshot_floor"], 100);
    assert_eq!(configured["run"], serde_json::Value::Null);
    assert_eq!(configured["run_health"], "not_applicable");
    assert_eq!(configured["run_id"], serde_json::Value::Null);
    assert_eq!(configured["run_disposition"], serde_json::Value::Null);
    assert_eq!(
        configured["supervisor_disposition"],
        serde_json::Value::Null
    );

    let claim = entries
        .iter()
        .find(|e| e["projection_key"] == "pool-exchange:8453:101")
        .unwrap();
    assert_eq!(claim["discovery_state"], "claim_only");
    assert_eq!(claim["discovery_state_present"], true);
    assert_eq!(claim["discovery_from_genesis"], true);
    assert_eq!(claim["discovery_scanned"], false);
    assert_eq!(claim["discovery_scanned_block"], serde_json::Value::Null);
    assert_eq!(claim["discovery_scanned_hash"], serde_json::Value::Null);
    assert_eq!(claim["discovery_origin"], serde_json::Value::Null);
    assert_eq!(claim["total_pools"], 1);
    assert_eq!(claim["pending_pools"], 1);
    assert_eq!(claim["missing_cursor_pools"], 1);
    assert_eq!(claim["incomplete_pools"], 1);
    assert_eq!(claim["liquidity_coverage_floor"], serde_json::Value::Null);
    assert_eq!(claim["snapshot_floor"], serde_json::Value::Null);
    assert_eq!(claim["run"], serde_json::Value::Null);

    let orphan = entries
        .iter()
        .find(|e| e["projection_key"] == "pool-exchange:8453:102")
        .unwrap();
    assert_eq!(orphan["orphan"], true);
    assert_eq!(orphan["family"], "pool_exchange");
    assert_eq!(orphan["chain_id"], chain);
    assert_eq!(orphan["exchange_id"], 102);
    assert_eq!(orphan["name"], serde_json::Value::Null);
    assert_eq!(orphan["active"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_state"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_state_present"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_from_genesis"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_scanned"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_scanned_block"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_scanned_hash"], serde_json::Value::Null);
    assert_eq!(orphan["discovery_origin"], serde_json::Value::Null);
    assert_eq!(orphan["total_pools"], serde_json::Value::Null);
    assert_eq!(orphan["pending_pools"], serde_json::Value::Null);
    assert_eq!(orphan["missing_cursor_pools"], serde_json::Value::Null);
    assert_eq!(orphan["incomplete_pools"], serde_json::Value::Null);
    assert_eq!(orphan["liquidity_coverage_floor"], serde_json::Value::Null);
    assert_eq!(orphan["snapshot_floor"], serde_json::Value::Null);
    assert_eq!(orphan["run"]["lifecycle"], "stopped");
    assert_eq!(orphan["run"]["stop_reason"], "reset_required");
    assert_eq!(orphan["run"]["disposition"], "intervention_required");
    assert_eq!(orphan["run_disposition"], "intervention_required");
    assert_eq!(orphan["run_health"], "not_applicable");
    assert_eq!(orphan["supervisor_disposition"], "intervention_required");
    assert!(orphan["run_id"].is_number());
    assert!(orphan["writer_epoch"].is_number());
    assert!(orphan["process_id"].is_number());
    assert_eq!(orphan["record_origin"], "run_owned");
    assert!(orphan["fence_device"].is_number());
    assert!(orphan["fence_inode"].is_number());
    assert!(orphan["record_version"].is_number());

    let market = entries
        .iter()
        .find(|e| e["projection_key"] == "aave-market:1")
        .unwrap();
    assert_eq!(market["orphan"], false);
    assert_eq!(market["family"], "aave_market");
    assert_eq!(market["chain_id"], 1);
    assert_eq!(market["market_id"], 1);
    assert_eq!(market["exchange_id"], serde_json::Value::Null);
    assert_eq!(market["name"], "MockAave");
    assert_eq!(market["discovery_state"], serde_json::Value::Null);
    assert_eq!(market["continuous_eligibility"], "not_evaluated");
    assert_eq!(market["run"]["stop_reason"], "target_complete");
    assert_eq!(market["run_health"], "not_applicable");
    assert_eq!(market["supervisor_disposition"], "clean");

    // Text renderer keeps existing lines and adds discovery/liquidity + orphan
    // markers with matching vocabulary and exit.
    let text_outcome = status(&db);
    assert_eq!(text_outcome.exit_code.code(), 69, "text/JSON exit parity");
    let lines = status_lines(&text_outcome);
    assert!(
        lines[0].contains("4 projection(s), 2 with a run record"),
        "{lines:?}"
    );
    let joined = lines.join("\n");
    assert!(
        joined.contains("  discovery:  scanned through 100 (genesis, from genesis: yes)"),
        "{joined}"
    );
    assert!(
        joined.contains(
            "  discovery:  from genesis: yes; scan frontier unavailable (claim retained)"
        ),
        "{joined}"
    );
    let claim_block = lines
        .windows(4)
        .find(|window| window[0].contains("pool-exchange:8453:101"))
        .unwrap();
    assert!(
        !claim_block
            .iter()
            .any(|line| line.contains("never scanned")),
        "{claim_block:?}"
    );
    assert!(
        joined.contains("  liquidity:  1 ready, 0 catching up, 0 pending, 0 snapshotting, 0 resnapshot required, 0 missing cursor, incomplete 0, coverage floor 100"),
        "{joined}"
    );
    assert!(
        joined.contains(
            "pool-exchange:8453:102 (no projection row; exchange configuration missing (orphan run))"
        ),
        "{joined}"
    );
    assert!(
        joined.contains("  discovery:  unavailable (exchange configuration missing (orphan run))"),
        "{joined}"
    );
    assert!(
        joined.contains("  liquidity:  unavailable (exchange configuration missing (orphan run))"),
        "{joined}"
    );

    // Deterministic: a second invocation differs only in the snapshot clock.
    #[expect(clippy::items_after_statements)]
    fn strip_clock(mut value: serde_json::Value) -> serde_json::Value {
        value.as_object_mut().unwrap().remove("snapshot_at_ms");
        if let Some(entries) = value
            .get_mut("entries")
            .and_then(serde_json::Value::as_array_mut)
        {
            for entry in entries {
                entry.as_object_mut().unwrap().remove("heartbeat_age_ms");
            }
        }
        value
    }
    let second = status_json_value(&status_json(&db));
    assert_eq!(strip_clock(value), strip_clock(second));
}

#[test]
#[expect(clippy::assert_is_empty)]
fn status_json_empty_database_is_success_and_has_null_disposition() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let outcome = status_json(&db);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let value = status_json_value(&outcome);
    assert_eq!(value["command"], "database status");
    assert_eq!(value["projections"], 0);
    assert_eq!(value["records"], 0);
    assert_eq!(value["disposition"], serde_json::Value::Null);
    assert!(value["entries"].as_array().unwrap().is_empty());
}

#[test]
fn status_aave_live_health_ignores_cursor_lag() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    registered_market(&db, 1, "MockAave", true);
    let projection = market_projection(&db, 1);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let started = registry.start(&mut conn, &guard, run_start()).unwrap();
    let now = i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX);
    registry
        .record_status(
            &mut conn,
            &started,
            StatusUpdate {
                cursor: Some(100),
                observed_head: Some(10_000),
                ..StatusUpdate::default()
            },
            now,
        )
        .unwrap();
    registry.heartbeat(&mut conn, &started, now).unwrap();

    let outcome = status(&db);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let lines = status_lines(&outcome);
    let health = line_starting_with(&lines, "  health: ");
    assert!(
        health.starts_with("  health: unknown ("),
        "Aave database status cannot certify liveness without a chain observation: {health}"
    );
    assert!(!health.contains("lagging"), "{health}");

    let value = status_json_value(&status_json(&db));
    let entry = value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["projection_key"] == "aave-market:1")
        .unwrap();
    assert_eq!(entry["run"]["cursor"], 100);
    assert_eq!(entry["run"]["observed_head"], 10_000);
    assert_eq!(entry["run_health"], "unknown");
    drop(guard);
}

#[test]
fn database_status_renders_legacy_adoption_fields_and_text_labels() {
    let dir = TempDir::new().unwrap();
    let db = rust_owned(dir.path());
    let chain = 8453;
    registered_exchange(&db, chain, 200, "dex_staged");
    registered_exchange(&db, chain, 201, "dex_baseline");
    let h = format!("0x{}", "44".repeat(32));
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO legacy_exchange_sync_evidence \
             (exchange_id, captured_at_ms, source, resolution_state) \
             VALUES (200, 1, 'v25_staging', 'unresolved')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin, \
              legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, \
              legacy_baseline_verification, resolved_by_resnapshot) \
             VALUES (201, 0, 300, ?1, 'windowed', 150, ?1, 'operator_attestation', 'verified', 0)",
            rusqlite::params![h],
        )
        .unwrap();
    }

    let outcome = status(&db);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let lines = status_lines(&outcome);
    let joined = lines.join("\n");
    assert!(
        joined.contains(
            "discovery:  legacy_adoption_required (legacy evidence staged; run degenbot pool adopt-legacy or --resnapshot-unresolved)"
        ),
        "{joined}"
    );
    assert!(
        joined.contains(
            "discovery:  legacy baseline at block 150; scanned through 300 (windowed, from genesis: no)"
        ),
        "{joined}"
    );

    let value = status_json_value(&status_json(&db));
    let entries = value["entries"].as_array().unwrap();
    let staged = entries.iter().find(|e| e["exchange_id"] == 200).unwrap();
    assert_eq!(staged["discovery_state"], "legacy_adoption_required");
    assert_eq!(staged["legacy_adoption_required"], true);
    assert_eq!(staged["legacy_baseline_block"], serde_json::Value::Null);
    assert_eq!(staged["baseline_covered"], false);
    assert_eq!(staged["discovery_from_genesis"], false);

    let baseline = entries.iter().find(|e| e["exchange_id"] == 201).unwrap();
    assert_eq!(baseline["discovery_state"], "baseline_scanned");
    assert_eq!(baseline["legacy_baseline_block"], 150);
    assert_eq!(baseline["legacy_baseline_source"], "operator_attestation");
    assert_eq!(baseline["legacy_baseline_verification"], "verified");
    assert_eq!(baseline["legacy_baseline_invalidated"], false);
    assert_eq!(baseline["legacy_adoption_required"], false);
    assert_eq!(baseline["resolved_by_resnapshot"], false);
    assert_eq!(baseline["baseline_covered"], true);
    assert_eq!(baseline["discovery_from_genesis"], false);
}
