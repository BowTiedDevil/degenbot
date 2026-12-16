//! Runtime contracts for the v24 `exchange_discovery_state` store: chain-qualified
//! doors, column-preserving independent writers, crash/rollback boundaries, and
//! claim-only rendering.
#![expect(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};

use alloy::primitives::B256;
use degenbot_db::discovery_coverage::{
    discovery_state_on_conn, mark_covered_on_conn, read_frontier_on_conn, write_frontier_on_conn,
    DiscoveryState,
};
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::pool_sync::{ScanFrontier, ScanFrontierAdvance, ScanFrontierOrigin};
use degenbot_db::sync::{BlockCoordinate, PoolSyncError};
use degenbot_db::{create_new_database, DbError};
use rusqlite::{params, Connection, OptionalExtension};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const WRONG_CHAIN: i64 = 2;
const EXCHANGE: i64 = 7;
const OTHER_EXCHANGE: i64 = 8;
const ABSENT_EXCHANGE: i64 = 999;
const FACTORY: &str = "0x1F98431c8aD98523631AE4a59f267346ea31F984";

type RawRow = (i64, Option<i64>, Option<String>, Option<String>);

fn fresh_db() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("degenbot.db");
    create_new_database(&path).unwrap();
    (dir, path)
}

fn seed_exchange(path: &Path, id: i64, chain_id: i64, name: &str) {
    Connection::open(path)
        .unwrap()
        .execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (?1, ?2, ?3, 1, ?4)",
            params![id, chain_id, name, FACTORY],
        )
        .unwrap();
}

fn raw_row(path: &Path, exchange_id: i64) -> Option<RawRow> {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT covered_from_genesis, scanned_block, scanned_hash, scanned_origin \
             FROM exchange_discovery_state WHERE exchange_id = ?1",
            params![exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .unwrap()
}

fn state_row_count(path: &Path) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM exchange_discovery_state", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn view_discovery(path: &Path, exchange_id: i64) -> (i64, i64, i64) {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT discovery_state_present, discovery_from_genesis, discovery_scanned \
             FROM exchange_sync_status WHERE exchange_id = ?1",
            params![exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn coordinate(block: u64, seed: u8) -> BlockCoordinate {
    BlockCoordinate::new(block, B256::repeat_byte(seed))
}

fn windowed(block: u64, seed: u8) -> ScanFrontier {
    ScanFrontier::new(coordinate(block, seed), ScanFrontierOrigin::Windowed)
}

fn classify(path: &Path, chain_id: i64, exchange_id: i64) -> Result<DiscoveryState, DbError> {
    discovery_state_on_conn(&Connection::open(path).unwrap(), chain_id, exchange_id)
}

#[test]
fn absent_row_frontier_first_defaults_claim_to_zero_and_stores_the_triple() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
    let at_100 = windowed(100, 0xAA);

    let written = handle
        .pool_sync_transaction(EXCHANGE, |tx| {
            tx.advance_scan_frontier(
                CHAIN,
                &ScanFrontierAdvance::advance(at_100.coordinate(), ScanFrontierOrigin::Windowed),
            )
        })
        .unwrap();
    assert_eq!(written, at_100);
    assert_eq!(
        raw_row(&path, EXCHANGE),
        Some((
            0,
            Some(100),
            Some(at_100.coordinate().block_hash().to_string()),
            Some(String::from("windowed")),
        )),
        "the absent row is inserted by DEFAULT 0 with the scanned triple"
    );
    assert!(!handle
        .exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap());
    assert_eq!(
        classify(&path, CHAIN, EXCHANGE).unwrap(),
        DiscoveryState::Scanned {
            covered_from_genesis: false,
            coordinate: at_100.coordinate(),
            origin: ScanFrontierOrigin::Windowed,
        }
    );
    assert_eq!(view_discovery(&path, EXCHANGE), (1, 0, 1));
}

#[test]
fn frontier_then_claim_preserves_the_scanned_triple() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
    let at_100 = windowed(100, 0xAA);
    handle
        .pool_sync_transaction(EXCHANGE, |tx| {
            tx.advance_scan_frontier(
                CHAIN,
                &ScanFrontierAdvance::advance(at_100.coordinate(), ScanFrontierOrigin::Windowed),
            )
        })
        .unwrap();
    let after_frontier = raw_row(&path, EXCHANGE);

    handle
        .mark_exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap();
    assert!(handle
        .exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap());
    let after_claim = raw_row(&path, EXCHANGE);
    let expected = after_frontier.map(|(_, block, hash, origin)| (1, block, hash, origin));
    assert_eq!(
        after_claim, expected,
        "the claim writer preserves the scanned triple"
    );
    assert_eq!(view_discovery(&path, EXCHANGE), (1, 1, 1));
}

