//! The typed pool, token, discovery, and path-graph aggregates against real
//! `SQLite`: fixture parity with the raw doors, empty-map and update-block
//! extremes, native sentinel identity, and multi-exchange status coherence
//! under a concurrent writer.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use alloy::primitives::{Address, B256};
use degenbot_core::address_utils::NATIVE_SENTINEL_ALL_ES;
use degenbot_pathfinding::PoolKind;
use rusqlite::Connection;
use tempfile::TempDir;

use super::pool_chain::{two_chains, ABSENT_CHAIN, OTHER_CHAIN};
use crate::connection::DegenbotDb;
use crate::read_session::{Observation, PoolRef, ReadError, ScopeError};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::lifecycle::{Health, Lifecycle, Mode};
use crate::sync::registry::{RunRegistry, RunStart, StartedRun, StatusUpdate};

const NOW_MS: i64 = 1_000_000;
const CHAIN: i64 = 8453;
const CURSOR: i64 = 500;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// A writable copy of a frozen fixture: a read session takes maintenance
/// participation, which creates a lock file beside the database, so the frozen
/// fixture itself is never touched.
fn fixture_copy(dir: &Path, name: &str) -> PathBuf {
    let destination = dir.join(name);
    std::fs::copy(fixture(name), &destination).unwrap();
    destination
}

fn read_only(path: &Path) -> DegenbotDb {
    DegenbotDb::open(path).map(|(db, _state)| db).unwrap()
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

/// One writer process holding every scope's fence over one live run: the
/// multi-exchange updater the status set must be judged against.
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

// ── fixture parity with the raw doors ───────────────────────────────────────

#[test]
fn pool_snapshot_v3_matches_the_raw_reads() {
    let dir = TempDir::new().unwrap();
    let database = fixture_copy(dir.path(), "parity.db");
    let db = read_only(&database);
    let address =
        Address::parse_checksummed("0x7b8c1d2E3f4a5b6c7d8E9f0A1b2C3D4E5f6a7b8c", None).unwrap();
    let raw_map = db.fetch_liquidity_map(address).unwrap();
    let raw_block = db.fetch_liquidity_update_block(address).unwrap();
    let scope = pool_scope(&database, CHAIN, 1);

    let snapshot = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v3(address))
        })
        .unwrap()
        .expect("the fixture's V3 pool has a liquidity snapshot");

    assert_eq!(snapshot.pool(), &PoolRef::v3(address));
    assert_eq!(Some(snapshot.liquidity().clone()), raw_map);
    assert_eq!(snapshot.update_block(), raw_block);
    assert_eq!(snapshot.pool().key(), crate::snapshot::PoolKey::V3(address));
}

#[test]
fn pool_snapshot_refuses_a_nonempty_map_without_an_update_stamp() {
    let dir = TempDir::new().unwrap();
    let database = fixture_copy(dir.path(), "parity.db");
    {
        let conn = Connection::open(&database).unwrap();
        conn.execute(
            "UPDATE uniswap_v3_pools SET liquidity_update_block = NULL WHERE pool_id = 1",
            [],
        )
        .unwrap();
    }
    let db = read_only(&database);
    let address =
        Address::parse_checksummed("0x7b8c1d2E3f4a5b6c7d8E9f0A1b2C3D4E5f6a7b8c", None).unwrap();
    let scope = pool_scope(&database, CHAIN, 1);
    let err = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v3(address))
        })
        .unwrap_err();
    assert!(
        matches!(err, ReadError::Db(crate::DbError::Decode(_))),
        "a non-empty map with no stamp must refuse, got {err:?}"
    );
}

