//! The v11 -> v12 continuous-evidence schema step, end to end (ADR-111 D5/D6).
//!
//! A fresh standalone file and a genuine v11 file upgraded through the explicit,
//! maintenance-fenced path carry one identical set of continuous-evidence
//! relations: the market-scoped branch cursor, the bounded frames with their
//! deltas, and the baseline checkpoints. The step is additive — it copies no
//! retired row, creates no row in any existing relation, and an ordinary open of
//! a v11 file still refuses `MigrationRequired`.

#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::migrations::V1_BASELINE_DDL;
use degenbot_db::ops::{create_new_database, upgrade_database, UpgradeOutcome};
use degenbot_db::schema::{table, RUST_SCHEMA_VERSION};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;

/// The relations the v12 step adds, frames before their frame-owned deltas.
const CONTINUOUS_TABLES: [&str; 4] = [
    table::AAVE_V3_CONTINUOUS_CURSOR,
    table::AAVE_V3_CONTINUOUS_FRAMES,
    table::AAVE_V3_CONTINUOUS_DELTAS,
    table::AAVE_V3_CONTINUOUS_CHECKPOINTS,
];

fn hash_at(branch: u64, number: u64) -> B256 {
    B256::from(U256::from(number | (branch << 40)).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn fresh(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    create_new_database(&path).unwrap();
    path
}

fn connect(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    conn
}

fn stamp(path: &Path) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn tables(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap()
}

fn columns(path: &Path, name: &str) -> Vec<(String, String, i64, Option<String>, i64)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn.prepare(&format!("PRAGMA table_info({name})")).unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn table_sql(path: &Path, name: &str) -> String {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            params![name],
            |row| row.get(0),
        )
        .unwrap()
}

/// A genuine v11 file: the frozen released baseline shape minus the
/// continuous-evidence relations, stamped at 11 — the shape the v11 step left
/// behind.
fn as_v11(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    let objects: Vec<(String, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT type, name FROM sqlite_master \
                 WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
                 AND name <> '_degenbot_db_schema_version' ORDER BY type, name",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    for (kind, name) in objects {
        conn.execute_batch(&format!("DROP {kind} IF EXISTS \"{name}\";"))
            .unwrap();
    }
    conn.execute_batch(V1_BASELINE_DDL).unwrap();
    for name in CONTINUOUS_TABLES {
        conn.execute_batch(&format!("DROP TABLE {name};")).unwrap();
    }
    conn.execute(
        "UPDATE _degenbot_db_schema_version SET schema_version = 11",
        [],
    )
    .unwrap();
}

/// Existing relations the step must neither copy into nor write through.
fn seed_existing(conn: &Connection) {
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (1, ?1, 'market', 1)",
        params![CHAIN],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
         VALUES (1, ?1, 'dex', 1, 900, '0x0000000000000000000000000000000000000001')",
        params![CHAIN],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
         writer_epoch, process_id, mode, lifecycle, cursor, disposition, record_origin, \
         record_version) \
         VALUES ('aave-market:1', 'identity', 7, 1, 4242, 'backfill', 'stopped', 900, \
         'clean', 'run_owned', 3)",
        [],
    )
    .unwrap();
}

fn count(conn: &Connection, name: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {name}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn fresh_and_upgraded_v11_converge_on_one_continuous_evidence_definition() {
    let dir = TempDir::new().unwrap();
    let head = fresh(dir.path(), "head.db");
    assert_eq!(stamp(&head), i64::from(RUST_SCHEMA_VERSION));
    let head_tables = tables(&head);
    for name in CONTINUOUS_TABLES {
        assert!(head_tables.iter().any(|t| t == name), "head creates {name}");
    }

    let v11 = fresh(dir.path(), "v11.db");
    as_v11(&v11);
    assert_eq!(stamp(&v11), 11, "the fixture is a genuine v11 file");
    for name in CONTINUOUS_TABLES {
        assert!(
            !tables(&v11).iter().any(|t| t == name),
            "a v11 file carries no {name}"
        );
    }
    {
        let conn = connect(&v11);
        seed_existing(&conn);
    }

    assert_eq!(
        upgrade_database(&MaintenanceGuard::acquire(&v11).unwrap()).unwrap(),
        UpgradeOutcome::Migrated {
            from: 11,
            to: RUST_SCHEMA_VERSION
        }
    );
    assert_eq!(stamp(&v11), i64::from(RUST_SCHEMA_VERSION));
    assert_eq!(tables(&v11), head_tables, "the table sets converge");
    for name in CONTINUOUS_TABLES {
        assert_eq!(
            columns(&v11, name),
            columns(&head, name),
            "{name} columns converge on the head"
        );
        assert_eq!(
            table_sql(&v11, name),
            table_sql(&head, name),
            "{name} is the head's own DDL, not a second copy"
        );
    }

    let conn = connect(&v11);
    for name in CONTINUOUS_TABLES {
        assert_eq!(count(&conn, name), 0, "{name} starts empty");
    }
    let market: (i64, i64) = conn
        .query_row(
            "SELECT chain_id, last_update_block_hash IS NULL \
             FROM aave_v3_markets WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(market, (CHAIN, 1));
    let exchange: (i64, i64, String, i64) = conn
        .query_row(
            "SELECT id, chain_id, name, active FROM exchanges WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        exchange,
        (1, CHAIN, "dex".to_string(), 1),
        "the configuration-only exchange row survives intact"
    );
    let legacy_exchange_columns: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('exchanges') \
             WHERE name IN ('last_update_block', 'last_update_block_hash', \
                           'cursor_origin', 'discovered_from_genesis')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        legacy_exchange_columns, 0,
        "the v24 cutover contracts exchanges to configuration only"
    );
    let registry: (String, Option<i64>, i64) = conn
        .query_row(
            "SELECT lifecycle, cursor, record_version FROM updater_run_registry \
             WHERE projection_key = 'aave-market:1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(registry, ("stopped".to_string(), Some(900), 3));

    assert_eq!(
        upgrade_database(&MaintenanceGuard::acquire(&v11).unwrap()).unwrap(),
        UpgradeOutcome::AlreadyCurrent,
        "the step is idempotent at the stamp"
    );
}

fn insert_market(conn: &Connection, id: i64) {
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, ?2, ?3, 1)",
        params![id, CHAIN, format!("market-{id}")],
    )
    .unwrap();
}