#[test]
fn claim_then_frontier_preserves_the_claim_and_claim_only_renders_claim_only() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();

    handle
        .mark_exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap();
    assert_eq!(
        raw_row(&path, EXCHANGE),
        Some((1, None, None, None)),
        "the claim writer creates a claim-only row with a NULL triple"
    );
    assert!(handle
        .exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap());
    let frontier = handle
        .pool_sync_transaction(EXCHANGE, |tx| tx.scan_frontier(CHAIN))
        .unwrap();
    assert_eq!(frontier, None, "claim-only stores no scan frontier");
    let state = classify(&path, CHAIN, EXCHANGE).unwrap();
    assert_eq!(state, DiscoveryState::ClaimOnly);
    assert_eq!(state.label(), "claim_only");
    assert_eq!(view_discovery(&path, EXCHANGE), (1, 1, 0));

    let at_100 = windowed(100, 0xAA);
    handle
        .pool_sync_transaction(EXCHANGE, |tx| {
            tx.advance_scan_frontier(
                CHAIN,
                &ScanFrontierAdvance::advance(at_100.coordinate(), ScanFrontierOrigin::Windowed),
            )
        })
        .unwrap();
    assert_eq!(
        raw_row(&path, EXCHANGE),
        Some((
            1,
            Some(100),
            Some(at_100.coordinate().block_hash().to_string()),
            Some(String::from("windowed")),
        )),
        "the frontier writer preserves covered_from_genesis=1"
    );
    assert_eq!(
        classify(&path, CHAIN, EXCHANGE).unwrap(),
        DiscoveryState::Scanned {
            covered_from_genesis: true,
            coordinate: at_100.coordinate(),
            origin: ScanFrontierOrigin::Windowed,
        }
    );
    assert_eq!(view_discovery(&path, EXCHANGE), (1, 1, 1));
}

