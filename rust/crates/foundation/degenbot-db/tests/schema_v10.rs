//! The production schema v10 cursor-state step and the v11 cursor cutover, end
//! to end (ADR-111 D3/D7).
//!
//! The live Aave driver reads `aave_v3_markets.last_update_block_hash`,
//! `cursor_origin`, and the continuous-observation triple, so a database the
//! production head creates — or one an operator upgrades from v9 — must carry them;
//! and the retirement pass must leave no projection-persistence table behind. These
//! tests use the real paths (`create_new_database`, `upgrade_database`,
//! `DegenbotDb::open`) against genuine v9- and v10-shaped files: the columns are
//! dropped and the stamp rewound, so the upgrade has to add them itself rather than
//! rely on a head that already declared them.

#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::migrations::V1_BASELINE_DDL;
use degenbot_db::ops::{create_new_database, upgrade_database, UpgradeOutcome};
use degenbot_db::sync::fence::ProjectionWriterGuard;
use degenbot_db::sync::registry::{RunRegistry, RunStart};
use degenbot_db::sync::{Lifecycle, Mode, ProjectionId, RecordedMode};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;

/// The exclusive maintenance hold every upgrade requires by type.
fn maintenance(path: &Path) -> MaintenanceGuard {
    MaintenanceGuard::acquire(path).unwrap()
}

/// The five `aave_v3_markets` cursor columns the live driver reads, and the one
/// `exchanges` column beside them.
const CURSOR_COLUMNS: [&str; 5] = [
    "last_update_block_hash",
    "cursor_origin",
    "continuous_eligibility",
    "continuous_observed_finalized",
    "continuous_observed_at_ms",
];

/// The projection-persistence relations a pre-cutover database carries, as steps
/// 4-8 of the migration registry declared them. A head past v11 creates none of
/// them, so a v9-shaped fixture states the four the classifier reads directly.
const LEGACY_PROJECTION_DDL: &str = "\
CREATE TABLE IF NOT EXISTS aave_v3_block_anchors (\n\tchain_id INTEGER NOT NULL,\n\tblock_number INTEGER NOT NULL,\n\tblock_hash VARCHAR(66) NOT NULL,\n\tparent_hash VARCHAR(66) NOT NULL,\n\tPRIMARY KEY (chain_id, block_hash),\n\tUNIQUE (chain_id, block_hash, block_number, parent_hash)\n);\nCREATE TABLE IF NOT EXISTS aave_v3_transaction_anchors (\n\tchain_id INTEGER NOT NULL,\n\ttx_hash VARCHAR(66) NOT NULL,\n\tblock_hash VARCHAR(66) NOT NULL,\n\ttx_index INTEGER NOT NULL,\n\tPRIMARY KEY (chain_id, tx_hash),\n\tUNIQUE (chain_id, tx_hash, block_hash, tx_index),\n\tUNIQUE (chain_id, block_hash, tx_index)\n);\nCREATE TABLE IF NOT EXISTS aave_v3_delta_journal (\n\tid INTEGER NOT NULL,\n\tmarket_id INTEGER NOT NULL,\n\tsequence INTEGER NOT NULL,\n\tposition_ordinal INTEGER NOT NULL,\n\tchain_id INTEGER NOT NULL,\n\tblock_number INTEGER NOT NULL,\n\tblock_hash VARCHAR(66) NOT NULL,\n\tparent_hash VARCHAR(66) NOT NULL,\n\ttx_hash VARCHAR(66) NOT NULL,\n\ttx_index INTEGER NOT NULL,\n\tlog_index INTEGER NOT NULL,\n\tgeneration_id INTEGER,\n\tencoding_version TEXT NOT NULL,\n\tdelta_encoding TEXT NOT NULL,\n\tPRIMARY KEY (id),\n\tUNIQUE (market_id, sequence)\n);\nCREATE TABLE IF NOT EXISTS aave_v3_projection_cursors (\n\tmarket_id INTEGER NOT NULL,\n\tchain_id INTEGER NOT NULL,\n\tblock_number INTEGER NOT NULL,\n\tblock_hash VARCHAR(66) NOT NULL,\n\tparent_hash VARCHAR(66) NOT NULL,\n\ttx_hash VARCHAR(66) NOT NULL,\n\ttx_index INTEGER NOT NULL,\n\tlog_index INTEGER NOT NULL,\n\tjournal_sequence INTEGER NOT NULL,\n\trange_end_block INTEGER NOT NULL,\n\tPRIMARY KEY (market_id)\n);";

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

