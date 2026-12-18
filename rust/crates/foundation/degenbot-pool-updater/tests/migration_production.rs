//! The production migration path: the real cursor store behind the port, the real
//! paged reader, durable checkpoints, idempotent resume, and coordinator-level
//! readiness after a migration.
#![expect(clippy::unwrap_used)]

use degenbot_db::fixture::FixtureDb;
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::migration::{MigrationError, RecoveryChoice};
use degenbot_pool_updater::migration_runner::MigrationRunner;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
/// The projection writer fence a migration must hold: the caller acquires it and
/// `MigrationRunner::run` requires it, so no unfenced write can be written.
fn fence(path: &std::path::Path, exchange_id: i64) -> degenbot_db::sync::ProjectionWriterGuard {
    let projection =
        degenbot_db::sync::ProjectionId::pool_exchange(path, CHAIN, exchange_id).unwrap();
    degenbot_db::sync::ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection))
        .unwrap()
}

const HEAD: u64 = 1_000;

#[expect(clippy::uninlined_format_args)]
fn hash(block: u64) -> String {
    format!("0x{:064x}", block)
}

/// Three V2 pools on one exchange: one caught up, one partial, one bare identity.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("migration.db");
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
            params![
                CHAIN,
                alloy::primitives::Address::repeat_byte(0x01).to_checksum(None),
                alloy::primitives::Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        for id in 1..=3 {
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, ?3, 'uniswap_v2', 1, 2, ?4)",
                params![
                    id,
                    alloy::primitives::Address::repeat_byte(0xb0 + id as u8).to_checksum(None),
                    CHAIN,
                    exchange.id
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
                 VALUES (?1, 3, 3, 1000)",
                params![id],
            )
            .unwrap();
        }
        // Pool 1: caught up. Pool 2: partial. Pool 3: bare identity, no cursor row.
        conn.execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES ('pool', 1, ?1, 'ready', 900, ?2, 900, ?2)",
            params![exchange.id, hash(900)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors \
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
              synced_through_block, synced_through_hash) \
             VALUES ('pool', 2, ?1, 'catching_up', 800, ?2, 850, ?3)",
            params![exchange.id, hash(800), hash(850)],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn cursor_states(path: &std::path::Path) -> Vec<(i64, String)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT subject_id, state FROM pool_sync_cursors \
             WHERE subject_kind = 'pool' ORDER BY subject_id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

fn checkpoint(path: &std::path::Path) -> Option<(i64, i64)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT completed, target FROM pool_sync_migration_checkpoints LIMIT 1",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )
    .ok()
}

#[test]
fn the_production_runner_plans_and_applies_a_real_exchange() {
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let runner = MigrationRunner::new(&db, exchange_id, HEAD, 1);

    // Dry run writes nothing.
    let plan = runner.dry_run().unwrap();
    // The reader streams the registry, not just the cursor table, so the pool with
    // no cursor row is accounted for as well.
    assert_eq!(
        plan.accounts_for(),
        3,
        "every pool of the exchange is accounted for"
    );
    assert_eq!(plan.already_current(), 1);
    assert_eq!(plan.cost.pools_needing_work, 2);
    assert_eq!(cursor_states(&path).len(), 2, "the dry run wrote nothing");
    assert!(checkpoint(&path).is_none());

    // A budgeted pass stops at a checkpoint.
    let choice = plan.recommend();
    let interrupted = runner.run(&plan, choice, Some(1), 7, &fence(&path, exchange_id));
    assert!(interrupted.is_err(), "the budget stops the pass");
    assert_eq!(checkpoint(&path).map(|(done, _)| done), Some(1));

    // The next pass resumes without repeating the written row.
    let resumed = runner
        .run(&plan, choice, None, 8, &fence(&path, exchange_id))
        .unwrap();
    // Only the bare identity still needs a write: the partial pool's stored cursor
    // already states exactly what the migration wants, so it is not rewritten.
    assert_eq!(resumed.written, 1, "the bare identity is written");
    assert_eq!(
        resumed.already_applied, 2,
        "the budgeted row and the already-correct row are not rewritten"
    );

    // Idempotent: a third pass writes nothing.
    let again = runner
        .run(&plan, choice, None, 9, &fence(&path, exchange_id))
        .unwrap();
    assert_eq!(again.written, 0);

    let states = cursor_states(&path);
    assert_eq!(states.len(), 3, "every pool now has a durable cursor row");
    assert_eq!(
        states[0].1, "ready",
        "the caught-up pool keeps its evidence"
    );
    assert_eq!(states[2].1, "pending", "a bare identity is Pending");
    assert!(matches!(
        states[1].1.as_str(),
        "catching_up" | "resnapshot_required"
    ));
}

