//! Red-first acceptance for the typed multi-exchange pool backfill writer
//! (ADR-111 D3/D4, ADR-112 D5/D6) against real post-cutover SQLite files: mixed
//! initial heights, the per-scope registry mirror, the origin-first hash-free
//! pool cursor, and the rollback every failure owes across every exchange.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::Cell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::{run_pool_chunk, PoolChunkApply, PoolChunkError, PoolChunkEvidence, PoolChunkWriter};
use crate::liquidity_updater::LiquidityWriteSet;
use crate::pool_updater::PoolUpdaterDb;
use crate::sync::continuous::catch_up::ChunkCommitError;
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::lifecycle::{CursorOrigin, Lifecycle, Mode, StopReason};
use crate::sync::registry::{RunOutcome, RunRecord, RunRegistry, RunStart, StatusUpdate};
use crate::sync::{probe, FenceProbe, ProjectionId, ProjectionWriterGuard, TerminalDisposition};
use crate::BlockLog;
use crate::DbError;

const CHAIN: i64 = 1;

fn chain_column() -> i64 {
    CHAIN
}

fn request(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("pool".to_string()),
        pending_action_resolved: false,
        now_ms,
    }
}

fn exchange(db: &Path, exchange_id: i64) -> ProjectionId {
    ProjectionId::pool_exchange(db, chain_column(), exchange_id).unwrap()
}

fn market(db: &Path, market_id: i64) -> ProjectionId {
    ProjectionId::aave_market(db, market_id).unwrap()
}

/// The run's own write handle, plus a second connection the assertions read
/// through: the handle is the only door to the writer, so a test that needs the
/// committed state reads it the way an operator's read-only handle would.
fn fresh(dir: &Path) -> (PathBuf, PoolUpdaterDb<'static>, Connection) {
    let path = dir.join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
    handle
        .lock()
        .execute_batch("PRAGMA foreign_keys=ON")
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    (path, handle, conn)
}

fn insert_exchange(
    conn: &Connection,
    exchange_id: i64,
    chain_id: i64,
    marker: Option<i64>,
    origin: Option<CursorOrigin>,
) {
    conn.execute(
        "INSERT INTO exchanges \
         (id, chain_id, name, active, last_update_block, factory, deployer, cursor_origin) \
         VALUES (?1, ?2, ?3, 1, ?4, ?5, NULL, ?6)",
        params![
            exchange_id,
            chain_id,
            format!("exchange-{exchange_id}"),
            marker,
            format!("0x{exchange_id:040x}"),
            origin.map(CursorOrigin::as_str)
        ],
    )
    .unwrap();
}

fn cold_boot(conn: &Connection, exchange_id: i64) {
    insert_exchange(
        conn,
        exchange_id,
        chain_column(),
        None,
        Some(CursorOrigin::ColdBoot),
    );
}

fn forward(conn: &Connection, exchange_id: i64, marker: i64) {
    insert_exchange(
        conn,
        exchange_id,
        chain_column(),
        Some(marker),
        Some(CursorOrigin::Forward),
    );
}

fn registry(db: &Path) -> RunRegistry {
    RunRegistry::new(db).unwrap()
}

fn acquire<'db>(
    handle: &'db PoolUpdaterDb<'db>,
    registry: &RunRegistry,
    database: &Path,
    scopes: &[ProjectionId],
    now_ms: i64,
) -> PoolChunkWriter<'db> {
    let guard = ProjectionWriterGuard::acquire(database, scopes).unwrap();
    PoolChunkWriter::acquire(handle, registry, guard, &request(now_ms)).unwrap()
}

fn exchange_row(conn: &Connection, exchange_id: i64) -> (i64, Option<i64>, Option<String>) {
    conn.query_row(
        "SELECT chain_id, last_update_block, cursor_origin FROM exchanges WHERE id = ?1",
        params![exchange_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn record(
    registry: &RunRegistry,
    conn: &Connection,
    _db: &Path,
    scope: &ProjectionId,
) -> RunRecord {
    registry
        .load(conn, scope)
        .unwrap()
        .expect("a registry record")
}

fn registry_rows(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn digest(conn: &Connection, query: &str) -> String {
    let mut statement = conn.prepare(query).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for column in 0..columns {
            let value: rusqlite::types::Value = row.get(column).unwrap();
            write!(out, "{value:?},").unwrap();
        }
        out.push('\n');
    }
    out
}

/// Every row a pool chunk may touch: the exchange cursors, the run registry, and
/// the relational table the tests' closures write.
fn committed_state(conn: &Connection) -> String {
    [
        digest(conn, "SELECT * FROM exchanges ORDER BY id"),
        digest(
            conn,
            "SELECT * FROM updater_run_registry ORDER BY projection_key",
        ),
        digest(conn, "SELECT * FROM erc20_tokens ORDER BY id"),
    ]
    .join("\n")
}

/// The chunk's own transaction, reached through this module tree's privacy so a
/// rollback probe can tamper with the state the commit revalidates and still
/// observe what a driver's apply observes.
fn raw<'tx>(apply: &PoolChunkApply<'tx>) -> &'tx Connection {
    apply.transaction
}

fn apply_token(conn: &Connection, token_id: i64) {
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (?1, ?2, ?3, 'token', 'TKN', 18)",
        params![token_id, chain_column(), format!("0x{token_id:040x}")],
    )
    .unwrap();
}

fn keys(scopes: &[super::PoolScope]) -> Vec<String> {
    scopes
        .iter()
        .map(|scope| scope.projection().key())
        .collect()
}

#[test]
fn mixed_initial_heights_commit_to_one_common_end() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    forward(&conn, 2, 5_000);
    let registry = registry(&db);

    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    assert_eq!(keys(writer.scopes()).len(), 2, "both scopes are accounted");
    let cold = writer.cursor(&exchange(&db, 1)).unwrap();
    assert_eq!(cold.origin(), CursorOrigin::ColdBoot);
    assert_eq!(cold.height(), None);
    assert_eq!(cold.chain_id(), 1);
    let hot = writer.cursor(&exchange(&db, 2)).unwrap();
    assert_eq!(hot.origin(), CursorOrigin::Forward);
    assert_eq!(hot.height(), Some(5_000));

    let committed = writer
        .chunk(
            PoolChunkEvidence::new(5_010)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 5_001),
        )
        .unwrap()
        .commit(
            |apply| {
                apply_token(raw(apply), 1);
                Ok(())
            },
            1_500,
        )
        .unwrap();

    assert_eq!(
        exchange_row(&conn, 1),
        (chain_column(), Some(5_010), Some("continuous".to_string())),
        "a cold-boot exchange joins the run at the common end"
    );
    assert_eq!(
        exchange_row(&conn, 2),
        (chain_column(), Some(5_010), Some("continuous".to_string()))
    );
    for scope in committed.scopes() {
        assert_eq!(scope.cursor().height(), Some(5_010));
        assert_eq!(scope.cursor().origin(), CursorOrigin::Continuous);
    }
    assert_eq!(
        committed.cursor(&exchange(&db, 1)).unwrap().height(),
        Some(5_010)
    );

    let first = record(&registry, &conn, &db, &exchange(&db, 1));
    let second = record(&registry, &conn, &db, &exchange(&db, 2));
    assert_eq!(first.run_id, second.run_id, "one run identity, every scope");
    assert_eq!(first.writer_epoch, second.writer_epoch);
    for mirrored in [&first, &second] {
        assert_eq!(mirrored.cursor, Some(5_010));
        assert_eq!(mirrored.cursor_hash, None, "a pool cursor has no hash");
        assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Continuous));
        assert_eq!(mirrored.lifecycle, Lifecycle::CatchingUp);
        assert_eq!(mirrored.heartbeat_at_ms, Some(1_500));
        assert_eq!(
            mirrored.evidence.rows, None,
            "pool backfill writes no evidence"
        );
    }
    let tokens: i64 = conn
        .query_row("SELECT COUNT(*) FROM erc20_tokens", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        tokens, 1,
        "the relational apply committed with every cursor"
    );
    assert_eq!(
        writer.cursor(&exchange(&db, 2)).unwrap().height(),
        Some(5_010)
    );
}

