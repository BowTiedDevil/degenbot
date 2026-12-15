//! The read-only chain-family session against real `SQLite`: per-pool map and
//! update-stamp coherence, the chain aggregate's maps + newest + membership, the
//! family boundary, and maintenance participation.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use alloy::primitives::{Address, B256};
use rusqlite::Connection;
use tempfile::TempDir;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::read::{ExchangeFamily, GraphEdition};
use crate::read_session::{
    Observation, PoolChainLiquiditySnapshot, PoolChainReadSession, PoolChainScope,
    PoolChainSnapshot, PoolRef, ReadError, ScopeError,
};
use crate::rows::{ExchangeRow, LiquidityPoolRow};
use crate::snapshot::PoolKey;

const NOW_MS: i64 = 1_000_000;
const CHAIN: i64 = 8453;
const HEAD: i64 = 21_000_000;

/// The evidence a production caller acquires before it opens the observed
/// session door.
fn observation() -> Observation {
    Observation::at(NOW_MS, HEAD)
}

fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    crate::ops::create_new_database(&path).unwrap();
    path
}

fn read_only(path: &Path) -> DegenbotDb {
    DegenbotDb::open(path).map(|(db, _state)| db).unwrap()
}

fn write(path: &Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys=OFF;")
        .unwrap();
    connection
}

/// One chain with two V3-family exchanges, a V4 exchange, two V3 pools at
/// different update blocks, one V2 pool (never a V3 read's row), and two V4
/// managed pools across one manager.
const SEEDED: &str = "
    INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
        (1, 8453, '0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b', 'TokA', 'TKA', 18),
        (2, 8453, '0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA', 'TokB', 'TKB', 18);
    INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) VALUES
        (1, 8453, 'uniswap_v3', 1, 100, '{exchange_factory}'),
        (2, 8453, 'aerodrome_v3', 1, 300, '{aerodrome_factory}'),
        (3, 8453, 'uniswap_v4', 1, 250, '{exchange_factory}');
    INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
        (10, '{pool_a}', 8453, 'uniswap_v3', 1, 2, 1),
        (11, '{pool_b}', 8453, 'aerodrome_v3', 1, 2, 2),
        (12, '{pool_v2}', 8453, 'uniswap_v2', 1, 2, 1);
    INSERT INTO uniswap_v3_pools
        (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
         fee_token0, fee_token1, fee_denominator) VALUES
        (10, 60, 100, 0, 500, 500, 1000000);
    INSERT INTO aerodrome_v3_pools
        (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
         fee_token0, fee_token1, fee_denominator) VALUES
        (11, 10, 300, 0, 3, 3, 10000);
    INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)
        VALUES (12, 3, 3, 1000);
    INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 10, -120, '1000', '1000'),
        (2, 10, 120, '-1000', '1000'),
        (3, 11, -60, '500', '500'),
        (4, 11, 60, '-500', '500');
    INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
        (1, '{manager}', 8453, 'uniswap_v4', NULL, 3);
    INSERT INTO managed_pools (id, kind, manager_id) VALUES
        (20, 'uniswap_v4', 1),
        (21, 'uniswap_v4', 1),
        (22, 'uniswap_v2', 1);
    INSERT INTO uniswap_v4_pools
        (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
         fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block)
        VALUES
        (20, '{hash_a}', '{hooks}', 1, 2, 500, 500, 1000000, 10, 250),
        (21, '{hash_b}', '{hooks}', 1, 2, 500, 500, 1000000, 10, 400);
    INSERT INTO managed_pool_liquidity_positions
        (id, managed_pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 20, -240, '700', '700'),
        (2, 21, 240, '-700', '700');
    INSERT INTO pool_sync_cursors
        (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
         synced_through_block, synced_through_hash) VALUES
        ('pool', 10, 1, 'ready', 100, '0x1111111111111111111111111111111111111111111111111111111111111111', 100, '0x1111111111111111111111111111111111111111111111111111111111111111'),
        ('pool', 11, 2, 'ready', 300, '0x2222222222222222222222222222222222222222222222222222222222222222', 300, '0x2222222222222222222222222222222222222222222222222222222222222222'),
        ('managed_pool', 20, 3, 'ready', 250, '0x3333333333333333333333333333333333333333333333333333333333333333', 250, '0x3333333333333333333333333333333333333333333333333333333333333333'),
        ('managed_pool', 21, 3, 'ready', 400, '0x4444444444444444444444444444444444444444444444444444444444444444', 400, '0x4444444444444444444444444444444444444444444444444444444444444444');
";