#[test]
fn pool_snapshot_v4_matches_the_raw_reads() {
    let dir = TempDir::new().unwrap();
    let database = fixture_copy(dir.path(), "parity.db");
    let db = read_only(&database);
    let manager =
        Address::parse_checksummed("0x498581fF718922c3f8e6A244956aF099B2652b2b", None).unwrap();
    let pool_hash = B256::from_slice(
        &alloy::hex::decode("96d4b53a38337a5733179751781178a2613306063c511b78cd02684739288c0a")
            .unwrap(),
    );
    let raw_map = db.fetch_liquidity_map_v4(manager, pool_hash).unwrap();
    let raw_block = db
        .fetch_liquidity_update_block_v4(manager, pool_hash)
        .unwrap();
    let scope = pool_scope(&database, CHAIN, 1);

    let snapshot = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v4(manager, pool_hash))
        })
        .unwrap()
        .expect("the fixture's V4 pool has a liquidity snapshot");

    assert_eq!(Some(snapshot.liquidity().clone()), raw_map);
    assert_eq!(snapshot.update_block(), raw_block);
    assert_eq!(
        snapshot.pool().key(),
        crate::snapshot::PoolKey::V4 {
            pool_manager: manager,
            pool_hash: format!("{pool_hash}"),
        }
    );
}

/// The catalog carries exactly what the two reads a strategy's live context
/// performs return: one row per id, one id per address.
#[test]
fn token_catalog_matches_the_raw_token_reads() {
    let dir = TempDir::new().unwrap();
    let database = fixture_copy(dir.path(), "parity.db");
    let db = read_only(&database);
    let scope = pool_scope(&database, CHAIN, 1);

    let catalog = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.token_catalog(CHAIN)
        })
        .unwrap();

    assert!(!catalog.is_empty());
    assert_eq!(catalog.chain_id(), CHAIN);
    for row in catalog.tokens() {
        assert_eq!(
            catalog.token(u64::try_from(row.id).unwrap()),
            Some(row),
            "the catalog's id lookup is the raw id read"
        );
        assert_eq!(
            db.fetch_token_by_id(row.id).unwrap().as_ref(),
            Some(row),
            "the catalog row is the raw fetch_token_by_id row"
        );
    }

    let addresses: Vec<Address> = catalog.tokens().iter().map(|row| row.address).collect();
    let raw = db.fetch_token_ids_by_address(CHAIN, &addresses).unwrap();
    for address in addresses {
        assert_eq!(
            catalog.token_id(&address),
            raw.get(&address).copied(),
            "the catalog's address index is the raw batch resolution"
        );
    }
    for row in catalog.tokens() {
        assert_eq!(
            catalog.token_id(&row.address),
            Some(u64::try_from(row.id).expect("fixture token ids fit u64")),
            "every row in the catalog resolves through the address index"
        );
    }
    assert_eq!(catalog.token_id(&Address::repeat_byte(0xAB)), None);
    assert_eq!(
        catalog.token(999_999),
        None,
        "an id the chain does not store resolves to nothing"
    );
}

#[test]
fn path_graph_matches_the_raw_graph_reads() {
    let dir = TempDir::new().unwrap();
    let database = fixture_copy(dir.path(), "pathfinding.db");
    let db = read_only(&database);
    let kinds = [PoolKind::V2, PoolKind::V3, PoolKind::V4];
    let scope = pool_scope(&database, CHAIN, 1);

    let graph = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.path_graph(CHAIN, &kinds, 2)
        })
        .unwrap();

    assert_eq!(graph.chain_id(), CHAIN);
    assert_eq!(
        graph.data(),
        &db.fetch_path_graph_edges(CHAIN, &kinds).unwrap(),
        "the typed graph is the raw edge read"
    );
    assert_eq!(
        graph.candidate_tokens(),
        &db.fetch_tokens_with_min_degree(CHAIN, 2, &kinds).unwrap(),
        "the candidate set is the raw degree read"
    );
    assert_ne!(graph.edges(), []);
    assert!(!graph.candidate_tokens().is_empty());
}

#[test]
fn the_chain_scoped_session_answers_the_same_path_graph() {
    let dir = TempDir::new().unwrap();
    let database = fixture_copy(dir.path(), "pathfinding.db");
    let db = read_only(&database);
    let kinds = [PoolKind::V2, PoolKind::V3, PoolKind::V4];
    let exchange = pool_scope(&database, CHAIN, 1);
    let chain_scope = crate::read_session::PoolChainScope::chain(&database, CHAIN).unwrap();

    let market = db
        .observe_at(&exchange, observation(CURSOR), NOW_MS, |session| {
            session.path_graph(CHAIN, &kinds, 2)
        })
        .unwrap();
    let chain_graph = db
        .read_pool_chain_at(&chain_scope, NOW_MS, |session| {
            session.path_graph(&kinds, 2)
        })
        .unwrap();

    assert_eq!(
        chain_graph, market,
        "one body answers both read classes: an exchange scope names the chain, \
         and the graph reads that chain whole"
    );
    assert_eq!(chain_graph.chain_id(), CHAIN);
    assert_ne!(chain_graph.edges(), []);
}

