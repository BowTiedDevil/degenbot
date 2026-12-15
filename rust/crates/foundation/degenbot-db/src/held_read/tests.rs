//! The held read against real `SQLite`: one frozen cut under a concurrent
//! writer, aggregate parity with a one-shot session, the holder/close protocol,
//! and the participation hold that fences maintenance off the cut.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, B256};
use rusqlite::Connection;
use tempfile::TempDir;

use super::{HeldRead, HeldReadCloseError, HOLDER_DRAIN_BUDGET};
use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::read_session::{Observation, PoolConstructionInput, PoolRef, PoolSnapshot, ReadError};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{Lifecycle, Mode};
use crate::sync::registry::{RunRegistry, RunStart, StartedRun, StatusUpdate};
use crate::PoolKind;

const NOW_MS: i64 = 1_000_000;
const CHAIN: i64 = 8453;
const CURSOR: i64 = 500;
const V3_POOL: &str = "0x1000000000000000000000000000000000000001";
const V4_MANAGER: &str = "0x2000000000000000000000000000000000000001";
const V4_HASH: &str = "0x3000000000000000000000000000000000000000000000000000000000000001";

/// One chain's stored state: two tokens plus the zero-address sentinel, one V3
/// exchange with a V3 and a V2 pool, one V4 managed pool, and the V3 pool's
/// tick rows and liquidity clock.
const SEEDED: &str = "
    INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
        (1, 8453, '0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b', 'TokA', 'TKA', 18),
        (2, 8453, '0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA', 'TokB', 'TKB', 18),
        (3, 8453, '0x0000000000000000000000000000000000000000', 'Native', 'NAT', 18);
    INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) VALUES
        (1, 8453, 'uniswap_v3', 1, 100, '0x1F98431c8aD98523631AE4a59f267346ea31F984');
    INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
        (10, '0x1000000000000000000000000000000000000001', 8453, 'uniswap_v3', 1, 2, 1),
        (12, '0x1000000000000000000000000000000000000003', 8453, 'uniswap_v2', 1, 2, 1);
    INSERT INTO uniswap_v3_pools
        (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
         fee_token0, fee_token1, fee_denominator) VALUES
        (10, 60, 100, 0, 500, 500, 1000000);
    INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)
        VALUES (12, 3, 3, 1000);
    INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 10, -100, '1000', '1000'),
        (2, 10, 100, '-1000', '0');
    INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
        (1, '0x2000000000000000000000000000000000000001', 8453, 'uniswap_v4', NULL, 1);
    INSERT INTO managed_pools (id, kind, manager_id) VALUES (20, 'uniswap_v4', 1);
    INSERT INTO uniswap_v4_pools
        (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
         fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block)
        VALUES
        (20, '0x3000000000000000000000000000000000000000000000000000000000000001',
         '0x0000000000000000000000000000000000000000', 3, 2, 500, 500, 1000000, 10, 100);
    INSERT INTO managed_pool_liquidity_positions
        (id, managed_pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 20, -240, '500', '500');
    INSERT INTO pool_sync_cursors
        (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
         synced_through_block, synced_through_hash) VALUES
        ('pool', 10, 1, 'ready', 100, '0x1111111111111111111111111111111111111111111111111111111111111111', 100, '0x1111111111111111111111111111111111111111111111111111111111111111'),
        ('managed_pool', 20, 1, 'ready', 100, '0x2222222222222222222222222222222222222222222222222222222222222222', 100, '0x2222222222222222222222222222222222222222222222222222222222222222');
";

fn v3_pool() -> Address {
    Address::parse_checksummed(V3_POOL, None).unwrap()
}

fn v4_manager() -> Address {
    Address::parse_checksummed(V4_MANAGER, None).unwrap()
}

fn v4_hash() -> B256 {
    B256::from_slice(&alloy::hex::decode(&V4_HASH[2..]).unwrap())
}

fn observation(head: i64) -> Observation {
    Observation::at(NOW_MS, head)
}

fn pool_scope(database: &Path, chain_id: i64, exchange_id: i64) -> ProjectionId {
    ProjectionId::pool_exchange(database, chain_id, exchange_id).unwrap()
}

/// A file-backed database with the Rust schema, ready to be seeded through
/// [`DegenbotDb::open_for_writes`].
fn write_database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    crate::ops::create_new_database(&path).unwrap();
    path
}