struct Seeded {
    _dir: TempDir,
    database: PathBuf,
    pool_a: Address,
    pool_b: Address,
    pool_v2: Address,
    manager: Address,
    hash_a: B256,
    hash_b: B256,
}

fn seeded() -> Seeded {
    let dir = TempDir::new().unwrap();
    let database = database(dir.path());
    let pool_a = Address::repeat_byte(0x11);
    let pool_b = Address::repeat_byte(0x22);
    let pool_v2 = Address::repeat_byte(0x33);
    let manager = Address::repeat_byte(0x44);
    let hash_a = B256::repeat_byte(0xA1);
    let hash_b = B256::repeat_byte(0xB2);
    let hooks = Address::ZERO;
    write(&database)
        .execute_batch(
            &SEEDED
                .replace("{pool_a}", &pool_a.to_checksum(None))
                .replace("{pool_b}", &pool_b.to_checksum(None))
                .replace("{pool_v2}", &pool_v2.to_checksum(None))
                .replace("{manager}", &manager.to_checksum(None))
                .replace("{hash_a}", &format!("{hash_a}"))
                .replace("{hash_b}", &format!("{hash_b}"))
                .replace("{hooks}", &hooks.to_checksum(None))
                .replace(
                    "{exchange_factory}",
                    &Address::repeat_byte(0x55).to_checksum(None),
                )
                .replace(
                    "{aerodrome_factory}",
                    &Address::repeat_byte(0x66).to_checksum(None),
                ),
        )
        .unwrap();
    Seeded {
        _dir: dir,
        database,
        pool_a,
        pool_b,
        pool_v2,
        manager,
        hash_a,
        hash_b,
    }
}

fn v3_scope(database: &Path) -> PoolChainScope {
    PoolChainScope::new(database, CHAIN, ExchangeFamily::V3).unwrap()
}

fn v4_scope(database: &Path) -> PoolChainScope {
    PoolChainScope::new(database, CHAIN, ExchangeFamily::V4).unwrap()
}

fn chain_of(db: &DegenbotDb, scope: &PoolChainScope) -> PoolChainSnapshot {
    db.observe_pool_chain_at(scope, observation(), NOW_MS, |session| {
        session.chain_snapshot()
    })
    .unwrap()
}

fn liquidity_of(db: &DegenbotDb, scope: &PoolChainScope) -> PoolChainLiquiditySnapshot {
    db.observe_pool_chain_at(scope, observation(), NOW_MS, |session| {
        session.chain_liquidity_snapshot()
    })
    .unwrap()
}

#[test]
fn chain_snapshot_binds_the_newest_stamp_and_membership_from_one_cut() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let snapshot = chain_of(&db, &v3_scope(&seeded.database));

    assert_eq!(snapshot.chain_id(), CHAIN);
    assert_eq!(snapshot.family(), ExchangeFamily::V3);
    assert_eq!(
        snapshot.newest_block(),
        Some(100),
        "the family anchor is the minimum per-pool V3 coverage"
    );
    assert_eq!(
        snapshot.pools(),
        [PoolKey::V3(seeded.pool_a), PoolKey::V3(seeded.pool_b)],
        "membership is the V3 pools only, in address order"
    );
    assert!(
        !snapshot.pools().contains(&PoolKey::V3(seeded.pool_v2)),
        "a V2-kind pool row is not a V3 liquidity member"
    );
}

#[test]
fn chain_liquidity_snapshot_binds_every_map_to_the_chain_it_was_read_for() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let snapshot = liquidity_of(&db, &v3_scope(&seeded.database));

    assert_eq!(snapshot.chain_id(), CHAIN);
    assert_eq!(snapshot.family(), ExchangeFamily::V3);
    let maps = snapshot.liquidity_maps();
    assert_eq!(maps.len(), 2, "one entry per pool holding a position");
    assert_eq!(maps[0].0, PoolKey::V3(seeded.pool_a));
    assert_eq!(maps[0].1.len(), 2);
    assert_eq!(maps[1].0, PoolKey::V3(seeded.pool_b));
    assert_eq!(
        maps[0]
            .1
            .keys()
            .copied()
            .collect::<std::collections::BTreeSet<i32>>(),
        std::collections::BTreeSet::from([-120, 120]),
        "each map is that pool's own tick rows"
    );
}

