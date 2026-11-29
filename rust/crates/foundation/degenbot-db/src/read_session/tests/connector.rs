//! The connector roster against real `SQLite`: the four populations from one
//! chain-only session, their order, the chain filter, the frozen cut a
//! concurrent commit cannot pierce, and the unobserved (offline-boot) arm.

#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::{Address, B256};
use rusqlite::Connection;
use tempfile::TempDir;

use crate::connection::DegenbotDb;
use crate::read_session::{Observation, PoolChainScope};

const NOW_MS: i64 = 1_000_000;
const CHAIN: i64 = 8453;
const HEAD: i64 = 21_000_000;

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

fn chain_scope(database: &Path) -> PoolChainScope {
    PoolChainScope::chain(database, CHAIN).unwrap()
}

const V2_POOL: Address = Address::repeat_byte(0xB1);
const V3_POOL: Address = Address::repeat_byte(0xC1);
const PANCAKE_POOL: Address = Address::repeat_byte(0xC2);
const FOREIGN_V3_POOL: Address = Address::repeat_byte(0xC3);
const V4_MANAGER: Address = Address::repeat_byte(0xE0);
const V4_STATE_VIEW: Address = Address::repeat_byte(0xE1);
const V4_HASH: B256 = B256::repeat_byte(0xA1);
const LFJ_POOL: Address = Address::repeat_byte(0xD1);
const LFJ_MANAGER: Address = Address::repeat_byte(0xD2);

/// One chain with a V2 species row, two V3 species rows, a V3 row on another
/// chain, a V4 managed pool, and an unsupported family on both sides of the
/// polymorphic base.
fn seeded() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let database = database(dir.path());
    write(&database)
        .execute_batch(&format!(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
               (1, 8453, '0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b', 'A', 'A', 18),
               (2, 8453, '0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA', 'B', 'B', 18);
             INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
               (1, 8453, 'aerodrome_v2', 1, '0x420DD381b31aEf6683db6B902084cB0FFECe40Da'),
               (2, 8453, 'uniswap_v3', 1, '0x33128a8fC17869897dcE68Ed026d694621f6FDfD'),
               (3, 8453, 'uniswap_v4', 1, '0x0000000000000000000000000000000000000001');
             INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
               (1, '{v2_pool}', 8453, 'aerodrome_v2', 1, 2, 1),
               (2, '{v3_pool}', 8453, 'uniswap_v3', 1, 2, 2),
               (3, '{pancake_pool}', 8453, 'pancakeswap_v3', 1, 2, 2),
               (4, '{foreign_v3_pool}', 1, 'uniswap_v3', 1, 2, 2),
               (5, '{lfj}', 8453, 'lfj_binned', 1, 2, 1);
             INSERT INTO aerodrome_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator, stable)
               VALUES (1, 5, 7, 10000, 0);
             INSERT INTO uniswap_v3_pools
               (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator)
               VALUES (2, 60, 3000, 3000, 1000000), (4, 60, 3000, 3000, 1000000);
             INSERT INTO pancakeswap_v3_pools
               (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator)
               VALUES (3, 1, 100, 100, 1000000);
             INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
               (1, '{v4_manager}', 8453, 'uniswap_v4', '{v4_state_view}', 3),
               (2, '{lfj_mgr}', 8453, 'lfj_binned', NULL, 1);
             INSERT INTO managed_pools (id, kind, manager_id) VALUES
               (10, 'uniswap_v4', 1), (11, 'lfj_binned', 2);
             INSERT INTO uniswap_v4_pools
               (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id,
                fee_currency0, fee_currency1, fee_denominator, tick_spacing) VALUES
               (10, '{V4_HASH}', '0x0000000000000000000000000000000000000000',
                1, 2, 500, 500, 1000000, 10);",
            v2_pool = V2_POOL.to_checksum(None),
            v3_pool = V3_POOL.to_checksum(None),
            pancake_pool = PANCAKE_POOL.to_checksum(None),
            foreign_v3_pool = FOREIGN_V3_POOL.to_checksum(None),
            lfj = LFJ_POOL.to_checksum(None),
            lfj_mgr = LFJ_MANAGER.to_checksum(None),
            v4_manager = V4_MANAGER.to_checksum(None),
            v4_state_view = V4_STATE_VIEW.to_checksum(None),
        ))
        .unwrap();
    (dir, database)
}