fn seed(database: &Path, sql: &str) {
    let (db, _state) = DegenbotDb::open_for_writes(database).unwrap();
    let conn = db.lock();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    conn.execute_batch(sql).unwrap();
}

fn seeded(dir: &Path) -> PathBuf {
    let database = write_database(dir);
    seed(&database, SEEDED);
    database
}

/// One writer process holding the exchange scope's fence over one live run: the
/// updater a held read's statuses are judged beside.
struct PoolWriter {
    _guard: ProjectionWriterGuard,
    conn: Connection,
    registry: RunRegistry,
    run: StartedRun,
}

impl PoolWriter {
    fn following(scopes: &[ProjectionId], cursor: i64) -> Self {
        let database = scopes[0].database();
        let guard = ProjectionWriterGuard::acquire(database, scopes).unwrap();
        let mut conn = Connection::open(database).unwrap();
        let registry = RunRegistry::new(database).unwrap();
        let run = registry
            .start(
                &mut conn,
                &guard,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: None,
                    family: None,
                    pending_action_resolved: false,
                    now_ms: NOW_MS,
                },
            )
            .unwrap();
        let mut writer = Self {
            _guard: guard,
            conn,
            registry,
            run,
        };
        writer.record(Lifecycle::Following, cursor);
        writer
    }

    fn record(&mut self, lifecycle: Lifecycle, cursor: i64) {
        self.registry
            .record_status(
                &mut self.conn,
                &self.run,
                StatusUpdate {
                    lifecycle: Some(lifecycle),
                    cursor: Some(cursor),
                    observed_head: Some(cursor),
                    ..StatusUpdate::default()
                },
                NOW_MS,
            )
            .unwrap();
    }
}

/// A later writer commit is a valid later writer commit: it never advances,
/// invalidates, or perturbs the cut the held read froze, and every concurrent
/// holder reads that same one cut.
#[test]
fn a_later_writer_commit_never_advances_the_frozen_cut() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let (held, _state) = HeldRead::open(&database).unwrap();
    let pool = PoolRef::v3(v3_pool());

    let frozen = held
        .pool_snapshot(&pool)
        .unwrap()
        .expect("the seeded pool has a snapshot");
    assert_eq!(
        held.snapshot_seed_block(CHAIN).unwrap(),
        Some(100),
        "S is the frozen cut's newest update block"
    );

    let first = held.acquire().expect("an open cut admits holders");
    let second = held.acquire().expect("every ask is served");

    let writer = Connection::open(&database).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
        .unwrap();
    writer
        .execute(
            "UPDATE pool_sync_cursors SET snapshot_block = 110, synced_through_block = 110 WHERE exchange_id = 1",
            [],
        )
        .unwrap();
    writer
        .execute_batch(
            "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross)
                 VALUES (3, 10, 60, '77', '77');",
        )
        .unwrap();

    assert_eq!(
        held.snapshot_seed_block(CHAIN).unwrap(),
        Some(100),
        "the writer's commit leaves the held cut's S untouched"
    );
    assert_eq!(
        first.pool_snapshot(&pool).unwrap(),
        Some(frozen.clone()),
        "the first holder reads the frozen map"
    );
    assert_eq!(
        second.pool_snapshot(&pool).unwrap(),
        Some(frozen.clone()),
        "the second holder reads the same one cut"
    );

    drop(first);
    drop(second);
    held.close().unwrap();

    let (later_boot, _state) = HeldRead::open(&database).unwrap();
    assert_eq!(
        later_boot.snapshot_seed_block(CHAIN).unwrap(),
        Some(110),
        "a later boot anchors on the state the writer committed"
    );
    assert_ne!(
        later_boot.pool_snapshot(&pool).unwrap(),
        Some(frozen),
        "the later boot's tick map carries the committed tick row"
    );
    later_boot.close().unwrap();
}