#[test]
fn a_cold_boot_exchange_starts_at_block_one_and_commits_forward() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    let registry = registry(&db);
    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);

    writer
        .chunk(PoolChunkEvidence::new(10).starting(exchange(&db, 1), 1))
        .unwrap()
        .commit(|_apply| Ok(()), 1_100)
        .unwrap();

    assert_eq!(
        exchange_row(&conn, 1),
        (chain_column(), Some(10), Some("continuous".to_string()))
    );
    let mirrored = record(&registry, &conn, &db, &exchange(&db, 1));
    assert_eq!(mirrored.cursor, Some(10));
    assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(mirrored.cursor_hash, None);
}

#[test]
fn a_journal_free_chunk_states_continuous_and_clears_the_anchor_it_cannot_prove() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, 1, 900);
    conn.execute(
        "UPDATE exchanges SET last_update_block_hash = ?1 WHERE id = 1",
        params!["0x2222222222222222222222222222222222222222222222222222222222222222"],
    )
    .unwrap();
    let registry = registry(&db);
    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);

    writer
        .chunk(PoolChunkEvidence::new(950).starting(exchange(&db, 1), 901))
        .unwrap()
        .commit(|_apply| Ok(()), 1_100)
        .unwrap();

    let stored: (Option<i64>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin FROM exchanges \
             WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        (Some(950), None, Some("continuous".to_string())),
        "a journal-free chunk states the adoption it crossed and no anchor it cannot prove"
    );
    let mirrored = record(&registry, &conn, &db, &exchange(&db, 1));
    assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(mirrored.cursor, Some(950));
}

#[test]
fn an_empty_relational_apply_still_advances_every_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    forward(&conn, 2, 900);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 2), exchange(&db, 1)],
        1_000,
    );

    let committed = writer
        .chunk(
            PoolChunkEvidence::new(1_000)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 901),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 1_500)
        .unwrap();

    assert_eq!(committed.records().len(), 2);
    assert_eq!(exchange_row(&conn, 1).1, Some(1_000));
    assert_eq!(exchange_row(&conn, 2).1, Some(1_000));
}

#[test]
fn a_moved_per_scope_mirror_refuses_before_the_apply() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    forward(&conn, 2, 5_000);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let chunk = writer
        .chunk(
            PoolChunkEvidence::new(5_010)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 5_001),
        )
        .unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET cursor = 9_999 \
         WHERE projection_key = 'pool-exchange:1:2'",
        [],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(5_000)
                    && moved.expected.origin == Some(CursorOrigin::Forward)
                    && moved.current.height == Some(9_999)
        ),
        "the moved scope's own mirror is the refusal, got {error:?}"
    );
    assert!(!applied.get(), "a moved mirror never reaches the apply");
    assert_eq!(committed_state(&conn), before);
    assert_eq!(
        writer.cursor(&exchange(&db, 2)).unwrap().height(),
        Some(5_000)
    );
}

#[test]
fn a_mirror_moved_during_the_apply_rolls_back_every_exchange() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let chunk = writer
        .chunk(
            PoolChunkEvidence::new(400)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 1),
        )
        .unwrap();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply_token(raw(apply), 3);
                raw(apply)
                    .execute(
                        "UPDATE updater_run_registry SET cursor = 399 \
                         WHERE projection_key = 'pool-exchange:1:1'",
                        [],
                    )
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::CursorMoved(ref moved) if moved.current.height == Some(399)),
        "the last-before-commit mirror write catches the move, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the closure's mirror move and the apply roll back with the chunk"
    );
}

#[test]
fn a_superseded_run_identity_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let chunk = writer
        .chunk(
            PoolChunkEvidence::new(200)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 1),
        )
        .unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242 \
         WHERE projection_key = 'pool-exchange:1:2'",
        [],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::StaleWriter { .. }),
        "got {error:?}"
    );
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_replaced_fence_in_one_scope_rolls_back_every_exchange() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let chunk = writer
        .chunk(
            PoolChunkEvidence::new(800)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 1),
        )
        .unwrap();
    let path = exchange(&db, 2).lock_path();
    std::fs::remove_file(&path).unwrap();
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)
        .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::FenceCompromised { .. }),
        "one replaced scope fence compromises the whole chunk, got {error:?}"
    );
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_fence_replaced_during_the_apply_rolls_back_every_exchange() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let chunk = writer
        .chunk(
            PoolChunkEvidence::new(810)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 1),
        )
        .unwrap();
    let path = exchange(&db, 1).lock_path();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply_token(raw(apply), 8);
                std::fs::remove_file(&path).unwrap();
                std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::FenceCompromised { .. }),
        "got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn one_exchange_marker_move_rolls_back_every_exchange() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    forward(&conn, 2, 5_000);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let chunk = writer
        .chunk(
            PoolChunkEvidence::new(5_010)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 5_001),
        )
        .unwrap();
    conn.execute(
        "UPDATE exchanges SET last_update_block = 5_005 WHERE id = 2",
        [],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(5_000) && moved.current.height == Some(5_005)
        ),
        "the moved exchange row is a moved cursor, got {error:?}"
    );
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
    assert_eq!(
        exchange_row(&conn, 1).1,
        None,
        "the other exchange never commits"
    );
}

#[test]
fn a_marker_moved_during_the_apply_rolls_back_the_other_exchange() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    forward(&conn, 2, 4_000);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let chunk = writer
        .chunk(
            PoolChunkEvidence::new(4_010)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 4_001),
        )
        .unwrap();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply_token(raw(apply), 9);
                raw(apply)
                    .execute(
                        "UPDATE exchanges SET last_update_block = 3_999 WHERE id = 2",
                        [],
                    )
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::CursorMoved(_)), "got {error:?}");
    assert_eq!(
        committed_state(&conn),
        before,
        "the closure's marker move and the apply roll back with every exchange"
    );
}