#[test]
fn a_pool_snapshot_carries_its_own_update_block_never_the_family_stamp() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let scope = v3_scope(&seeded.database);

    let (pool_a, pool_b, newest) = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            let pool_a = session
                .pool_snapshot(&PoolRef::v3(seeded.pool_a))?
                .expect("pool A has a snapshot");
            let pool_b = session
                .pool_snapshot(&PoolRef::v3(seeded.pool_b))?
                .expect("pool B has a snapshot");
            Ok((pool_a, pool_b, session.chain_snapshot()?.newest_block()))
        })
        .unwrap();

    assert_eq!(pool_a.update_block(), Some(100));
    assert_eq!(
        pool_b.update_block(),
        Some(300),
        "the ticks a pool holds decide its stamp, not the family's aggregate"
    );
    assert_eq!(newest, Some(100));
    assert_eq!(
        pool_a.pool(),
        &PoolRef::v3(seeded.pool_a),
        "the snapshot names the identity it was read under"
    );
}

#[test]
fn each_chain_door_is_one_cut_across_a_concurrent_writer_commit() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let scope = v3_scope(&seeded.database);
    let writer = write(&seeded.database);

    let (meta_before, meta_after, maps_before, maps_after) = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            let meta_before = session.chain_snapshot()?;
            let maps_before = session.chain_liquidity_snapshot()?;
            writer
                .execute_batch(
                    "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross)
                       VALUES (5, 11, 0, '250', '250');
                     UPDATE aerodrome_v3_pools SET liquidity_update_block = 900 WHERE pool_id = 11;
                     UPDATE exchanges SET last_update_block = 900 WHERE id = 2;
                     UPDATE pool_sync_cursors SET synced_through_block = 900 WHERE exchange_id IN (1, 2);",
                )
                .unwrap();
            let meta_after = session.chain_snapshot()?;
            let maps_after = session.chain_liquidity_snapshot()?;
            Ok((meta_before, meta_after, maps_before, maps_after))
        })
        .unwrap();

    assert_eq!(
        meta_before, meta_after,
        "one transaction reads one cut: a commit mid-session cannot split the metadata"
    );
    assert_eq!(
        maps_before, maps_after,
        "nor the bulk maps, which carry their own chain identity"
    );
    assert_eq!(meta_before.newest_block(), Some(100));
    assert_eq!(maps_before.liquidity_maps()[1].1.len(), 2);

    let fresh_meta = chain_of(&db, &scope);
    let fresh_maps = liquidity_of(&db, &scope);
    assert_eq!(
        fresh_meta.newest_block(),
        Some(900),
        "a fresh session sees the writer's commit"
    );
    assert_eq!(fresh_maps.liquidity_maps()[1].1.len(), 3);
}

#[test]
fn a_pool_snapshot_pair_survives_a_concurrent_writer_commit() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let scope = v3_scope(&seeded.database);
    let writer = write(&seeded.database);

    let (before, after) = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            let before = session
                .pool_snapshot(&PoolRef::v3(seeded.pool_b))?
                .expect("pool B has a snapshot");
            writer
                .execute_batch(
                    "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross)
                       VALUES (6, 11, 0, '250', '250');
                     UPDATE aerodrome_v3_pools SET liquidity_update_block = 900 WHERE pool_id = 11;",
                )
                .unwrap();
            let after = session
                .pool_snapshot(&PoolRef::v3(seeded.pool_b))?
                .expect("pool B still has a snapshot");
            Ok((before, after))
        })
        .unwrap();

    assert_eq!(
        before, after,
        "the map and its own stamp are one value: a commit cannot land between them"
    );
    assert_eq!(before.update_block(), Some(300));
    assert_eq!(before.liquidity().tick_data.len(), 2);

    let fresh = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v3(seeded.pool_b))
        })
        .unwrap()
        .expect("pool B has a snapshot");
    assert_eq!(fresh.update_block(), Some(900));
    assert_eq!(fresh.liquidity().tick_data.len(), 3);
}

#[test]
fn a_family_with_no_pools_reads_as_an_empty_aggregate() {
    let dir = TempDir::new().unwrap();
    let database = database(dir.path());
    let db = read_only(&database);
    let scope = PoolChainScope::new(&database, CHAIN, ExchangeFamily::V3).unwrap();

    let snapshot = chain_of(&db, &scope);
    assert_eq!(snapshot.newest_block(), None);
    assert_eq!(snapshot.pools(), []);
    let liquidity = liquidity_of(&db, &scope);
    assert_eq!(liquidity.chain_id(), CHAIN);
    assert_eq!(liquidity.liquidity_maps(), []);

    let missing = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v3(Address::repeat_byte(0x99)))
        })
        .unwrap();
    assert!(missing.is_none(), "an unknown pool misses");
}

