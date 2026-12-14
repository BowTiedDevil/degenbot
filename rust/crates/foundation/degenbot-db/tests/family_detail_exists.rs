//! The family detail-exists read seam (card B5-C1's V2 half): a pool NAMED at scan
//! time whose detail never committed must answer `false`, so a snapshot is not
//! taken for a pool whose creation did not complete (or was withdrawn).
//!
//! One test per family plus the property itself: named-but-undetailed is false,
//! the same pool after its detail write is true, and a V4 kind (which has no
//! `pools`-keyed subclass table) is refused rather than answered with a lie.
#![expect(clippy::unwrap_used, clippy::expect_used)]

use alloy::primitives::Address;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::sync::pool_sync_family;
use degenbot_db::{DbError, V4PoolRowInput};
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

fn seeded(kind: &str) -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{kind}.db"));
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, kind, Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![CHAIN, token0(), token1()],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

/// The property, for one family: a NAMED row answers false until its detail
/// lands, then true — and the handle door agrees with the `_on_conn` door.
fn detail_exists_property(kind: &str, address_seed: u8) {
    let (_dir, path, exchange_id) = seeded(kind);
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let id = db
        .pool_sync_transaction::<(i64, bool), degenbot_db::sync::PoolSyncError>(exchange_id, |tx| {
            Ok(pool_sync_family::find_or_create_pool(
                tx.connection(),
                CHAIN,
                kind,
                exchange_id,
                &pool_address(address_seed),
                &token0(),
                &token1(),
            )?)
        })
        .unwrap()
        .0;

    // Named, but no detail row: the creation did not complete.
    assert!(
        !db.family_detail_exists(id, kind).unwrap(),
        "{kind}: a base-only row has no detail"
    );
    {
        let conn = Connection::open(&path).unwrap();
        assert!(
            !degenbot_db::DegenbotDb::fetch_family_detail_exists_on_conn(&conn, id, kind).unwrap(),
            "{kind}: the _on_conn door agrees"
        );
    }

    // The family writes its detail: now the creation is complete.
    let written =
        db.pool_sync_transaction::<(), degenbot_db::sync::PoolSyncError>(exchange_id, |tx| {
            if kind.ends_with("_v2") {
                // Aerodrome's detail row requires its stable flag (NOT NULL).
                let stable = (kind == "aerodrome_v2").then_some(false);
                pool_sync_family::write_v2_pool_detail(
                    tx.connection(),
                    id,
                    kind,
                    30,
                    30,
                    10_000,
                    stable,
                )?;
            } else {
                pool_sync_family::write_v3_pool_detail(
                    tx.connection(),
                    id,
                    kind,
                    3_000,
                    3_000,
                    1_000_000,
                    60,
                )?;
            }
            Ok(())
        });
    assert!(written.is_ok(), "{kind}: {written:?}");
    assert!(
        db.family_detail_exists(id, kind).unwrap(),
        "{kind}: the detail row is now present"
    );
}

#[test]
fn a_named_but_undetailed_uniswap_v2_pool_answers_false_then_true() {
    detail_exists_property("uniswap_v2", 0xa1);
}

#[test]
fn a_named_but_undetailed_aerodrome_v2_pool_answers_false_then_true() {
    detail_exists_property("aerodrome_v2", 0xa2);
}

#[test]
fn a_named_but_undetailed_uniswap_v3_pool_answers_false_then_true() {
    detail_exists_property("uniswap_v3", 0xa3);
}

#[test]
fn a_named_but_undetailed_sushiswap_v3_pool_answers_false_then_true() {
    detail_exists_property("sushiswap_v3", 0xa4);
}

/// A V4 kind has no `pools`-keyed subclass table, so the seam refuses it by name
/// instead of reporting a confident `false`.
#[test]
fn a_v4_kind_is_refused_by_name() {
    let (_dir, path, _exchange_id) = seeded("uniswap_v4");
    let (handle, _state) = degenbot_db::DegenbotDb::open(&path).unwrap();
    let refused = handle
        .fetch_family_detail_exists(1, "uniswap_v4")
        .unwrap_err();
    assert!(
        matches!(&refused, DbError::Decode(message) if message.contains("no pools-keyed subclass detail table")),
        "a V4 kind is refused with the reason, got {refused:?}"
    );
}

/// The V4 detail is a `managed_pools`-keyed row, so the answering read for it is
/// the identity/detail pair rather than this `pools` seam — pinned here so nobody
/// mistakes the refusal above for a gap.
#[test]
fn a_v4_managed_pool_detail_is_tracked_by_its_own_row() {
    let (_dir, path, _exchange_id) = seeded("uniswap_v4");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
         VALUES (1, ?1, ?2, 'uniswap_v4', 1)",
        params![Address::repeat_byte(0xcc).to_checksum(None), CHAIN],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
        [],
    )
    .unwrap();
    let detail: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM uniswap_v4_pools WHERE managed_pool_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(detail, 0, "a named V4 row starts without detail");
    drop(conn);
    // Writing the detail through the family seam makes it present.
    let row = V4PoolRowInput {
        pool_hash: format!("0x{}", "11".repeat(32)),
        hooks: Address::repeat_byte(0xdd),
        currency0_address: Address::repeat_byte(0x01),
        currency1_address: Address::repeat_byte(0x02),
        fee: 500,
        tick_spacing: 10,
    };
    let (pools, _state) = PoolUpdaterDb::open(&path).unwrap();
    pools
        .pool_sync_transaction::<(), degenbot_db::sync::PoolSyncError>(1, |tx| {
            pool_sync_family::upsert_v4_pool_detail(tx.connection(), 1, CHAIN, 1_000_000, &row)?;
            Ok(())
        })
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    let detail: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM uniswap_v4_pools WHERE managed_pool_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(detail, 1);
}