#[test]
fn pool_construction_input_matches_the_raw_discovery_read() {
    let dir = TempDir::new().unwrap();
    let database = fixture_copy(dir.path(), "parity.db");
    let db = read_only(&database);
    let v3_exchange = db
        .fetch_exchange_by_name(CHAIN, "aerodrome_v3")
        .unwrap()
        .unwrap();
    let v4_exchange = db
        .fetch_exchange_by_name(CHAIN, "uniswap_v4")
        .unwrap()
        .unwrap();
    let scopes = [
        pool_scope(&database, CHAIN, v4_exchange.id),
        pool_scope(&database, CHAIN, v3_exchange.id),
        pool_scope(&database, CHAIN, v3_exchange.id),
    ];
    let observed = db
        .observe_at(&scopes[0], observation(CURSOR), NOW_MS, |session| {
            session.pool_construction_input(CHAIN, &scopes)
        })
        .unwrap();

    assert_eq!(observed.chain_id(), CHAIN);
    assert_eq!(
        observed.discovery(),
        db.fetch_discovery_rows(CHAIN).unwrap().as_slice(),
        "the construction rows are the raw discovery rows"
    );
    assert_eq!(
        observed.tokens(),
        &db.observe_at(&scopes[0], observation(CURSOR), NOW_MS, |session| {
            session.token_catalog(CHAIN)
        })
        .unwrap(),
        "the construction catalog is the chain catalog"
    );

    assert_eq!(
        observed.exchanges().len(),
        2,
        "two exchanges, deduplicated from three requested scopes"
    );
    let exchanges: Vec<i64> = observed
        .exchanges()
        .iter()
        .map(|status| match status.projection().family() {
            ProjectionFamily::PoolExchange { exchange_id, .. } => exchange_id,
            other @ ProjectionFamily::AaveMarket(_) => {
                panic!("expected a pool-exchange status, got {other:?}")
            }
        })
        .collect();
    let mut sorted = exchanges.clone();
    sorted.sort_unstable();
    assert_eq!(
        exchanges, sorted,
        "statuses are in deterministic sorted order"
    );
    for status in observed.exchanges() {
        assert!(status.record().is_none(), "the fixture registers no run");
        assert_eq!(status.health(), Health::NotApplicable);
    }
}

// ── the projection-scoped door resolves against its own scope's chain ─────

#[test]
fn projection_scoped_pool_snapshot_reads_only_its_scope_chain_s_rows() {
    let chains = two_chains();
    let db = read_only(&chains.database);
    let pool = PoolRef::v3(chains.pool);

    for (chain_id, ticks, block) in [
        (CHAIN, [-100, 100], 100_i64),
        (OTHER_CHAIN, [-200, 200], 700),
    ] {
        let scope = pool_scope(&chains.database, chain_id, 1);
        let snapshot = db
            .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
                session.pool_snapshot(&pool)
            })
            .unwrap()
            .expect("both chains store this address");

        assert_eq!(
            snapshot.update_block(),
            Some(block),
            "the stamp is this scope's chain's own"
        );
        assert_eq!(
            snapshot
                .liquidity()
                .tick_data
                .keys()
                .copied()
                .collect::<std::collections::BTreeSet<i32>>(),
            ticks
                .into_iter()
                .collect::<std::collections::BTreeSet<i32>>(),
            "the ticks are this scope's chain's own"
        );
    }

    let absent = pool_scope(&chains.database, ABSENT_CHAIN, 1);
    assert!(
        db.observe_at(&absent, observation(CURSOR), NOW_MS, |session| {
            session.pool_snapshot(&pool)
        })
        .unwrap()
        .is_none(),
        "a chain holding no such pool misses instead of falling through"
    );

    let v4 = PoolRef::v4(chains.manager, chains.hash);
    let mainnet = pool_scope(&chains.database, CHAIN, 2);
    let other = pool_scope(&chains.database, OTHER_CHAIN, 4);
    let mainnet_v4 = db
        .observe_at(&mainnet, observation(CURSOR), NOW_MS, |session| {
            session.pool_snapshot(&v4)
        })
        .unwrap()
        .expect("chain 8453 stores this managed pool");
    let other_v4 = db
        .observe_at(&other, observation(CURSOR), NOW_MS, |session| {
            session.pool_snapshot(&v4)
        })
        .unwrap()
        .expect("chain 10 stores this managed pool");
    assert_eq!(mainnet_v4.update_block(), Some(250));
    assert_eq!(other_v4.update_block(), Some(800));
    assert_ne!(mainnet_v4.liquidity(), other_v4.liquidity());
}