#[test]
fn the_v4_family_aggregate_is_manager_and_hash_keyed() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let snapshot = chain_of(&db, &v4_scope(&seeded.database));

    assert_eq!(snapshot.family(), ExchangeFamily::V4);
    assert_eq!(snapshot.newest_block(), Some(250));
    assert_eq!(
        snapshot.pools(),
        [
            PoolKey::V4 {
                pool_manager: seeded.manager,
                pool_hash: format!("{}", seeded.hash_a),
            },
            PoolKey::V4 {
                pool_manager: seeded.manager,
                pool_hash: format!("{}", seeded.hash_b),
            }
        ],
        "membership keeps the manager identity, ordered by hash"
    );
    let liquidity = liquidity_of(&db, &v4_scope(&seeded.database));
    assert_eq!(liquidity.family(), ExchangeFamily::V4);
    assert_eq!(liquidity.liquidity_maps().len(), 2);
    assert_eq!(
        liquidity.liquidity_maps()[0].0,
        PoolKey::V4 {
            pool_manager: seeded.manager,
            pool_hash: format!("{}", seeded.hash_a),
        }
    );

    let pool = db
        .observe_pool_chain_at(
            &v4_scope(&seeded.database),
            observation(),
            NOW_MS,
            |session| session.pool_snapshot(&PoolRef::v4(seeded.manager, seeded.hash_b)),
        )
        .unwrap()
        .expect("the second V4 pool has a snapshot");
    assert_eq!(pool.update_block(), Some(400));
    assert_eq!(pool.liquidity().tick_data.len(), 1);
}

#[test]
fn a_reference_outside_the_scope_family_is_refused() {
    let seeded = seeded();
    let db = read_only(&seeded.database);

    let v3_session = db.observe_pool_chain_at(
        &v3_scope(&seeded.database),
        observation(),
        NOW_MS,
        |session| session.pool_snapshot(&PoolRef::v4(seeded.manager, seeded.hash_a)),
    );
    match v3_session {
        Err(ReadError::Scope(ScopeError::PoolFamilyMismatch { family, reference })) => {
            assert_eq!(family, ExchangeFamily::V3);
            assert_eq!(reference, PoolRef::v4(seeded.manager, seeded.hash_a));
        }
        other => panic!("a V4 reference under a V3 scope must refuse, got {other:?}"),
    }

    let v4_session = db.observe_pool_chain_at(
        &v4_scope(&seeded.database),
        observation(),
        NOW_MS,
        |session| session.pool_snapshot(&PoolRef::v3(seeded.pool_a)),
    );
    match v4_session {
        Err(ReadError::Scope(ScopeError::PoolFamilyMismatch { family, .. })) => {
            assert_eq!(family, ExchangeFamily::V4);
        }
        other => panic!("a V3 reference under a V4 scope must refuse, got {other:?}"),
    }

    assert!(
        db.observe_pool_chain_at(
            &v3_scope(&seeded.database),
            observation(),
            NOW_MS,
            |session| { session.pool_snapshot(&PoolRef::v3(seeded.pool_a)) }
        )
        .unwrap()
        .is_some(),
        "the refusing session leaves the in-family door working"
    );
}

#[test]
fn the_metadata_door_never_executes_the_liquidity_scan() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let scope = v3_scope(&seeded.database);

    // A tick stored as text is unreadable as a tick: the bulk scan must fail on
    // it. The metadata tables are untouched, so any door that answers anyway
    // provably never consumed a liquidity row.
    write(&seeded.database)
        .execute_batch(
            "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross)
               VALUES (9, 10, 'not-a-tick', '1', '1');",
        )
        .unwrap();

    let metadata = chain_of(&db, &scope);
    assert_eq!(metadata.newest_block(), Some(100));
    assert_eq!(
        metadata.pools(),
        [PoolKey::V3(seeded.pool_a), PoolKey::V3(seeded.pool_b)]
    );

    let bulk = db.observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
        session.chain_liquidity_snapshot()
    });
    assert!(
        bulk.is_err(),
        "the bulk door scans, so the unreadable tick row refuses it"
    );

    // The per-pool door reads one pool's rows, so it hits the corrupt row's pool
    // too — the contrast is the same one the two chain doors draw.
    let pool = db.observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
        session.pool_snapshot(&PoolRef::v3(seeded.pool_a))
    });
    assert!(pool.is_err(), "one pool's own scan meets the corrupt row");
    let untouched = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v3(seeded.pool_b))
        })
        .unwrap();
    assert!(
        untouched.is_some(),
        "a pool this session's read does not touch still answers"
    );
}

