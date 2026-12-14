//! `database migrate-pool-sync --dry-run` must leave the database byte-identical.
//!
//! The comparison is over the **main `.db` file only**. SQLite touches `-wal` and
//! `-shm` on open regardless of writes, so hashing them would produce a false red:
//! their contents are an artefact of the connection, not of the command.
//!
//! The assertion compares the whole file's bytes rather than a `sha256` digest — that
//! is strictly stricter than a hash comparison and needs no extra dependency. The
//! files hashed are exactly: `degenbot.db` (the main database). Excluded: `-wal`,
//! `-shm`, and the `.db.bak` sibling (not created by this arm).
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use degenbot_cli_core::{
    run, CliContext, Command, CommandOutcome, DatabaseCommand, DatabaseReport, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::fixture::FixtureDb;
use tempfile::TempDir;

const CHAIN: i64 = 1;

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
}

impl RecordingPrompter {
    /// Every question the arm asked, in order.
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

fn run_db(
    command: DatabaseCommand,
    path: &Path,
    prompter: &RecordingPrompter,
    env: &MapEnv,
) -> CommandOutcome {
    let ctx = CliContext::new(env).with_database(path.display().to_string());
    run(&Command::Database(command), &ctx, prompter)
}

/// A Rust-owned database holding one exchange and one legacy fixed-pin row: enough
/// for the migration to have a real subject.
fn seeded() -> (TempDir, PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("degenbot.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(
                CHAIN,
                "uniswap_v2",
                alloy::primitives::Address::repeat_byte(0xf3),
                None,
            )
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            rusqlite::params![
                CHAIN,
                alloy::primitives::Address::repeat_byte(0x01).to_checksum(None),
                alloy::primitives::Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v2', 1, 2, ?3)",
            rusqlite::params![
                alloy::primitives::Address::repeat_byte(0xb1).to_checksum(None),
                CHAIN,
                exchange.id
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
             VALUES (1, 3, 3, 1000)",
            [],
        )
        .unwrap();
        // One legacy fixed-pin row: partial evidence, so the plan has a catch-up subject.
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
             snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
             VALUES ('pool', 1, ?1, 'catching_up', 800, ?2, 850, ?3)",
            rusqlite::params![
                exchange.id,
                format!("0x{:064x}", 800),
                format!("0x{:064x}", 850)
            ],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

/// The migration's whole footprint: EVERY cursor row — both subject kinds, all eight
/// columns — and every checkpoint row, all four columns.
///
/// A refusal must leave both identical, so "refused before writing" is provable without
/// knowing which subject kinds or coordinates the arm would have touched: a predicate
/// here would hide exactly the rows a widened write would reach.
#[derive(Debug, PartialEq, Eq)]
struct Footprint {
    cursors: Vec<String>,
    checkpoints: Vec<String>,
}

fn cursor_rows(path: &std::path::Path) -> Footprint {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut cursors = conn
        .prepare(
            "SELECT subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
             synced_through_block, synced_through_hash FROM pool_sync_cursors \
             ORDER BY subject_kind, subject_id",
        )
        .unwrap();
    let cursors: Vec<String> = cursors
        .query_map([], |row| {
            Ok(format!(
                "{}:{} exchange={} state={} snapshot={:?}/{:?} synced_through={:?}/{:?}",
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    let mut checkpoints = conn
        .prepare(
            "SELECT exchange_id, completed, target, updated_at_ms \
             FROM pool_sync_migration_checkpoints ORDER BY exchange_id",
        )
        .unwrap();
    let checkpoints: Vec<String> = checkpoints
        .query_map([], |row| {
            Ok(format!(
                "exchange={} completed={} target={} updated_at_ms={}",
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    Footprint {
        cursors,
        checkpoints,
    }
}

#[test]
fn a_dry_run_leaves_the_main_database_byte_identical() {
    let (_dir, path, exchange_id) = seeded();
    let before = std::fs::read(&path).unwrap();

    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: Some(degenbot_pool_updater::migration::RESNAPSHOT_UNIT_BLOCKS),
            dry_run: true,
            force: true,
        },
        &path,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, degenbot_cli_core::ExitCode::Success);
    let report = outcome.report().expect("a dry run reports its plan");
    match report {
        degenbot_cli_core::CommandReport::Database(DatabaseReport::MigratePoolSync {
            dry_run,
            accounts_for,
            needs_catch_up,
            needs_first_snapshot,
            ..
        }) => {
            assert!(*dry_run, "the arm ran in dry-run mode");
            assert_eq!(*accounts_for, 1, "the seeded legacy row is accounted for");
            // B12R1-10: the counters are asserted through the production report, so the
            // split is pinned by the path the operator uses.
            assert_eq!(*needs_catch_up, 1, "the partial row catches up");
            assert_eq!(*needs_first_snapshot, 0, "no pool needs a first snapshot");
        }
        other => panic!("expected a migrate-pool-sync report, got {other:?}"),
    }

    // Hashed: the MAIN database file only (`degenbot.db`). Excluded: `-wal`, `-shm`
    // (touched on open regardless of writes) and the `.db.bak` sibling.
    let after = std::fs::read(&path).unwrap();
    assert_eq!(
        before.len(),
        after.len(),
        "a dry run must not change the main .db's length"
    );
    assert!(
        before == after,
        "a dry run must leave the main .db byte-identical ({} bytes compared)",
        before.len()
    );
}

/// The defect this test exists for: the migration must be a FENCED projection writer.
/// A second handle holding the exchange's writer guard must make the migration refuse
/// rather than write beside a live updater.
#[test]
fn a_migration_refuses_while_another_handle_holds_the_projection_fence() {
    use degenbot_db::sync::{ProjectionId, ProjectionWriterGuard};

    let (_dir, path, exchange_id) = seeded();
    let projection = ProjectionId::pool_exchange(&path, CHAIN, exchange_id).unwrap();
    let held = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
    let before = cursor_rows(&path);

    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: Some(degenbot_pool_updater::migration::RESNAPSHOT_UNIT_BLOCKS),
            dry_run: false,
            force: true,
        },
        &path,
        &prompter,
        &env(),
    );
    // B12R1-03: the VARIANT, not merely "some error", and the post-state — a
    // write-then-fail must be distinguishable from refused-before-writing.
    match outcome
        .error()
        .expect("a fenced projection refuses the migration")
    {
        degenbot_cli_core::CliError::MigratePoolSync { reason, .. } => assert!(
            reason.contains("fence was refused"),
            "the refusal names the fence, got: {reason}"
        ),
        other => panic!("expected the fence refusal, got {other:?}"),
    }
    assert_ne!(outcome.exit_code, degenbot_cli_core::ExitCode::Success);
    assert_eq!(
        cursor_rows(&path),
        before,
        "refused-before-writing: every cursor row and the checkpoint are unchanged"
    );
    drop(held);
}

/// B12R1-04: the apply arm's SUCCESS evidence, plus the prompt-call assertions that
/// are the only thing in the suite able to see the B12R1-02 gate at all.
#[test]
fn an_apply_run_writes_every_row_and_says_so() {
    let (_dir, path, exchange_id) = seeded();
    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: Some(degenbot_pool_updater::migration::RESNAPSHOT_UNIT_BLOCKS),
            dry_run: false,
            force: false,
        },
        &path,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, degenbot_cli_core::ExitCode::Success);
    assert_eq!(
        prompter.calls().len(),
        1,
        "the apply arm asks before it rewrites cursors"
    );
    let (written, already_applied) = match outcome.report().expect("a report") {
        degenbot_cli_core::CommandReport::Database(DatabaseReport::MigratePoolSync {
            written,
            already_applied,
            ..
        }) => (*written, *already_applied),
        other => panic!("expected the migrate report, got {other:?}"),
    };
    assert_eq!(written, Some(1), "the one seeded legacy row was written");
    assert_eq!(already_applied, Some(0));

    // The operator-facing rendering, with the figures pinned loosely so a wording
    // change does not break the test.
    let rendered = match outcome.report().expect("a report") {
        degenbot_cli_core::CommandReport::Database(report) => report.render_lines().join("\n"),
        other => panic!("expected the migrate report, got {other:?}"),
    };
    assert!(
        rendered.contains("written=1"),
        "the rendering names the write: {rendered}"
    );
    assert!(
        rendered.contains("already_applied=0"),
        "the rendering names the skip count: {rendered}"
    );
    assert!(rendered.contains("mode=apply"), "{rendered}");

    // Read the resulting state back: the single row is present and no longer partial.
    let footprint = cursor_rows(&path);
    assert_eq!(
        footprint.cursors.len(),
        1,
        "one pool cursor: the checkpoint is its own row, not a cursor"
    );
    assert!(
        footprint.cursors[0].starts_with("pool:1 exchange="),
        "the seeded pool's cursor is the row: {}",
        footprint.cursors[0]
    );
    assert_eq!(
        footprint.checkpoints.len(),
        1,
        "the apply pass recorded one progress marker for the exchange"
    );
}

/// B12R1-04: a second invocation writes only what is missing — CLI-level idempotence.
#[test]
fn a_second_run_does_not_rewrite_the_first_runs_row() {
    let (_dir, path, exchange_id) = seeded();
    let first = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: Some(degenbot_pool_updater::migration::RESNAPSHOT_UNIT_BLOCKS),
            dry_run: false,
            force: true,
        },
        &path,
        &RecordingPrompter::new(true),
        &env(),
    );
    assert_eq!(first.exit_code, degenbot_cli_core::ExitCode::Success);
    let after_first = cursor_rows(&path);

    let second = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: Some(degenbot_pool_updater::migration::RESNAPSHOT_UNIT_BLOCKS),
            dry_run: false,
            force: true,
        },
        &path,
        &RecordingPrompter::new(true),
        &env(),
    );
    assert_eq!(second.exit_code, degenbot_cli_core::ExitCode::Success);
    let (written, already_applied) = match second.report().expect("a report") {
        degenbot_cli_core::CommandReport::Database(DatabaseReport::MigratePoolSync {
            written,
            already_applied,
            ..
        }) => (*written, *already_applied),
        other => panic!("expected the migrate report, got {other:?}"),
    };
    assert_eq!(written, Some(0), "nothing left to write");
    let rendered = match second.report().expect("a report") {
        degenbot_cli_core::CommandReport::Database(report) => report.render_lines().join("\n"),
        other => panic!("expected the migrate report, got {other:?}"),
    };
    assert!(rendered.contains("written=0"), "{rendered}");
    assert!(rendered.contains("already_applied=1"), "{rendered}");
    assert_eq!(
        already_applied,
        Some(1),
        "the first run's row is not rewritten"
    );
    assert_eq!(
        cursor_rows(&path),
        after_first,
        "a re-run leaves every cursor row identical"
    );
}

/// B12R1-04: `--dry-run` must never prompt.
#[test]
fn a_dry_run_never_prompts() {
    let (_dir, path, exchange_id) = seeded();
    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: Some(degenbot_pool_updater::migration::RESNAPSHOT_UNIT_BLOCKS),
            dry_run: true,
            force: false,
        },
        &path,
        &prompter,
        &env(),
    );
    assert_eq!(outcome.exit_code, degenbot_cli_core::ExitCode::Success);
    assert!(
        prompter.calls().is_empty(),
        "a dry run takes no fence, so it has nothing to confirm: {:?}",
        prompter.calls()
    );
}