#[test]
fn projection_scoped_pool_snapshot_refuses_a_non_pool_scope() {
    let chains = two_chains();
    let db = read_only(&chains.database);
    let market = 7;
    let aave = crate::sync::identity::ProjectionId::aave_market(&chains.database, market).unwrap();

    let refused = db.observe_at(&aave, observation(CURSOR), NOW_MS, |session| {
        session.pool_snapshot(&PoolRef::v3(chains.pool))
    });

    match refused {
        Err(ReadError::Scope(ScopeError::UnsupportedFamily { family })) => assert_eq!(
            family,
            ProjectionFamily::AaveMarket(market),
            "an Aave market scope names no chain a pool read could resolve against"
        ),
        other => panic!("a non-pool scope must refuse as UnsupportedFamily, got {other:?}"),
    }
}

// ── edge cases: empty maps, update-block extremes, sentinel identity ────────

const SEEDED_POOLS: &str = "
    INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
        (1, 8453, '0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b', 'TokA', 'TKA', 18),
        (2, 8453, '0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA', 'TokB', 'TKB', 18),
        (3, 8453, '0x0000000000000000000000000000000000000000', 'Native', 'NAT', 18),
        (4, 8453, '{all_es}', 'CurveNative', 'CNAT', 18);
    INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
        (1, 8453, 'uniswap_v3', 1, '0x1F98431c8aD98523631AE4a59f267346ea31F984');
    INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
        (10, '0x1000000000000000000000000000000000000001', 8453, 'uniswap_v3', 1, 2, 1),
        (11, '0x1000000000000000000000000000000000000002', 8453, 'uniswap_v3', 1, 2, 1),
        (12, '0x1000000000000000000000000000000000000003', 8453, 'uniswap_v2', 1, 2, 1);
    INSERT INTO uniswap_v3_pools
        (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
         fee_token0, fee_token1, fee_denominator) VALUES
        (10, 60, NULL, NULL, 500, 500, 1000000),
        (11, 60, 9223372036854775807, 0, 500, 500, 1000000);
    INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)
        VALUES (12, 3, 3, 1000);
    INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 11, -100, '1000', '1000'),
        (2, 11, 100, '-1000', '0');
    INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
        (1, '0x2000000000000000000000000000000000000001', 8453, 'uniswap_v4', NULL, 1);
    INSERT INTO managed_pools (id, kind, manager_id) VALUES
        (20, 'uniswap_v4', 1),
        (21, 'uniswap_v4', 1);
    INSERT INTO uniswap_v4_pools
        (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
         fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block)
        VALUES
        (20, '0x3000000000000000000000000000000000000000000000000000000000000001',
         '0x0000000000000000000000000000000000000000', 3, 4, 500, 500, 1000000, 10, NULL),
        (21, '0x3000000000000000000000000000000000000000000000000000000000000002',
         '0x0000000000000000000000000000000000000000', 3, 4, 500, 500, 1000000, 10,
         9223372036854775807);
    INSERT INTO managed_pool_liquidity_positions
        (id, managed_pool_id, tick, liquidity_net, liquidity_gross) VALUES
        (1, 21, -240, '500', '500');
";

fn seeded(dir: &Path) -> (PathBuf, DegenbotDb) {
    let database = write_database(dir);
    seed(
        &database,
        &SEEDED_POOLS.replace("{all_es}", &NATIVE_SENTINEL_ALL_ES.to_checksum(None)),
    );
    let db = read_only(&database);
    (database, db)
}

