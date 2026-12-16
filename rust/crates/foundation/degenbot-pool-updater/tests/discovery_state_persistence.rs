//! Coordinator persistence for the v24 discovery store: the frontier write in
//! `apply_events_atomically` and the genesis claim read/write share the
//! chain-qualified `exchange_discovery_state` doors and keep independent fields.
#![expect(clippy::unwrap_used, clippy::expect_used)]

use alloy::primitives::B256;
use degenbot_db::create_new_database;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::pool_sync::{ScanFrontier, ScanFrontierAdvance, ScanFrontierOrigin};
use degenbot_db::sync::{BlockCoordinate, PoolSyncError};
use degenbot_pool_updater::{
    AdapterError, CoordinatorError, CoverageAdvance, DbPoolSyncStore, PoolSyncStore,
};
use rusqlite::Connection;
use tempfile::TempDir;

const CHAIN: i64 = 1;
const EXCHANGE: i64 = 7;
const FACTORY: &str = "0x1F98431c8aD98523631AE4a59f267346ea31F984";

fn seeded() -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("discovery-coordinator.db");
    create_new_database(&path).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (?1, ?2, 'uniswap_v2', 1, ?3)",
            rusqlite::params![EXCHANGE, CHAIN, FACTORY],
        )
        .unwrap();
    (dir, path)
}

fn coordinate(block: u64, seed: u8) -> BlockCoordinate {
    BlockCoordinate::new(block, B256::repeat_byte(seed))
}

#[test]
fn coordinator_frontier_commits_to_discovery_state_and_rolls_back_on_refusal() {
    let (_dir, path) = seeded();
    let (updater, _state) = PoolUpdaterDb::open(&path).unwrap();
    let mut store = DbPoolSyncStore::new(&updater, EXCHANGE);
    assert!(!store.discovery_covered_from_genesis().unwrap());
    assert_eq!(store.scan_frontier().unwrap(), None);

    let at_100 = ScanFrontier::new(coordinate(100, 0xAA), ScanFrontierOrigin::Windowed);
    let mut apply = |_family: Option<&Connection>| -> Result<(), AdapterError> { Ok(()) };
    let recorded = store
        .apply_events_atomically(
            &mut apply,
            &[],
            &CoverageAdvance::none(at_100.coordinate()),
            &[],
            Some(&ScanFrontierAdvance::advance(
                at_100.coordinate(),
                ScanFrontierOrigin::Windowed,
            )),
        )
        .unwrap();
    assert_eq!(recorded, 0);
    assert_eq!(store.scan_frontier().unwrap(), Some(at_100));

    let conn = Connection::open(&path).unwrap();
    let row: (i64, Option<i64>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT covered_from_genesis, scanned_block, scanned_hash, scanned_origin \
             FROM exchange_discovery_state WHERE exchange_id = ?1",
            rusqlite::params![EXCHANGE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        (
            0,
            Some(100),
            Some(at_100.coordinate().block_hash().to_string()),
            Some(String::from("windowed")),
        ),
        "the absent row is frontier-first with the schema default claim 0"
    );

    let regressed =
        ScanFrontierAdvance::advance(coordinate(80, 0xBB), ScanFrontierOrigin::Windowed);
    let error = store
        .apply_events_atomically(
            &mut apply,
            &[],
            &CoverageAdvance::none(at_100.coordinate()),
            &[],
            Some(&regressed),
        )
        .expect_err("a regressed frontier refuses the atomic commit");
    assert!(matches!(
        error,
        CoordinatorError::Store(PoolSyncError::ScanFrontierRegression { .. })
    ));
    assert_eq!(
        store.scan_frontier().unwrap(),
        Some(at_100),
        "the refused frontier commit leaves the stored frontier unchanged"
    );

    updater
        .mark_exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap();
    assert!(store.discovery_covered_from_genesis().unwrap());
    assert_eq!(
        store.scan_frontier().unwrap(),
        Some(at_100),
        "the independent claim preserves the frontier"
    );
}