/// The rendered report lines of one `migrate-pool-sync` invocation, joined.
fn rendered(path: &Path, exchange: i64, resnapshot_unit: Option<u64>) -> String {
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange,
            target: 1_000,
            resnapshot_unit,
            dry_run: true,
            force: true,
        },
        path,
        &RecordingPrompter::new(true),
        &env(),
    );
    assert_eq!(
        outcome.exit_code,
        degenbot_cli_core::ExitCode::Success,
        "the render fixture must run: {:?}",
        outcome.error()
    );
    match outcome.report().expect("a report") {
        degenbot_cli_core::CommandReport::Database(report) => report.render_lines().join("\n"),
        other => panic!("expected a database report, got {other:?}"),
    }
}

/// B12R2-08: the rendered `recommend=` line is what the operator acts on, and the unit
/// decides it. The seeded row holds snapshot 800 and coverage 850, so catching up from
/// 850 to the target 1,000 costs 150 pool-blocks while one resnapshot costs one unit.
#[test]
fn the_rendered_recommendation_follows_the_resnapshot_unit() {
    let (_dir, path, exchange_id) = seeded();

    // No measurement supplied: the policy's unit of 1 prices a resnapshot BELOW the 150
    // blocks of catch-up, so the plan recommends the resnapshot — and says the unit that
    // decided it was not calibrated.
    let default_unit = rendered(&path, exchange_id, None);
    assert!(
        default_unit.contains("recommend=resnapshot"),
        "the default unit recommends the resnapshot: {default_unit}"
    );
    assert!(
        default_unit.contains("resnapshot_unit=1"),
        "the deciding unit is rendered: {default_unit}"
    );
    assert!(
        default_unit.contains("resnapshot_unit_calibrated=false"),
        "a policy-default unit is never presented as a measurement: {default_unit}"
    );

    // An operator measurement of a million blocks per pool: catching up is far cheaper.
    let measured = rendered(&path, exchange_id, Some(1_000_000));
    assert!(
        measured.contains("recommend=catch-up"),
        "a measured unit flips the recommendation: {measured}"
    );
    assert!(
        measured.contains("resnapshot_unit_calibrated=true"),
        "the supplied unit is rendered as the operator's: {measured}"
    );
}