#[test]
fn pool_snapshot_reports_empty_maps_and_update_block_extremes() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let independent = read_only(&database);
    let scope = pool_scope(&database, CHAIN, 1);
    let empty =
        Address::parse_checksummed("0x1000000000000000000000000000000000000001", None).unwrap();
    let extreme =
        Address::parse_checksummed("0x1000000000000000000000000000000000000002", None).unwrap();
    let v2 =
        Address::parse_checksummed("0x1000000000000000000000000000000000000003", None).unwrap();
    let manager =
        Address::parse_checksummed("0x2000000000000000000000000000000000000001", None).unwrap();
    let empty_hash = B256::from_slice(
        &alloy::hex::decode("3000000000000000000000000000000000000000000000000000000000000001")
            .unwrap(),
    );
    let extreme_hash = B256::from_slice(
        &alloy::hex::decode("3000000000000000000000000000000000000000000000000000000000000002")
            .unwrap(),
    );

    db.observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
        let empty_map = session
            .pool_snapshot(&PoolRef::v3(empty))?
            .expect("a pool with no initialized ticks still has a snapshot");
        assert!(empty_map.liquidity().tick_data.is_empty());
        assert_eq!(empty_map.update_block(), None);

        let extreme_map = session
            .pool_snapshot(&PoolRef::v3(extreme))?
            .expect("the second V3 pool has a snapshot");
        assert_eq!(
            extreme_map.update_block(),
            Some(i64::MAX),
            "an extreme marker block survives the typed aggregate"
        );
        assert_eq!(extreme_map.liquidity().tick_data.len(), 2);
        assert_eq!(
            db_read(&independent, extreme),
            Some(extreme_map.liquidity().clone()),
            "the typed snapshot is the raw liquidity-map read"
        );

        assert!(
            session.pool_snapshot(&PoolRef::v3(v2))?.is_none(),
            "a V2-kind pool is not a V3 liquidity snapshot"
        );
        assert!(
            session
                .pool_snapshot(&PoolRef::v3(Address::repeat_byte(0x77)))?
                .is_none(),
            "an unknown pool misses"
        );

        let empty_v4 = session
            .pool_snapshot(&PoolRef::v4(manager, empty_hash))?
            .expect("the V4 pool with no ticks has a snapshot");
        assert!(empty_v4.liquidity().tick_data.is_empty());
        assert_eq!(empty_v4.update_block(), None);

        let extreme_v4 = session
            .pool_snapshot(&PoolRef::v4(manager, extreme_hash))?
            .expect("the second V4 pool has a snapshot");
        assert_eq!(extreme_v4.update_block(), Some(i64::MAX));
        assert_eq!(extreme_v4.liquidity().tick_data.len(), 1);
        assert!(
            session
                .pool_snapshot(&PoolRef::v4(Address::repeat_byte(0x66), extreme_hash))?
                .is_none(),
            "a V4 hash under another manager misses"
        );
        Ok(())
    })
    .unwrap();
}

fn db_read(db: &DegenbotDb, pool: Address) -> Option<crate::snapshot::LiquidityMap> {
    db.fetch_liquidity_map(pool).unwrap()
}

#[test]
fn exchange_statuses_dedups_and_orders_deterministically() {
    let dir = TempDir::new().unwrap();
    let (database, db) = statuses_database(dir.path());
    let second = pool_scope(&database, CHAIN, 2);
    let fifth = pool_scope(&database, CHAIN, 5);
    let _writer = PoolWriter::following(&[fifth.clone(), second.clone()], CURSOR);

    let requested = [fifth.clone(), second.clone(), fifth.clone(), second.clone()];
    let set = db
        .observe_at(&second, observation(CURSOR), NOW_MS, |session| {
            session.exchange_statuses(&requested)
        })
        .unwrap();
    let reversed = db
        .observe_at(&second, observation(CURSOR), NOW_MS, |session| {
            session.exchange_statuses(&requested.into_iter().rev().collect::<Vec<_>>())
        })
        .unwrap();

    assert_eq!(set.len(), 2, "duplicates collapse");
    assert_eq!(
        set, reversed,
        "the request's spelling never perturbs the set"
    );
    let scopes = set.scopes();
    assert_eq!(scopes[0], &second);
    assert!(
        matches!(
            scopes[1].family(),
            ProjectionFamily::PoolExchange { exchange_id: 5, .. }
        ),
        "the set is ordered by exchange id, not by request order"
    );
    for status in &set {
        assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
        assert_eq!(status.health(), Health::Live);
    }
    assert_eq!(
        set.get(CHAIN, 2)
            .map(crate::read_session::ScopeStatus::health),
        Some(Health::Live)
    );
    assert!(set.get(CHAIN, 3).is_none());
}

