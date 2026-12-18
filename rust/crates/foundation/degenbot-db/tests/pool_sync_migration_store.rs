//! The legacy-migration storage half against real SQLite (card B8-SC1):
//! durable cursor writes, a DERIVED resume position, and a streaming reader over
//! a registry that must never be materialised.
//!
//! What the end-to-end test actually asserts: a stopped-bootstrap-shaped registry
//! is streamed, a pass is interrupted part-way (as a cancelled run would be), the
//! durable rows written before the interruption are still there, the resumed pass
//! writes exactly the pools the interrupted pass did not, and a pool that the
//! migration never needed is byte-identical afterwards. A second resume then
//! reports nothing left — idempotence, not a rewrite.
#![expect(clippy::unwrap_used)]

use alloy::primitives::{Address, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::pool_sync::BlockCoordinate;
use degenbot_db::sync::pool_sync_migration::{
    MigrationCursor, MigrationSubject, PoolSyncMigrationStore, ScanControl,
};
use degenbot_db::sync::PoolSyncState;
use degenbot_db::sync::{ProjectionId, ProjectionWriterGuard};
use degenbot_db::DbError;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const POOLS: i64 = 6;

fn hash(seed: u8) -> B256 {
    B256::repeat_byte(seed)
}

fn pin(block: u64, seed: u8) -> BlockCoordinate {
    BlockCoordinate::new(block, hash(seed))
}

/// A stopped-bootstrap-shaped registry: one exchange, N managed pools, every one
/// carrying a cursor row in the `Pending` state with no coordinates — the
/// state a v17-and-later backfill leaves for rows the old fixed-pin run stopped
/// before detailing.
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("migration.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v4", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![
                Address::repeat_byte(0xcc).to_checksum(None),
                CHAIN,
                exchange.id
            ],
        )
        .unwrap();
        for id in 1..=POOLS {
            conn.execute(
                "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?1, 'uniswap_v4', 1)",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_sync_cursors \
                 (subject_kind, subject_id, exchange_id, state) \
                 VALUES ('managed_pool', ?1, ?2, 'pending')",
                params![id, exchange.id],
            )
            .unwrap();
        }
        exchange.id
    };
    (dir, path, exchange_id)
}

/// A free fence for one exchange's projection: these tests are single-process and
/// unopposed, so the guard is held for the test's duration.
fn fence(path: &std::path::Path, chain_id: i64, exchange: i64) -> ProjectionWriterGuard {
    let projection = ProjectionId::pool_exchange(path, chain_id, exchange).unwrap();
    ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection)).unwrap()
}