#[test]
fn a_multi_scope_stop_finishes_every_record_and_releases_every_fence() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    writer
        .chunk(
            PoolChunkEvidence::new(110)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 1),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 1_500)
        .unwrap();

    let records = writer
        .stop(
            RunOutcome {
                reason: StopReason::TargetComplete,
                last_error: None,
            },
            3_000,
        )
        .unwrap();

    assert_eq!(records.len(), 2);
    for stopped in &records {
        assert_eq!(stopped.lifecycle, Lifecycle::Stopped);
        assert_eq!(stopped.stop_reason, Some(StopReason::TargetComplete));
        assert_eq!(stopped.disposition, TerminalDisposition::Clean);
        assert_eq!(stopped.stopped_at_ms, Some(3_000));
        assert_eq!(stopped.cursor, Some(110));
        assert_eq!(stopped.cursor_origin, Some(CursorOrigin::Continuous));
    }
    assert_eq!(records[0].run_id, records[1].run_id);
    assert_eq!(
        record(&registry, &conn, &db, &exchange(&db, 2)),
        records[1],
        "the stop lands on every scoped record"
    );
    assert_eq!(
        exchange_row(&conn, 1).1,
        Some(110),
        "a stop moves no cursor"
    );

    ProjectionWriterGuard::acquire_with_retry(
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        Duration::ZERO,
    )
    .expect("a stopped writer releases every fence it held");
}

#[test]
fn a_sorted_guard_dedups_the_scopes_it_holds() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let guard = ProjectionWriterGuard::acquire(
        &db,
        &[exchange(&db, 2), exchange(&db, 1), exchange(&db, 1)],
    )
    .unwrap();

    let writer = PoolChunkWriter::acquire(&handle, &registry, guard, &request(1_000)).unwrap();

    assert_eq!(
        keys(writer.scopes()),
        vec![
            "pool-exchange:1:1".to_string(),
            "pool-exchange:1:2".to_string()
        ],
        "the guard holds one sorted, deduplicated scope per exchange"
    );
    assert_eq!(registry_rows(&conn), 2, "one record per held scope");
}

#[test]
fn missing_and_duplicate_scope_updates_are_scope_shape_refusals() {
    let dir = TempDir::new().unwrap();
    let (db, _handle, mut conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let guard = ProjectionWriterGuard::acquire(&db, &[exchange(&db, 1), exchange(&db, 2)]).unwrap();
    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    let key = exchange(&db, 1).key();
    let other = exchange(&db, 2).key();
    let update = StatusUpdate {
        observed_head: Some(50),
        ..StatusUpdate::default()
    };

    let missing =
        RunRegistry::scope_status_on(&conn, &run, &[(key.clone(), update.clone())], 1_500)
            .unwrap_err();
    assert!(
        matches!(missing, SyncError::ScopeShape { .. }),
        "a missing scope update refuses, got {missing:?}"
    );

    let duplicated = RunRegistry::scope_status_on(
        &conn,
        &run,
        &[(key.clone(), update.clone()), (key.clone(), update.clone())],
        1_500,
    )
    .unwrap_err();
    assert!(matches!(duplicated, SyncError::ScopeShape { .. }));

    let empty = RunRegistry::scope_status_on(&conn, &run, &[], 1_500).unwrap_err();
    assert!(matches!(empty, SyncError::ScopeShape { .. }));

    let claim = CursorClaim::new(None, None, None, Some(CursorOrigin::ColdBoot));
    let partial_claims = RunRegistry::scope_chunk_status_on(
        &conn,
        &run,
        &[(key.clone(), claim.clone())],
        &[
            (key.clone(), update.clone()),
            (other.clone(), update.clone()),
        ],
        1_500,
    )
    .unwrap_err();
    assert!(
        matches!(partial_claims, SyncError::ScopeShape { .. }),
        "a missing claim refuses before any record moves, got {partial_claims:?}"
    );

    let records = RunRegistry::scope_status_on(
        &conn,
        &run,
        &[(other, update.clone()), (key, update)],
        1_500,
    )
    .unwrap();
    assert_eq!(records.len(), 2);
    for scoped in &records {
        assert_eq!(scoped.observed_head, Some(50));
        assert_eq!(scoped.heartbeat_at_ms, Some(1_500));
    }
}

#[test]
fn a_guard_with_foreign_or_mixed_chain_scopes_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    let registry = registry(&db);

    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();
    let foreign = PoolChunkWriter::acquire(&handle, &registry, guard, &request(1_000)).unwrap_err();
    assert!(
        matches!(foreign, SyncError::ScopeShape { .. }),
        "got {foreign:?}"
    );

    let one = ProjectionId::pool_exchange(&db, 1, 1).unwrap();
    let five = ProjectionId::pool_exchange(&db, 5, 2).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[one, five]).unwrap();
    let mixed = PoolChunkWriter::acquire(&handle, &registry, guard, &request(1_000)).unwrap_err();
    assert!(
        matches!(mixed, SyncError::ScopeShape { .. }),
        "one run drives one chain, got {mixed:?}"
    );
    assert_eq!(
        registry_rows(&conn),
        0,
        "a refused acquisition writes no record"
    );
}

#[test]
fn an_exchange_row_on_another_chain_refuses_acquisition() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    insert_exchange(&conn, 1, 5, None, Some(CursorOrigin::ColdBoot));
    let registry = registry(&db);
    let guard = ProjectionWriterGuard::acquire(&db, &[exchange(&db, 1)]).unwrap();

    let error = PoolChunkWriter::acquire(&handle, &registry, guard, &request(1_000)).unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.chain == Some(1) && moved.current.chain == Some(5)
        ),
        "a row on another chain than its scope names is a moved cursor, got {error:?}"
    );
    assert_eq!(registry_rows(&conn), 0);
}

#[test]
fn a_missing_exchange_row_rolls_back_the_admission() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    let registry = registry(&db);
    let guard = ProjectionWriterGuard::acquire(&db, &[exchange(&db, 9)]).unwrap();

    let error = PoolChunkWriter::acquire(&handle, &registry, guard, &request(1_000)).unwrap_err();

    assert!(
        matches!(error, SyncError::Db(DbError::MissingRow(_))),
        "got {error:?}"
    );
    assert_eq!(
        registry_rows(&conn),
        0,
        "the admitted run rolls back with the read"
    );
}

#[test]
fn an_unresumable_origin_refuses_toward_a_reset() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    insert_exchange(&conn, 1, chain_column(), None, None);
    let registry = registry(&db);
    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);
    assert_eq!(
        writer.cursor(&exchange(&db, 1)).unwrap().origin(),
        CursorOrigin::Unknown,
        "a row with no recorded origin is the ambiguous state"
    );

    let error = writer
        .chunk(PoolChunkEvidence::new(10).starting(exchange(&db, 1), 1))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::ResetRequired,
            ..
        }
    ));
    assert_eq!(
        ChunkRefusal::ResetRequired.stop_reason(),
        StopReason::ResetRequired
    );
    assert_eq!(exchange_row(&conn, 1).1, None, "nothing moved");
}

