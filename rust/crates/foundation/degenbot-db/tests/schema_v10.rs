//! The production schema v10 cursor-state migration, end to end.
//!
//! The live Aave driver reads `aave_v3_markets.last_update_block_hash`,
//! `cursor_origin`, and the continuous-observation triple, so a database the
//! production head creates — or one an operator upgrades from v9 — must carry them.
//! These tests use the real paths (`create_new_database`, `upgrade_database`,
//! `DegenbotDb::open`) against genuine v9-shaped files: the columns are dropped and
//! the stamp rewound to 9, so the upgrade has to add them itself rather than rely on
//! a head that already declared them.

#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_db::ops::{create_new_database, upgrade_database, UpgradeOutcome};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;

/// The five `aave_v3_markets` cursor columns the live driver reads, and the one
/// `exchanges` column beside them.
const CURSOR_COLUMNS: [&str; 5] = [
    "last_update_block_hash",
    "cursor_origin",
    "continuous_eligibility",
    "continuous_observed_finalized",
    "continuous_observed_at_ms",
];

/// The legacy projection-persistence tables the retirement card still owns: the
/// schema bump must leave every one of them in place.
const LEGACY_TABLES: [&str; 15] = [
    "aave_v3_checkpoint_asset_configs",
    "aave_v3_checkpoint_user_collaterals",
    "aave_v3_checkpoint_emode_categories",
    "aave_v3_checkpoint_positions",
    "aave_v3_checkpoint_generations",
    "aave_v3_checkpoint_assets",
    "aave_v3_checkpoint_contracts",
    "aave_v3_checkpoint_gho",
    "aave_v3_checkpoint_users",
    "aave_v3_projection_checkpoints",
    "aave_v3_projection_cursors",
    "aave_v3_delta_journal",
    "aave_v3_generations",
    "aave_v3_transaction_anchors",
    "aave_v3_block_anchors",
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

fn stamp(path: &Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT schema_version FROM _degenbot_db_schema_version",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn columns(path: &Path, table: &str) -> Vec<(String, String, i64, Option<String>, i64)> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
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

fn table_exists(path: &Path, table: &str) -> bool {
    let conn = Connection::open(path).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |row| row.get(0),
        )
        .unwrap();
    count > 0
}

/// Rewind `path`'s two cursor-bearing tables to their v9 shape and restamp it at 9,
/// so the upgrade has to add the columns the way a real v9 file needs them.
fn as_v9(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=OFF;
         CREATE TABLE aave_v3_markets_v9 (
             id INTEGER NOT NULL,
             chain_id INTEGER NOT NULL,
             name TEXT NOT NULL,
             active BOOLEAN NOT NULL,
             last_update_block INTEGER,
             PRIMARY KEY (id)
         );
         INSERT INTO aave_v3_markets_v9 (id, chain_id, name, active, last_update_block)
             SELECT id, chain_id, name, active, last_update_block FROM aave_v3_markets;
         DROP TABLE aave_v3_markets;
         ALTER TABLE aave_v3_markets_v9 RENAME TO aave_v3_markets;
         CREATE TABLE exchanges_v9 (
             id INTEGER NOT NULL,
             chain_id INTEGER NOT NULL,
             name TEXT NOT NULL,
             active BOOLEAN NOT NULL,
             last_update_block INTEGER,
             factory VARCHAR(42) NOT NULL,
             deployer VARCHAR(42),
             PRIMARY KEY (id)
         );
         INSERT INTO exchanges_v9 (id, chain_id, name, active, last_update_block, factory, deployer)
             SELECT id, chain_id, name, active, last_update_block, factory, deployer FROM exchanges;
         DROP TABLE exchanges;
         ALTER TABLE exchanges_v9 RENAME TO exchanges;
         UPDATE _degenbot_db_schema_version SET schema_version = 9;",
    )
    .unwrap();
}