/// The held read and a one-shot [`crate::read_session::ReadSession`] answer the
/// same values for every M1.5e aggregate, including the same-transaction status
/// set judged against one observation.
#[test]
fn a_held_read_and_a_one_shot_session_answer_identical_aggregates() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let scope = pool_scope(&database, CHAIN, 1);
    let _writer = PoolWriter::following(std::slice::from_ref(&scope), CURSOR);
    let (db, _state) = DegenbotDb::open(&database).unwrap();
    let (held, _state) = HeldRead::open(&database).unwrap();
    let observed = observation(CURSOR);

    let session = db
        .observe_at(&scope, observed, NOW_MS, |session| {
            Ok((
                session.pool_snapshot(&PoolRef::v3(v3_pool()))?,
                session.pool_snapshot(&PoolRef::v4(v4_manager(), v4_hash()))?,
                session.token_catalog(CHAIN)?,
                session.path_graph(CHAIN, &PoolKind::ALL, 1)?,
                session.exchange_statuses(std::slice::from_ref(&scope))?,
                session.pool_construction_input(CHAIN, std::slice::from_ref(&scope))?,
            ))
        })
        .unwrap();

    let held_view = (
        held.pool_snapshot(&PoolRef::v3(v3_pool())).unwrap(),
        held.pool_snapshot(&PoolRef::v4(v4_manager(), v4_hash()))
            .unwrap(),
        held.token_catalog(CHAIN).unwrap(),
        held.path_graph(CHAIN, &PoolKind::ALL, 1).unwrap(),
        held.exchange_statuses_at(std::slice::from_ref(&scope), observed, NOW_MS)
            .unwrap(),
        held.pool_construction_input_at(CHAIN, std::slice::from_ref(&scope), observed, NOW_MS)
            .unwrap(),
    );

    assert_eq!(
        held_view, session,
        "the two read classes answer one value set"
    );
    let construction: &PoolConstructionInput = &held_view.5;
    assert_eq!(construction.chain_id(), CHAIN);
    assert_eq!(
        construction.discovery().len(),
        3,
        "two unified pool rows plus the V4 managed pool"
    );
    assert_eq!(construction.exchanges().len(), 1);
    assert_eq!(construction.tokens().native_sentinel_ids(), vec![3]);
    let snapshot: &PoolSnapshot = held_view.0.as_ref().expect("the V3 pool resolves");
    assert_eq!(snapshot.update_block(), Some(100));

    let holder = held.acquire().expect("an open cut admits holders");
    assert_eq!(
        holder.pool_snapshot(&PoolRef::v3(v3_pool())).unwrap(),
        held_view.0,
        "a holder answers the owner's door"
    );
    drop(holder);
    held.close().unwrap();
}

/// The close refuses new holders the moment it starts, refuses the doors of the
/// holders already reading, and does not commit until those holders let go.
#[test]
fn a_close_refuses_new_holders_before_it_drains() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let held = Arc::new(HeldRead::open(&database).unwrap().0);
    let holder = held.acquire().expect("an open cut admits holders");

    let (events, finished) = std::sync::mpsc::channel();
    let closer = {
        let held = Arc::clone(&held);
        std::thread::spawn(move || {
            let outcome = held.close();
            events.send(()).unwrap();
            outcome
        })
    };

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !held.is_closed() {
        assert!(std::time::Instant::now() < deadline, "the close starts");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        held.acquire().is_none(),
        "a holder cannot join a cut that is closing"
    );
    assert!(
        finished.try_recv().is_err(),
        "the drain has not committed while a holder still reads"
    );
    assert!(
        matches!(
            holder.pool_snapshot(&PoolRef::v3(v3_pool())),
            Err(ReadError::HeldReadClosed)
        ),
        "a holder cannot read a cut that is closing"
    );

    drop(holder);
    finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the drain completes once the last holder releases");
    closer.join().unwrap().expect("the drain finds no holder");
}

/// A holder that outlives the drain budget is the typed refusal — never a
/// commit under a live reader — and the release still lets a later close commit.
#[test]
fn a_stuck_holder_refuses_the_close_within_its_budget() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let (held, _state) = HeldRead::open(&database).unwrap();
    let holder = held.acquire().expect("an open cut admits holders");
    assert_eq!(
        HOLDER_DRAIN_BUDGET,
        Duration::from_secs(30),
        "the close's own budget is the documented 30 seconds"
    );

    match held.close_within(Duration::from_millis(20)) {
        Err(HeldReadCloseError::HoldersHeld { held, budget_ms }) => {
            assert_eq!(held, 1);
            assert_eq!(budget_ms, 20);
        }
        other => panic!("a stuck holder must refuse the close, got {other:?}"),
    }
    assert!(
        held.acquire().is_none(),
        "the refusal left the cut closed to new holders"
    );

    drop(holder);
    held.close()
        .expect("the released holder lets the close commit");
    held.close().expect("close is idempotent");
    assert!(held.is_closed());

    let (later_boot, _state) = HeldRead::open(&database).unwrap();
    later_boot.close().unwrap();
}