#[test]
fn a_session_holds_shared_maintenance_participation_and_reports_its_observation() {
    let seeded = seeded();
    let db = read_only(&seeded.database);
    let scope = v3_scope(&seeded.database);
    let stale = Observation::at(NOW_MS - 45_000, HEAD);

    db.observe_pool_chain_at(&scope, stale, NOW_MS, |session| {
        assert_eq!(session.scope(), &scope);
        assert_eq!(session.observation(), Some(stale));
        assert_eq!(
            session.observation_age_ms(),
            Some(45_000),
            "the session displays the evidence's age rather than enforcing a policy"
        );
        assert!(
            matches!(
                MaintenanceGuard::acquire(&seeded.database),
                Err(DbError::MaintenanceHeld { .. })
            ),
            "a participant excludes maintenance for the session's whole lifetime"
        );
        Ok(())
    })
    .unwrap();
    assert!(
        MaintenanceGuard::acquire(&seeded.database).is_ok(),
        "the participation hold is released with the session"
    );
}

// ── chain identity: one spelling, two chains ───────────────────────────────

pub(super) const OTHER_CHAIN: i64 = 10;
pub(super) const ABSENT_CHAIN: i64 = 42_161;

/// Two chains storing the SAME V3 pool address and the SAME V4
/// (manager address, pool hash) pair, each with its own ticks and its own update
/// stamp: the one shape an address-only lookup cannot tell apart.
const TWO_CHAINS: &str = "
    INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
        (1, 8453, '0x1111111111111111111111111111111111111111', 'A0', 'A0', 18),
        (2, 8453, '0x2222222222222222222222222222222222222222', 'A1', 'A1', 18),
        (3, 10, '0x3333333333333333333333333333333333333333', 'B0', 'B0', 18),
        (4, 10, '0x4444444444444444444444444444444444444444', 'B1', 'B1', 18);
    INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) VALUES
        (1, 8453, 'uniswap_v3', 1, 100, '{factory}'),
        (2, 8453, 'uniswap_v4', 1, 250, '{factory}'),
        (3, 10, 'uniswap_v3', 1, 700, '{factory}'),
        (4, 10, 'uniswap_v4', 1, 800, '{factory}');
    INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
        (10, '{pool}', 8453, 'uniswap_v3', 1, 2, 1),
        (20, '{pool}', 10, 'uniswap_v3', 3, 4, 3);
    INSERT INTO uniswap_v3_pools
        (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
         fee_token0, fee_token1, fee_denominator) VALUES
        (10, 60, 100, 0, 500, 500, 1000000),
        (20, 60, 700, 0, 500, 500, 1000000);
    INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 10, -100, '1000', '1000'),
        (2, 10, 100, '-1000', '1000'),
        (3, 20, -200, '2000', '2000'),
        (4, 20, 200, '-2000', '2000');
    INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
        (1, '{manager}', 8453, 'uniswap_v4', NULL, 2),
        (2, '{manager}', 10, 'uniswap_v4', NULL, 4);
    INSERT INTO managed_pools (id, kind, manager_id) VALUES
        (30, 'uniswap_v4', 1),
        (40, 'uniswap_v4', 2);
    INSERT INTO uniswap_v4_pools
        (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
         fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block)
        VALUES
        (30, '{hash}', '{hooks}', 1, 2, 500, 500, 1000000, 10, 250),
        (40, '{hash}', '{hooks}', 3, 4, 500, 500, 1000000, 10, 800);
    INSERT INTO managed_pool_liquidity_positions
        (id, managed_pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 30, -240, '700', '700'),
        (2, 40, 240, '-700', '700');
    INSERT INTO pool_sync_cursors
        (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
         synced_through_block, synced_through_hash) VALUES
        ('pool', 10, 1, 'ready', 100, '0x1111111111111111111111111111111111111111111111111111111111111111', 100, '0x1111111111111111111111111111111111111111111111111111111111111111'),
        ('pool', 20, 3, 'ready', 700, '0x2222222222222222222222222222222222222222222222222222222222222222', 700, '0x2222222222222222222222222222222222222222222222222222222222222222'),
        ('managed_pool', 30, 2, 'ready', 250, '0x3333333333333333333333333333333333333333333333333333333333333333', 250, '0x3333333333333333333333333333333333333333333333333333333333333333'),
        ('managed_pool', 40, 4, 'ready', 800, '0x4444444444444444444444444444444444444444444444444444444444444444', 800, '0x4444444444444444444444444444444444444444444444444444444444444444');
";

/// One pool address and one manager/hash pair, each stored on two chains.
pub(super) struct TwoChains {
    pub(super) _dir: TempDir,
    pub(super) database: PathBuf,
    pub(super) pool: Address,
    pub(super) manager: Address,
    pub(super) hash: B256,
}