#[test]
fn a_continuous_origin_resumes_where_its_anchor_states() {
    let dir = TempDir::new().unwrap();
    let (db, _handle, _conn) = fresh(dir.path());
    let scope = super::PoolScope {
        projection: exchange(&db, 1),
        cursor: super::PoolCursor {
            exchange_id: 1,
            chain_id: 1,
            height: Some(100),
            origin: CursorOrigin::Continuous,
        },
    };

    let resume = super::resumable(&scope).expect("a proven anchor is a resumable claim");

    assert_eq!(resume.origin(), CursorOrigin::Continuous);
    assert_eq!(resume.height(), Some(100));
}

#[test]
fn malformed_markers_fail_closed() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    insert_exchange(
        &conn,
        1,
        chain_column(),
        Some(40),
        Some(CursorOrigin::ColdBoot),
    );
    let store = registry(&db);
    let mut writer = acquire(&handle, &store, &db, &[exchange(&db, 1)], 1_000);

    let stamped = writer
        .chunk(PoolChunkEvidence::new(100).starting(exchange(&db, 1), 1))
        .unwrap_err();
    assert!(
        matches!(
            stamped,
            SyncError::Refused {
                refusal: ChunkRefusal::PoolMarkerStamped { marker: 40 },
                ..
            }
        ),
        "a cold boot carries no marker, got {stamped:?}"
    );
    assert_eq!(
        ChunkRefusal::PoolMarkerStamped { marker: 40 }.stop_reason(),
        StopReason::InternalFailure
    );

    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    insert_exchange(&conn, 1, chain_column(), None, Some(CursorOrigin::Forward));
    let store = registry(&db);
    let mut writer = acquire(&handle, &store, &db, &[exchange(&db, 1)], 1_000);
    let missing = writer
        .chunk(PoolChunkEvidence::new(100).starting(exchange(&db, 1), 1))
        .unwrap_err();
    assert!(
        matches!(
            missing,
            SyncError::Refused {
                refusal: ChunkRefusal::PoolMarkerMissing,
                ..
            }
        ),
        "a forward origin needs its marker, got {missing:?}"
    );
}

#[test]
fn a_negative_marker_is_malformed_instead_of_clamped() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    insert_exchange(
        &conn,
        1,
        chain_column(),
        Some(-5),
        Some(CursorOrigin::Forward),
    );
    let registry = registry(&db);
    let guard = ProjectionWriterGuard::acquire(&db, &[exchange(&db, 1)]).unwrap();

    let error = PoolChunkWriter::acquire(&handle, &registry, guard, &request(1_000)).unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::Unknown { field, .. } if field == "exchanges.last_update_block"
        ),
        "a negative marker is refused, never clamped to zero, got {error:?}"
    );
    assert_eq!(registry_rows(&conn), 0);
    assert_eq!(exchange_row(&conn, 1).1, Some(-5), "the row is untouched");
}

#[test]
fn a_continuous_request_acquires_the_same_pool_capability() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    let registry = registry(&db);
    let guard = ProjectionWriterGuard::acquire(&db, &[exchange(&db, 1)]).unwrap();
    let continuous = request(1_000);

    let writer = PoolChunkWriter::acquire(&handle, &registry, guard, &continuous)
        .expect("the unified engine's mode is data on one capability, not a second pipeline");

    assert_eq!(writer.scopes().len(), 1);
    assert_eq!(
        registry_rows(&conn),
        1,
        "the run is admitted under its own mode"
    );
}

#[test]
fn an_overlapping_acquisition_refuses_the_whole_guard_and_leaks_no_fence() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let _second = acquire(&handle, &registry, &db, &[exchange(&db, 2)], 1_000);

    let refused = ProjectionWriterGuard::acquire_with_retry(
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        matches!(refused, SyncError::MarketHeld { .. }),
        "the held scope refuses the whole sorted acquisition, got {refused:?}"
    );
    assert_eq!(
        registry_rows(&conn),
        1,
        "a refused guard writes no record for the scopes it did not take"
    );
    ProjectionWriterGuard::acquire_with_retry(&db, &[exchange(&db, 1)], Duration::ZERO)
        .expect("the prefix the refused acquisition took is released");
    let held = ProjectionWriterGuard::acquire_with_retry(&db, &[exchange(&db, 2)], Duration::ZERO)
        .unwrap_err();
    assert!(
        matches!(held, SyncError::MarketHeld { .. }),
        "the scope the running writer holds stays held, got {held:?}"
    );
}

#[test]
fn disjoint_pool_runs_proceed_independently() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    forward(&conn, 2, 7_000);
    let registry = registry(&db);
    let mut first = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);
    let mut second = acquire(&handle, &registry, &db, &[exchange(&db, 2)], 1_100);

    first
        .chunk(PoolChunkEvidence::new(20).starting(exchange(&db, 1), 1))
        .unwrap()
        .commit(|_apply| Ok(()), 1_500)
        .unwrap();
    second
        .chunk(PoolChunkEvidence::new(7_010).starting(exchange(&db, 2), 7_001))
        .unwrap()
        .commit(|_apply| Ok(()), 1_600)
        .unwrap();

    assert_eq!(exchange_row(&conn, 1).1, Some(20));
    assert_eq!(exchange_row(&conn, 2).1, Some(7_010));
    let left = record(&registry, &conn, &db, &exchange(&db, 1));
    let right = record(&registry, &conn, &db, &exchange(&db, 2));
    assert_ne!(left.run_id, right.run_id, "disjoint runs are disjoint runs");
    assert_eq!(left.cursor, Some(20));
    assert_eq!(right.cursor, Some(7_010));
}

#[test]
fn a_second_chunk_resumes_every_scope_from_the_committed_marker() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    forward(&conn, 2, 50);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );

    writer
        .chunk(
            PoolChunkEvidence::new(60)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 51),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 1_100)
        .unwrap();
    assert_eq!(writer.cursor(&exchange(&db, 1)).unwrap().height(), Some(60));

    let resumed = writer
        .chunk(
            PoolChunkEvidence::new(70)
                .starting(exchange(&db, 1), 61)
                .starting(exchange(&db, 2), 61),
        )
        .unwrap();

    resumed.commit(|_apply| Ok(()), 1_200).unwrap();

    assert_eq!(exchange_row(&conn, 1).1, Some(70));
    assert_eq!(exchange_row(&conn, 2).1, Some(70));
    for scope in [1, 2] {
        let mirrored = record(&registry, &conn, &db, &exchange(&db, scope));
        assert_eq!(mirrored.cursor, Some(70));
        assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Continuous));
    }
}

#[test]
fn a_pool_chunk_names_each_scope_exactly_once() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );

    let missing = writer
        .chunk(PoolChunkEvidence::new(100).starting(exchange(&db, 1), 1))
        .unwrap_err();
    assert!(
        matches!(missing, SyncError::ScopeShape { .. }),
        "got {missing:?}"
    );

    let duplicated = writer
        .chunk(
            PoolChunkEvidence::new(100)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 1), 1),
        )
        .unwrap_err();
    assert!(matches!(duplicated, SyncError::ScopeShape { .. }));
    assert_eq!(
        PoolChunkEvidence::new(100)
            .starting(exchange(&db, 1), 1)
            .terminal(),
        100
    );
}

