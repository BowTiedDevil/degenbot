//! No-duplicate-writer contract: one writer per scope, and one write transaction
//! per chunk file (ADR-111 D3, ADR-112 D5/D6).
//!
//! The invariant (`docs/architecture/chunk-atomicity.md`): "At most one connection
//! holds a write transaction on the database during a chunk, and at most one run
//! holds a scope." Two layers carry it, and each is asserted here on the layers
//! that actually own it:
//!
//! - **The scope fence.** `ProjectionWriterGuard` takes every held projection's
//!   exclusive sibling-`flock` fence, and `PoolChunkWriter::acquire` refuses
//!   (`SyncError::MarketHeld`) when a competitor already holds one. A refused
//!   acquisition rolls its own transaction back, so a second writer creates no
//!   partial run record and no exchange-row change.
//! - **The file-level write transaction.** Two `FixtureDb` instances on one file
//!   have SEPARATE in-process mutexes (`parking_lot::Mutex` is per instance), so
//!   the mutex is not the cross-process guard: the chunk's write transaction is,
//!   and a second connection's acquisition blocks on `SQLite`'s file lock and
//!   then returns `SQLITE_BUSY`. No second writer can interleave with a chunk.
//!
//! The third test is the structural companion: it proves the in-process mutex is
//! per-instance, which is WHY the fence and the file lock — not the mutex — are
//! the guards a second writer meets.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::forward;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    CursorOrigin, Mode, PoolChunkWriter, PoolCursor, ProjectionId, ProjectionWriterGuard,
    RunOutcome, RunRegistry, RunStart, StopReason, SyncError,
};
use degenbot_db::{DbError, PoolUpdaterDb};
use degenbot_pool_updater::{PoolSyncError, POOL_SYNC_FAMILY};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use tempfile::TempDir;

const CHAIN: i64 = 1;

/// The exchange's seeded `Forward` claim.
fn seeded_claim(span_from: u64) -> (Option<i64>, Option<String>) {
    (
        Some(i64::try_from(span_from - 1).unwrap()),
        Some(CursorOrigin::Forward.as_str().to_string()),
    )
}

fn run_start(target: &str) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some(target.to_string()),
        family: Some(POOL_SYNC_FAMILY.to_string()),
        pending_action_resolved: false,
        now_ms: forward::RUN_NOW_MS,
    }
}

#[test]
fn a_held_scope_fence_refuses_a_second_writer_and_admits_it_when_released() {
    let capture = forward::surface_capture();
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = capture.span;
    let chunk_size = span.to_block - span.from_block + 1;

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "one-writer.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let projection =
        ProjectionId::pool_exchange(&path, chain_id, exchange_id).expect("the scope's identity");
    let held_key = projection.key();
    let registry = RunRegistry::new(&path).expect("the registry opens beside the database");

    // The first writer: the typed acquisition the driver performs, holding the
    // scope's fence and one admitted run.
    let handle = PoolUpdaterDb::borrow_fixture(&db);
    let holder = {
        let guard = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection))
            .expect("the scope is free");
        PoolChunkWriter::acquire(
            &handle,
            &registry,
            guard,
            &run_start(&span.to_block.to_string()),
        )
        .expect("the first run is admitted")
    };
    assert_eq!(
        forward::registry_rows(&path),
        1,
        "the admitted run states exactly one scoped record"
    );

    // The competitor: the SUPPORTED entry point over the committed capture.
    let transport = CassetteReplayTransport::new(cassette);
    let refused = forward::ForwardRun::to(chain_id, span.to_block, chunk_size)
        .run_on_fixture(&db, transport.as_alloy_provider().provider_arc())
        .expect_err("a held scope refuses the second writer");
    match refused {
        PoolSyncError::Sync(SyncError::MarketHeld {
            projection: named, ..
        }) => assert!(
            named.contains(&held_key),
            "the refusal names the held scope: {named}"
        ),
        other => panic!("a held scope is a typed coordination refusal, got {other:?}"),
    }
    assert_eq!(
        forward::registry_rows(&path),
        1,
        "the refused acquisition created no second run record"
    );
    assert_eq!(
        forward::cursor_row(&path, exchange_id),
        seeded_claim(span.from_block),
        "the refused acquisition moved no cursor"
    );
    assert_eq!(
        transport.served_snapshot().requests,
        0,
        "the fence refusal lands before any chain read"
    );

    // The holder stops cleanly; the fence is released and the same request
    // commits — one writer at a time, never two.
    holder
        .stop(
            RunOutcome {
                reason: StopReason::AdministrativeStop,
                last_error: None,
            },
            forward::RUN_NOW_MS,
        )
        .expect("the holder records its own outcome");
    let committed = forward::ForwardRun::to(chain_id, span.to_block, chunk_size)
        .run_on_fixture(&db, transport.as_alloy_provider().provider_arc())
        .expect("the released scope admits the run");
    assert_eq!(committed.outcome, StopReason::TargetComplete);
    assert_eq!(
        forward::cursor_row(&path, exchange_id).0,
        Some(i64::try_from(span.to_block).unwrap()),
        "the admitted writer advanced the cursor"
    );
}