pub(super) fn two_chains() -> TwoChains {
    let dir = TempDir::new().unwrap();
    let database = database(dir.path());
    let pool = Address::repeat_byte(0x77);
    let manager = Address::repeat_byte(0x88);
    let hash = B256::repeat_byte(0xC3);
    write(&database)
        .execute_batch(
            &TWO_CHAINS
                .replace("{pool}", &pool.to_checksum(None))
                .replace("{manager}", &manager.to_checksum(None))
                .replace("{hash}", &format!("{hash}"))
                .replace("{hooks}", &Address::ZERO.to_checksum(None))
                .replace("{factory}", &Address::repeat_byte(0x55).to_checksum(None)),
        )
        .unwrap();
    TwoChains {
        _dir: dir,
        database,
        pool,
        manager,
        hash,
    }
}

fn scope_of(database: &Path, chain_id: i64, family: ExchangeFamily) -> PoolChainScope {
    PoolChainScope::new(database, chain_id, family).unwrap()
}

fn pool_snapshot_of(
    db: &DegenbotDb,
    scope: &PoolChainScope,
    pool: &PoolRef,
) -> Option<crate::read_session::PoolSnapshot> {
    db.observe_pool_chain_at(scope, observation(), NOW_MS, |session| {
        session.pool_snapshot(pool)
    })
    .unwrap()
}

#[test]
fn a_v3_address_stored_on_two_chains_reads_only_its_own_chain_s_rows() {
    let chains = two_chains();
    let db = read_only(&chains.database);
    let pool = PoolRef::v3(chains.pool);

    let mainnet = pool_snapshot_of(
        &db,
        &scope_of(&chains.database, CHAIN, ExchangeFamily::V3),
        &pool,
    )
    .expect("chain 8453 holds the pool");
    let other = pool_snapshot_of(
        &db,
        &scope_of(&chains.database, OTHER_CHAIN, ExchangeFamily::V3),
        &pool,
    )
    .expect("chain 10 holds the pool");

    assert_eq!(
        mainnet
            .liquidity()
            .tick_data
            .keys()
            .copied()
            .collect::<std::collections::BTreeSet<i32>>(),
        std::collections::BTreeSet::from([-100, 100])
    );
    assert_eq!(mainnet.update_block(), Some(100));
    assert_eq!(
        other
            .liquidity()
            .tick_data
            .keys()
            .copied()
            .collect::<std::collections::BTreeSet<i32>>(),
        std::collections::BTreeSet::from([-200, 200])
    );
    assert_eq!(other.update_block(), Some(700));

    assert!(
        pool_snapshot_of(
            &db,
            &scope_of(&chains.database, ABSENT_CHAIN, ExchangeFamily::V3),
            &pool
        )
        .is_none(),
        "a chain holding no such pool misses instead of falling through to another chain's row"
    );
}

#[test]
fn a_v4_manager_and_hash_stored_on_two_chains_reads_only_its_own_chain_s_rows() {
    let chains = two_chains();
    let db = read_only(&chains.database);
    let pool = PoolRef::v4(chains.manager, chains.hash);

    let mainnet = pool_snapshot_of(
        &db,
        &scope_of(&chains.database, CHAIN, ExchangeFamily::V4),
        &pool,
    )
    .expect("chain 8453 holds the managed pool");
    let other = pool_snapshot_of(
        &db,
        &scope_of(&chains.database, OTHER_CHAIN, ExchangeFamily::V4),
        &pool,
    )
    .expect("chain 10 holds the managed pool");

    assert_eq!(
        mainnet
            .liquidity()
            .tick_data
            .keys()
            .copied()
            .collect::<std::collections::BTreeSet<i32>>(),
        std::collections::BTreeSet::from([-240])
    );
    assert_eq!(mainnet.update_block(), Some(250));
    assert_eq!(
        other
            .liquidity()
            .tick_data
            .keys()
            .copied()
            .collect::<std::collections::BTreeSet<i32>>(),
        std::collections::BTreeSet::from([240])
    );
    assert_eq!(other.update_block(), Some(800));

    assert!(
        pool_snapshot_of(
            &db,
            &scope_of(&chains.database, ABSENT_CHAIN, ExchangeFamily::V4),
            &pool
        )
        .is_none(),
        "a chain holding no such manager misses instead of reading another chain's rows"
    );
}