#[test]
fn every_scope_is_validated_forward_from_its_own_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, 1, 1_000);
    forward(&conn, 2, 5_000);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );

    let gap = writer
        .chunk(
            PoolChunkEvidence::new(5_010)
                .starting(exchange(&db, 1), 1_001)
                .starting(exchange(&db, 2), 5_002),
        )
        .unwrap_err();
    assert!(
        matches!(
            gap,
            SyncError::Refused {
                refusal: ChunkRefusal::Gap {
                    first: 5_002,
                    stored: 5_000
                },
                ..
            }
        ),
        "the scope whose start skips a height is refused, got {gap:?}"
    );

    let overlap = writer
        .chunk(
            PoolChunkEvidence::new(5_010)
                .starting(exchange(&db, 1), 1_001)
                .starting(exchange(&db, 2), 5_000),
        )
        .unwrap_err();
    assert!(matches!(
        overlap,
        SyncError::Refused {
            refusal: ChunkRefusal::NotForward {
                first: 5_000,
                stored: 5_000
            },
            ..
        }
    ));

    let advanced = writer
        .chunk(
            PoolChunkEvidence::new(4_000)
                .starting(exchange(&db, 1), 1_001)
                .starting(exchange(&db, 2), 4_000),
        )
        .unwrap_err();
    assert!(matches!(
        advanced,
        SyncError::Refused {
            refusal: ChunkRefusal::AlreadyAdvanced {
                terminal: 4_000,
                stored: 5_000
            },
            ..
        }
    ));
    assert_eq!(exchange_row(&conn, 1).1, Some(1_000), "nothing moved");
    assert_eq!(exchange_row(&conn, 2).1, Some(5_000));
}

#[test]
fn a_terminal_below_a_scopes_first_block_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    let registry = registry(&db);
    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);

    let error = writer
        .chunk(PoolChunkEvidence::new(50).starting(exchange(&db, 1), 100))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::TerminalBelowFirst {
                first: 100,
                terminal: 50
            },
            ..
        }
    ));
}

#[test]
fn acquisition_drops_a_stale_hash_from_the_pool_mirror() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, 1, 130);
    conn.execute(
        "INSERT INTO updater_run_registry (projection_key, database_identity, lifecycle, \
         stop_reason, cursor, cursor_hash, cursor_origin, heartbeat_at_ms, disposition, \
         continuous_eligibility, record_origin, record_version) \
         VALUES ('pool-exchange:1:1', 'identity', 'stopped', 'target_complete', 99, ?1, \
         'forward', 10, 'clean', 'not_evaluated', 'run_owned', 4)",
        params!["0x1111111111111111111111111111111111111111111111111111111111111111"],
    )
    .unwrap();
    let registry = registry(&db);

    let writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);

    let mirrored = record(&registry, &conn, &db, &exchange(&db, 1));
    assert_eq!(mirrored.cursor, Some(130), "the mirror follows the row");
    assert_eq!(
        mirrored.cursor_hash, None,
        "a pool mirror never carries a terminal hash"
    );
    assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(
        writer.cursor(&exchange(&db, 1)).unwrap().height(),
        Some(130)
    );
}

#[test]
fn acquisition_mirrors_a_null_marker_as_no_position() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    conn.execute(
        "INSERT INTO updater_run_registry (projection_key, database_identity, lifecycle, \
         stop_reason, cursor, cursor_hash, cursor_origin, heartbeat_at_ms, disposition, \
         continuous_eligibility, record_origin, record_version) \
         VALUES ('pool-exchange:1:1', 'identity', 'stopped', 'target_complete', 99, ?1, \
         'forward', 10, 'clean', 'not_evaluated', 'run_owned', 4)",
        params!["0x1111111111111111111111111111111111111111111111111111111111111111"],
    )
    .unwrap();
    let registry = registry(&db);

    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);

    let mirrored = record(&registry, &conn, &db, &exchange(&db, 1));
    assert_eq!(
        mirrored.cursor, None,
        "a NULL marker has no numeric position to mirror"
    );
    assert_eq!(mirrored.cursor_hash, None);
    assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::ColdBoot));

    writer
        .chunk(PoolChunkEvidence::new(10).starting(exchange(&db, 1), 1))
        .unwrap()
        .commit(|_apply| Ok(()), 1_500)
        .unwrap();
    assert_eq!(exchange_row(&conn, 1).1, Some(10));
}

#[test]
fn a_typed_apply_refusal_keeps_its_own_error_and_rolls_back_every_exchange() {
    #[derive(Debug, PartialEq, Eq)]
    enum DriverRefusal {
        VerificationFailed(u64),
    }

    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, 1);
    cold_boot(&conn, 2);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, 1), exchange(&db, 2)],
        1_000,
    );
    let before = committed_state(&conn);

    let error = writer
        .chunk(
            PoolChunkEvidence::new(810)
                .starting(exchange(&db, 1), 1)
                .starting(exchange(&db, 2), 1),
        )
        .unwrap()
        .commit_with(
            |apply| {
                apply_token(raw(apply), 1);
                Err::<(), DriverRefusal>(DriverRefusal::VerificationFailed(810))
            },
            1_200,
        )
        .unwrap_err();

    match error {
        ChunkCommitError::Apply(DriverRefusal::VerificationFailed(height)) => {
            assert_eq!(height, 810, "the driver's own refusal survives the commit");
        }
        other => panic!("a refused apply must keep the driver's error, got {other:?}"),
    }
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_typed_commit_returns_the_applies_own_output_beside_the_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let registry = registry(&db);
    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, ONE_SCOPE)], 1_000);

    let committed = writer
        .chunk(PoolChunkEvidence::new(10).starting(exchange(&db, ONE_SCOPE), 1))
        .unwrap()
        .commit_with(
            |apply| {
                apply_token(raw(apply), 1);
                Ok::<_, std::convert::Infallible>(7_u32)
            },
            1_500,
        )
        .unwrap();

    assert_eq!(
        committed.output(),
        &7,
        "the apply's own report is the commit's output, not an outer capture"
    );
    assert_eq!(
        exchange_row(&conn, ONE_SCOPE).1,
        Some(10),
        "the same commit lands the cursor"
    );
}

#[test]
fn the_typed_commit_error_states_the_half_that_failed() {
    let apply: ChunkCommitError<&str> = ChunkCommitError::Apply("diverged at 810");
    assert_eq!(apply.to_string(), "diverged at 810");
    let sync: ChunkCommitError<&str> = ChunkCommitError::Sync(SyncError::NoScopes);
    assert_eq!(sync.to_string(), SyncError::NoScopes.to_string());
}

fn token_rows(conn: &Connection) -> String {
    digest(conn, "SELECT * FROM erc20_tokens ORDER BY id")
}