fn insert_frame(conn: &Connection, market: i64, number: u64) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_frames \
         (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            market,
            i64::try_from(number).unwrap(),
            rendered(hash_at(1, number)),
            i64::try_from(number - 1).unwrap(),
            rendered(hash_at(1, number - 1))
        ],
    )
    .unwrap();
}

#[test]
fn the_cursor_is_one_exact_terminal_pair_per_market() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "cursor.db");
    let conn = connect(&path);
    insert_market(&conn, 1);
    insert_market(&conn, 2);

    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (1, 100, ?1)",
        params![rendered(hash_at(1, 100))],
    )
    .unwrap();
    assert!(
        conn.execute(
            "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
             VALUES (1, 101, ?1)",
            params![rendered(hash_at(1, 101))]
        )
        .is_err(),
        "a market has exactly one cursor"
    );
    assert!(
        conn.execute(
            "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
             VALUES (3, 100, ?1)",
            params![rendered(hash_at(1, 100))]
        )
        .is_err(),
        "a cursor names an existing market"
    );
    assert!(
        conn.execute(
            "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
             VALUES (2, -1, ?1)",
            params![rendered(hash_at(1, 100))]
        )
        .is_err(),
        "a negative height is not a chain height"
    );
    for malformed in [
        "0x00",
        "100000000000000000000000000000000000000000000000000000000000000001",
    ] {
        assert!(
            conn.execute(
                "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
                 VALUES (2, 100, ?1)",
                params![malformed]
            )
            .is_err(),
            "the terminal hash must be one 0x 32-byte value: {malformed}"
        );
    }
}

#[test]
fn frames_are_market_scoped_terminal_and_parent_identities() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "frames.db");
    let conn = connect(&path);
    insert_market(&conn, 1);
    insert_market(&conn, 2);

    insert_frame(&conn, 1, 101);
    assert_eq!(
        count(&conn, "aave_v3_continuous_deltas"),
        0,
        "an empty frame is a complete frame"
    );

    assert!(
        conn.execute(
            "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
             VALUES (1, 101, ?1, 100, ?2)",
            params![rendered(hash_at(1, 101)), rendered(hash_at(1, 100))]
        )
        .is_err(),
        "a frame identity is unique"
    );
    assert!(
        conn.execute(
            "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
             VALUES (1, 102, ?1, 100, ?2)",
            params![rendered(hash_at(1, 102)), rendered(hash_at(1, 100))]
        )
        .is_err(),
        "the parent height is exactly the terminal height minus one"
    );
    assert!(
        conn.execute(
            "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
             VALUES (1, 0, ?1, -1, ?2)",
            params![rendered(hash_at(1, 0)), rendered(hash_at(1, 1))]
        )
        .is_err(),
        "a frame with no parent height cannot state a parent identity"
    );
    for (number, hash, parent_hash) in [
        (102_u64, "0x00".to_string(), rendered(hash_at(1, 101))),
        (102, rendered(hash_at(1, 102)), "not-a-hash".to_string()),
    ] {
        assert!(
            conn.execute(
                "INSERT INTO aave_v3_continuous_frames \
                 (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
                 VALUES (1, ?1, ?2, ?3, ?4)",
                params![
                    i64::try_from(number).unwrap(),
                    hash,
                    i64::try_from(number - 1).unwrap(),
                    parent_hash
                ]
            )
            .is_err(),
            "both terminal and parent identities are 0x 32-byte hashes"
        );
    }
}