#[test]
fn crash_between_commits_leaves_the_other_dimension_intact() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    let at_100 = windowed(100, 0xAA);
    {
        let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
        handle
            .pool_sync_transaction(EXCHANGE, |tx| {
                tx.advance_scan_frontier(
                    CHAIN,
                    &ScanFrontierAdvance::advance(
                        at_100.coordinate(),
                        ScanFrontierOrigin::Windowed,
                    ),
                )
            })
            .unwrap();
    }

    {
        let (restarted, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
        assert_eq!(
            restarted
                .pool_sync_transaction(EXCHANGE, |tx| tx.scan_frontier(CHAIN))
                .unwrap(),
            Some(at_100),
            "a commit between the two writes leaves the frontier durable"
        );
        assert!(!restarted
            .exchange_discovered_from_genesis(CHAIN, EXCHANGE)
            .unwrap());
    }

    {
        let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
        handle
            .mark_exchange_discovered_from_genesis(CHAIN, EXCHANGE)
            .unwrap();
    }
    let (restarted, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
    assert!(restarted
        .exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap());
    assert_eq!(
        restarted
            .pool_sync_transaction(EXCHANGE, |tx| tx.scan_frontier(CHAIN))
            .unwrap(),
        Some(at_100),
        "the later claim commit does not disturb the frontier"
    );
}

#[test]
fn crash_between_claim_first_commits_leaves_the_claim_only() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    {
        let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
        handle
            .mark_exchange_discovered_from_genesis(CHAIN, EXCHANGE)
            .unwrap();
    }
    let (restarted, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
    assert!(restarted
        .exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap());
    assert_eq!(
        restarted
            .pool_sync_transaction(EXCHANGE, |tx| tx.scan_frontier(CHAIN))
            .unwrap(),
        None
    );
    assert_eq!(
        classify(&path, CHAIN, EXCHANGE).unwrap(),
        DiscoveryState::ClaimOnly
    );
}

#[test]
fn rollback_of_each_writer_leaves_no_partial_change() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
    let at_100 = windowed(100, 0xAA);
    let at_120 = windowed(120, 0xBB);

    let refused_frontier_first: Result<ScanFrontier, PoolSyncError> =
        handle.pool_sync_transaction(EXCHANGE, |tx| {
            tx.advance_scan_frontier(
                CHAIN,
                &ScanFrontierAdvance::advance(at_100.coordinate(), ScanFrontierOrigin::Windowed),
            )?;
            Err(PoolSyncError::EmptyBatch)
        });
    assert!(matches!(
        refused_frontier_first,
        Err(PoolSyncError::EmptyBatch)
    ));
    assert_eq!(
        raw_row(&path, EXCHANGE),
        None,
        "a rolled-back first frontier write leaves no row"
    );

    handle
        .pool_sync_transaction(EXCHANGE, |tx| {
            tx.advance_scan_frontier(
                CHAIN,
                &ScanFrontierAdvance::advance(at_100.coordinate(), ScanFrontierOrigin::Windowed),
            )
        })
        .unwrap();
    let before = raw_row(&path, EXCHANGE);
    let refused_frontier: Result<ScanFrontier, PoolSyncError> =
        handle.pool_sync_transaction(EXCHANGE, |tx| {
            tx.advance_scan_frontier(
                CHAIN,
                &ScanFrontierAdvance::advance(at_120.coordinate(), ScanFrontierOrigin::Windowed),
            )?;
            Err(PoolSyncError::EmptyBatch)
        });
    assert!(matches!(refused_frontier, Err(PoolSyncError::EmptyBatch)));
    assert_eq!(raw_row(&path, EXCHANGE), before);

    let refused_claim: Result<(), PoolSyncError> = handle.pool_sync_transaction(EXCHANGE, |tx| {
        tx.mark_exchange_discovered_from_genesis(CHAIN)?;
        Err(PoolSyncError::EmptyBatch)
    });
    assert!(matches!(refused_claim, Err(PoolSyncError::EmptyBatch)));
    assert_eq!(raw_row(&path, EXCHANGE), before);
    assert!(!handle
        .exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap());
}

#[test]
fn wrong_chain_and_absent_exchange_are_refused_without_creating_rows() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
    let advance = ScanFrontierAdvance::advance(coordinate(100, 0xAA), ScanFrontierOrigin::Windowed);

    for chain_id in [WRONG_CHAIN, CHAIN] {
        let exchange_id = if chain_id == CHAIN {
            ABSENT_EXCHANGE
        } else {
            EXCHANGE
        };
        assert!(matches!(
            handle.mark_exchange_discovered_from_genesis(chain_id, exchange_id),
            Err(DbError::MissingRow(_))
        ));
        assert!(matches!(
            handle.exchange_discovered_from_genesis(chain_id, exchange_id),
            Err(DbError::MissingRow(_))
        ));
        assert!(matches!(
            discovery_state_on_conn(&Connection::open(&path).unwrap(), chain_id, exchange_id),
            Err(DbError::MissingRow(_))
        ));
        let wrote: Result<ScanFrontier, PoolSyncError> = handle
            .pool_sync_transaction(exchange_id, |tx| {
                tx.advance_scan_frontier(chain_id, &advance)
            });
        assert!(matches!(
            wrote,
            Err(PoolSyncError::Db(DbError::MissingRow(_)))
        ));
        let read: Result<Option<ScanFrontier>, PoolSyncError> =
            handle.pool_sync_transaction(exchange_id, |tx| tx.scan_frontier(chain_id));
        assert!(matches!(
            read,
            Err(PoolSyncError::Db(DbError::MissingRow(_)))
        ));
    }
    assert_eq!(state_row_count(&path), 0, "no refused call created a row");
    assert_eq!(
        classify(&path, CHAIN, EXCHANGE).unwrap(),
        DiscoveryState::NeverScanned
    );
    assert_eq!(
        classify(&path, CHAIN, EXCHANGE).unwrap().label(),
        "never_scanned"
    );
}