const ONE_SCOPE: i64 = 1;

#[test]
fn one_scope_chunk_commits_its_rows_and_cursor_together() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let projection = exchange(&db, ONE_SCOPE);

    let completion = run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(900).starting(projection.clone(), 1),
        &request(1_000),
        |apply| {
            apply_token(raw(apply), 7);
            Ok::<(), DbError>(())
        },
    )
    .unwrap();

    assert_eq!(
        exchange_row(&conn, ONE_SCOPE),
        (chain_column(), Some(900), Some("continuous".to_string())),
        "the rows and the range end land in one chunk"
    );
    assert!(!token_rows(&conn).is_empty(), "the apply's rows committed");
    assert_eq!(
        completion.chunk().cursor(&projection).unwrap().height(),
        Some(900)
    );
    let terminal = &completion.records()[0];
    assert_eq!(terminal.lifecycle, Lifecycle::Stopped);
    assert_eq!(terminal.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(terminal.disposition, TerminalDisposition::Clean);
    assert!(
        matches!(probe(&projection.lock_path()).unwrap(), FenceProbe::Free(_)),
        "a stopped run releases its fence"
    );
}

#[test]
fn an_empty_chunk_advances_the_cursor_alone() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let projection = exchange(&db, ONE_SCOPE);

    run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(900).starting(projection.clone(), 1),
        &request(1_000),
        |_apply| Ok::<(), DbError>(()),
    )
    .unwrap();

    assert_eq!(
        exchange_row(&conn, ONE_SCOPE),
        (chain_column(), Some(900), Some("continuous".to_string()))
    );
    assert_eq!(token_rows(&conn), "", "an empty chunk writes no rows");
}

#[test]
fn a_refused_apply_rolls_every_row_back_and_records_the_failure() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let projection = exchange(&db, ONE_SCOPE);
    let before = exchange_row(&conn, ONE_SCOPE);
    let refusal = DbError::Decode("the driver refused the chunk".to_string());
    let stated = refusal.to_string();

    let failure = run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(900).starting(projection.clone(), 1),
        &request(1_000),
        |apply| {
            apply_token(raw(apply), 7);
            Err::<(), DbError>(refusal)
        },
    )
    .unwrap_err();

    assert!(matches!(failure, PoolChunkError::Commit { .. }));
    assert_eq!(failure.to_string(), stated);
    assert_eq!(token_rows(&conn), "", "the apply's rows rolled back");
    assert_eq!(
        exchange_row(&conn, ONE_SCOPE),
        before,
        "the cursor stayed put"
    );
    let record = record(&registry(&db), &conn, &db, &projection);
    assert_eq!(record.lifecycle, Lifecycle::Failed);
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(
        record.last_error.as_deref(),
        Some(stated.as_str()),
        "the terminal record carries the original error text"
    );
    assert!(
        matches!(probe(&projection.lock_path()).unwrap(), FenceProbe::Free(_)),
        "no active run is abandoned with its fence released"
    );
}

#[test]
fn a_refused_chunk_validation_records_its_terminal_outcome() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, ONE_SCOPE, 500);
    let projection = exchange(&db, ONE_SCOPE);
    let applied = Cell::new(false);

    let failure = run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(500).starting(projection.clone(), 499),
        &request(1_000),
        |_apply| {
            applied.set(true);
            Ok::<(), DbError>(())
        },
    )
    .unwrap_err();

    assert!(!applied.get(), "a refused chunk never reaches the apply");
    match failure.attempt() {
        Some(ChunkCommitError::Sync(SyncError::Refused {
            refusal: ChunkRefusal::AlreadyAdvanced { terminal, stored },
            ..
        })) => assert_eq!((*terminal, *stored), (500, 500)),
        other => panic!("a validation refusal must be its own typed refusal, got {other:?}"),
    }
    assert_eq!(
        exchange_row(&conn, ONE_SCOPE),
        (chain_column(), Some(500), Some("forward".to_string()))
    );
    let record = record(&registry(&db), &conn, &db, &projection);
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    assert!(
        record
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("at or below the stored cursor")),
        "the refusal's own words reach the record, got {:?}",
        record.last_error
    );
}

#[test]
fn a_second_forward_chunk_runs_after_a_clean_one() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let projection = exchange(&db, ONE_SCOPE);

    run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(10).starting(projection.clone(), 1),
        &request(1_000),
        |apply| {
            apply_token(raw(apply), 7);
            Ok::<(), DbError>(())
        },
    )
    .unwrap();
    let second = run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(20).starting(projection.clone(), 11),
        &request(2_000),
        |apply| {
            apply_token(raw(apply), 8);
            Ok::<(), DbError>(())
        },
    )
    .unwrap();

    assert_eq!(
        exchange_row(&conn, ONE_SCOPE),
        (chain_column(), Some(20), Some("continuous".to_string()))
    );
    assert_eq!(
        second.records()[0].stop_reason,
        Some(StopReason::TargetComplete)
    );
    assert_eq!(
        token_rows(&conn).lines().count(),
        2,
        "both chunks' rows are present"
    );
}

#[test]
fn a_non_file_handle_is_refused_before_any_fence() {
    let dir = TempDir::new().unwrap();
    let (memory, _state) = PoolUpdaterDb::open(Path::new(":memory:")).unwrap();
    let projection = exchange(dir.path(), ONE_SCOPE);

    let failure = run_pool_chunk(
        &memory,
        &projection,
        PoolChunkEvidence::new(10).starting(projection.clone(), 1),
        &request(1_000),
        |_apply| Ok::<(), DbError>(()),
    )
    .unwrap_err();

    assert!(
        matches!(failure, PoolChunkError::Sync(_)),
        "a handle with no file identity owes no terminal record, got {failure:?}"
    );
    assert!(
        matches!(probe(&projection.lock_path()).unwrap(), FenceProbe::Missing),
        "no fence is taken"
    );
}

#[test]
fn a_handle_for_another_database_is_refused() {
    let dir = TempDir::new().unwrap();
    let (_first, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let other = dir.path().join("other.db");
    crate::create_new_database(&other).unwrap();
    let projection = exchange(&other, ONE_SCOPE);

    let failure = run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(10).starting(projection.clone(), 1),
        &request(1_000),
        |_apply| Ok::<(), DbError>(()),
    )
    .unwrap_err();

    assert!(
        matches!(
            failure,
            PoolChunkError::Sync(SyncError::DatabaseMismatch { .. })
        ),
        "the handle and the projection must name one file, got {failure:?}"
    );
}