#[test]
fn token_catalog_keeps_native_sentinel_identities() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = pool_scope(&database, CHAIN, 1);

    let catalog = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.token_catalog(CHAIN)
        })
        .unwrap();

    assert_eq!(
        catalog.native_sentinel_ids(),
        vec![3, 4],
        "the V4 and Curve sentinel rows keep distinct ids in protocol order"
    );
    assert_eq!(catalog.token_id(&Address::ZERO), Some(3));
    assert_eq!(catalog.token_id(&NATIVE_SENTINEL_ALL_ES), Some(4));
    assert_ne!(
        catalog.token_id(&Address::ZERO),
        catalog.token_id(&NATIVE_SENTINEL_ALL_ES),
        "the database never coalesces the protocol spellings"
    );
    assert!(crate::pathfinding::is_protocol_native_sentinel(
        &NATIVE_SENTINEL_ALL_ES
    ));
}

// ── multi-exchange status coherence ────────────────────────────────────────

fn two_exchanges(database: &Path) {
    seed(
        database,
        "INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
            (2, 8453, 'uniswap_v3', 1, '0x1F98431c8aD98523631AE4a59f267346ea31F984'),
            (5, 8453, 'aerodrome_v3', 1, '0x1AE92F98d07afFD821725Cd463C223c1E8C5A6d2');",
    );
}

fn statuses_database(dir: &Path) -> (PathBuf, DegenbotDb) {
    let database = write_database(dir);
    two_exchanges(&database);
    let db = read_only(&database);
    (database, db)
}

#[test]
fn exchange_statuses_refuses_foreign_database_family_and_chain() {
    let dir = TempDir::new().unwrap();
    let (database, db) = statuses_database(dir.path());
    let second = pool_scope(&database, CHAIN, 2);
    let other_dir = TempDir::new().unwrap();
    let (other_database, _other_db) = statuses_database(other_dir.path());
    let foreign = pool_scope(&other_database, CHAIN, 2);

    let error = db
        .observe_at(&second, observation(CURSOR), NOW_MS, |session| {
            session.exchange_statuses(&[second.clone(), foreign.clone()])
        })
        .unwrap_err();
    match error {
        ReadError::Scope(ScopeError::ForeignDatabase { session, scope }) => {
            assert_eq!(session, database);
            assert_eq!(scope, foreign);
        }
        other => panic!("a foreign scope must be refused, got {other:?}"),
    }

    let market = ProjectionId::aave_market(&database, 7).unwrap();
    let error = db
        .observe_at(&second, observation(CURSOR), NOW_MS, |session| {
            session.exchange_statuses(&[market])
        })
        .unwrap_err();
    assert!(
        matches!(
            error,
            ReadError::Scope(ScopeError::UnsupportedFamily {
                family: ProjectionFamily::AaveMarket(7)
            })
        ),
        "an Aave market scope is not a pool exchange, got {error:?}"
    );

    let other_chain = pool_scope(&database, CHAIN, 2);
    let same_database_other_chain = pool_scope(&database, 1, 2);
    let error = db
        .observe_at(&other_chain, observation(CURSOR), NOW_MS, |session| {
            session.exchange_statuses(&[other_chain.clone(), same_database_other_chain])
        })
        .unwrap_err();
    assert!(
        matches!(error, ReadError::Scope(ScopeError::ForeignChain { .. })),
        "one set never mixes chains, got {error:?}"
    );

    let error = db
        .observe_at(&other_chain, observation(CURSOR), NOW_MS, |session| {
            session.pool_construction_input(CHAIN, &[pool_scope(&database, 1, 2)])
        })
        .unwrap_err();
    assert!(
        matches!(
            error,
            ReadError::Scope(ScopeError::ForeignChain { chain_id, .. }) if chain_id == CHAIN
        ),
        "construction input refuses a scope from another chain, got {error:?}"
    );
}

