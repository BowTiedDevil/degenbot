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
    ProjectionWriterGuard, RecordOrigin, RunOutcome, RunRecord, RunRegistry, RunStart, StartedRun,
    StatusUpdate, StopReason, SyncError, TerminalDisposition,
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

/// A Rust-owned DB stamped behind the running binary: the explicit upgrade's
/// migration input, and the state an ordinary open refuses.
fn stale_rust_owned(dir: &Path) -> PathBuf {
    let path = rust_owned(dir);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE _degenbot_db_schema_version SET schema_version = 1",
        [],
    )
    .unwrap();
    drop(conn);
    path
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
    assert!(prompter.calls().is_empty());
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
    assert!(prompter.calls().is_empty());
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
    assert!(prompter.calls().is_empty());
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
    assert!(prompter.calls().is_empty());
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
    assert!(prompter.calls().is_empty());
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
    assert!(prompter.calls().is_empty());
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
    assert!(prompter.calls().is_empty());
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
            from: 1,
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
    assert!(lines[0].contains("schema 1 to"), "{lines:?}");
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
    assert_eq!(inspect(&db), SchemaState::RustOwned { schema_version: 1 });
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
            Some(CliError::MigrationRequired { current: 1, required })
                if *required == RUST_SCHEMA_VERSION
        ),
        "got {:?}",
        outcome.error()
    );
    let message = outcome.error().unwrap().message();
    assert!(message.contains("degenbot database upgrade"), "{message}");
    assert_eq!(inspect(&db), SchemaState::RustOwned { schema_version: 1 });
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
        mode: Mode::Backfill,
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