/// B12R2-07: `RESNAPSHOT_UNIT_BLOCKS` is documented as uncalibrated, so an APPLY that
/// would commit `resnapshot_required` on it asks first. A declined answer takes no write
/// and records no checkpoint; an accepted one proceeds as the operator's own choice.
#[test]
fn an_uncalibrated_resnapshot_recommendation_asks_before_it_commits() {
    let (_dir, path, exchange_id) = seeded();
    let before = cursor_rows(&path);

    let declined = RecordingPrompter::new(false);
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: None,
            dry_run: false,
            force: true,
        },
        &path,
        &declined,
        &env(),
    );
    assert!(
        matches!(outcome.error(), Some(degenbot_cli_core::CliError::Aborted)),
        "a declined uncalibrated choice aborts: {:?}",
        outcome.error()
    );
    let asked = declined.calls();
    assert_eq!(
        asked.len(),
        1,
        "`--force` skips the ordinary confirmation, not this one: {asked:?}"
    );
    assert!(
        asked[0].0.contains("--resnapshot-unit"),
        "the question names the flag that would settle it: {asked:?}"
    );
    assert_eq!(
        cursor_rows(&path),
        before,
        "a declined choice writes no cursor and records no checkpoint"
    );

    // Answering it proceeds: the choice is the operator's, so nothing else blocks it.
    let accepted = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: None,
            dry_run: false,
            force: true,
        },
        &path,
        &accepted,
        &env(),
    );
    assert_eq!(
        outcome.exit_code,
        degenbot_cli_core::ExitCode::Success,
        "an accepted choice applies: {:?}",
        outcome.error()
    );
    assert_eq!(accepted.calls().len(), 1, "the question was asked once");
    assert_ne!(
        cursor_rows(&path),
        before,
        "the accepted choice wrote the row"
    );
}