/// The participation hold lives exactly as long as the cut: maintenance cannot
/// take the database while it is open, and the connection it holds is
/// `query_only`.
#[test]
fn the_held_read_holds_participation_and_a_query_only_connection() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let (held, _state) = HeldRead::open(&database).unwrap();

    assert!(
        matches!(
            MaintenanceGuard::acquire(&database),
            Err(DbError::MaintenanceHeld { .. })
        ),
        "a participant excludes exclusive maintenance for its lifetime"
    );

    {
        let connection = held.inner.connection.lock();
        let query_only: i64 = connection
            .query_row("PRAGMA query_only", [], |row| row.get(0))
            .unwrap();
        assert_eq!(query_only, 1, "the held connection is read-only");
        assert!(
            connection
                .execute_batch("UPDATE exchanges SET last_update_block = 1 WHERE id = 1")
                .is_err(),
            "a write through the held connection is refused"
        );
    }

    held.close().unwrap();
    let maintenance =
        MaintenanceGuard::acquire(&database).expect("the released cut admits maintenance");
    drop(maintenance);
}

/// `Drop` takes the same safe path: it drains the holder still reading, then
/// commits and releases the participation the cut held.
#[test]
fn a_dropped_held_read_drains_commits_and_releases() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let held = HeldRead::open(&database).unwrap().0;
    let holder = held.acquire().expect("an open cut admits holders");
    let weak = Arc::downgrade(&held.inner);

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(holder);
    });
    drop(held);
    releaser.join().unwrap();

    assert!(
        weak.upgrade().is_none(),
        "the drop released the held connection"
    );
    let maintenance =
        MaintenanceGuard::acquire(&database).expect("the dropped cut releases participation");
    drop(maintenance);
    let (fresh, _state) = HeldRead::open(&database).unwrap();
    assert_eq!(fresh.snapshot_seed_block(CHAIN).unwrap(), Some(100));
    fresh
        .close()
        .expect("the released cut is never the last word");
}

/// Once a close starts, no door may read the draining cut — neither the
/// owner's nor an existing holder's. The refused close leaves the transaction
/// open, so this pins the door edge itself rather than a released handle.
#[test]
fn a_closing_cut_refuses_every_owner_and_holder_door() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let (held, _state) = HeldRead::open(&database).unwrap();
    let holder = held.acquire().expect("an open cut admits holders");
    let pool = PoolRef::v3(v3_pool());

    assert!(
        held.pool_snapshot(&pool).unwrap().is_some(),
        "an open cut serves the owner's doors"
    );
    assert!(
        holder.pool_snapshot(&pool).unwrap().is_some(),
        "an open cut serves a holder's doors"
    );

    assert!(matches!(
        held.close_within(Duration::from_millis(20)),
        Err(HeldReadCloseError::HoldersHeld { held: 1, .. })
    ));

    let refused = [
        held.pool_snapshot(&pool).err(),
        held.token_catalog(CHAIN).err(),
        held.path_graph(CHAIN, &PoolKind::ALL, 1).err(),
        held.exchange_clocks(CHAIN).err(),
        held.snapshot_seed_block(CHAIN).err(),
        holder.pool_snapshot(&pool).err(),
        holder.token_catalog(CHAIN).err(),
        holder.path_graph(CHAIN, &PoolKind::ALL, 1).err(),
        holder.exchange_clocks(CHAIN).err(),
    ];
    for refusal in refused {
        assert!(
            matches!(refusal, Some(ReadError::HeldReadClosed)),
            "a door on a closing cut must refuse with the typed closed error, got {refusal:?}"
        );
    }

    drop(holder);
    held.close()
        .expect("the released holder lets the close commit");
    assert!(matches!(
        held.pool_snapshot(&pool),
        Err(ReadError::HeldReadClosed)
    ));
}