#[test]
fn multi_exchange_status_coherence_under_a_concurrent_writer() {
    let dir = TempDir::new().unwrap();
    let (database, db) = statuses_database(dir.path());
    let second = pool_scope(&database, CHAIN, 2);
    let fifth = pool_scope(&database, CHAIN, 5);
    let mut writer = PoolWriter::following(&[second.clone(), fifth.clone()], CURSOR);

    let (before, after) = db
        .observe_at(&second, observation(CURSOR), NOW_MS, |session| {
            let before = session.exchange_statuses(&[second.clone(), fifth.clone()])?;
            writer.record(Lifecycle::CatchingUp, CURSOR);
            let after = session.exchange_statuses(&[fifth.clone(), second.clone()])?;
            Ok((before, after))
        })
        .unwrap();

    assert_eq!(
        before, after,
        "the registry rows are one snapshot for the session's whole lifetime"
    );
    for status in &after {
        assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
        assert_eq!(status.health(), Health::Live);
    }
    let first_version = before
        .get(CHAIN, 2)
        .and_then(|status| status.record().map(|record| record.record_version));

    let live = db
        .observe_at(&second, observation(CURSOR), NOW_MS, |session| {
            session.exchange_statuses(&[second.clone(), fifth.clone()])
        })
        .unwrap();
    for status in &live {
        assert_eq!(
            status.lifecycle(),
            Some(Lifecycle::CatchingUp),
            "a new session sees the writer's one committed status write"
        );
    }
    assert_ne!(
        live.get(CHAIN, 2)
            .and_then(|status| status.record().map(|record| record.record_version)),
        first_version,
        "the multi-exchange status write advanced every scoped record once"
    );
    assert_eq!(
        live.get(CHAIN, 5)
            .and_then(|status| status.record().map(|record| record.record_version)),
        live.get(CHAIN, 2)
            .and_then(|status| status.record().map(|record| record.record_version)),
        "one multi-exchange run's status write covers both scopes"
    );
}

#[test]
fn a_session_sees_one_cut_across_a_concurrent_writer_commit() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = pool_scope(&database, CHAIN, 1);
    let pool =
        Address::parse_checksummed("0x1000000000000000000000000000000000000001", None).unwrap();
    let independent = read_only(&database);
    let mode: String = independent
        .lock()
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        mode, "wal",
        "the frozen cut is WAL snapshot isolation, not a lock the writer waits on"
    );

    let (frozen, live) = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            let frozen = (
                session.pool_snapshot(&PoolRef::v3(pool))?,
                session.pool_construction_input(CHAIN, std::slice::from_ref(&scope))?,
                session.path_graph(CHAIN, &[PoolKind::V2, PoolKind::V3, PoolKind::V4], 1)?,
            );
            let baseline = independent.fetch_liquidity_map(pool).unwrap();

            seed(
                &database,
                "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross)
                     VALUES (9, 10, 60, '77', '77');
                 UPDATE uniswap_v3_pools SET liquidity_update_block = 777 WHERE pool_id = 10;
                 INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)
                     VALUES (99, '0x1000000000000000000000000000000000000009', 8453, 'uniswap_v3', 1, 2, 1);",
            );

            let again = (
                session.pool_snapshot(&PoolRef::v3(pool))?,
                session.pool_construction_input(CHAIN, std::slice::from_ref(&scope))?,
                session.path_graph(CHAIN, &[PoolKind::V2, PoolKind::V3, PoolKind::V4], 1)?,
            );
            Ok((frozen, (again, baseline)))
        })
        .unwrap();
    let (repeated, baseline) = live;

    assert_eq!(frozen, repeated, "every aggregate read is one snapshot");
    assert_eq!(
        baseline.expect("the pool has a map").tick_data.len(),
        0,
        "a per-call read before the commit sees the old cut"
    );

    let fresh = independent.fetch_liquidity_map(pool).unwrap().unwrap();
    assert_eq!(
        fresh.tick_data.len(),
        1,
        "a per-call read after the commit sees the advance"
    );
    let after = db
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.pool_snapshot(&PoolRef::v3(pool))
        })
        .unwrap()
        .unwrap();
    assert_eq!(after.update_block(), Some(777));
    assert_eq!(after.liquidity().tick_data.len(), 1);
}

