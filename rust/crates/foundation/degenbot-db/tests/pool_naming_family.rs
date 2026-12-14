//! The V2/V3 and V4 detail doors (card IN5VQV, fix wave 3): a creation event
//! NAMES its row before any detail write, and the detail write lands on that
//! named id without ever minting a second base row.
//!
//! The properties under test, per family:
//! - N names for one identity with NO detail write between them -> one base row
//!   and the same id each time (the pre-detail window);
//! - writing the detail onto a door-named id creates NO second base row;
//! - a duplicate creation event does not mint a second row;
//! - a chunk that fails after the doors rolls back completely.
#![expect(clippy::unwrap_used, clippy::expect_used)]

use alloy::primitives::Address;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::{pool_sync_family, PoolSubject, PoolSyncError};
use degenbot_db::V4PoolRowInput;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;

fn token0() -> String {
    Address::repeat_byte(0x01).to_checksum(None)
}

fn token1() -> String {
    Address::repeat_byte(0x02).to_checksum(None)
}

fn pool_address(seed: u8) -> String {
    Address::repeat_byte(seed).to_checksum(None)
}

fn manager_address() -> String {
    Address::repeat_byte(0xcc).to_checksum(None)
}

fn pool_hash(seed: u8) -> String {
    format!("0x{}", format!("{seed:02x}").repeat(32))
}

/// A temp DB with one exchange, one PoolManager, two tokens, and no pools.
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("naming-family.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![CHAIN, token0(), token1()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![manager_address(), CHAIN, exchange.id],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn pool_rows(path: &std::path::Path) -> Vec<i64> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn.prepare("SELECT id FROM pools ORDER BY id").unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// V2/V3: two names for one identity BEFORE any detail write resolve to one row,
/// and the detail then lands on that id without creating a second base row.
#[test]
fn v3_two_names_before_detail_then_detail_lands_on_the_named_id() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let named = db
        .pool_sync_transaction::<(i64, bool, i64, bool), PoolSyncError>(exchange_id, |tx| {
            let (first, first_created) = pool_sync_family::find_or_create_pool(
                tx.connection(),
                CHAIN,
                "uniswap_v3",
                exchange_id,
                &pool_address(0xaa),
                &token0(),
                &token1(),
            )?;
            // No detail write between the two names: the pre-detail window.
            let (second, second_created) = pool_sync_family::find_or_create_pool(
                tx.connection(),
                CHAIN,
                "uniswap_v3",
                exchange_id,
                &pool_address(0xaa),
                &token0(),
                &token1(),
            )?;
            pool_sync_family::write_v3_pool_detail(
                tx.connection(),
                first,
                "uniswap_v3",
                3_000,
                3_000,
                1_000_000,
                60,
            )?;
            Ok((first, first_created, second, second_created))
        })
        .unwrap();
    let (first, first_created, second, second_created) = named;
    assert!(first_created);
    assert!(
        !second_created,
        "a duplicate creation resolves the same row"
    );
    assert_eq!(first, second);
    assert_eq!(
        pool_rows(&path),
        vec![first],
        "the detail write created no second base row"
    );
    let conn = Connection::open(&path).unwrap();
    let detail: (i64, i64) = conn
        .query_row(
            "SELECT tick_spacing, fee_token0 FROM uniswap_v3_pools WHERE pool_id = ?1",
            params![first],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(detail, (60, 3_000), "detail landed on the named id");
}

/// V2: the same window, plus Aerodrome's `stable` detail column.
#[test]
fn v2_two_names_before_detail_then_detail_lands_on_the_named_id() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let (id, created) = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            let (first, first_created) = pool_sync_family::find_or_create_pool(
                tx.connection(),
                CHAIN,
                "aerodrome_v2",
                exchange_id,
                &pool_address(0xbb),
                &token0(),
                &token1(),
            )?;
            let (second, _) = pool_sync_family::find_or_create_pool(
                tx.connection(),
                CHAIN,
                "aerodrome_v2",
                exchange_id,
                &pool_address(0xbb),
                &token0(),
                &token1(),
            )?;
            assert_eq!(first, second);
            pool_sync_family::write_v2_pool_detail(
                tx.connection(),
                first,
                "aerodrome_v2",
                30,
                30,
                10_000,
                Some(false),
            )?;
            Ok((first, first_created))
        })
        .unwrap();
    assert!(created);
    assert_eq!(pool_rows(&path), vec![id]);
    let conn = Connection::open(&path).unwrap();
    let detail: (i64, Option<i64>) = conn
        .query_row(
            "SELECT fee_token0, stable FROM aerodrome_v2_pools WHERE pool_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(detail, (30, Some(0)));
}