#[test]
fn wrong_chain_and_absent_exchange_are_refused_on_preexisting_rows() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    seed_exchange(&path, OTHER_EXCHANGE, CHAIN, "uniswap_v2");
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
    let at_100 = windowed(100, 0xAA);
    handle
        .pool_sync_transaction(EXCHANGE, |tx| {
            tx.advance_scan_frontier(
                CHAIN,
                &ScanFrontierAdvance::advance(at_100.coordinate(), ScanFrontierOrigin::Windowed),
            )
        })
        .unwrap();
    handle
        .mark_exchange_discovered_from_genesis(CHAIN, EXCHANGE)
        .unwrap();
    handle
        .mark_exchange_discovered_from_genesis(CHAIN, OTHER_EXCHANGE)
        .unwrap();
    let scanned_before = raw_row(&path, EXCHANGE);
    let claim_only_before = raw_row(&path, OTHER_EXCHANGE);
    assert_eq!(claim_only_before, Some((1, None, None, None)));

    let advance_120 =
        ScanFrontierAdvance::advance(coordinate(120, 0xBB), ScanFrontierOrigin::Genesis);
    for (chain_id, exchange_id) in [
        (WRONG_CHAIN, EXCHANGE),
        (WRONG_CHAIN, OTHER_EXCHANGE),
        (CHAIN, ABSENT_EXCHANGE),
    ] {
        assert!(matches!(
            handle.mark_exchange_discovered_from_genesis(chain_id, exchange_id),
            Err(DbError::MissingRow(_))
        ));
        assert!(matches!(
            handle.exchange_discovered_from_genesis(chain_id, exchange_id),
            Err(DbError::MissingRow(_))
        ));
        assert!(matches!(
            discovery_state_on_conn(&Connection::open(&path).unwrap(), chain_id, exchange_id),
            Err(DbError::MissingRow(_))
        ));
        let wrote: Result<ScanFrontier, PoolSyncError> = handle
            .pool_sync_transaction(exchange_id, |tx| {
                tx.advance_scan_frontier(chain_id, &advance_120)
            });
        assert!(matches!(
            wrote,
            Err(PoolSyncError::Db(DbError::MissingRow(_)))
        ));
        let read: Result<Option<ScanFrontier>, PoolSyncError> =
            handle.pool_sync_transaction(exchange_id, |tx| tx.scan_frontier(chain_id));
        assert!(matches!(
            read,
            Err(PoolSyncError::Db(DbError::MissingRow(_)))
        ));
    }
    assert_eq!(
        raw_row(&path, EXCHANGE),
        scanned_before,
        "a refused write mutates no preexisting scanned row"
    );
    assert_eq!(
        raw_row(&path, OTHER_EXCHANGE),
        claim_only_before,
        "a refused write mutates no preexisting claim-only row"
    );
    assert_eq!(state_row_count(&path), 2);
    assert_eq!(
        classify(&path, CHAIN, EXCHANGE).unwrap(),
        DiscoveryState::Scanned {
            covered_from_genesis: true,
            coordinate: at_100.coordinate(),
            origin: ScanFrontierOrigin::Windowed,
        }
    );
    assert_eq!(
        classify(&path, CHAIN, OTHER_EXCHANGE).unwrap(),
        DiscoveryState::ClaimOnly
    );
}

#[test]
fn correct_chain_store_doors_pass_with_foreign_keys_on() {
    let (_dir, path) = fresh_db();
    seed_exchange(&path, EXCHANGE, CHAIN, "uniswap_v3");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    let fk: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .unwrap();
    assert_eq!(fk, 1);

    assert!(
        conn.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (999, 1, ?1, 'windowed')",
            params![B256::repeat_byte(0x01).to_string()],
        )
        .is_err(),
        "the FK refuses a discovery row for an absent exchange"
    );
    assert_eq!(
        discovery_state_on_conn(&conn, CHAIN, EXCHANGE).unwrap(),
        DiscoveryState::NeverScanned
    );

    let at_100 = windowed(100, 0xAA);
    write_frontier_on_conn(&conn, CHAIN, EXCHANGE, at_100).unwrap();
    assert_eq!(
        read_frontier_on_conn(&conn, CHAIN, EXCHANGE).unwrap(),
        Some(at_100)
    );
    mark_covered_on_conn(&conn, CHAIN, EXCHANGE).unwrap();
    assert_eq!(
        discovery_state_on_conn(&conn, CHAIN, EXCHANGE).unwrap(),
        DiscoveryState::Scanned {
            covered_from_genesis: true,
            coordinate: at_100.coordinate(),
            origin: ScanFrontierOrigin::Windowed,
        }
    );
}
