//! The v12 -> v13 identity-evidence schema step, end to end (card LPRXIO,
//! ADR-111 D12).
//!
//! A genuine v12 file and a fresh standalone file carry one identical set of
//! identity-evidence relations: the durable identity sequence and the
//! identity-creation journal. The step is additive to the relational state and
//! it fails loud for the evidence it cannot vouch for: every market holding
//! retained frames or deltas from before the identity fix is marked
//! `continuous_reset_required`, the typed reset outcome, because their bare
//! surrogate ids can name two logical rows and can never be replayed. An
//! ordinary open of a v12 file still refuses `MigrationRequired`.

#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::migrations::V1_BASELINE_DDL;
use degenbot_db::ops::{create_new_database, upgrade_database, UpgradeOutcome};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const MARKET: i64 = 1;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number | 0x5000).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn fresh(path: &Path) -> PathBuf {
    create_new_database(path).unwrap();
    path.to_path_buf()
}

fn connect(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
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

fn table_exists(path: &Path, name: &str) -> bool {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        > 0
}

/// A genuine v12 file: the frozen released baseline shape minus the
/// identity-evidence relations, stamped at 12 — the shape the v12 step left
/// behind.
fn as_v12(path: &Path) {
    let conn = connect(path);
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
    for name in [
        "aave_v3_identity_creations",
        "aave_v3_identity_sequences",
        "pool_exchange_continuous_checkpoints",
        "pool_exchange_continuous_deltas",
        "pool_exchange_continuous_frames",
    ] {
        conn.execute_batch(&format!("DROP TABLE {name};")).unwrap();
    }
    conn.execute(
        "UPDATE _degenbot_db_schema_version SET schema_version = 12",
        [],
    )
    .unwrap();
}

/// The retained evidence from before the identity fix: one frame and one delta
/// whose subject is a bare surrogate id, exactly the rows the fix makes
/// uninterpretable.
fn retained_pre_identity_evidence(path: &Path) {
    let conn = connect(path);
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, \
         last_update_block_hash, cursor_origin) \
         VALUES (?1, 1, 'market', 1, 100, ?2, 'continuous')",
        params![MARKET, rendered(hash_at(100))],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, 101, ?2)",
        params![MARKET, rendered(hash_at(101))],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
         VALUES (?1, 101, ?2, 100, ?3)",
        params![MARKET, rendered(hash_at(101)), rendered(hash_at(100))],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_deltas \
             (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
         VALUES (?1, ?2, 0, 'aave.canonical-delta/v1', ?3)",
        params![
            MARKET,
            rendered(hash_at(101)),
            "1/101/0000000000000000000000000000000000000000000000000000000000005065/0000000000000000000000000000000000000000000000000000000000000033/0/1              generation none effect=gho-refresh-discount{28080}"
        ],
    )
    .unwrap();
}

#[test]
fn an_ordinary_open_of_a_pre_identity_file_refuses_the_migration() {
    let dir = TempDir::new().unwrap();
    let path = fresh(&dir.path().join("refuse.db"));
    as_v12(&path);
    let error = degenbot_db::DegenbotDb::open(&path)
        .map(|(db, _state)| drop(db))
        .unwrap_err();
    assert!(
        matches!(
            error,
            degenbot_db::DbError::MigrationRequired {
                current: 12,
                required: degenbot_db::schema::RUST_SCHEMA_VERSION
            }
        ),
        "{error}"
    );
}

#[test]
fn the_identity_step_creates_the_relations_and_seeds_the_sequence_floor() {
    let dir = TempDir::new().unwrap();
    let path = fresh(&dir.path().join("step.db"));
    as_v12(&path);
    {
        let conn = connect(&path);
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, 1, 'market', 1)",
            params![MARKET],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
             stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
             VALUES (28_080, ?1, '0x00000000000000000000000000000000000000a1', 0, 0, NULL, NULL, '0')",
            params![MARKET],
        )
        .unwrap();
    }

    let maintenance = MaintenanceGuard::acquire(&path).unwrap();
    let outcome = upgrade_database(&maintenance).unwrap();
    drop(maintenance);

    // The chain from 12 runs through every later step, so this fixture is also the
    // pre-bump evidence for the pool continuity step it lands on.
    assert_eq!(
        outcome,
        UpgradeOutcome::Migrated {
            from: 12,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION
        }
    );
    assert_eq!(
        stamp(&path),
        i64::from(degenbot_db::schema::RUST_SCHEMA_VERSION)
    );
    assert!(table_exists(&path, "aave_v3_identity_sequences"));
    assert!(table_exists(&path, "aave_v3_identity_creations"));
    let next: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT next_id FROM aave_v3_identity_sequences WHERE table_name = 'aave_v3_users'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        next, 28_080,
        "the sequence floor is the stored maximum, so no stored id is ever handed out again"
    );
    let eligibility: String = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT continuous_eligibility FROM aave_v3_markets WHERE id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        eligibility, "not_evaluated",
        "a market with no retained evidence is untouched"
    );
}

#[test]
fn the_step_marks_the_market_whose_retained_evidence_predates_the_identity_fix() {
    let dir = TempDir::new().unwrap();
    let path = fresh(&dir.path().join("ambiguous.db"));
    as_v12(&path);
    retained_pre_identity_evidence(&path);

    let maintenance = MaintenanceGuard::acquire(&path).unwrap();
    upgrade_database(&maintenance).unwrap();
    drop(maintenance);

    let conn = Connection::open(&path).unwrap();
    let eligibility: String = conn
        .query_row(
            "SELECT continuous_eligibility FROM aave_v3_markets WHERE id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        eligibility, "continuous_reset_required",
        "the retained evidence is the typed reset outcome, never replayed under old assumptions"
    );
    let frames: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_continuous_frames WHERE market_id = ?1",
            params![MARKET],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        frames, 1,
        "the evidence rows themselves are kept for the reset"
    );
    let sequences: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_identity_sequences",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sequences > 0);
}

#[test]
fn a_fresh_file_carries_the_same_identity_relations_as_an_upgraded_one() {
    let dir = TempDir::new().unwrap();
    let fresh_path = fresh(&dir.path().join("fresh.db"));
    let upgraded = fresh(&dir.path().join("upgraded.db"));
    as_v12(&upgraded);
    let maintenance = MaintenanceGuard::acquire(&upgraded).unwrap();
    upgrade_database(&maintenance).unwrap();
    drop(maintenance);

    let schema_of = |path: &Path| -> Vec<(String, String)> {
        let conn = Connection::open(path).unwrap();
        let mut statement = conn
            .prepare("SELECT name, sql FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| {
                let sql: String = row.get(1)?;
                Ok((row.get(0)?, sql.replace('"', "")))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        schema_of(&fresh_path),
        schema_of(&upgraded),
        "a fresh file and a v12 file upgraded through the step state one schema"
    );
}