#[test]
fn the_chain_aggregate_is_chain_scoped_for_the_same_identities() {
    let chains = two_chains();
    let db = read_only(&chains.database);

    let mainnet = chain_of(&db, &scope_of(&chains.database, CHAIN, ExchangeFamily::V3));
    let other = chain_of(
        &db,
        &scope_of(&chains.database, OTHER_CHAIN, ExchangeFamily::V3),
    );

    assert_eq!(mainnet.pools(), [PoolKey::V3(chains.pool)]);
    assert_eq!(mainnet.newest_block(), Some(100));
    assert_eq!(other.pools(), [PoolKey::V3(chains.pool)]);
    assert_eq!(other.newest_block(), Some(700));

    let mainnet_maps = liquidity_of(&db, &scope_of(&chains.database, CHAIN, ExchangeFamily::V3));
    let other_maps = liquidity_of(
        &db,
        &scope_of(&chains.database, OTHER_CHAIN, ExchangeFamily::V3),
    );
    assert_eq!(
        mainnet_maps.liquidity_maps()[0].1.len(),
        2,
        "the bulk aggregate's map is this chain's ticks"
    );
    assert_eq!(other_maps.liquidity_maps()[0].1.len(), 2);
    assert_ne!(
        mainnet_maps.liquidity_maps()[0].1,
        other_maps.liquidity_maps()[0].1,
        "two chains' rows for one spelling are different rows"
    );

    let mainnet_v4 = chain_of(&db, &scope_of(&chains.database, CHAIN, ExchangeFamily::V4));
    let other_v4 = chain_of(
        &db,
        &scope_of(&chains.database, OTHER_CHAIN, ExchangeFamily::V4),
    );
    assert_eq!(
        mainnet_v4.pools(),
        [PoolKey::V4 {
            pool_manager: chains.manager,
            pool_hash: format!("{}", chains.hash),
        }]
    );
    assert_eq!(mainnet_v4.newest_block(), Some(250));
    assert_eq!(other_v4.newest_block(), Some(800));
    assert!(
        chain_of(
            &db,
            &scope_of(&chains.database, ABSENT_CHAIN, ExchangeFamily::V3)
        )
        .pools()
        .is_empty(),
        "a chain with no pools reads as an empty membership"
    );
}

// ── chain-scoped lookup doors ──────────────────────────────────────────────

fn chain_scope(database: &Path, chain_id: i64) -> PoolChainScope {
    PoolChainScope::chain(database, chain_id).unwrap()
}

/// Every chain-scoped lookup door's answer, as one comparable value: the doors
/// are read through the session alone, so no raw handle is needed to prove
/// anything here.
#[derive(Debug, PartialEq)]
struct Lookups {
    discovery: Vec<crate::discovery_read::DiscoveryPoolRow>,
    tokens: crate::read_session::TokenCatalog,
    graph: crate::read_session::PathGraph,
    edition: GraphEdition,
    exchange: Option<ExchangeRow>,
    by_name: Option<ExchangeRow>,
    pool: Option<LiquidityPoolRow>,
}

fn lookups(session: &PoolChainReadSession<'_>, pool: Address) -> Result<Lookups, ReadError> {
    Ok(Lookups {
        discovery: session.discovery_rows()?,
        tokens: session.token_catalog()?,
        graph: session.path_graph(
            &[
                crate::PoolKind::V2,
                crate::PoolKind::V3,
                crate::PoolKind::V4,
            ],
            2,
        )?,
        edition: session.graph_edition()?,
        exchange: session.exchange(1)?,
        by_name: session.exchange_by_name("uniswap_v3")?,
        pool: session.pool_row(pool)?,
    })
}

#[test]
fn the_lookup_doors_answer_from_the_scope_chain_alone() {
    let chains = two_chains();
    let db = read_only(&chains.database);

    let read = db
        .observe_pool_chain_at(
            &chain_scope(&chains.database, CHAIN),
            observation(),
            NOW_MS,
            |session| lookups(session, chains.pool),
        )
        .unwrap();

    assert_eq!(
        read.discovery.len(),
        2,
        "one chain's candidate rows only: its V3 pool and its managed pool"
    );
    assert_eq!(read.discovery[0].token0().chain, CHAIN);
    assert_eq!(read.tokens.chain_id(), CHAIN);
    assert_eq!(read.tokens.len(), 2);
    assert_eq!(read.graph.chain_id(), CHAIN);
    assert!(
        !read.graph.edges().iter().any(|edge| edge.2 == 20),
        "the graph is scoped to this session's chain, never the namesake row another chain stores"
    );
    assert_eq!(
        read.tokens.token_id(&Address::repeat_byte(0x11)),
        Some(1),
        "the catalog's address index resolves this chain's token row"
    );
    assert_eq!(read.tokens.native_sentinel_ids().len(), 0);
    assert_eq!(
        read.edition,
        GraphEdition {
            v2v3_count: 1,
            v2v3_max_id: 10,
            v4_count: 1,
            v4_max_id: 30,
        }
    );
    assert_eq!(
        read.exchange
            .expect("chain 8453 stores exchange 1")
            .chain_id,
        CHAIN
    );
    assert_eq!(
        read.by_name
            .expect("chain 8453 has a uniswap_v3 exchange")
            .id,
        1,
        "the by-name lookup is the chain's own row, not another chain's namesake"
    );
    let pool = read.pool.expect("chain 8453 stores the pool");
    assert_eq!(pool.id, 10);
    assert_eq!(pool.chain, CHAIN);
}