/// A released cut never serves a later writer's commit: the frozen view is gone
/// and the released handle has no transaction to re-enter, so every aggregate
/// door refuses instead of answering live, unfenced rows.
#[test]
fn a_released_cut_never_serves_a_later_writer_commit() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let (held, _state) = HeldRead::open(&database).unwrap();
    let pool = PoolRef::v3(v3_pool());
    assert!(held.pool_snapshot(&pool).unwrap().is_some());
    held.close().expect("a sole owner closes its cut");

    let writer = Connection::open(&database).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
        .unwrap();
    writer
        .execute_batch(
            "UPDATE pool_sync_cursors SET snapshot_block = 110, synced_through_block = 110 WHERE exchange_id = 1;
             INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross)
                 VALUES (3, 10, 60, '77', '77');
             INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals)
                 VALUES (4, 8453, '0x4200000000000000000000000000000000000006', 'TokC', 'TKC', 18);",
        )
        .unwrap();

    assert!(matches!(
        held.pool_snapshot(&pool),
        Err(ReadError::HeldReadClosed)
    ));
    assert!(matches!(
        held.token_catalog(CHAIN),
        Err(ReadError::HeldReadClosed)
    ));
    assert!(matches!(
        held.path_graph(CHAIN, &PoolKind::ALL, 1),
        Err(ReadError::HeldReadClosed)
    ));
    assert!(matches!(
        held.snapshot_seed_block(CHAIN),
        Err(ReadError::HeldReadClosed)
    ));

    let (fresh, _state) = HeldRead::open(&database).unwrap();
    assert_eq!(
        fresh.snapshot_seed_block(CHAIN).unwrap(),
        Some(110),
        "a later boot reads the state the writer committed"
    );
    assert_eq!(fresh.token_catalog(CHAIN).unwrap().len(), 4);
    fresh.close().unwrap();
}

/// The close's `COMMIT` cannot pass a read that already holds the connection:
/// the door takes the connection lock before it checks `closed`, so a read in
/// flight at that instant finishes, and the commit waits for it.
#[test]
fn an_in_flight_read_finishes_before_the_commit() {
    let dir = TempDir::new().unwrap();
    let database = seeded(dir.path());
    let held = Arc::new(HeldRead::open(&database).unwrap().0);

    let (in_flight, reading) = std::sync::mpsc::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    let reader = {
        let held = Arc::clone(&held);
        std::thread::spawn(move || {
            let connection = held.inner.connection.lock();
            in_flight.send(()).unwrap();
            resumed.recv().unwrap();
            let still_open: i64 = connection
                .query_row("SELECT COUNT(*) FROM exchanges", [], |row| row.get(0))
                .expect("an in-flight read still runs inside the open transaction");
            still_open
        })
    };
    reading.recv().unwrap();

    let closer = {
        let held = Arc::clone(&held);
        std::thread::spawn(move || held.close())
    };
    while !held.is_closed() {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !closer.is_finished(),
        "the commit waits for the in-flight reader's connection"
    );

    resume.send(()).unwrap();
    assert_eq!(reader.join().unwrap(), 1, "the in-flight read completed");
    closer
        .join()
        .unwrap()
        .expect("the commit runs once the read ends");
}

