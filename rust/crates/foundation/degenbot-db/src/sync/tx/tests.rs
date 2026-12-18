//! Cross-process independent-market writers: two real processes, one market
//! each, committing the same read-then-write window in rounds against one
//! database file — and the contention sibling, where one process holds a chunk
//! commit's write lock while the other commits its own windows.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use alloy::primitives::{B256, U256};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::aave_updater::AaveUpdaterDb;
use crate::sync::continuous::catch_up::{read_market_cursor, RunHolder};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{Lifecycle, Mode};
use crate::sync::registry::{RunRegistry, RunStart, StatusUpdate};

const ROUNDS: u64 = 3;
const SEED_HEIGHT: u64 = 1000;
const NOW_MS: i64 = 1_000;
/// How long the contention helper holds its chunk commit's write lock: inside
/// `crate::pragma::BUSY_TIMEOUT_MS` so the sibling waits it out rather than
/// failing, and far longer than the measured steady-state window (13-88 ms), so
/// a sibling window that survives it waited rather than found the lock free.
const HELD_CHUNK_COMMIT: Duration = Duration::from_secs(6);
const _: () = assert!(
    HELD_CHUNK_COMMIT.as_millis() < crate::pragma::BUSY_TIMEOUT_MS as u128,
    "the held commit window must stay inside the busy-timeout budget"
);
/// How long each writer holds its read before it writes. Each round's read is
/// taken before either process writes, so the pair always meets the same
/// read-then-write shape an independent-market commit has.
const READ_WINDOW: Duration = Duration::from_millis(60);

fn render(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn hash_at(height: u64) -> B256 {
    B256::from(U256::from(height).to_be_bytes::<32>())
}

fn seed_market(db: &Path, market: i64) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO aave_v3_markets \
         (id, chain_id, name, active, last_update_block, last_update_block_hash, cursor_origin, \
          continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms) \
         VALUES (?1, 1, 'market', 1, ?2, ?3, 'forward', 'eligible', 990, 900)",
        params![
            market,
            i64::try_from(SEED_HEIGHT).unwrap(),
            render(hash_at(SEED_HEIGHT))
        ],
    )
    .unwrap();
}

fn scope(db: &Path, market: i64) -> ProjectionId {
    ProjectionId::aave_market(db, market).unwrap()
}

/// Spawn one writer process and hand it its market over stdin: the child reads
/// its whole assignment from the pipe, so neither process needs an environment
/// variable to name the database or the market.
fn spawn(db: &Path, market: i64) -> Child {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sync::tx::tests::independent_market_writer_child",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", db.display()).unwrap();
    writeln!(stdin, "{market}").unwrap();
    drop(stdin);
    child
}

fn finished(child: Child, market: i64) -> Output {
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "market {market}'s writer failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn market_height(db: &Path, market: i64) -> u64 {
    let conn = Connection::open(db).unwrap();
    let height: i64 = conn
        .query_row(
            "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
            params![market],
            |row| row.get(0),
        )
        .unwrap();
    u64::try_from(height).unwrap()
}

fn observed_head(db: &Path, market: i64) -> Option<i64> {
    let conn = Connection::open(db).unwrap();
    RunRegistry::new(db)
        .unwrap()
        .load(&conn, &scope(db, market))
        .unwrap()
        .unwrap()
        .observed_head
}

#[test]
fn independent_market_writers_commit_concurrently() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("degenbot.db");
    crate::create_new_database(&db).unwrap();
    seed_market(&db, 1);
    seed_market(&db, 2);

    let one = spawn(&db, 1);
    let two = spawn(&db, 2);
    finished(one, 1);
    finished(two, 2);

    let written = i64::try_from(SEED_HEIGHT + ROUNDS).unwrap();
    for market in [1, 2] {
        assert_eq!(
            market_height(&db, market),
            SEED_HEIGHT + ROUNDS,
            "market {market} committed every round"
        );
        assert_eq!(
            observed_head(&db, market),
            Some(written),
            "market {market}'s registry mirror states its last commit"
        );
    }
}

#[test]
#[ignore = "child-process helper: commits read-then-write rounds for one market"]
fn independent_market_writer_child() {
    let mut assignment = String::new();
    std::io::stdin().read_to_string(&mut assignment).unwrap();
    let mut lines = assignment.lines();
    let db = PathBuf::from(lines.next().unwrap());
    let market: i64 = lines.next().unwrap().parse().unwrap();
    let (handle, _state) = AaveUpdaterDb::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let scope = scope(&db, market);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&scope)).unwrap();
    let holder = RunHolder::admit(
        &handle,
        &registry,
        guard,
        &RunStart {
            mode: Mode::Continuous,
            target_spec: Some("finalized".to_string()),
            family: Some("aave".to_string()),
            pending_action_resolved: false,
            now_ms: NOW_MS,
        },
    )
    .unwrap();
    holder
        .fenced_status(|transaction| {
            RunRegistry::status_on(
                transaction,
                &holder.run,
                &StatusUpdate {
                    lifecycle: Some(Lifecycle::Following),
                    ..StatusUpdate::default()
                },
                NOW_MS,
            )
        })
        .unwrap();
    for round in 1..=ROUNDS {
        let height = i64::try_from(SEED_HEIGHT + round).unwrap();
        holder
            .fenced_status(|transaction| {
                let cursor = read_market_cursor(transaction, &scope, market)?;
                std::thread::sleep(READ_WINDOW);
                transaction.execute(
                    "UPDATE aave_v3_markets SET last_update_block = ?1, \
                     last_update_block_hash = ?2 WHERE id = ?3",
                    params![height, render(hash_at(SEED_HEIGHT + round)), market],
                )?;
                debug_assert_eq!(cursor.height(), Some(SEED_HEIGHT + round - 1));
                RunRegistry::status_on(
                    transaction,
                    &holder.run,
                    &StatusUpdate {
                        observed_head: Some(height),
                        ..StatusUpdate::default()
                    },
                    NOW_MS,
                )
            })
            .unwrap();
    }
}