#[test]
fn a_row_on_another_chain_is_never_a_chain_scoped_answer() {
    let chains = two_chains();
    let db = read_only(&chains.database);

    let (foreign_exchange, foreign_name, own_pool) = db
        .observe_pool_chain_at(
            &chain_scope(&chains.database, CHAIN),
            observation(),
            NOW_MS,
            |session| {
                Ok((
                    session.exchange(3)?,
                    session.exchange_by_name("uniswap_v4")?,
                    session.pool_row(chains.pool)?,
                ))
            },
        )
        .unwrap();

    assert!(
        foreign_exchange.is_none(),
        "exchange 3 is chain 10's row, so this chain's server answers no exchange"
    );
    assert_eq!(
        foreign_name.expect("chain 8453 has its own uniswap_v4").id,
        2
    );
    assert_eq!(
        own_pool
            .expect("the address is stored on this chain too")
            .id,
        10,
        "the same address on another chain is a different row"
    );

    let other_chain = db
        .observe_pool_chain_at(
            &chain_scope(&chains.database, OTHER_CHAIN),
            observation(),
            NOW_MS,
            |session| {
                Ok((
                    session.exchange(1)?,
                    session.exchange(3)?,
                    session.pool_row(chains.pool)?,
                ))
            },
        )
        .unwrap();
    assert!(other_chain.0.is_none());
    assert_eq!(
        other_chain.1.expect("chain 10's exchange").chain_id,
        OTHER_CHAIN
    );
    assert_eq!(other_chain.2.expect("chain 10's pool row").id, 20);
}

#[test]
fn every_lookup_door_reads_one_cut_across_a_concurrent_writer_commit() {
    let chains = two_chains();
    let db = read_only(&chains.database);
    let writer = write(&chains.database);
    let scope = chain_scope(&chains.database, CHAIN);

    let (before, after) = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            let before = lookups(session, chains.pool)?;
            writer
                .execute_batch(
                    "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals)
                       VALUES (9, 8453, '0x9999999999999999999999999999999999999999', 'N', 'N', 18);
                     INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory)
                       VALUES (9, 8453, 'sushi_v3', 1, 900, '0x5555555555555555555555555555555555555555');
                     INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)
                       VALUES (60, '0x6666666666666666666666666666666666666666', 8453,
                               'uniswap_v2', 1, 2, 1);
                     INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)
                       VALUES (60, 3, 3, 1000);
                     UPDATE exchanges SET name = 'renamed' WHERE id = 1;",
                )
                .unwrap();
            let after = lookups(session, chains.pool)?;
            Ok((before, after))
        })
        .unwrap();

    assert_eq!(
        before, after,
        "one transaction reads one cut: a commit mid-session cannot split any door"
    );
    assert_eq!(before.discovery.len(), 2);
    assert_eq!(before.edition.v2v3_max_id, 10);

    let fresh = db
        .observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            lookups(session, chains.pool)
        })
        .unwrap();
    assert_eq!(
        fresh.discovery.len(),
        3,
        "a fresh session sees the writer's commit"
    );
    assert_eq!(fresh.edition.v2v3_max_id, 60);
    assert_eq!(
        fresh.tokens.len(),
        3,
        "the catalog is the same snapshot as the rows it indexes"
    );
    assert_eq!(
        fresh.exchange.expect("exchange 1 still exists").name,
        "renamed"
    );
}

#[test]
fn a_chain_only_scope_cannot_answer_a_pool_family_door() {
    let chains = two_chains();
    let db = read_only(&chains.database);
    let scope = chain_scope(&chains.database, CHAIN);

    for outcome in [
        db.observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v3(chains.pool)).map(|_| ())
        }),
        db.observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            session.chain_snapshot().map(|_| ())
        }),
        db.observe_pool_chain_at(&scope, observation(), NOW_MS, |session| {
            session.chain_liquidity_snapshot().map(|_| ())
        }),
    ] {
        match outcome {
            Err(ReadError::Scope(ScopeError::ChainScopeHasNoFamily { chain_id })) => {
                assert_eq!(chain_id, CHAIN);
            }
            other => panic!("a chain-only scope must refuse a pool-family door, got {other:?}"),
        }
    }
}
