//! The V3 liquidity-update marker's contract, pinned per supported subclass
//! (B4-C2): which table and columns carry it, that the write door and the read
//! door agree about it for EVERY V3 family (not only `uniswap_v3`), and that a
//! marker write which would land nowhere is refused instead of silently
//! succeeding.
//!
//! The marker is the commit-time fence's evidence: the V4/V3 event folds re-read
//! it through their own transaction and abort when it moved. A fence that reads
//! a different table than the one the writer stamped reports "no stamped
//! marker" forever, which is why this contract is pinned per family rather than
//! once.
#![expect(clippy::unwrap_used)]

use alloy::primitives::Address;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::schema::table::v2_v3_subclass_table;
use degenbot_db::{BlockLog, DbError};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const BLOCK: u64 = 95;
const LOG_INDEX: u64 = 1;

/// Every V3 family the schema admits, with the subclass table the species
/// manifest resolves for it.
const V3_KINDS: &[(&str, &str)] = &[
    ("uniswap_v3", "uniswap_v3_pools"),
    ("sushiswap_v3", "sushiswap_v3_pools"),
    ("pancakeswap_v3", "pancakeswap_v3_pools"),
    ("aerodrome_v3", "aerodrome_v3_pools"),
];

fn pool_address() -> Address {
    Address::repeat_byte(0xaa)
}

/// A temp DB holding one exchange + one V3 pool of `kind`, with its subclass
/// row present. Returns the path so the doors open the file the production way.
fn seeded(dir: &TempDir, kind: &str) -> std::path::PathBuf {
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
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, ?2, ?3, 1, 2, ?4)",
            params![pool_address().to_checksum(None), CHAIN, kind, exchange.id],
        )
        .unwrap();
        let table = v2_v3_subclass_table(kind).unwrap();
        conn.execute(
            &format!(
                "INSERT INTO {table} \
                 (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator) \
                 VALUES (1, 60, 3000, 3000, 1000000)"
            ),
            [],
        )
        .unwrap();
        exchange.id
    };
    let _ = exchange_id;
    path
}

fn marker_in(path: &std::path::Path, table: &str) -> Option<(Option<i64>, Option<i64>)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        &format!(
            "SELECT liquidity_update_block, liquidity_update_log_index FROM {table} \
             WHERE pool_id = 1"
        ),
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

/// Contract, per family: the write door stamps the subclass table the species
/// manifest resolves from `pools.kind`, the read door reports that same stamp,
/// and no OTHER subclass table carries this pool's marker. A fence resolving the
/// table from the same mapping therefore cannot disagree with the scan.
#[test]
fn every_v3_subclass_stamps_and_reads_the_marker_from_its_own_subclass_table() {
    for (kind, expected_table) in V3_KINDS {
        let dir = TempDir::new().unwrap();
        let path = seeded(&dir, kind);
        assert_eq!(*expected_table, v2_v3_subclass_table(kind).unwrap());

        let (db, _state) = degenbot_db::DegenbotDb::open_for_writes(&path).unwrap();
        db.set_v3_liquidity_update_marker(1, BLOCK, LOG_INDEX)
            .unwrap();

        // The write landed in THIS family's subclass table...
        assert_eq!(
            marker_in(&path, expected_table),
            Some((Some(95), Some(1))),
            "{kind}: the marker lives in its own subclass table"
        );
        // ...and in no other V3 subclass table for this pool id.
        for (other_kind, other_table) in V3_KINDS {
            if other_table == expected_table {
                continue;
            }
            assert_eq!(
                marker_in(&path, other_table),
                None,
                "{kind}: no marker leaked into {other_kind}'s table"
            );
        }

        // The read door the scan uses reports exactly that stamp.
        let state = db
            .fetch_v3_pool_update_state(CHAIN, pool_address().to_checksum(None).as_str())
            .unwrap()
            .unwrap();
        assert_eq!(state.pool_id, 1);
        assert_eq!(state.tick_spacing, 60);
        assert_eq!(
            state.last_update,
            Some(BlockLog {
                block: 95,
                log_index: 1,
            }),
            "{kind}: the read door reports the marker the write door stamped"
        );
    }
}

/// A marker write that matches no subclass row is refused, not silently
/// dropped: otherwise the writer believes it stamped a marker the fence can
/// never see, which is the failure mode this contract exists to prevent.
#[test]
fn a_marker_write_with_no_subclass_row_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = seeded(&dir, "sushiswap_v3");
    {
        // Remove the marker's home while leaving the polymorphic base row.
        let conn = Connection::open(&path).unwrap();
        conn.execute("DELETE FROM sushiswap_v3_pools WHERE pool_id = 1", [])
            .unwrap();
    }
    let (db, _state) = degenbot_db::DegenbotDb::open_for_writes(&path).unwrap();
    let refused = db
        .set_v3_liquidity_update_marker(1, BLOCK, LOG_INDEX)
        .unwrap_err();
    assert!(
        matches!(refused, DbError::MissingRow(_)),
        "a marker with no home is a missing row, got {refused:?}"
    );
    // And the read door honestly reports no stamp rather than a stale one.
    let state = db
        .fetch_v3_pool_update_state(CHAIN, pool_address().to_checksum(None).as_str())
        .unwrap();
    assert_eq!(state, None, "no subclass row means no updater state");
}
