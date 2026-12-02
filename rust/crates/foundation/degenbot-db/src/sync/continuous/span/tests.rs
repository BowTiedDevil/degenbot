//! The two halves of an evidence span: at one anchor, the prune's bound and a
//! recovery's bound delete complementary rows.

#![expect(clippy::unwrap_used)]

use alloy::primitives::{B256, U256};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::super::coverage::{select_base, select_newest};
use super::super::evidence::BranchCursor;
use super::{delete_above, delete_below};

const MARKET: i64 = 1;
const ANCHOR: u64 = 10;
const NEWEST: u64 = 20;
const HEIGHTS: [u64; 4] = [5, 10, 15, 20];

fn hash_at(height: u64) -> B256 {
    B256::from(U256::from(height).to_be_bytes::<32>())
}

fn render(hash: B256) -> String {
    alloy::hex::encode_prefixed(hash)
}

fn fixture(dir: &TempDir) -> Connection {
    let path = dir.path().join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, 1, 'market', 1)",
        params![MARKET],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![
            MARKET,
            i64::try_from(NEWEST).unwrap(),
            render(hash_at(NEWEST))
        ],
    )
    .unwrap();
    for height in HEIGHTS {
        let frame = render(hash_at(height));
        conn.execute(
            "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                MARKET,
                i64::try_from(height).unwrap(),
                frame,
                i64::try_from(height - 1).unwrap(),
                render(hash_at(height - 1))
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_deltas \
             (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
             VALUES (?1, ?2, 0, 'v1', ?3)",
            params![MARKET, frame, format!("delta {height}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_checkpoints \
             (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, ?2, ?3, 'v1', ?4)",
            params![
                MARKET,
                i64::try_from(height).unwrap(),
                render(hash_at(height)),
                format!("checkpoint {height}")
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_identity_creations \
             (market_id, creation_order, table_name, row_id, row_encoding, branch_parent, frame_hash) \
             VALUES (?1, ?2, 'aave_v3_users', ?2, 'row', ?3, ?3)",
            params![
                MARKET,
                i64::try_from(height).unwrap(),
                render(hash_at(height))
            ],
        )
        .unwrap();
    }
    conn
}

fn frames(conn: &Connection) -> Vec<u64> {
    let mut statement = conn
        .prepare("SELECT block_number FROM aave_v3_continuous_frames ORDER BY block_number")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| u64::try_from(row.unwrap()).unwrap())
        .collect()
}

fn checkpoints(conn: &Connection) -> Vec<u64> {
    let mut statement = conn
        .prepare("SELECT block_number FROM aave_v3_continuous_checkpoints ORDER BY block_number")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| u64::try_from(row.unwrap()).unwrap())
        .collect()
}

fn count(conn: &Connection, table: &str) -> u64 {
    let query = format!("SELECT COUNT(*) FROM {table}");
    let rows: i64 = conn.query_row(&query, [], |row| row.get(0)).unwrap();
    u64::try_from(rows).unwrap()
}

#[test]
fn prune_and_recovery_delete_complementary_span_rows() {
    let dir = TempDir::new().unwrap();
    let conn = fixture(&dir);
    let base = select_base(&conn, MARKET, ANCHOR).unwrap().unwrap();
    let newest = select_newest(&conn, MARKET).unwrap().unwrap();

    let pruned = delete_below(&conn, MARKET, base, newest).unwrap();
    assert_eq!(
        pruned.frames(),
        2,
        "the prune removes the frames at or below the base"
    );
    assert_eq!(pruned.deltas(), 2);
    assert_eq!(pruned.creations(), 2);
    assert_eq!(pruned.checkpoints(), 2);
    assert_eq!(
        frames(&conn),
        vec![HEIGHTS[2], HEIGHTS[3]],
        "the prune keeps every frame above the base"
    );
    assert_eq!(
        checkpoints(&conn),
        vec![ANCHOR, NEWEST],
        "and exactly the base and newest checkpoints"
    );

    let ancestor = BranchCursor::new(MARKET, ANCHOR, hash_at(ANCHOR)).unwrap();
    let abandoned = delete_above(&conn, MARKET, ancestor).unwrap();
    assert_eq!(
        abandoned.frames(),
        2,
        "the recovery removes exactly the frames the prune kept above the anchor"
    );
    assert_eq!(abandoned.deltas(), 2);
    assert_eq!(abandoned.creations(), 2);
    assert_eq!(
        abandoned.checkpoints(),
        1,
        "the recovery removes the newest checkpoint the prune kept above the anchor"
    );

    assert!(
        frames(&conn).is_empty(),
        "the two bounds partition every frame"
    );
    assert_eq!(count(&conn, "aave_v3_continuous_deltas"), 0);
    assert_eq!(count(&conn, "aave_v3_identity_creations"), 0);
    assert_eq!(
        checkpoints(&conn),
        vec![ANCHOR],
        "the anchor's own checkpoint is the one row both bounds retain"
    );
}