#[test]
fn the_typed_runner_error_retains_both_halves() {
    let commit: PoolChunkError<&str> = PoolChunkError::Commit {
        attempt: Box::new(ChunkCommitError::Apply("diverged at 810")),
    };
    assert_eq!(commit.to_string(), "diverged at 810");
    let stop_only: PoolChunkError<&str> = PoolChunkError::Stop {
        attempt: None,
        stop: SyncError::NoScopes,
    };
    assert_eq!(
        stop_only.to_string(),
        format!(
            "the committed chunk's terminal record failed: {}",
            SyncError::NoScopes
        )
    );
    let both: PoolChunkError<&str> = PoolChunkError::Stop {
        attempt: Some(Box::new(ChunkCommitError::Apply("diverged at 810"))),
        stop: SyncError::NoScopes,
    };
    let stated = both.to_string();
    assert!(stated.contains("diverged at 810"), "got {stated}");
    assert!(
        stated.contains(&SyncError::NoScopes.to_string()),
        "got {stated}"
    );
}

/// The successor identity a stop can actually meet: the record moves WITH the
/// chunk's own commit, because the fence admits no second writer while this run
/// lives and an apply-side rewrite alone is revalidated by the chunk's status
/// write before the commit. The trigger states that ordering deterministically.
const SUCCESSOR_TAKES_THE_RECORD: &str = "\
CREATE TRIGGER a_successor_takes_the_record AFTER INSERT ON updater_run_registry \
BEGIN \
  UPDATE updater_run_registry \
     SET run_id = run_id + 1, writer_epoch = writer_epoch + 1 \
   WHERE projection_key = NEW.projection_key; \
END";

#[test]
fn a_stop_that_finds_a_successor_reports_it_and_leaves_the_chunk_committed() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let projection = exchange(&db, ONE_SCOPE);

    let failure = run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(900).starting(projection.clone(), 1),
        &request(1_000),
        |apply| {
            apply_token(raw(apply), 7);
            raw(apply)
                .execute_batch(SUCCESSOR_TAKES_THE_RECORD)
                .map_err(DbError::Sqlite)
        },
    )
    .unwrap_err();

    match failure {
        PoolChunkError::Stop {
            attempt: None,
            stop: SyncError::StaleWriter { .. },
        } => {}
        other => panic!("a superseded terminal write must keep the chunk, got {other:?}"),
    }
    assert_eq!(
        exchange_row(&conn, ONE_SCOPE),
        (chain_column(), Some(900), Some("continuous".to_string())),
        "the chunk committed before the terminal write was attempted"
    );
    assert!(!token_rows(&conn).is_empty(), "the apply's rows committed");
    let record = record(&registry(&db), &conn, &db, &projection);
    assert_eq!(record.stop_reason, None, "no terminal outcome was recorded");
    assert_eq!(record.lifecycle, Lifecycle::CatchingUp);
    assert_eq!(record.stopped_at_ms, None);
    assert!(
        matches!(probe(&projection.lock_path()).unwrap(), FenceProbe::Free(_)),
        "the failed terminal write still releases the fence"
    );
}

#[test]
fn an_apply_that_moves_the_record_rolls_back_and_records_the_failure() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    cold_boot(&conn, ONE_SCOPE);
    let projection = exchange(&db, ONE_SCOPE);

    let failure = run_pool_chunk(
        &handle,
        &projection,
        PoolChunkEvidence::new(900).starting(projection.clone(), 1),
        &request(1_000),
        |apply| {
            apply_token(raw(apply), 7);
            raw(apply)
                .execute_batch(
                    "UPDATE updater_run_registry                      SET run_id = run_id + 1, writer_epoch = writer_epoch + 1",
                )
                .map_err(DbError::Sqlite)
        },
    )
    .unwrap_err();

    assert!(
        matches!(
            failure.attempt(),
            Some(ChunkCommitError::Sync(SyncError::StaleWriter { .. }))
        ),
        "the chunk's own status write revalidates the run identity, got {failure:?}"
    );
    assert_eq!(
        token_rows(&conn),
        "",
        "a tampered chunk rolls every row back"
    );
    assert_eq!(
        exchange_row(&conn, ONE_SCOPE),
        (chain_column(), None, Some("cold_boot".to_string())),
        "the cursor stayed put"
    );
    let record = record(&registry(&db), &conn, &db, &projection);
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
}

const SECOND_SCOPE: i64 = 2;

fn follow_anchor(height: u64) -> degenbot_core::canonical_head::ChainAnchor {
    let hash = alloy::primitives::keccak256(format!("pool-chunk-follow:{height}"));
    let parent = alloy::primitives::keccak256(format!("pool-chunk-follow:{}", height - 1));
    degenbot_core::canonical_head::ChainAnchor::new(
        u64::try_from(chain_column()).unwrap(),
        height,
        hash,
        parent,
    )
    .unwrap()
}

fn exchange_anchor_row(
    conn: &Connection,
    exchange_id: i64,
) -> (Option<i64>, Option<String>, Option<String>) {
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin FROM exchanges WHERE id = ?1",
        params![exchange_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn frames(conn: &Connection, exchange_id: i64) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM pool_exchange_continuous_frames \
             WHERE exchange_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    statement
        .query_map(params![exchange_id], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

#[test]
fn a_follow_chunk_names_every_held_scope_and_anchors_each_exchange() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, ONE_SCOPE, 900);
    forward(&conn, SECOND_SCOPE, 900);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, ONE_SCOPE), exchange(&db, SECOND_SCOPE)],
        1_000,
    );
    let anchor = follow_anchor(901);

    let committed = writer
        .chunk(
            PoolChunkEvidence::new(anchor.number())
                .starting(exchange(&db, ONE_SCOPE), 901)
                .starting(exchange(&db, SECOND_SCOPE), 901)
                .following(super::PoolFollowEvidence::new(
                    ONE_SCOPE,
                    anchor,
                    Vec::new(),
                ))
                .following(super::PoolFollowEvidence::new(
                    SECOND_SCOPE,
                    anchor,
                    Vec::new(),
                ))
                .placed_against(902),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 1_500)
        .unwrap();

    for scope in [ONE_SCOPE, SECOND_SCOPE] {
        assert_eq!(
            exchange_anchor_row(&conn, scope),
            (
                Some(901),
                Some(anchor.hash().to_string()),
                Some("continuous".to_string())
            ),
            "every scope states the followed branch's own anchor"
        );
        assert_eq!(
            frames(&conn, scope),
            vec![901],
            "every scope retains the followed block's frame"
        );
        let mirrored = record(&registry, &conn, &db, &exchange(&db, scope));
        assert_eq!(mirrored.cursor, Some(901));
        assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Continuous));
        assert_eq!(
            mirrored.lifecycle,
            Lifecycle::Following,
            "a chunk placed against a head one block above its terminal is following"
        );
    }
    for scope in committed.scopes() {
        assert_eq!(scope.cursor().origin(), CursorOrigin::Continuous);
        assert_eq!(scope.cursor().height(), Some(901));
    }
}

