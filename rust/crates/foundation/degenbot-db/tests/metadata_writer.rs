//! The metadata-only write capability against real connections and a second
//! process: one token-metadata write lands beside a frozen held read, shares
//! maintenance participation with readers, and leaves no projection fence or
//! run-registry record behind.

#![cfg(feature = "sql-ledger")]
#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tempfile::TempDir;

use degenbot_db::fixture::FixtureDb;
use degenbot_db::maintenance::{MaintenanceGuard, ParticipantGuard};
use degenbot_db::metadata::MetadataWriter;
use degenbot_db::sync::fence::{probe, FenceProbe};
use degenbot_db::sync::identity::ProjectionId;
use degenbot_db::sync::registry::RunRegistry;
use degenbot_db::{DbError, HeldRead};
const CHAIN: i64 = 8453;
const TOKEN_ID: i64 = 1;
const TOKEN: &str = "0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b";
const ABSENT_TOKEN: &str = "0x0000000000000000000000000000000000000001";
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// A file-backed database with one token row whose metadata cells are `NULL` —
/// the row a boot fetches and then backfills.
fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    degenbot_db::create_new_database(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (?1, ?2, ?3, NULL, NULL, NULL)",
        rusqlite::params![TOKEN_ID, CHAIN, TOKEN],
    )
    .unwrap();
    path
}

/// The stored metadata cells of the seeded row, read over a fresh connection.
fn stored_metadata(path: &Path) -> (Option<String>, Option<String>, Option<i64>) {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT name, symbol, decimals FROM erc20_tokens WHERE id = ?1",
            [TOKEN_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn run_registry_rows(path: &Path) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// Every sibling `.lock` file a directory holds, sorted.
fn lock_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| {
            std::path::Path::new(name)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
        })
        .collect();
    names.sort();
    names
}

fn wait_for(path: &Path, what: &str) {
    let deadline = Instant::now() + READY_TIMEOUT;
    while !path.exists() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_metadata_write_lands_beside_a_frozen_held_read() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let (held, _state) = HeldRead::open(&db).unwrap();
    let frozen = held.token_catalog(CHAIN).unwrap();
    assert_eq!(frozen.tokens()[0].name, None);

    let writer = MetadataWriter::open(&db).unwrap();
    assert_eq!(writer.database(), std::fs::canonicalize(&db).unwrap());
    writer
        .update_erc20_token_metadata(CHAIN, TOKEN, Some("Test"), Some("TST"), Some(6))
        .unwrap();

    assert_eq!(
        held.token_catalog(CHAIN).unwrap(),
        frozen,
        "a later writer commit never advances the frozen cut"
    );
    assert_eq!(
        stored_metadata(&db),
        (Some("Test".to_owned()), Some("TST".to_owned()), Some(6)),
        "the write is committed for every later reader"
    );
    let (fresh, _state) = FixtureDb::open(&db).unwrap();
    let row = fresh.fetch_token_by_id(TOKEN_ID).unwrap().unwrap();
    assert_eq!(row.name.as_deref(), Some("Test"));
    assert_eq!(row.symbol.as_deref(), Some("TST"));
    assert_eq!(row.decimals, Some(6));

    held.close().unwrap();
}

#[test]
fn the_capability_shares_participation_and_excludes_exclusive_maintenance() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());

    let writer = MetadataWriter::open(&db).unwrap();
    assert!(
        matches!(
            MaintenanceGuard::acquire(&db),
            Err(DbError::MaintenanceHeld { .. })
        ),
        "an exclusive maintenance is refused while the capability lives"
    );
    let other_participant = ParticipantGuard::acquire(&db).unwrap();
    let (held, _state) = HeldRead::open(&db).unwrap();
    // The cut freezes at its first read, so establish it before the write.
    let frozen = held.token_catalog(CHAIN).unwrap();
    writer
        .update_erc20_token_metadata(CHAIN, TOKEN, Some("Test"), Some("TST"), Some(6))
        .unwrap();
    assert_eq!(held.token_catalog(CHAIN).unwrap(), frozen);
    assert_eq!(stored_metadata(&db).1, Some("TST".to_owned()));

    drop((other_participant, held, writer));
    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    assert!(
        matches!(
            MetadataWriter::open(&db),
            Err(DbError::MaintenanceHeld { .. })
        ),
        "the capability is refused while maintenance is exclusive"
    );
    drop(maintenance);
    drop(MetadataWriter::open(&db).unwrap());
}