#[test]
fn requiring_current_still_fails_closed_while_a_set_observes_the_scope() {
    let dir = TempDir::new().unwrap();
    let (database, db) = statuses_database(dir.path());
    let second = pool_scope(&database, CHAIN, 2);

    let observed = db
        .observe_at(&second, observation(CURSOR), NOW_MS, |session| {
            session.exchange_statuses(std::slice::from_ref(&second))
        })
        .unwrap();
    assert!(observed.get(CHAIN, 2).unwrap().record().is_none());

    let mut ran = false;
    let refused = db.require_current_at(&second, observation(CURSOR), NOW_MS, |_session| {
        ran = true;
        Ok(())
    });
    assert!(
        matches!(
            refused,
            Err(ReadError::Refused {
                refusal: crate::read_session::Refusal::NoStatus,
                ..
            })
        ),
        "observing a status set never admits a current read, got {refused:?}"
    );
    assert!(!ran);

    let writer = PoolWriter::following(std::slice::from_ref(&second), CURSOR);
    let admitted = db
        .require_current_at(&second, observation(CURSOR), NOW_MS, |session| {
            Ok(session.current_status().health())
        })
        .unwrap();
    assert_eq!(admitted, Health::Live);

    let mut writer = writer;
    writer.record(Lifecycle::CatchingUp, CURSOR);
    let refused = db.require_current_at(&second, observation(CURSOR), NOW_MS, |_session| Ok(()));
    assert!(
        matches!(
            refused,
            Err(ReadError::Refused {
                refusal: crate::read_session::Refusal::NotFollowing {
                    lifecycle: Lifecycle::CatchingUp
                },
                ..
            })
        ),
        "the policy door still refuses a non-following scope, got {refused:?}"
    );
}

/// The M1.6 strategy-policy boundary: a `RequireCurrent` gate over an Aave
/// market scope with no admitted run record has no status to admit it, so the
/// door stays fail-closed instead of demanding an observation nothing
/// produces.
#[test]
fn requiring_current_on_an_aave_market_scope_fails_closed() {
    let dir = TempDir::new().unwrap();
    let (database, db) = statuses_database(dir.path());
    let market = ProjectionId::aave_market(&database, 1).unwrap();

    let mut ran = false;
    let refused = db.require_current_at(&market, observation(CURSOR), NOW_MS, |_session| {
        ran = true;
        Ok(())
    });
    assert!(
        matches!(
            refused,
            Err(ReadError::Refused {
                refusal: crate::read_session::Refusal::NoStatus,
                ..
            })
        ),
        "an Aave market scope has no run status to admit it, got {refused:?}"
    );
    assert!(!ran, "a refused admission never runs the read");

    let observed_scope = db
        .observe_at(&market, observation(CURSOR), NOW_MS, |session| {
            Ok(session.scope().clone())
        })
        .unwrap();
    assert_eq!(
        observed_scope, market,
        "the Observe door admits the same scope, so the refusal is the policy's, not the read's"
    );
}

#[test]
fn aggregate_reads_cannot_open_a_second_transaction() {
    let dir = TempDir::new().unwrap();
    let (database, db) = seeded(dir.path());
    let scope = pool_scope(&database, CHAIN, 1);

    db.observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
        assert!(
            db.try_lock().is_none(),
            "the session owns the handle, so no caller can assemble an aggregate from a second read"
        );
        let catalog = session.token_catalog(CHAIN)?;
        let snapshot = session.pool_snapshot(&PoolRef::v3(
            Address::parse_checksummed("0x1000000000000000000000000000000000000002", None).unwrap(),
        ))?;
        assert!(snapshot.is_some());
        assert!(!catalog.is_empty());
        Ok(())
    })
    .unwrap();

    assert!(
        db.lock()
            .execute("CREATE TABLE should_fail (a INT)", [])
            .is_err(),
        "the reader handle stays query_only outside the session too"
    );
}