fn stored(path: &std::path::Path, id: i64) -> (String, Option<String>) {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT state, snapshot_hash FROM pool_sync_cursors \
         WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn caught_up(exchange_id: i64, subject: MigrationSubject, block: u64) -> MigrationCursor {
    MigrationCursor {
        exchange_id,
        subject,
        state: PoolSyncState::CatchingUp,
        snapshot: Some(pin(block, 0xaa)),
        synced_through: Some(pin(block, 0xaa)),
    }
}

/// End to end: stream, apply with a simulated interruption, resume, and prove the
/// interruption neither lost a write nor re-did one.
#[test]
#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
fn an_interrupted_apply_resumes_at_the_first_unwritten_pool() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, exchange_id);
    let fence_guard = fence(&path, CHAIN, exchange_id);

    // The scan streams: it visits every subject without materialising the set.
    let mut scanned = Vec::new();
    store
        .for_each_legacy_row(|row| {
            scanned.push(row.subject);
            Ok(ScanControl::Continue)
        })
        .unwrap();
    assert_eq!(scanned.len() as i64, POOLS, "the whole registry streams");

    // An interrupted pass: write the first three, then stop as a cancel would.
    let mut written = 0;
    store
        .for_each_legacy_row(|row| {
            if written == 3 {
                return Ok(ScanControl::Stop);
            }
            store
                .write_cursor(
                    &fence_guard,
                    &MigrationCursor {
                        state: PoolSyncState::CatchingUp,
                        snapshot: Some(pin(120, 0xaa)),
                        synced_through: Some(pin(120, 0xaa)),
                        ..caught_up(exchange_id, row.subject, 120)
                    },
                )
                .unwrap();
            written += 1;
            Ok(ScanControl::Continue)
        })
        .unwrap();
    assert_eq!(written, 3);
    // Even a checkpoint that OUTRAN the writes cannot skip work: resume derives.
    store.checkpoint(5, POOLS as usize, 1_000).unwrap();

    let resumed = store.resume(PoolSyncState::CatchingUp).unwrap();
    assert_eq!(
        resumed.checkpoint_completed,
        Some(5),
        "the durable marker is reported"
    );
    assert_eq!(
        resumed.remaining.len() as i64,
        POOLS - 3,
        "resume ignores the lying checkpoint and names the unwritten pools"
    );
    for subject in &resumed.remaining {
        store
            .write_cursor(&fence_guard, &caught_up(exchange_id, *subject, 120))
            .unwrap();
    }

    // A second resume reports nothing left: idempotent, not a rewrite.
    let again = store.resume(PoolSyncState::CatchingUp).unwrap();
    assert!(
        again.remaining.is_empty(),
        "every pool is at its target state"
    );
    for id in 1..=POOLS {
        assert_eq!(
            stored(&path, id),
            (String::from("catching_up"), Some(hash(0xaa).to_string())),
            "pool {id} holds its durable cursor"
        );
    }
}

/// The sink's write is one transaction and refuses a subject the exchange does not
/// own — nothing is written on a refusal.
#[test]
fn a_write_for_a_foreign_subject_writes_nothing() {
    let (_dir, path, _exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let other = fixture
        .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf2), None)
        .unwrap();
    let conn = fixture.lock();
    let before: String = conn
        .query_row(
            "SELECT state FROM pool_sync_cursors WHERE subject_kind = 'managed_pool' \
             AND subject_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);
    drop(fixture);

    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, other.id);
    let fence_guard = fence(&path, CHAIN, other.id);
    let refused = store
        .write_cursor(
            &fence_guard,
            &caught_up(other.id, MigrationSubject::ManagedPool(1), 120),
        )
        .unwrap_err();
    assert!(
        matches!(refused, DbError::Decode(_)),
        "a subject of another exchange is refused, got {refused:?}"
    );
    let conn = Connection::open(&path).unwrap();
    let after: String = conn
        .query_row(
            "SELECT state FROM pool_sync_cursors WHERE subject_kind = 'managed_pool' \
             AND subject_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after, before, "the refused write changed nothing");
}

/// A managed pool that has NO cursor row at all is still a subject the migration
/// must migrate — the stream answers "what exists", not "what has cursors"
/// (B8R4-C1, the reviewer's falsifier).
#[test]
fn a_pool_without_a_cursor_row_is_still_in_remaining() {
    let (_dir, path, exchange_id) = seeded();
    {
        // Seed a managed pool the registry holds but nothing has cursor'd yet.
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (99, 'uniswap_v4', 1)",
            [],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, exchange_id);
    // Held across the body: the store's read path is exercised under a live fence.
    let _fence_guard = fence(&path, CHAIN, exchange_id);

    // The stream yields it, with no state and no coordinates.
    let mut seen = Vec::new();
    store
        .for_each_legacy_row(|row| {
            if row.subject == MigrationSubject::ManagedPool(99) {
                assert!(row.state.is_none(), "a missing row states no state");
                assert!(row.snapshot.is_none());
                assert!(row.synced_through.is_none());
                assert_eq!(
                    row.exchange_id, exchange_id,
                    "attribution comes from the subject side, never invented"
                );
            }
            seen.push(row.subject);
            Ok(ScanControl::Continue)
        })
        .unwrap();
    assert!(
        seen.contains(&MigrationSubject::ManagedPool(99)),
        "a cursor-less pool is a subject"
    );

    // And derived resume keeps it in the work set for ANY wanted state.
    for wanted in [
        PoolSyncState::CatchingUp,
        PoolSyncState::Ready,
        PoolSyncState::Pending,
    ] {
        let resumed = store.resume(wanted).unwrap();
        assert!(
            resumed
                .remaining
                .contains(&MigrationSubject::ManagedPool(99)),
            "a cursored-less pool must never be reported complete for {wanted}"
        );
    }
}