/// B12R2-09: the open's schema state is JUDGED, not discarded. An Alembic-stamped file is
/// refused by the arm itself — the write open would otherwise hand back a writer over a
/// schema this binary never adopted — before any prompt, and `--dry-run` included.
#[test]
fn a_legacy_alembic_file_is_refused_before_any_prompt() {
    let (_dir, path, exchange_id) = seeded();
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);")
            .unwrap();
    }
    let before = cursor_rows(&path);

    let prompter = RecordingPrompter::new(true);
    let outcome = run_db(
        DatabaseCommand::MigratePoolSync {
            exchange: exchange_id,
            target: 1_000,
            resnapshot_unit: Some(degenbot_pool_updater::migration::RESNAPSHOT_UNIT_BLOCKS),
            dry_run: true,
            force: false,
        },
        &path,
        &prompter,
        &env(),
    );
    assert!(
        matches!(
            outcome.error(),
            Some(degenbot_cli_core::CliError::LegacyAlembic)
        ),
        "a legacy file is a typed refusal: {:?}",
        outcome.error()
    );
    assert!(
        prompter.calls().is_empty(),
        "the refusal precedes every prompt: {:?}",
        prompter.calls()
    );
    assert_eq!(
        cursor_rows(&path),
        before,
        "the refusal wrote no cursor and no checkpoint"
    );
}