/// One run's admission facts, so both the sibling and the holder state the same
/// start shape.
fn run_start(family_target: &str) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some(family_target.to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms: NOW_MS,
    }
}

/// Spawn the helper that holds one chunk commit's write lock, handing it the
/// database, its market, how long to hold, and the marker file it creates from
/// inside the held transaction.
fn spawn_holding_chunk_commit(db: &Path, market: i64, hold: Duration, held_marker: &Path) -> Child {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sync::tx::tests::held_chunk_commit_child",
            "--ignored",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", db.display()).unwrap();
    writeln!(stdin, "{market}").unwrap();
    writeln!(stdin, "{}", hold.as_millis()).unwrap();
    writeln!(stdin, "{}", held_marker.display()).unwrap();
    drop(stdin);
    child
}

/// Wait until the helper's marker file states its write lock is held. The helper
/// writes it inside the held transaction, so the sibling's own window is
/// guaranteed to meet a held lock rather than race the helper's startup.
fn wait_for_held_window(held_marker: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !held_marker.exists() {
        assert!(
            Instant::now() < deadline,
            "the chunk-commit helper never opened its window: {} stayed absent",
            held_marker.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The cross-family contention seam: one run holds a chunk
/// commit's write lock for 6 s while a sibling run commits its own
/// read-then-write windows on the same file.
///
/// The two runs hold disjoint projection scopes, so no fence serializes them;
/// what serializes them is `SQLite`'s file-level write lock, absorbed by
/// `crate::pragma::BUSY_TIMEOUT_MS`. A budget shorter than the held window turns
/// every sibling window into `database is locked` — the measured mutual kill that
/// stopped the demonstration (the pool's chunk commit killed the Aave run and the
/// Aave's per-block writes killed the pool run). Both runs must commit.
#[test]
fn a_held_chunk_commit_does_not_kill_a_sibling_writer() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("degenbot.db");
    crate::create_new_database(&db).unwrap();
    seed_market(&db, 1);
    seed_market(&db, 2);

    // The sibling admits before the helper opens its window, so the contention
    // under test is the write lock alone and never admission.
    let (handle, _state) = AaveUpdaterDb::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let sibling_scope = scope(&db, 2);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&sibling_scope)).unwrap();
    let holder = RunHolder::admit(&handle, &registry, guard, &run_start("finalized")).unwrap();

    let held_marker = dir.path().join("chunk-commit-held");
    let child = spawn_holding_chunk_commit(&db, 1, HELD_CHUNK_COMMIT, &held_marker);
    wait_for_held_window(&held_marker);

    for round in 1..=ROUNDS {
        let height = i64::try_from(SEED_HEIGHT + round).unwrap();
        holder
            .fenced_status(|transaction| {
                let cursor = read_market_cursor(transaction, &sibling_scope, 2)?;
                transaction.execute(
                    "UPDATE aave_v3_markets SET last_update_block = ?1, \
                     last_update_block_hash = ?2 WHERE id = ?3",
                    params![height, render(hash_at(SEED_HEIGHT + round)), 2],
                )?;
                debug_assert_eq!(cursor.height(), Some(SEED_HEIGHT + round - 1));
                RunRegistry::status_on(
                    transaction,
                    &holder.run,
                    &StatusUpdate {
                        observed_head: Some(height),
                        ..StatusUpdate::default()
                    },
                    NOW_MS,
                )
            })
            .expect("the sibling's window outlasts the held chunk commit instead of dying");
    }
    finished(child, 1);

    assert_eq!(
        market_height(&db, 2),
        SEED_HEIGHT + ROUNDS,
        "the sibling committed every round against the held chunk commit"
    );
    assert_eq!(
        market_height(&db, 1),
        SEED_HEIGHT + 1,
        "the holder committed its own chunk"
    );
}

#[test]
#[ignore = "child-process helper: holds one chunk commit's write lock for the contention seam"]
fn held_chunk_commit_child() {
    let mut assignment = String::new();
    std::io::stdin().read_to_string(&mut assignment).unwrap();
    let mut lines = assignment.lines();
    let db = PathBuf::from(lines.next().unwrap());
    let market: i64 = lines.next().unwrap().parse().unwrap();
    let hold_ms: u64 = lines.next().unwrap().parse().unwrap();
    let held_marker = PathBuf::from(lines.next().unwrap());
    let (handle, _state) = AaveUpdaterDb::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let scope = scope(&db, market);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&scope)).unwrap();
    let holder = RunHolder::admit(&handle, &registry, guard, &run_start("finalized")).unwrap();
    let height = i64::try_from(SEED_HEIGHT + 1).unwrap();
    holder
        .fenced_status(|transaction| {
            let cursor = read_market_cursor(transaction, &scope, market)?;
            transaction.execute(
                "UPDATE aave_v3_markets SET last_update_block = ?1, \
                 last_update_block_hash = ?2 WHERE id = ?3",
                params![height, render(hash_at(SEED_HEIGHT + 1)), market],
            )?;
            std::fs::write(&held_marker, b"held").unwrap();
            std::thread::sleep(Duration::from_millis(hold_ms));
            debug_assert_eq!(cursor.height(), Some(SEED_HEIGHT));
            RunRegistry::status_on(
                transaction,
                &holder.run,
                &StatusUpdate {
                    observed_head: Some(height),
                    ..StatusUpdate::default()
                },
                NOW_MS,
            )
        })
        .unwrap();
}