/// Reset a created file to the frozen released baseline shape, keeping its
/// stamp table, so a historical fixture rewinds the released tables rather than
/// the v24 target head.
fn reset_to_baseline(path: &Path) {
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

/// The file's complete table set: the schema statement is the set itself, never a
/// subtraction of names a past release owned.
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

/// Rewind `path`'s two cursor-bearing tables to their v9 shape and restamp it at 9,
/// so the upgrade has to add the columns the way a real v9 file needs them. The
/// projection-persistence relations the classifier reads are stated alongside, as
/// the v9 file's steps 4-8 left them.
fn as_v9(path: &Path) {
    reset_to_baseline(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(LEGACY_PROJECTION_DDL).unwrap();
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

/// The v8 shape: the v9 file minus the run registry step, stamped at 8, so the
/// upgrade replays the registry registration (v9) and both cursor steps (v10, v11).
fn as_v8(path: &Path) {
    as_v9(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "DROP TABLE updater_run_registry;
         UPDATE _degenbot_db_schema_version SET schema_version = 8;",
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
fn the_fresh_head_carries_the_cursor_state_and_no_projection_persistence() {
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
    let exchange_columns: Vec<String> = columns(&path, "exchanges")
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    assert_eq!(
        exchange_columns,
        vec!["id", "chain_id", "name", "active", "factory", "deployer"],
        "the fresh v24 exchange row is configuration only"
    );
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = 'exchange_discovery_state'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1,
        "the fresh head carries exchange_discovery_state"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'view' AND name = 'exchange_sync_status'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1,
        "the fresh head carries exchange_sync_status"
    );
    drop(conn);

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
#[expect(clippy::too_many_lines)]
fn upgrading_a_genuine_v9_file_classifies_it_and_converges_on_the_head() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "v9.db");

    as_v9(&path);
    assert_eq!(stamp(&path), 9, "the fixture is a genuine v9 file");
    assert!(
        !columns(&path, "aave_v3_markets")
            .iter()
            .any(|(name, ..)| name == "cursor_origin"),
        "the v9 shape has no cursor columns"
    );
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

    assert_eq!(
        upgrade_database(&maintenance(&path)).unwrap(),
        UpgradeOutcome::Migrated {
            from: 9,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION
        }
    );

    // The migrated shape is the fresh head's shape, table for table and column
    // for column: fresh-standalone and v9-to-head converge.
    let fresh_path = fresh(dir.path(), "head.db");
    assert_eq!(tables(&path), tables(&fresh_path));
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
        "the configuration row survives the v24 cutover"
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
        "v24 removes the legacy exchange progress columns"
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

    // The migration is idempotent at the stamp: a second upgrade does nothing.
    assert_eq!(
        upgrade_database(&maintenance(&path)).unwrap(),
        UpgradeOutcome::AlreadyCurrent
    );
}

#[test]
fn upgrading_a_v10_file_preserves_a_forward_drivers_exact_triple() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "v10.db");
    reset_to_baseline(&path);
    {
        let conn = Connection::open(&path).unwrap();
        let hash = rendered(hash_at(0xabc, 1_010));
        for (id, numeric, origin, terminal) in [
            (1_i64, Some(1_010_i64), "forward", Some(hash.as_str())),
            (2, None, "cold_boot", None),
        ] {
            conn.execute(
                "INSERT INTO aave_v3_markets \
                 (id, chain_id, name, active, last_update_block, last_update_block_hash, \
                  cursor_origin, continuous_eligibility, continuous_observed_finalized, \
                  continuous_observed_at_ms) \
                 VALUES (?1, ?2, 'market', 1, ?3, ?4, ?5, 'eligible', 1_008, 42)",
                params![id, CHAIN, numeric, terminal, origin],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE _degenbot_db_schema_version SET schema_version = 10",
            [],
        )
        .unwrap();
    }

    assert_eq!(
        upgrade_database(&maintenance(&path)).unwrap(),
        UpgradeOutcome::Migrated {
            from: 10,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION
        }
    );

    let conn = Connection::open(&path).unwrap();
    let forward: (Option<i64>, Option<String>, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        forward,
        (
            Some(1_010),
            Some(rendered(hash_at(0xabc, 1_010))),
            "forward".to_string()
        ),
        "a classified row's exact triple is authoritative: the retirement pass keeps it"
    );
    let observation: (String, Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT continuous_eligibility, continuous_observed_finalized, \
             continuous_observed_at_ms FROM aave_v3_markets WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        observation,
        ("eligible".to_string(), Some(1_008), Some(42)),
        "the continuous observation survives the retirement pass"
    );
    let cold_boot: (Option<i64>, Option<String>, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = 2",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(cold_boot, (None, None, "cold_boot".to_string()));
}

#[test]
fn the_state_step_leaves_a_head_that_already_declares_the_columns_alone() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "head.db");
    reset_to_baseline(&path);
    {
        let conn = Connection::open(&path).unwrap();
        market(&conn, 1, None);
        // A head file stamped behind the binary replays the steps against columns
        // the head already declared. The origin column therefore existed before
        // the step, which means the row's stated origin is a decision it may not
        // overwrite — the ALTERs are skipped and nothing is reclassified.
        conn.execute(
            "UPDATE _degenbot_db_schema_version SET schema_version = 9",
            [],
        )
        .unwrap();
    }

    assert_eq!(
        upgrade_database(&maintenance(&path)).unwrap(),
        UpgradeOutcome::Migrated {
            from: 9,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION
        }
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
        origin, "unknown",
        "a stated origin is never reclassified, and unknown is a stated origin"
    );
    let fresh_path = fresh(dir.path(), "head_reference.db");
    assert_eq!(
        columns(&path, "aave_v3_markets"),
        columns(&fresh_path, "aave_v3_markets"),
        "the column additions are idempotent against a head that declares them"
    );
}

#[test]
#[expect(clippy::too_many_lines)]
fn upgrading_a_genuine_v8_file_replays_every_step_and_admits_its_first_run() {
    let dir = TempDir::new().unwrap();
    let path = fresh(dir.path(), "v8.db");
    as_v8(&path);
    assert_eq!(stamp(&path), 8, "the fixture is a genuine v8 file");
    assert!(
        !tables(&path)
            .iter()
            .any(|table| table.as_str() == "updater_run_registry"),
        "a v8 file carries no run registry"
    );

    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        linked_market(&conn, 1, 0xabc, 1_005, 1_010);
        market(&conn, 2, Some(1_000));
        for (id, name, marker) in [(1_i64, "cold", None::<i64>), (2, "warm", Some(1_000))] {
            conn.execute(
                "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
                 VALUES (?1, ?2, ?3, 1, ?4, '0x0000000000000000000000000000000000000001')",
                params![id, CHAIN, name, marker],
            )
            .unwrap();
        }
    }

    assert_eq!(
        upgrade_database(&maintenance(&path)).unwrap(),
        UpgradeOutcome::Migrated {
            from: 8,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION
        }
    );

    // Every step converged: a v8 file and a fresh head are the same shape, table
    // for table and column for column.
    let fresh_path = fresh(dir.path(), "head.db");
    assert_eq!(tables(&path), tables(&fresh_path));
    assert_eq!(
        columns(&path, "aave_v3_markets"),
        columns(&fresh_path, "aave_v3_markets")
    );
    assert_eq!(
        columns(&path, "exchanges"),
        columns(&fresh_path, "exchanges")
    );

    let conn = Connection::open(&path).unwrap();
    let linked: (
        Option<i64>,
        Option<String>,
        String,
        String,
        Option<i64>,
        Option<i64>,
    ) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin, \
             continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms \
             FROM aave_v3_markets WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        linked,
        (
            Some(1_010),
            Some(rendered(hash_at(0xabc, 1_010))),
            "forward".to_string(),
            "not_evaluated".to_string(),
            None,
            None
        ),
        "the proved range end survives as an exact Forward anchor, with no fabricated eligibility"
    );
    let ambiguous: (Option<i64>, Option<String>, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = 2",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        ambiguous,
        (Some(1_000), None, "unknown".to_string()),
        "a numeric claim with no exact anchor stays Unknown and keeps its height for the reset"
    );
    for (id, name) in [(1_i64, "cold"), (2, "warm")] {
        let row: (i64, String, i64) = conn
            .query_row(
                "SELECT id, name, active FROM exchanges WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (id, name.to_string(), 1),
            "exchange {id} configuration survives the v24 cutover"
        );
    }
    let legacy_exchange_columns: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('exchanges') \
             WHERE name IN ('last_update_block', 'last_update_block_hash', \
                           'cursor_origin', 'discovered_from_genesis')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_exchange_columns, 0);
    drop(conn);

    // The first post-migration startup check: the migrated market is admissible,
    // and admission records the run beside the authoritative cursor.
    let registry = RunRegistry::new(&path).unwrap();
    let projection = ProjectionId::aave_market(&path, 1).unwrap();
    let guard = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&projection)).unwrap();
    let mut conn = Connection::open(&path).unwrap();
    let started = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                target_spec: Some("finalized".to_string()),
                family: Some("aave".to_string()),
                pending_action_resolved: false,
                now_ms: 1_000,
            },
        )
        .unwrap();
    assert_eq!(started.records().len(), 1);
    let record = &started.records()[0];
    assert_eq!(record.mode, Some(RecordedMode::Runnable(Mode::Continuous)));
    assert_eq!(record.lifecycle, Lifecycle::Starting);
    let after: (Option<i64>, Option<String>, String) = conn
        .query_row(
            "SELECT last_update_block, last_update_block_hash, cursor_origin \
             FROM aave_v3_markets WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        after,
        (
            Some(1_010),
            Some(rendered(hash_at(0xabc, 1_010))),
            "forward".to_string()
        ),
        "admission mirrors the run; it never rewrites the cursor it did not advance"
    );
}
