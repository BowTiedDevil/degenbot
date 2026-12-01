#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::retained_evidence;
use crate::schema::table;

const MARKET: i64 = 1;
const OTHER: i64 = 2;
const CHAIN: u64 = 1;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn column(value: u64) -> i64 {
    i64::try_from(value).unwrap()
}

fn fixture(dir: &Path) -> (PathBuf, Connection) {
    let path = dir.join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    for market in [MARKET, OTHER] {
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, ?2, ?3, 1)",
            params![market, column(CHAIN), format!("market-{market}")],
        )
        .unwrap();
    }
    (path, conn)
}

fn frame(conn: &Connection, market: i64, height: u64) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_frames \
         (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            market,
            column(height),
            rendered(hash_at(height)),
            column(height - 1),
            rendered(hash_at(height - 1))
        ],
    )
    .unwrap();
}

fn delta(conn: &Connection, market: i64, height: u64, sequence: u64, payload: &str) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_deltas \
         (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
         VALUES (?1, ?2, ?3, 'v1', ?4)",
        params![market, rendered(hash_at(height)), column(sequence), payload],
    )
    .unwrap();
}

fn checkpoint(conn: &Connection, market: i64, height: u64, payload: &str) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_checkpoints \
         (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
         VALUES (?1, ?2, ?3, 'v1', ?4)",
        params![market, column(height), rendered(hash_at(height)), payload],
    )
    .unwrap();
}

/// The evidence one market stores: two checkpointed frames, each with two
/// deltas.
fn evidence_for(conn: &Connection, market: i64, base: u64) {
    for height in base..base + 2 {
        frame(conn, market, height);
        delta(conn, market, height, 0, "first delta payload");
        delta(conn, market, height, 1, "second delta payload");
        checkpoint(conn, market, height, "checkpoint payload");
    }
}

/// The stored payload bytes of one market's evidence rows, measured the way a
/// caller would: the columns' own lengths.
fn payload_bytes(conn: &Connection, market: i64) -> i64 {
    conn.query_row(
        "SELECT (SELECT COALESCE(SUM(length(block_hash) + length(parent_block_hash)), 0) \
                 FROM aave_v3_continuous_frames WHERE market_id = ?1) \
              + (SELECT COALESCE(SUM(length(encoding_version) + length(delta_encoding)), 0) \
                 FROM aave_v3_continuous_deltas WHERE market_id = ?1) \
              + (SELECT COALESCE(SUM(length(encoding_version) + length(checkpoint_payload)), 0) \
                 FROM aave_v3_continuous_checkpoints WHERE market_id = ?1)",
        params![market],
        |row| row.get(0),
    )
    .unwrap()
}

/// The physical bytes the evidence tables and their indexes occupy, read
/// independently of the measurement under test.
fn stored_pages(conn: &Connection) -> i64 {
    let mut names = vec![
        table::AAVE_V3_CONTINUOUS_FRAMES.to_string(),
        table::AAVE_V3_CONTINUOUS_DELTAS.to_string(),
        table::AAVE_V3_CONTINUOUS_CHECKPOINTS.to_string(),
    ];
    let mut statement = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'index' \
             AND tbl_name IN (?1, ?2, ?3)",
        )
        .unwrap();
    names.extend(
        statement
            .query_map(
                params![
                    table::AAVE_V3_CONTINUOUS_FRAMES,
                    table::AAVE_V3_CONTINUOUS_DELTAS,
                    table::AAVE_V3_CONTINUOUS_CHECKPOINTS
                ],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
            .map(Result::unwrap),
    );
    names
        .iter()
        .map(|name| {
            conn.query_row(
                "SELECT COALESCE(SUM(pgsize), 0) FROM dbstat WHERE name = ?1",
                params![name],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        })
        .sum()
}

#[test]
fn the_measurement_counts_exactly_the_markets_rows_and_its_newest_checkpoint() {
    let dir = TempDir::new().unwrap();
    let (_path, conn) = fixture(dir.path());
    evidence_for(&conn, MARKET, 1_000);
    frame(&conn, OTHER, 1_000);
    checkpoint(&conn, OTHER, 1_000, "another market's payload");

    let measured = retained_evidence(&conn, MARKET).unwrap();

    assert_eq!(measured.frames(), 2);
    assert_eq!(measured.deltas(), 4);
    assert_eq!(measured.checkpoints(), 2);
    assert_eq!(measured.rows(), 8, "frames, deltas, and checkpoints alike");
    assert_eq!(
        measured.checkpoint(),
        Some((1_001, hash_at(1_001))),
        "the newest checkpoint the market retains, as its exact identity"
    );
}

#[test]
fn the_measurement_reports_storage_pages_not_payload_lengths() {
    let dir = TempDir::new().unwrap();
    let (_path, conn) = fixture(dir.path());
    evidence_for(&conn, MARKET, 1_000);

    let measured = retained_evidence(&conn, MARKET).unwrap();
    let payload = payload_bytes(&conn, MARKET);
    let pages = stored_pages(&conn);

    assert!(
        measured.bytes() > u64::try_from(payload).unwrap(),
        "storage includes page, row, and index overhead: {} bytes measured for {payload} payload bytes",
        measured.bytes()
    );
    assert_eq!(
        measured.bytes(),
        u64::try_from(pages).unwrap(),
        "every page of the three evidence tables and their indexes is counted"
    );
}

#[test]
fn a_second_markets_rows_are_never_left_out_of_the_firsts_usage() {
    let dir = TempDir::new().unwrap();
    let (_path, conn) = fixture(dir.path());
    evidence_for(&conn, MARKET, 1_000);
    let before = retained_evidence(&conn, MARKET).unwrap();

    for height in 2_000..2_100 {
        frame(&conn, OTHER, height);
        delta(&conn, OTHER, height, 0, "another market's delta payload");
    }
    let after = retained_evidence(&conn, MARKET).unwrap();

    assert_eq!(
        after.frames(),
        before.frames(),
        "row counts are this market's own"
    );
    assert_eq!(after.deltas(), before.deltas());
    assert!(
        after.bytes() >= before.bytes(),
        "another market's rows share the same pages and must still be attributed: {} then {}",
        before.bytes(),
        after.bytes()
    );
    assert!(
        after.bytes()
            >= u64::try_from(payload_bytes(&conn, OTHER) + payload_bytes(&conn, MARKET)).unwrap(),
        "the conservative share covers every market's retained rows"
    );
}

#[test]
fn the_measurement_agrees_before_and_after_the_commit_that_wrote_it() {
    let dir = TempDir::new().unwrap();
    let (_path, mut conn) = fixture(dir.path());
    let transaction = conn.transaction().unwrap();
    evidence_for(&transaction, MARKET, 1_000);
    let inside = retained_evidence(&transaction, MARKET).unwrap();
    transaction.commit().unwrap();

    let after = retained_evidence(&conn, MARKET).unwrap();

    assert_eq!(
        inside, after,
        "the measurement reads the pages the transaction wrote, and committing moves none"
    );
}