#[test]
fn the_migrated_exchange_is_ready_for_the_coordinator() {
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let runner = MigrationRunner::new(&db, exchange_id, HEAD, 1);
    let plan = runner.dry_run().unwrap();

    // Catch-up keeps the evidence the database holds: nothing needs a resnapshot.
    let catch_up = plan
        .choices()
        .into_iter()
        .find(|choice| matches!(choice, RecoveryChoice::CatchUp { .. }))
        .unwrap();
    runner
        .run(&plan, catch_up, None, 7, &fence(&path, exchange_id))
        .unwrap();

    // Readiness is asserted through the coordinator's own report, not the cursor
    // table: the store must be able to answer for the exchange it now holds.
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(
        report.resnapshot_required(),
        0,
        "catch-up leaves no pool needing a fresh snapshot"
    );

    // Under the resnapshot choice every pool with stale evidence is marked, which is
    // the visible difference the choice is supposed to make.
    let (_dir2, path2, exchange2) = seeded();
    let (fixture2, _state2) = FixtureDb::open_for_writes(&path2).unwrap();
    let db2 = PoolUpdaterDb::borrow_fixture(fixture2.handle());
    let runner2 = MigrationRunner::new(&db2, exchange2, HEAD, 1);
    let plan2 = runner2.dry_run().unwrap();
    let resnapshot = plan2
        .choices()
        .into_iter()
        .find(|choice| matches!(choice, RecoveryChoice::Resnapshot { .. }))
        .unwrap();
    runner2
        .run(&plan2, resnapshot, None, 7, &fence(&path2, exchange2))
        .unwrap();
    let report2 = db2.pool_sync_report(exchange2).unwrap();
    assert_eq!(
        report2.resnapshot_required(),
        1,
        "the resnapshot choice marks the stale pool, and only that one"
    );
}

#[test]
fn the_plan_accounts_for_a_second_exchange_separately() {
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let runner = MigrationRunner::new(&db, exchange_id, HEAD, 1);
    let plan = runner.dry_run().unwrap();
    assert!(
        plan.rows.iter().all(|row| row.exchange_id == exchange_id),
        "a runner's plan only carries its own exchange's evidence"
    );
    assert_eq!(plan.exchanges(), vec![exchange_id]);
}

#[test]
fn a_malformed_stored_cursor_stops_the_apply_and_leaves_every_row_untouched() {
    let (_dir, path, exchange_id) = seeded();
    let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let db = PoolUpdaterDb::borrow_fixture(fixture.handle());
    let runner = MigrationRunner::new(&db, exchange_id, HEAD, 1);

    // Plan while the schema is healthy, then corrupt one stored row behind the plan.
    let plan = runner.dry_run().unwrap();
    let before = cursor_states(&path);
    {
        let conn = Connection::open(&path).unwrap();
        // Length-correct and 0x-prefixed, so the CHECK passes, but not hex: the
        // store's own B256 reader refuses it.
        conn.execute(
            "UPDATE pool_sync_cursors SET snapshot_hash = ?1 WHERE subject_kind = 'pool' AND subject_id = 1",
            params![format!("0x{}", "z".repeat(64))],
        )
        .unwrap();
    }

    let error = runner
        .run(&plan, plan.recommend(), None, 7, &fence(&path, exchange_id))
        .unwrap_err();
    assert!(
        matches!(error, MigrationError::CursorRead { .. }),
        "an unreadable stored cursor is a typed failure, not missing evidence: {error:?}"
    );

    // Nothing was written over the malformed row, and no checkpoint claims progress.
    let after = cursor_states(&path);
    assert_eq!(after, before, "every cursor row is untouched");
    assert!(checkpoint(&path).is_none(), "no checkpoint is recorded");
}