#[test]
fn a_follow_chunk_transitions_a_lagging_run_to_catching_up() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, ONE_SCOPE, 900);
    let registry = registry(&db);
    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, ONE_SCOPE)], 1_000);
    let anchor = follow_anchor(901);

    writer
        .chunk(
            PoolChunkEvidence::new(anchor.number())
                .starting(exchange(&db, ONE_SCOPE), 901)
                .following(super::PoolFollowEvidence::new(
                    ONE_SCOPE,
                    anchor,
                    Vec::new(),
                ))
                .placed_against(950),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 1_500)
        .unwrap();

    let mirrored = record(&registry, &conn, &db, &exchange(&db, ONE_SCOPE));
    assert_eq!(
        mirrored.lifecycle,
        Lifecycle::CatchingUp,
        "the placement is the lag, not the phase: a follow chunk far behind the head is catching up"
    );
}

#[test]
fn a_follow_chunk_that_omits_a_held_scope_refuses_before_the_apply() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, ONE_SCOPE, 900);
    forward(&conn, SECOND_SCOPE, 900);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, ONE_SCOPE), exchange(&db, SECOND_SCOPE)],
        1_000,
    );
    let anchor = follow_anchor(901);
    let before = committed_state(&conn);

    let error = writer
        .chunk(
            PoolChunkEvidence::new(anchor.number())
                .starting(exchange(&db, ONE_SCOPE), 901)
                .starting(exchange(&db, SECOND_SCOPE), 901)
                .following(super::PoolFollowEvidence::new(
                    ONE_SCOPE,
                    anchor,
                    Vec::new(),
                )),
        )
        .expect_err("a follow chunk names every scope it advances");

    assert!(
        matches!(error, SyncError::ScopeShape { .. }),
        "the omitted scope is a shape refusal, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before, "nothing was written");
}

#[test]
fn a_follow_chunk_naming_a_scope_the_writer_does_not_hold_refuses() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, ONE_SCOPE, 900);
    let registry = registry(&db);
    let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, ONE_SCOPE)], 1_000);
    let anchor = follow_anchor(901);

    let error = writer
        .chunk(
            PoolChunkEvidence::new(anchor.number())
                .starting(exchange(&db, ONE_SCOPE), 901)
                .following(super::PoolFollowEvidence::new(
                    ONE_SCOPE,
                    anchor,
                    Vec::new(),
                ))
                .following(super::PoolFollowEvidence::new(
                    SECOND_SCOPE,
                    anchor,
                    Vec::new(),
                )),
        )
        .expect_err("a foreign scope cannot ride a follow chunk");

    assert!(
        matches!(error, SyncError::ScopeShape { .. }),
        "the scope the writer does not hold is a shape refusal, got {error:?}"
    );
}

#[test]
fn a_follow_chunk_whose_scopes_name_two_terminals_refuses() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, ONE_SCOPE, 900);
    forward(&conn, SECOND_SCOPE, 900);
    let registry = registry(&db);
    let mut writer = acquire(
        &handle,
        &registry,
        &db,
        &[exchange(&db, ONE_SCOPE), exchange(&db, SECOND_SCOPE)],
        1_000,
    );

    let error = writer
        .chunk(
            PoolChunkEvidence::new(901)
                .starting(exchange(&db, ONE_SCOPE), 901)
                .starting(exchange(&db, SECOND_SCOPE), 901)
                .following(super::PoolFollowEvidence::new(
                    ONE_SCOPE,
                    follow_anchor(901),
                    Vec::new(),
                ))
                .following(super::PoolFollowEvidence::new(
                    SECOND_SCOPE,
                    follow_anchor(902),
                    Vec::new(),
                )),
        )
        .expect_err("one chunk commits one common terminal");

    assert!(
        matches!(error, SyncError::ScopeShape { .. }),
        "two terminals in one chunk is a shape refusal, got {error:?}"
    );
}

/// Seed one V4 managed pool with a committed map and marker, so a delta refusal
/// can be judged by what the rows and the marker still say.
fn seed_v4_pool(conn: &Connection) {
    for id in [1, 2] {
        apply_token(conn, id);
    }
    conn.execute(
        "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
         VALUES (1, ?1, ?2, 'uniswap_v4', 1)",
        params![format!("0x{:040x}", 9), chain_column()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
         currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing, \
         liquidity_update_block, liquidity_update_log_index) \
         VALUES (1, ?1, ?2, 1, 2, 0, 0, 1000000, 60, 900, 0)",
        params![format!("0x{}", "11".repeat(32)), format!("0x{:040x}", 3)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO managed_pool_liquidity_positions \
         (managed_pool_id, tick, liquidity_net, liquidity_gross) VALUES (1, -120, '5', '5')",
        [],
    )
    .unwrap();
}

fn v4_map_state(conn: &Connection) -> (i64, (Option<i64>, Option<i64>)) {
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM managed_pool_liquidity_positions WHERE managed_pool_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let marker = conn
        .query_row(
            "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v4_pools \
             WHERE managed_pool_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (rows, marker)
}

fn drain_delta(last_event: Option<BlockLog>) -> LiquidityWriteSet {
    LiquidityWriteSet {
        pool_id: 1,
        tick_spacing: 60,
        tick_data: hashbrown::HashMap::new(),
        drained_ticks: vec![-120],
        drained_pool: true,
        last_event,
    }
}

/// B3-C8: the chunk writer's delta door is the door the marker fence did not
/// cover. A marker-free write set through it must be refused with
/// `UnfencedLiquidityWrite` and leave BOTH the map and the marker untouched;
/// the stamped twin through the same door must still apply.
#[test]
fn a_marker_free_delta_through_the_chunk_door_is_refused_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let (db, handle, conn) = fresh(dir.path());
    forward(&conn, 1, 900);
    seed_v4_pool(&conn);
    let before = v4_map_state(&conn);
    assert_eq!(before, (1, (Some(900), Some(0))));
    let registry = registry(&db);

    {
        let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_000);
        let tx = writer
            .chunk(PoolChunkEvidence::new(950).starting(exchange(&db, 1), 901))
            .unwrap();
        // The door the finding names: the chunk apply's own delta persist.
        let refused = tx
            .commit(
                |apply| apply.persist_v4_liquidity_delta(&drain_delta(None)),
                1_100,
            )
            .expect_err("a marker-free delta is refused at the chunk door");
        assert!(
            matches!(
                refused,
                SyncError::Db(DbError::UnfencedLiquidityWrite { pool_id: 1 })
            ),
            "the refusal names the pool and the unfenced class, got {refused:?}"
        );
    }
    assert_eq!(
        v4_map_state(&conn),
        before,
        "the refused write moved neither the map nor the marker"
    );

    // The stamped twin through the same door applies, so the refusal is about
    // the marker and not about the door being unusable.
    {
        let mut writer = acquire(&handle, &registry, &db, &[exchange(&db, 1)], 1_200);
        let tx = writer
            .chunk(PoolChunkEvidence::new(960).starting(exchange(&db, 1), 901))
            .unwrap();
        tx.commit(
            |apply| {
                apply.persist_v4_liquidity_delta(&drain_delta(Some(BlockLog {
                    block: 955,
                    log_index: 3,
                })))
            },
            1_300,
        )
        .unwrap();
    }
    assert_eq!(
        v4_map_state(&conn),
        (0, (Some(955), Some(3))),
        "the stamped delta drained the tick and moved the marker with it"
    );
}