#[test]
fn one_chain_only_session_reads_every_population() {
    let (_dir, database) = seeded();
    let db = read_only(&database);
    let roster = db
        .read_pool_chain_at(&chain_scope(&database), NOW_MS, |session| {
            assert_eq!(
                session.observation(),
                None,
                "a boot that observed nothing reports no evidence"
            );
            assert_eq!(session.observation_age_ms(), None);
            session.connector_roster()
        })
        .unwrap();

    assert_eq!(roster.chain_id(), CHAIN);

    assert_eq!(roster.v2().len(), 1, "one V2 species row");
    let v2 = &roster.v2()[0];
    assert_eq!(v2.pool.kind, "aerodrome_v2");
    assert_eq!(
        (v2.fee_token0, v2.fee_token1, v2.fee_denominator),
        (5, 7, 10_000),
        "the discovered per-pool fee survives the roster read"
    );

    assert_eq!(
        roster
            .v3()
            .iter()
            .map(|row| (row.kind.as_str(), row.pool_id))
            .collect::<Vec<_>>(),
        vec![("uniswap_v3", 2), ("pancakeswap_v3", 3)],
        "every manifest V3 species, chain-filtered, the foreign-chain row absent"
    );
    assert_eq!(roster.v3()[0].address, V3_POOL.to_checksum(None));
    assert_eq!(
        (roster.v3()[0].fee_token0, roster.v3()[0].tick_spacing),
        (3000, 60)
    );

    assert_eq!(roster.v4().len(), 1, "one V4 managed pool");
    assert_eq!(roster.v4()[0].managed_pool_id, 10);
    assert_eq!(roster.v4()[0].pool_hash, V4_HASH);
    assert_eq!(roster.v4()[0].manager.address, V4_MANAGER);
    assert_eq!(roster.v4()[0].manager.state_view, Some(V4_STATE_VIEW));

    let unsupported = roster.unsupported();
    assert_eq!(unsupported.len(), 2, "one pools row, one managed family");
    assert!(
        unsupported
            .iter()
            .any(|row| row.address == LFJ_POOL && row.kind == "lfj_binned"),
        "a `pools` table row is keyed by its pool address"
    );
    assert!(
        unsupported
            .iter()
            .any(|row| row.address == LFJ_MANAGER && row.kind == "lfj_binned"),
        "a managed family is keyed by its MANAGER address"
    );
}

/// The roster is ONE cut: a commit from another connection during the session
/// cannot reach it, and the next session sees it.
#[test]
fn a_concurrent_commit_cannot_pierce_the_session_cut() {
    let (_dir, database) = seeded();
    let db = read_only(&database);
    let scope = chain_scope(&database);

    let (first, second) = db
        .observe_pool_chain_at(&scope, Observation::at(NOW_MS, HEAD), NOW_MS, |session| {
            let first = session.connector_roster()?;
            write(&database)
                .execute_batch(
                    "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)
                       VALUES (9, '0x0000000000000000000000000000000000000b09', 8453,
                               'uniswap_v2', 1, 2, 1);
                     INSERT INTO uniswap_v2_pools
                       (pool_id, fee_token0, fee_token1, fee_denominator) VALUES (9, 3, 3, 1000);",
                )
                .unwrap();
            let second = session.connector_roster()?;
            Ok::<_, crate::read_session::ReadError>((first, second))
        })
        .unwrap();

    assert_eq!(
        first.v2().len(),
        second.v2().len(),
        "the session's transaction is one snapshot across every population"
    );
    assert_eq!(first, second, "the same session answers the same roster");
    let after = db
        .observe_pool_chain_at(&scope, Observation::at(NOW_MS, HEAD), NOW_MS, |session| {
            session.connector_roster()
        })
        .unwrap();
    assert_eq!(after.v2().len(), 2, "the next session sees the commit");
}