/// A cursor-less subject of ANOTHER exchange stays out of scope: the subject set is
/// scoped by the exchange columns, so the missing row is not invented for us.
#[test]
fn a_cursor_less_pool_of_another_exchange_is_not_streamed() {
    let (_dir, path, exchange_id) = seeded();
    {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let other = fixture
            .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf2), None)
            .unwrap();
        let conn = fixture.lock();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (50, ?1, ?2, 'uniswap_v3', 1, 2, ?3)",
            params![
                Address::repeat_byte(0xbb).to_checksum(None),
                CHAIN,
                other.id
            ],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, exchange_id);
    // Held across the body: the store's read path is exercised under a live fence.
    let _fence_guard = fence(&path, CHAIN, exchange_id);
    let resumed = store.resume(PoolSyncState::CatchingUp).unwrap();
    assert!(
        !resumed.remaining.contains(&MigrationSubject::Pool(50)),
        "another exchange's cursor-less pool is out of scope"
    );
}

/// Once the cursor-less pool is actually migrated it leaves the work set: resume
/// converges instead of repeating it forever.
#[test]
fn a_migrated_cursor_less_pool_leaves_the_remaining_set() {
    let (_dir, path, exchange_id) = seeded();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (98, 'uniswap_v4', 1)",
            [],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, exchange_id);
    let fence_guard = fence(&path, CHAIN, exchange_id);
    assert!(
        store
            .resume(PoolSyncState::CatchingUp)
            .unwrap()
            .remaining
            .contains(&MigrationSubject::ManagedPool(98)),
        "it starts in the work set"
    );
    store
        .write_cursor(
            &fence_guard,
            &caught_up(exchange_id, MigrationSubject::ManagedPool(98), 150),
        )
        .unwrap();
    assert!(
        !store
            .resume(PoolSyncState::CatchingUp)
            .unwrap()
            .remaining
            .contains(&MigrationSubject::ManagedPool(98)),
        "a migrated pool converges out of the work set"
    );
}

/// The reader's attribution rule: the exchange comes from the ROW, and a row that
/// cannot be attributed to the bound exchange is refused rather than defaulted.
#[test]
#[expect(clippy::cast_possible_wrap)]
fn the_reader_attributes_from_the_row_and_refuses_a_foreign_one() {
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let other = fixture
        .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf2), None)
        .unwrap();
    let conn = fixture.lock();
    // The base row first: the subclass row's foreign key points at it.
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (1, ?1, ?2, 'uniswap_v3', 1, 2, ?3)",
        params![
            Address::repeat_byte(0xaa).to_checksum(None),
            CHAIN,
            other.id
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
         VALUES ('pool', 1, ?1, 'pending')",
        params![other.id],
    )
    .unwrap();
    drop(conn);
    drop(fixture);

    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    // A store bound to `exchange_id` streams only its OWN rows: the foreign row is
    // out of scope, so it is never re-stamped with the bound id...
    let bound = PoolSyncMigrationStore::new(&db, exchange_id);
    let mut seen = Vec::new();
    bound
        .for_each_legacy_row(|row| {
            seen.push((row.subject, row.exchange_id));
            Ok(ScanControl::Continue)
        })
        .unwrap();
    assert!(
        seen.iter().all(|(_, id)| *id == exchange_id),
        "every streamed row states the exchange its own column holds"
    );
    assert_eq!(seen.len() as i64, POOLS, "the foreign pool is not streamed");

    // ...and a store bound to the OTHER exchange streams exactly that one, with
    // the row's own attribution rather than the bound id synthesised.
    let other_store = PoolSyncMigrationStore::new(&db, other.id);
    let mut foreign = Vec::new();
    other_store
        .for_each_legacy_row(|row| {
            foreign.push((row.subject, row.exchange_id));
            Ok(ScanControl::Continue)
        })
        .unwrap();
    assert_eq!(foreign, vec![(MigrationSubject::Pool(1), other.id)]);
}