fn market(conn: &Connection, id: i64, numeric: Option<i64>) {
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (?1, ?2, 'market', 1, ?3)",
        params![id, CHAIN, numeric],
    )
    .unwrap();
}

fn link_chain(conn: &Connection, branch: u64, first: u64, last: u64) {
    for number in first..=last {
        conn.execute(
            "INSERT INTO aave_v3_block_anchors (chain_id, block_number, block_hash, parent_hash) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                CHAIN,
                i64::try_from(number).unwrap(),
                rendered(hash_at(branch, number)),
                rendered(hash_at(branch, number - 1))
            ],
        )
        .unwrap();
    }
}

/// A market whose stored evidence proves a linked range end: one exact cursor at
/// `position` (journal row, transaction anchor, and cursor, as the journaled writer
/// left them), a contiguous anchor path up to `range_end`, and the numeric claim
/// naming that range end.
fn linked_market(conn: &Connection, id: i64, branch: u64, position: u64, range_end: u64) {
    market(conn, id, Some(i64::try_from(range_end).unwrap()));
    link_chain(conn, branch, position, range_end);
    let number = i64::try_from(position).unwrap();
    let block_hash = rendered(hash_at(branch, position));
    let parent_hash = rendered(hash_at(branch, position - 1));
    let tx_hash = rendered(hash_at(0xfeed, position));
    conn.execute(
        "INSERT INTO aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index) \
         VALUES (?1, ?2, ?3, 0)",
        params![CHAIN, tx_hash, block_hash],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_delta_journal (id, market_id, sequence, position_ordinal, chain_id, \
         block_number, block_hash, parent_hash, tx_hash, tx_index, log_index, generation_id, \
         encoding_version, delta_encoding) \
         VALUES (?1, ?2, 1, 1, ?3, ?4, ?5, ?6, ?7, 0, 0, NULL, 'v1', 'delta')",
        params![id, id, CHAIN, number, block_hash, parent_hash, tx_hash],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_projection_cursors (market_id, chain_id, block_number, block_hash, \
         parent_hash, tx_hash, tx_index, log_index, journal_sequence, range_end_block) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 1, ?7)",
        params![
            id,
            CHAIN,
            number,
            block_hash,
            parent_hash,
            tx_hash,
            i64::try_from(range_end).unwrap()
        ],
    )
    .unwrap();
}

fn registry_row(conn: &Connection, projection: &str, cursor: i64) {
    conn.execute(
        "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
         writer_epoch, process_id, mode, lifecycle, cursor, disposition, record_origin, \
         record_version) \
         VALUES (?1, 'identity', 7, 1, 4242, 'backfill', 'stopped', ?2, 'clean', 'run_owned', 3)",
        params![projection, cursor],
    )
    .unwrap();
}

#[test]
fn the_fresh_head_carries_the_cursor_state_and_keeps_the_legacy_tables() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "fresh.db");

    assert_eq!(
        stamp(&path),
        i64::from(degenbot_db::schema::RUST_SCHEMA_VERSION)
    );
    let market_columns = columns(&path, "aave_v3_markets");
    for column in CURSOR_COLUMNS {
        assert!(
            market_columns.iter().any(|(name, ..)| name == column),
            "the fresh head must declare {column}"
        );
    }
    assert!(
        columns(&path, "exchanges")
            .iter()
            .any(|(name, ..)| name == "cursor_origin"),
        "a fresh exchange row states its cursor origin"
    );
    for table in LEGACY_TABLES {
        assert!(
            table_exists(&path, table),
            "{table} is the retirement card's to drop, not the schema bump's"
        );
    }

    // A row the writer does not classify states the migration-safe origin, and the
    // head's CHECK constraints are live.
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active) \
         VALUES (9, 1, 'market', 1)",
        [],
    )
    .unwrap();
    let origin: String = conn
        .query_row(
            "SELECT cursor_origin FROM aave_v3_markets WHERE id = 9",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(origin, "unknown");
    assert!(
        conn.execute(
            "UPDATE aave_v3_markets SET cursor_origin = 'bogus' WHERE id = 9",
            []
        )
        .is_err(),
        "the origin vocabulary is enforced"
    );
}