/// V4: the event names the base row, then writes its detail onto that id — no
/// second `managed_pools` row, and the identity still resolves to it afterwards.
#[test]
fn v4_detail_lands_on_the_door_named_id_without_a_second_base_row() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let row = V4PoolRowInput {
        pool_hash: pool_hash(0x11),
        hooks: Address::repeat_byte(0xdd),
        currency0_address: Address::repeat_byte(0x01),
        currency1_address: Address::repeat_byte(0x02),
        fee: 500,
        tick_spacing: 10,
    };
    let id = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            let (id, created) = pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x11),
            )?;
            assert!(created);
            pool_sync_family::upsert_v4_pool_detail(tx.connection(), id, CHAIN, 1_000_000, &row)?;
            // The detail write must not have split the identity.
            let again = pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x11),
            )?;
            assert_eq!(again, (id, false));
            Ok((id, created))
        })
        .map(|outcome: (i64, bool)| outcome.0)
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    let managed: i64 = conn
        .query_row("SELECT COUNT(*) FROM managed_pools", [], |row| row.get(0))
        .unwrap();
    assert_eq!(managed, 1, "one identity, one base row");
    let detail: (i64, i64) = conn
        .query_row(
            "SELECT fee_currency0, tick_spacing FROM uniswap_v4_pools \
             WHERE managed_pool_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(detail, (500, 10));
    let _ = exchange_id;
}

/// The identity-aware batch upsert must leave its base rows nameable: a bootstrap
/// row written by `upsert_v4_pools` resolves through the door afterwards instead
/// of being minted a second time.
#[test]
fn a_batch_created_v4_pool_is_nameable_afterwards() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let row = V4PoolRowInput {
        pool_hash: pool_hash(0x22),
        hooks: Address::repeat_byte(0xdd),
        currency0_address: Address::repeat_byte(0x01),
        currency1_address: Address::repeat_byte(0x02),
        fee: 3_000,
        tick_spacing: 60,
    };
    let batch_ids = {
        let (handle, _state) = degenbot_db::DegenbotDb::open_for_writes(&path).unwrap();
        handle
            .upsert_v4_pools(CHAIN, &manager_address(), 1_000_000, &[row])
            .unwrap()
    };
    let resolved = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            Ok(pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                CHAIN,
                &manager_address(),
                &pool_hash(0x22),
            )?)
        })
        .unwrap();
    assert_eq!(
        resolved,
        (batch_ids[0], false),
        "the batch row is nameable, not minted twice"
    );
}

/// A chunk that fails after both doors still rolls back completely.
#[test]
fn a_failed_chunk_rolls_back_named_rows_and_details() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let refused = db.pool_sync_transaction::<(), PoolSyncError>(exchange_id, |tx| {
        let (id, _) = pool_sync_family::find_or_create_pool(
            tx.connection(),
            CHAIN,
            "uniswap_v3",
            exchange_id,
            &pool_address(0xcc),
            &token0(),
            &token1(),
        )?;
        pool_sync_family::write_v3_pool_detail(
            tx.connection(),
            id,
            "uniswap_v3",
            3_000,
            3_000,
            1_000_000,
            60,
        )?;
        tx.register(&[PoolSubject::Pool { id }])?;
        // Refuses: an unknown subject closes the unit.
        tx.mark_resnapshot_required(&[PoolSubject::Pool { id: 999 }])?;
        Ok(())
    });
    assert!(
        matches!(
            refused,
            Err(PoolSyncError::UnknownSubject { .. } | PoolSyncError::CursorMissing { .. })
        ),
        "{refused:?}"
    );
    assert_eq!(pool_rows(&path), Vec::<i64>::new(), "no base row survived");
    let conn = Connection::open(&path).unwrap();
    let details: i64 = conn
        .query_row("SELECT COUNT(*) FROM uniswap_v3_pools", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(details, 0, "no detail row survived");
    assert_eq!(db.pool_sync_subjects(exchange_id).unwrap(), Vec::new());
}