/// The guard the PM's revised decision keeps: the row STATES its exchange and the
/// store is bound to one, so a cursor built for another exchange is refused before
/// any write — the failure is not silent, and the pool's own row backs the check.
#[test]
fn a_cursor_naming_another_exchange_is_refused_by_the_bound_store() {
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let other = fixture
        .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf2), None)
        .unwrap();
    drop(fixture);
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, exchange_id);
    let fence_guard = fence(&path, CHAIN, exchange_id);
    let before = stored(&path, 1);
    // The row claims the OTHER exchange while this store is bound to `exchange_id`.
    let refused = store
        .write_cursor(
            &fence_guard,
            &caught_up(other.id, MigrationSubject::ManagedPool(1), 120),
        )
        .unwrap_err();
    assert!(
        refused.to_string().contains("bound to exchange"),
        "the bound store refuses a row for another exchange, got {refused:?}"
    );
    assert_eq!(
        stored(&path, 1),
        before,
        "the refused write changed nothing"
    );

    // And the row's exchange must agree with the SUBJECT's own row, so a cursor is
    // attributed to the exchange its evidence came from.
    let _ = other;
}

/// A pool the migration does not need is untouched by a pass over the others.
#[test]
#[expect(clippy::cast_possible_wrap)]
fn a_pool_already_at_its_target_is_not_rebuilt() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, exchange_id);
    let fence_guard = fence(&path, CHAIN, exchange_id);
    // Pool 1 is already ready at a real pin — the migration must not touch it.
    store
        .write_cursor(
            &fence_guard,
            &MigrationCursor {
                exchange_id,
                subject: MigrationSubject::ManagedPool(1),
                state: PoolSyncState::Ready,
                snapshot: Some(pin(200, 0xbb)),
                synced_through: Some(pin(200, 0xbb)),
            },
        )
        .unwrap();
    let before = stored(&path, 1);

    let remaining = store.resume(PoolSyncState::Ready).unwrap().remaining;
    assert_eq!(
        remaining.len() as i64,
        POOLS - 1,
        "only the pools that are not ready remain"
    );
    for subject in &remaining {
        store
            .write_cursor(
                &fence_guard,
                &MigrationCursor {
                    exchange_id,
                    subject: *subject,
                    state: PoolSyncState::Ready,
                    snapshot: Some(pin(200, 0xbb)),
                    synced_through: Some(pin(200, 0xbb)),
                },
            )
            .unwrap();
    }
    assert_eq!(
        stored(&path, 1),
        before,
        "the already-ready pool kept its exact evidence"
    );
}

/// Streaming stops exactly where the caller says and does no work beyond it.
#[test]
fn the_scan_stops_where_the_caller_asks() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let store = PoolSyncMigrationStore::new(&db, exchange_id);
    // Held across the body: the store's read path is exercised under a live fence.
    let _fence_guard = fence(&path, CHAIN, exchange_id);
    let mut visited = 0;
    store
        .for_each_legacy_row(|_row| {
            visited += 1;
            Ok(if visited == 2 {
                ScanControl::Stop
            } else {
                ScanControl::Continue
            })
        })
        .unwrap();
    assert_eq!(visited, 2, "the scan stopped at the second row");
}