#[test]
fn a_metadata_write_takes_no_projection_fence_and_records_no_run() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = ProjectionId::aave_market(&db, 1).unwrap();
    assert!(
        matches!(probe(&scope.lock_path()).unwrap(), FenceProbe::Missing),
        "the scope starts unfenced"
    );

    let writer = MetadataWriter::open(&db).unwrap();
    writer
        .update_erc20_token_metadata(CHAIN, TOKEN, Some("Test"), Some("TST"), Some(6))
        .unwrap();

    assert!(
        matches!(
            probe(&scope.lock_path()).unwrap(),
            FenceProbe::Missing | FenceProbe::Free(_)
        ),
        "a metadata write takes no projection fence"
    );
    assert_eq!(
        lock_files(dir.path()),
        vec!["degenbot.db.maintenance.lock".to_owned()],
        "the only lock file a metadata write creates is the maintenance participant fence"
    );
    assert_eq!(run_registry_rows(&db), 0, "a metadata write records no run");
    let registry = RunRegistry::new(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    assert!(
        registry.load(&conn, &scope).unwrap().is_none(),
        "the scope carries no lifecycle or health row"
    );
}

#[test]
fn the_write_keeps_the_null_semantics_and_a_miss_is_refused() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let writer = MetadataWriter::open(&db).unwrap();

    writer
        .update_erc20_token_metadata(CHAIN, TOKEN, Some("Test"), Some("TST"), Some(6))
        .unwrap();
    writer
        .update_erc20_token_metadata(CHAIN, TOKEN, None, None, None)
        .unwrap();
    assert_eq!(
        stored_metadata(&db),
        (None, None, None),
        "each None field writes NULL"
    );

    let miss = writer
        .update_erc20_token_metadata(CHAIN, ABSENT_TOKEN, Some("X"), Some("Y"), Some(1))
        .unwrap_err();
    assert!(
        matches!(miss, DbError::MissingRow(_)),
        "a miss on (chain, address) must refuse, got {miss:?}"
    );
    assert_eq!(
        stored_metadata(&db),
        (None, None, None),
        "the refused miss writes nothing"
    );
}

/// An in-memory database has no file to fence, so the capability takes no
/// participation: a `:memory:` boot lands no fence file beside the process.
#[test]
fn an_in_memory_capability_takes_no_participation() {
    let writer = MetadataWriter::open(Path::new(":memory:")).unwrap();
    assert_eq!(writer.database(), Path::new(":memory:"));
    let miss = writer
        .update_erc20_token_metadata(CHAIN, TOKEN, Some("Test"), Some("TST"), Some(6))
        .unwrap_err();
    assert!(
        matches!(miss, DbError::MissingRow(_)),
        "an in-memory capability still refuses a zero-row metadata update"
    );
    assert!(
        !std::env::current_dir()
            .unwrap()
            .join(":memory:.maintenance.lock")
            .exists(),
        "an in-memory capability creates no participation file"
    );
}

/// The child: hold a frozen cut over `METADATA_DB`, arm `METADATA_READY`, then
/// prove the metadata commit its parent landed while the cut was frozen is
/// invisible to it.
#[test]
#[ignore = "child-process helper: holds a frozen held read until the parent releases it"]
fn frozen_read_child() {
    let db = PathBuf::from(std::env::var("METADATA_DB").unwrap());
    let ready = PathBuf::from(std::env::var("METADATA_READY").unwrap());
    let release = PathBuf::from(std::env::var("METADATA_RELEASE").unwrap());

    let (held, _state) = HeldRead::open(&db).unwrap();
    let frozen = held.token_catalog(CHAIN).unwrap();
    std::fs::write(&ready, b"ready").unwrap();
    wait_for(&release, "the parent's release of the frozen cut");

    let after = held.token_catalog(CHAIN).unwrap();
    assert_eq!(
        after, frozen,
        "another process's metadata commit never advances this frozen cut"
    );
    assert_eq!(after.tokens()[0].name, None);
    held.close().unwrap();
}

fn spawn_frozen_reader(db: &Path, ready: &Path, release: &Path) -> Child {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "frozen_read_child", "--ignored", "--nocapture"])
        .env("METADATA_DB", db)
        .env("METADATA_READY", ready)
        .env("METADATA_RELEASE", release)
        .spawn()
        .unwrap();
    wait_for(ready, "the child's frozen cut");
    child
}

#[test]
fn a_metadata_write_never_advances_another_process_s_frozen_cut() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let ready = dir.path().join("frozen.ready");
    let release = dir.path().join("frozen.release");
    let mut child = spawn_frozen_reader(&db, &ready, &release);

    let writer = MetadataWriter::open(&db).unwrap();
    writer
        .update_erc20_token_metadata(CHAIN, TOKEN, Some("Test"), Some("TST"), Some(6))
        .unwrap();
    assert_eq!(
        stored_metadata(&db),
        (Some("Test".to_owned()), Some("TST".to_owned()), Some(6)),
        "the write committed while the other process held the frozen cut"
    );

    std::fs::write(&release, b"release").unwrap();
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "the frozen reader must still see the pre-write row"
    );
}