/// Seed the same V3 address, V4 manager, and V4 pool hash on chains 1 and 8453
/// with distinct ticks. Each chain is either Proven (ready cursors) or
/// Unproven (Discovered), and the insertion order can be reversed so an
/// unordered LIMIT 1 lookup would be caught in both orders.
fn seed_duplicate_identities(database: &Path, proven_chain: i64, reverse: bool) {
    const V3_SAME: &str = "0x0000000000000000000000000000000000000010";
    const V4_SAME: &str = "0x0000000000000000000000000000000000000020";
    const V4_HASH: &str = "0x4444444444444444444444444444444444444444444444444444444444444444";

    let chain_rows = |chain: i64,
                      v3_ex: i64,
                      v4_ex: i64,
                      pool_id: i64,
                      managed_id: i64,
                      manager_id: i64,
                      v3_gross: &str,
                      v4_gross: &str,
                      block: i64,
                      hash: &str|
     -> String {
        let state = if chain == proven_chain {
            "ready"
        } else {
            "discovered"
        };
        format!(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) VALUES
               ({v3_ex}, {chain}, 'uniswap_v3', 1, {block}, '0x00000000000000000000000000000000000000f1'),
               ({v4_ex}, {chain}, 'uniswap_v4', 1, {block}, '0x00000000000000000000000000000000000000f2');
             INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
               ({pool_id}, '{V3_SAME}', {chain}, 'uniswap_v3', 1, 2, {v3_ex});
             INSERT INTO uniswap_v3_pools
               (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
                fee_token0, fee_token1, fee_denominator)
               VALUES ({pool_id}, 10, {block}, 0, 500, 500, 1000000);
             INSERT INTO liquidity_positions
               (id, pool_id, tick, liquidity_net, liquidity_gross)
               VALUES ({pool_id}, {pool_id}, 10, '{v3_gross}', '{v3_gross}');
             INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
               ({manager_id}, '{V4_SAME}', {chain}, 'uniswap_v4', NULL, {v4_ex});
             INSERT INTO managed_pools (id, kind, manager_id) VALUES
               ({managed_id}, 'uniswap_v4', {manager_id});
             INSERT INTO uniswap_v4_pools
               (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
                fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block)
               VALUES ({managed_id}, '{V4_HASH}', '0x0000000000000000000000000000000000000000',
                       1, 2, 500, 500, 1000000, 10, {block});
             INSERT INTO managed_pool_liquidity_positions
               (id, managed_pool_id, tick, liquidity_net, liquidity_gross)
               VALUES ({managed_id}, {managed_id}, 10, '{v4_gross}', '{v4_gross}');
             INSERT INTO pool_sync_cursors
               (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
                synced_through_block, synced_through_hash) VALUES
               ('pool', {pool_id}, {v3_ex}, '{state}', {block}, '{hash}', {block}, '{hash}'),
               ('managed_pool', {managed_id}, {v4_ex}, '{state}', {block}, '{hash}', {block}, '{hash}');
             "
        )
    };

    let one = chain_rows(
        1,
        1,
        2,
        10,
        30,
        1,
        "111",
        "333",
        100,
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    let two = chain_rows(
        CHAIN,
        3,
        4,
        20,
        31,
        2,
        "222",
        "444",
        200,
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    let mut sql = String::from(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
           (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18),
           (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
    );
    if reverse {
        sql.push_str(&two);
        sql.push_str(&one);
    } else {
        sql.push_str(&one);
        sql.push_str(&two);
    }
    seed(database, &sql);
}

#[test]
fn duplicate_identity_admission_is_chain_specific_in_both_orders() {
    use crate::read::{ExchangeFamily, FamilyAnchor};

    let v3 =
        Address::parse_checksummed("0x0000000000000000000000000000000000000010", None).unwrap();
    let manager =
        Address::parse_checksummed("0x0000000000000000000000000000000000000020", None).unwrap();
    let hash = B256::from_slice(
        &alloy::hex::decode("4444444444444444444444444444444444444444444444444444444444444444")
            .unwrap(),
    );
    let v3_ref = PoolRef::v3(v3);
    let v4_ref = PoolRef::v4(manager, hash);

    for (proven_chain, reverse) in [(1_i64, false), (CHAIN, true)] {
        let dir = TempDir::new().unwrap();
        let database = write_database(dir.path());
        seed_duplicate_identities(&database, proven_chain, reverse);

        let (held, _state) = HeldRead::open_for_chain(&database, CHAIN).unwrap();
        if proven_chain == CHAIN {
            assert_eq!(
                held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
                FamilyAnchor::Proven(200)
            );
            assert_eq!(
                held.family_anchor(CHAIN, ExchangeFamily::V4).unwrap(),
                FamilyAnchor::Proven(200)
            );
            let v3_snapshot = held.pool_snapshot(&v3_ref).unwrap().expect("8453 V3 map");
            assert_eq!(
                v3_snapshot
                    .liquidity()
                    .tick_data
                    .get(&10)
                    .unwrap()
                    .liquidity_gross
                    .to::<u64>(),
                222,
                "the bound chain's own V3 ticks are returned, not chain 1's 111"
            );
            assert_eq!(v3_snapshot.update_block(), Some(200));
            let v4_snapshot = held.pool_snapshot(&v4_ref).unwrap().expect("8453 V4 map");
            assert_eq!(
                v4_snapshot
                    .liquidity()
                    .tick_data
                    .get(&10)
                    .unwrap()
                    .liquidity_gross
                    .to::<u64>(),
                444,
                "the bound chain's own V4 ticks are returned, not chain 1's 333"
            );
            assert_eq!(v4_snapshot.update_block(), Some(200));
            assert_eq!(
                held.pool_snapshot_for_chain(1, &v3_ref).unwrap(),
                None,
                "a cut bound to 8453 refuses an explicit chain-1 map read"
            );
        } else {
            assert_eq!(
                held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
                FamilyAnchor::Unproven
            );
            assert_eq!(
                held.family_anchor(CHAIN, ExchangeFamily::V4).unwrap(),
                FamilyAnchor::Unproven
            );
            assert_eq!(
                held.pool_snapshot(&v3_ref).unwrap(),
                None,
                "the unproven bot chain bypasses V3 DB maps despite proven chain 1"
            );
            assert_eq!(
                held.pool_snapshot(&v4_ref).unwrap(),
                None,
                "the unproven bot chain bypasses V4 DB maps despite proven chain 1"
            );
        }
        held.close().unwrap();

        let (chain_one, _state) = HeldRead::open_for_chain(&database, 1).unwrap();
        if proven_chain == 1 {
            assert_eq!(
                chain_one
                    .pool_snapshot(&v3_ref)
                    .unwrap()
                    .unwrap()
                    .liquidity()
                    .tick_data
                    .get(&10)
                    .unwrap()
                    .liquidity_gross
                    .to::<u64>(),
                111
            );
            assert_eq!(
                chain_one
                    .pool_snapshot(&v4_ref)
                    .unwrap()
                    .unwrap()
                    .liquidity()
                    .tick_data
                    .get(&10)
                    .unwrap()
                    .liquidity_gross
                    .to::<u64>(),
                333
            );
        } else {
            assert_eq!(chain_one.pool_snapshot(&v3_ref).unwrap(), None);
            assert_eq!(chain_one.pool_snapshot(&v4_ref).unwrap(), None);
        }
        chain_one.close().unwrap();

        let (unbound, _state) = HeldRead::open(&database).unwrap();
        assert_eq!(
            unbound.pool_snapshot(&v3_ref).unwrap(),
            None,
            "an unbound cut refuses an identity present on two chains"
        );
        assert_eq!(unbound.pool_snapshot(&v4_ref).unwrap(), None);
        unbound.close().unwrap();
    }
}

#[test]
fn held_pool_snapshots_reuse_cached_family_anchors_for_many_pools() {
    use crate::read::{ExchangeFamily, FamilyAnchor};

    const POOLS: i64 = 512;
    let hash = format!("0x{}", "11".repeat(32));
    let dir = TempDir::new().unwrap();
    let database = write_database(dir.path());
    let mut sql = String::from(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
           (1, 8453, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18),
           (2, 8453, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);
         INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) VALUES
           (1, 8453, 'uniswap_v3', 1, 100, '0x00000000000000000000000000000000000000f1');",
    );
    for index in 1..=POOLS {
        let pool_id = 100 + index;
        let address = format!("0x{index:0>40}");
        sql.push_str(&format!(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)
               VALUES ({pool_id}, '{address}', 8453, 'uniswap_v3', 1, 2, 1);
             INSERT INTO uniswap_v3_pools
               (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
                fee_token0, fee_token1, fee_denominator)
               VALUES ({pool_id}, 10, 100, 0, 500, 500, 1000000);
             INSERT INTO liquidity_positions
               (id, pool_id, tick, liquidity_net, liquidity_gross)
               VALUES ({pool_id}, {pool_id}, 10, '100', '100');
             INSERT INTO pool_sync_cursors
               (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
                synced_through_block, synced_through_hash)
               VALUES ('pool', {pool_id}, 1, 'ready', 100, '{hash}', 100, '{hash}');
             "
        ));
    }
    seed(&database, &sql);

    let (held, _state) = HeldRead::open_for_chain(&database, CHAIN).unwrap();
    assert_eq!(held.anchor_computation_count(), 0);
    for index in 1..=POOLS {
        let address: Address = format!("0x{index:0>40}").parse().unwrap();
        let snapshot = held
            .pool_snapshot(&PoolRef::v3(address))
            .unwrap()
            .expect("ready pool map");
        assert_eq!(
            snapshot
                .liquidity()
                .tick_data
                .get(&10)
                .unwrap()
                .liquidity_gross
                .to::<u64>(),
            100
        );
    }
    assert_eq!(
        held.anchor_computation_count(),
        1,
        "whole-chain family anchors are computed once for the cut, not once per pool"
    );
    assert_eq!(
        held.family_anchor(CHAIN, ExchangeFamily::V3).unwrap(),
        FamilyAnchor::Proven(100)
    );
    assert_eq!(
        held.anchor_computation_count(),
        1,
        "subsequent anchor reads reuse the cached aggregate"
    );
    held.close().unwrap();
}