#[test]
fn upgrading_a_genuine_v9_file_adds_the_state_classifies_it_and_preserves_the_rest() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "v9.db");

    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        linked_market(&conn, 1, 0xabc, 1_005, 1_010);
        market(&conn, 2, Some(1_000));
        registry_row(&conn, "aave-market:1", 1_010);
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
             VALUES (1, 1, 'dex', 1, NULL, '0x0000000000000000000000000000000000000001')",
            [],
        )
        .unwrap();
    }
    as_v9(&path);
    assert_eq!(stamp(&path), 9, "the fixture is a genuine v9 file");
    assert!(
        !columns(&path, "aave_v3_markets")
            .iter()
            .any(|(name, ..)| name == "cursor_origin"),
        "the v9 shape has no cursor columns"
    );

    let outcome = upgrade_database(&path).unwrap();
    assert_eq!(outcome, UpgradeOutcome::Migrated { from: 9, to: 10 });
    assert_eq!(stamp(&path), 10);

    // The migrated shape is the fresh head's shape, column for column.
    let fresh_path = fresh(dir.path(), "head.db");
    assert_eq!(
        columns(&path, "aave_v3_markets"),
        columns(&fresh_path, "aave_v3_markets")
    );
    assert_eq!(
        columns(&path, "exchanges"),
        columns(&fresh_path, "exchanges")
    );

    let conn = Connection::open(&path).unwrap();
    // The linked market becomes a Forward claim at its proved range end.
    let linked: (Option<i64>, Option<String>, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(linked.0, Some(1_010));
    assert_eq!(
        linked.1.as_deref(),
        Some(rendered(hash_at(0xabc, 1_010)).as_str())
    );
    assert_eq!(linked.2, "forward");

    // The unprovable market keeps its numeric claim, carries no hash, and needs a
    // reset before forward work.
    let unknown: (Option<i64>, Option<String>, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = 2",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(unknown, (Some(1_000), None, "unknown".to_string()));

    let exchange_origin: String = conn
        .query_row(
            "SELECT cursor_origin FROM exchanges WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        exchange_origin, "cold_boot",
        "a NULL marker is a bootstrap start"
    );

    // Run history is not fabricated and not lost.
    let registry: (String, Option<i64>, i64) = conn
        .query_row(
            "SELECT lifecycle, cursor, record_version FROM updater_run_registry \
             WHERE projection_key = 'aave-market:1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(registry, ("stopped".to_string(), Some(1_010), 3));

    for table in LEGACY_TABLES {
        assert!(
            table_exists(&path, table),
            "{table} must survive the schema bump"
        );
    }

    // The migration is idempotent at the stamp: a second upgrade does nothing.
    assert_eq!(
        upgrade_database(&path).unwrap(),
        UpgradeOutcome::AlreadyCurrent
    );
}

#[test]
fn the_state_step_is_idempotent_on_a_head_that_already_declares_the_columns() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "head.db");
    {
        let conn = Connection::open(&path).unwrap();
        market(&conn, 1, None);
        // A head file stamped behind the binary replays the step against columns the
        // head already declared: the ALTERs are skipped and the row is classified.
        conn.execute(
            "UPDATE _degenbot_db_schema_version SET schema_version = 9",
            [],
        )
        .unwrap();
    }

    assert_eq!(
        upgrade_database(&path).unwrap(),
        UpgradeOutcome::Migrated { from: 9, to: 10 }
    );
    let conn = Connection::open(&path).unwrap();
    let origin: String = conn
        .query_row(
            "SELECT cursor_origin FROM aave_v3_markets WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        origin, "cold_boot",
        "a market with no claim is a bootstrap start"
    );
}