#[test]
fn a_held_chunk_transaction_serializes_a_second_writer_via_the_file_level_lock() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("one-chunk-tx.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let exchange = db
        .upsert_exchange(
            CHAIN,
            "uniswap_v2",
            alloy::primitives::Address::repeat_byte(0xf1),
            None,
        )
        .expect("the exchange row is writable");
    db.set_exchange_active(exchange.id, true)
        .expect("the exchange is active");
    let projection =
        ProjectionId::pool_exchange(&path, CHAIN, exchange.id).expect("the scope's identity");
    let registry = RunRegistry::new(&path).expect("the registry opens beside the database");

    // The chunk-tx state: one connection holds the database's write transaction
    // (the shape `PoolChunkTx::commit_with` opens).
    let mut holder = db.lock();
    let held_tx = holder.transaction().expect("the chunk transaction opens");
    held_tx
        .execute(
            "UPDATE exchanges SET last_update_block = 10 WHERE id = ?1",
            rusqlite::params![exchange.id],
        )
        .expect("the held transaction is a write transaction");

    // A second updater handle on the same file: its own mutex, so the in-process
    // guard does NOT serialize it — `SQLite` does, through the handle's own busy
    // timeout, and the refusal is the typed `DatabaseBusy` error. This test
    // states its own budget: the production window is sized to a held chunk
    // commit (`degenbot_db::pragma`), and this held transaction is refused
    // rather than waited out.
    let (second, _second_state) = FixtureDb::open_for_writes(&path).unwrap();
    second
        .lock()
        .busy_timeout(std::time::Duration::from_millis(1))
        .expect("the competitor's wait is stated by this test");
    let second_handle = PoolUpdaterDb::borrow_fixture(&second);
    let refused = {
        let guard = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection))
            .expect("the fence file itself is free");
        PoolChunkWriter::acquire(&second_handle, &registry, guard, &run_start("20"))
    };
    match refused {
        Err(SyncError::Db(DbError::Sqlite(rusqlite::Error::SqliteFailure(error, _))))
            if error.code == rusqlite::ErrorCode::DatabaseBusy => {}
        other => panic!(
            "a second writer must be refused by the file-level lock, not interleave; got {other:?}"
        ),
    }
    assert_eq!(
        forward::registry_rows(&path),
        0,
        "the refused acquisition recorded no run"
    );

    // The chunk commits; the lock releases, and the same acquisition succeeds.
    held_tx.commit().expect("the chunk commits");
    drop(holder);
    {
        let guard = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection))
            .expect("the fence file is free");
        let writer = PoolChunkWriter::acquire(&second_handle, &registry, guard, &run_start("20"))
            .expect("the released database admits the writer");
        assert_eq!(
            writer.cursor(&projection).and_then(PoolCursor::height),
            Some(10),
            "the admitted writer reads the marker the held chunk committed"
        );
    }
    assert_eq!(
        forward::registry_rows(&path),
        1,
        "the admitted acquisition records its run"
    );
}

#[test]
fn two_separate_degenbot_db_instances_do_not_share_the_in_process_mutex() {
    // Structural companion: the in-process `parking_lot::Mutex` is per INSTANCE,
    // so it cannot be the cross-writer guard — a second instance's `lock()`
    // acquires immediately while the first holds its write transaction, and the
    // refusal surfaces at the `SQLite` layer (the test above) instead.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mutex-scope.db");

    let (db1, _state1) = FixtureDb::open_for_writes(&path).unwrap();
    let (db2, _state2) = FixtureDb::open_for_writes(&path).unwrap();

    let mut guard1 = db1.lock();
    let held_tx = guard1.transaction().expect("db1's transaction opens");
    {
        let guard2 = db2.lock();
        let _count: i64 = guard2
            .query_row("SELECT COUNT(*) FROM exchanges", [], |row| row.get(0))
            .expect("a WAL reader is never blocked by a held writer");
    }
    drop(held_tx);
    drop(guard1);
}