#[test]
fn deltas_are_frame_owned_with_contiguous_sequences_and_cascade() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "deltas.db");
    let conn = connect(&path);
    insert_market(&conn, 1);
    insert_market(&conn, 2);
    insert_frame(&conn, 1, 101);
    insert_frame(&conn, 1, 102);

    let insert = |market: i64, frame: B256, sequence: i64, version: &str, encoding: &str| {
        conn.execute(
            "INSERT INTO aave_v3_continuous_deltas \
             (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![market, rendered(frame), sequence, version, encoding],
        )
    };
    for sequence in 0..3 {
        insert(
            1,
            hash_at(1, 101),
            sequence,
            "aave.canonical-delta/v1",
            "effect",
        )
        .unwrap();
    }
    assert!(
        insert(1, hash_at(1, 101), 0, "aave.canonical-delta/v1", "effect").is_err(),
        "a delta identity is unique"
    );
    assert!(
        insert(1, hash_at(1, 101), -1, "aave.canonical-delta/v1", "effect").is_err(),
        "a sequence is nonnegative"
    );
    for (version, encoding) in [("", "effect"), ("aave.canonical-delta/v1", "")] {
        assert!(
            insert(1, hash_at(1, 102), 0, version, encoding).is_err(),
            "the version and the encoding are nonempty"
        );
    }
    assert!(
        insert(2, hash_at(1, 101), 0, "aave.canonical-delta/v1", "effect").is_err(),
        "another market cannot own this frame's deltas"
    );
    assert!(
        insert(1, hash_at(1, 999), 0, "aave.canonical-delta/v1", "effect").is_err(),
        "a delta references a frame its market owns"
    );

    conn.execute(
        "DELETE FROM aave_v3_continuous_frames WHERE market_id = 1 AND block_number = 102",
        [],
    )
    .unwrap();
    assert_eq!(
        count(&conn, "aave_v3_continuous_deltas"),
        3,
        "the sibling frame's deltas are untouched"
    );
}

#[test]
fn checkpoints_are_market_scoped_versioned_baseline_anchors() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "checkpoints.db");
    let conn = connect(&path);
    insert_market(&conn, 1);

    let insert = |number: i64, hash: &str, version: &str, payload: &str| {
        conn.execute(
            "INSERT INTO aave_v3_continuous_checkpoints \
             (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (1, ?1, ?2, ?3, ?4)",
            params![number, hash, version, payload],
        )
    };
    insert(
        100,
        &rendered(hash_at(1, 100)),
        "aave.checkpoint/v1",
        "state",
    )
    .unwrap();
    assert!(
        insert(
            100,
            &rendered(hash_at(1, 100)),
            "aave.checkpoint/v1",
            "state"
        )
        .is_err(),
        "a checkpoint identity is unique"
    );
    assert!(
        insert(
            -1,
            &rendered(hash_at(1, 101)),
            "aave.checkpoint/v1",
            "state"
        )
        .is_err(),
        "a negative height is not a chain height"
    );
    assert!(
        insert(101, "0x11", "aave.checkpoint/v1", "state").is_err(),
        "the baseline anchor's hash is one 0x 32-byte value"
    );
    for (version, payload) in [("", "state"), ("aave.checkpoint/v1", "")] {
        assert!(
            insert(101, &rendered(hash_at(1, 101)), version, payload).is_err(),
            "the version and the payload are nonempty"
        );
    }
}

#[test]
fn every_continuous_relation_cascades_with_its_market() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "cascade.db");
    let conn = connect(&path);
    insert_market(&conn, 1);
    insert_market(&conn, 2);
    for market in [1_i64, 2] {
        conn.execute(
            "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
             VALUES (?1, 100, ?2)",
            params![market, rendered(hash_at(1, 100))],
        )
        .unwrap();
        insert_frame(&conn, market, 101);
        conn.execute(
            "INSERT INTO aave_v3_continuous_deltas \
             (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
             VALUES (?1, ?2, 0, 'aave.canonical-delta/v1', 'effect')",
            params![market, rendered(hash_at(1, 101))],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_checkpoints \
             (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, 100, ?2, 'aave.checkpoint/v1', 'state')",
            params![market, rendered(hash_at(1, 100))],
        )
        .unwrap();
    }

    conn.execute("DELETE FROM aave_v3_markets WHERE id = 1", [])
        .unwrap();
    for name in CONTINUOUS_TABLES {
        assert_eq!(
            count(&conn, name),
            1,
            "{name} keeps exactly the surviving market's row"
        );
        let survivor: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {name} WHERE market_id = 2"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(survivor, 1, "{name} retains market 2's evidence");
    }
}
