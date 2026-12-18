//! Acceptance for the atomic cursor cutover (ADR-111 D3/D7) against real
//! temporary v9 SQLite databases with foreign keys enabled: the per-market
//! cursor triples, the pool origins, the speculative columns and their
//! constraints, live-row preservation, and the caller-owned rollback a late
//! drop forces.
//!
//! The fixture vocabulary (`market`, `anchor`, `linked_chain`, `cursor_row`,
//! `exact_cursor`, `exchange`) is the evaluator's own, shared through `super`.

#![expect(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use alloy::primitives::B256;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::{
    asset, exchange, frozen_baseline_connection, hash_at, linked_chain, market, rendered,
    schema_stamp, CHAIN,
};
use crate::sync::cursor_migration::{
    apply_cursor_cutover, decode_hash, evaluate_cursor_migration, AaveCursorEvidence,
    CursorCutoverError,
};
use crate::sync::{ContinuousEligibility, CursorOrigin};

/// A genuine v9 file: the head's live relations, the five legacy projection DDL
/// batches a v4-v8 file carried, and neither cursor-origin column — a v9 file has
/// no cursor state at all, so every market and exchange is a classification
/// candidate.
fn enforced_database(dir: &Path) -> Connection {
    let path: PathBuf = dir.join("v9.db");
    let conn = frozen_baseline_connection(&path);
    crate::migrations::install_legacy_projection_schema(&conn).unwrap();
    rebuild_without_cursor_columns(&conn);
    // The cutover runs under the relations the live file enforces: the retired
    // tables are dropped with foreign keys on, in their FK-safe order.
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

/// Rewind `aave_v3_markets` and `exchanges` to the columns a v9 file carried.
///
/// The tables are re-created rather than altered: a v9 file never had a cursor
/// column, and `ALTER TABLE ... DROP COLUMN` refuses a column a `CHECK` names.
fn rebuild_without_cursor_columns(conn: &Connection) {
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
         INSERT INTO exchanges_v9
             (id, chain_id, name, active, last_update_block, factory, deployer)
             SELECT id, chain_id, name, active, last_update_block, factory, deployer
             FROM exchanges;
         DROP TABLE exchanges;
         ALTER TABLE exchanges_v9 RENAME TO exchanges;",
    )
    .unwrap();
}

fn token(conn: &Connection, id: i64) {
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (?1, 1, ?2, 'token', 'TKN', 18)",
        params![id, format!("0x{id:040x}")],
    )
    .unwrap();
}

fn unit_tx_hash(market_id: i64, number: i64) -> B256 {
    let tag = 0xfeed + u64::try_from(market_id).unwrap();
    hash_at(tag, u64::try_from(number).unwrap())
}

fn exact_cursor(conn: &Connection, market_id: i64, branch: u64, number: u64, range_end: i64) {
    let number = i64::try_from(number).unwrap();
    let hash = rendered(hash_at(branch, number.unsigned_abs()));
    let parent = rendered(hash_at(branch, number.unsigned_abs() - 1));
    let tx_hash = rendered(unit_tx_hash(market_id, number));
    conn.execute(
        "INSERT INTO aave_v3_transaction_anchors (chain_id, tx_hash, block_hash, tx_index) \
         VALUES (?1, ?2, ?3, 0)",
        params![CHAIN, tx_hash, hash],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_delta_journal (id, market_id, sequence, position_ordinal, chain_id, \
         block_number, block_hash, parent_hash, tx_hash, tx_index, log_index, generation_id, \
         encoding_version, delta_encoding) \
         VALUES (?1, ?2, 1, 1, ?3, ?4, ?5, ?6, ?7, 0, 0, NULL, 'v1', 'delta')",
        params![market_id, market_id, CHAIN, number, hash, parent, tx_hash],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_projection_cursors (market_id, chain_id, block_number, block_hash, \
         parent_hash, tx_hash, tx_index, log_index, journal_sequence, range_end_block) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 1, ?7)",
        params![market_id, CHAIN, number, hash, parent, tx_hash, range_end],
    )
    .unwrap();
}

fn user(conn: &Connection, id: i64, market_id: i64) {
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
         stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (?1, ?2, ?3, 0, 0, NULL, NULL, '0')",
        params![id, market_id, format!("0x{id:040x}")],
    )
    .unwrap();
}

fn collateral(conn: &Connection, id: i64, user_id: i64, asset_id: i64) {
    conn.execute(
        "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
         VALUES (?1, ?2, ?3, '1000', NULL)",
        params![id, user_id, asset_id],
    )
    .unwrap();
}

fn registry_row(conn: &Connection, projection_key: &str) {
    conn.execute(
        "INSERT INTO updater_run_registry (projection_key, database_identity, lifecycle, \
         disposition, record_origin, record_version) \
         VALUES (?1, 'identity', 'stopped', 'clean', 'diagnostic', 1)",
        params![projection_key],
    )
    .unwrap();
}

fn checkpoint_family(conn: &Connection) {
    let hash = rendered(hash_at(1, 100));
    let parent = rendered(hash_at(1, 99));
    let tx_hash = rendered(unit_tx_hash(1, 100));
    conn.execute(
        "INSERT INTO aave_v3_generations (id, market_id, entity, activation_kind, revision) \
         VALUES (1, 1, 'reserve', 'seed', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_projection_checkpoints (id, market_id, journal_sequence, chain_id, \
         block_number, block_hash, parent_hash, tx_hash, tx_index, log_index, range_end_block, \
         encoding_version) \
         VALUES (1, 1, 1, ?1, 100, ?2, ?3, ?4, 0, 0, 130, 'v1')",
        params![CHAIN, hash, parent, tx_hash],
    )
    .unwrap();
    for ddl in [
        "INSERT INTO aave_v3_checkpoint_generations (checkpoint_id, market_id, generation_id) \
         VALUES (1, 1, 1)",
        "INSERT INTO aave_v3_checkpoint_positions (checkpoint_id, position, position_id, balance, \
         last_index) VALUES (1, 'collateral', 1, '1', NULL)",
        "INSERT INTO aave_v3_checkpoint_assets (checkpoint_id, asset_id, underlying_address, \
         a_token_address, v_token_address, a_token_revision, v_token_revision) \
         VALUES (1, 1, '0x01', '0x02', '0x03', 0, 0)",
        "INSERT INTO aave_v3_checkpoint_contracts (checkpoint_id, name, address, revision) \
         VALUES (1, 'pool', '0x04', NULL)",
        "INSERT INTO aave_v3_checkpoint_gho (checkpoint_id, gho_id, token_id, v_token_id, \
         gho_token_address, v_token_address, discount_rate_strategy, discount_token) \
         VALUES (1, 1, 1, NULL, '0x05', NULL, NULL, NULL)",
        "INSERT INTO aave_v3_checkpoint_users (checkpoint_id, user_id, address, gho_discount, \
         stk_aave_balance, e_mode, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (1, 1, '0x06', 0, NULL, 0, NULL, '0')",
        "INSERT INTO aave_v3_checkpoint_asset_configs (checkpoint_id, asset_id, ltv, \
         liquidation_threshold, liquidation_bonus, e_mode_category_id, borrowing_enabled, \
         stable_borrowing_enabled, flash_loan_enabled, isolation_mode, borrowable_in_isolation, \
         debt_ceiling) VALUES (1, 1, 0, 0, 0, NULL, 0, 0, 0, 0, 0, NULL)",
        "INSERT INTO aave_v3_checkpoint_user_collaterals (checkpoint_id, user_id, asset_id, \
         enabled) VALUES (1, 1, 1, 1)",
        "INSERT INTO aave_v3_checkpoint_emode_categories (checkpoint_id, category_id, label, ltv, \
         liquidation_threshold, liquidation_bonus, price_source) \
         VALUES (1, 1, NULL, 0, 0, 0, NULL)",
    ] {
        conn.execute_batch(ddl).unwrap();
    }
}

fn late_child(conn: &Connection, number: u64) {
    // A live file never references a retired table; this child exists only to
    // make the anchor drop fail after every cursor write and the preceding drops
    // have landed.
    conn.execute_batch(
        "CREATE TABLE late_child (chain_id INTEGER NOT NULL, block_hash VARCHAR(66) NOT NULL, \
         FOREIGN KEY (chain_id, block_hash) REFERENCES aave_v3_block_anchors (chain_id, block_hash));",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO late_child (chain_id, block_hash) VALUES (?1, ?2)",
        params![CHAIN, rendered(hash_at(1, number))],
    )
    .unwrap();
}

fn digest(conn: &Connection, query: &str) -> String {
    let mut statement = conn.prepare(query).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for column in 0..columns {
            let value: rusqlite::types::Value = row.get(column).unwrap();
            write!(out, "{value:?},").unwrap();
        }
        out.push('\n');
    }
    out
}

fn preserved_relational_state(conn: &Connection) -> String {
    [
        digest(
            conn,
            "SELECT id, chain_id, name, active FROM aave_v3_markets ORDER BY id",
        ),
        digest(conn, "SELECT * FROM aave_v3_assets ORDER BY id"),
        digest(conn, "SELECT * FROM aave_v3_users ORDER BY id"),
        digest(
            conn,
            "SELECT * FROM aave_v3_collateral_positions ORDER BY id",
        ),
        digest(
            conn,
            "SELECT id, chain_id, name, active, last_update_block, factory, deployer \
             FROM exchanges ORDER BY id",
        ),
        digest(
            conn,
            "SELECT * FROM updater_run_registry ORDER BY projection_key",
        ),
    ]
    .join("\n")
}

fn legacy_projection_state(conn: &Connection) -> String {
    [
        digest(
            conn,
            "SELECT * FROM aave_v3_block_anchors ORDER BY block_number, block_hash",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_projection_cursors ORDER BY market_id",
        ),
        digest(conn, "SELECT * FROM aave_v3_delta_journal ORDER BY id"),
    ]
    .join("\n")
}

/// The complete live table set a cutover leaves behind, spelled out so the assertion is
/// a schema statement rather than a subtraction of the retired names.
const LIVE_TABLES: [&str; 46] = [
    "_degenbot_db_schema_version",
    "aave_gho_tokens",
    "aave_v3_asset_configs",
    "aave_v3_assets",
    "aave_v3_collateral_positions",
    "aave_v3_continuous_checkpoints",
    "aave_v3_continuous_cursor",
    "aave_v3_continuous_deltas",
    "aave_v3_continuous_frames",
    "aave_v3_contracts",
    "aave_v3_debt_positions",
    "aave_v3_emode_categories",
    "aave_v3_identity_creations",
    "aave_v3_identity_sequences",
    "aave_v3_markets",
    "aave_v3_user_collateral_configs",
    "aave_v3_users",
    "aerodrome_v2_pools",
    "aerodrome_v3_pools",
    "camelot_v2_pools",
    "erc20_tokens",
    "exchange_scan_frontiers",
    "exchanges",
    "lfj_pools",
    "liquidity_positions",
    "liquidity_verification_passes",
    "managed_pool_identities",
    "managed_pool_liquidity_positions",
    "managed_pools",
    "pancakeswap_v2_pools",
    "pancakeswap_v3_pools",
    "pool_exchange_continuous_checkpoints",
    "pool_exchange_continuous_deltas",
    "pool_exchange_continuous_frames",
    "pool_managers",
    "pool_sync_cursors",
    "pool_sync_migration_checkpoints",
    "pool_sync_event_receipts",
    "pools",
    "sushiswap_v2_pools",
    "sushiswap_v3_pools",
    "swapbased_v2_pools",
    "uniswap_v2_pools",
    "uniswap_v3_pools",
    "uniswap_v4_pools",
    "updater_run_registry",
];

fn live_schema() -> Vec<String> {
    let mut names: Vec<String> = LIVE_TABLES.map(str::to_string).to_vec();
    names.sort_unstable();
    names
}

fn tables(conn: &Connection) -> Vec<String> {
    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut statement = conn
        .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .unwrap();
    statement
        .query_map(params![table], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn column(conn: &Connection, table: &str, name: &str) -> (String, bool, Option<String>) {
    conn.query_row(
        "SELECT type, \"notnull\", dflt_value FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, name],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn foreign_key_violations(conn: &Connection) -> Vec<String> {
    let mut statement = conn.prepare("PRAGMA foreign_key_check").unwrap();
    let mut rows = statement.query([]).unwrap();
    let mut violations: Vec<String> = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        violations.push(row.get::<_, String>(0).unwrap());
    }
    violations
}

fn assert_integrity(conn: &Connection) {
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    assert_eq!(foreign_key_violations(conn), Vec::<String>::new());
}

fn market_cursor_height(conn: &Connection, market_id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
        params![market_id],
        |row| row.get(0),
    )
    .unwrap()
}

struct MarketCursor {
    origin: CursorOrigin,
    height: Option<i64>,
    hash: Option<B256>,
    eligibility: ContinuousEligibility,
    observed_finalized: Option<i64>,
    observed_at_ms: Option<i64>,
}

fn market_cursor(conn: &Connection, market_id: i64) -> MarketCursor {
    let (origin, eligibility, height, hash, finalized, at_ms): (
        String,
        String,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    ) = conn
        .query_row(
            "SELECT cursor_origin, continuous_eligibility, last_update_block, \
             last_update_block_hash, continuous_observed_finalized, continuous_observed_at_ms \
             FROM aave_v3_markets WHERE id = ?1",
            params![market_id],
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
    MarketCursor {
        origin: CursorOrigin::parse(&origin).unwrap(),
        eligibility: ContinuousEligibility::parse(&eligibility).unwrap(),
        hash: hash.as_deref().map(|value| decode_hash(value).unwrap()),
        height,
        observed_finalized: finalized,
        observed_at_ms: at_ms,
    }
}

fn exchange_origin(conn: &Connection, exchange_id: i64) -> (CursorOrigin, Option<i64>) {
    let (origin, marker): (String, Option<i64>) = conn
        .query_row(
            "SELECT cursor_origin, last_update_block FROM exchanges WHERE id = ?1",
            params![exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (CursorOrigin::parse(&origin).unwrap(), marker)
}

fn assert_forward_cursor(cursor: &MarketCursor, height: u64, terminal_hash: B256) {
    assert_eq!(cursor.origin, CursorOrigin::Forward);
    assert_eq!(cursor.height, Some(i64::try_from(height).unwrap()));
    assert_eq!(cursor.hash, Some(terminal_hash));
    assert_migrated_defaults(cursor);
}

fn assert_migrated_defaults(cursor: &MarketCursor) {
    assert_eq!(cursor.eligibility, ContinuousEligibility::NotEvaluated);
    assert_eq!(cursor.observed_finalized, None);
    assert_eq!(cursor.observed_at_ms, None);
    assert_ne!(cursor.origin, CursorOrigin::Continuous);
}

#[test]
fn a_linked_range_end_commits_the_forward_triple_the_evaluator_planned() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    token(&conn, 1);
    asset(&conn, 1, 1, Some(120));

    let transaction = conn.unchecked_transaction().unwrap();
    let applied = apply_cursor_cutover(&transaction).unwrap();
    assert_eq!(applied.markets.len(), 1);
    assert_eq!(
        applied.markets[0].evidence,
        AaveCursorEvidence::Forward {
            height: 130,
            terminal_hash: hash_at(1, 130)
        }
    );
    transaction.commit().unwrap();

    assert_forward_cursor(&market_cursor(&conn, 1), 130, hash_at(1, 130));
    assert_integrity(&conn);
    assert_eq!(
        schema_stamp(&conn),
        i64::from(crate::schema::RUST_SCHEMA_VERSION)
    );
}

#[test]
fn an_unprovable_range_end_moves_the_cursor_back_to_the_exact_event_position() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(400));
    linked_chain(&conn, 1, 295, 300);
    exact_cursor(&conn, 1, 1, 300, 400);

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    assert_forward_cursor(&market_cursor(&conn, 1), 300, hash_at(1, 300));
    assert_integrity(&conn);
}

#[test]
fn an_unknown_market_keeps_its_numeric_claim_and_is_left_without_a_hash() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(120));
    market(&conn, 2, CHAIN, Some(130));
    linked_chain(&conn, 2, 95, 130);
    exact_cursor(&conn, 2, 2, 100, 130);
    token(&conn, 1);
    asset(&conn, 1, 2, Some(-1));

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    let missing_cursor = market_cursor(&conn, 1);
    assert_eq!(missing_cursor.origin, CursorOrigin::Unknown);
    assert_eq!(missing_cursor.height, Some(120));
    assert_eq!(missing_cursor.hash, None);
    assert_migrated_defaults(&missing_cursor);

    let malformed = market_cursor(&conn, 2);
    assert_eq!(malformed.origin, CursorOrigin::Unknown);
    assert_eq!(malformed.height, Some(130));
    assert_eq!(malformed.hash, None);
    assert_migrated_defaults(&malformed);
    assert_integrity(&conn);
}

#[test]
fn a_market_with_no_claim_and_no_cursor_cold_boots_without_a_hash() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, None);

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    let cursor = market_cursor(&conn, 1);
    assert_eq!(cursor.origin, CursorOrigin::ColdBoot);
    assert_eq!(cursor.height, None);
    assert_eq!(cursor.hash, None);
    assert_migrated_defaults(&cursor);
    assert_integrity(&conn);
}

#[test]
fn pool_origins_follow_marker_presence_and_never_move_the_marker() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    exchange(&conn, 1, None);
    exchange(&conn, 2, Some(500));
    exchange(&conn, 3, Some(0));

    let transaction = conn.unchecked_transaction().unwrap();
    let applied = apply_cursor_cutover(&transaction).unwrap();
    assert_eq!(applied.pools.len(), 3);
    transaction.commit().unwrap();

    assert_eq!(
        exchange_origin(&conn, 1),
        (CursorOrigin::ColdBoot, None),
        "a NULL marker is a bootstrap start"
    );
    assert_eq!(
        exchange_origin(&conn, 2),
        (CursorOrigin::Forward, Some(500))
    );
    assert_eq!(exchange_origin(&conn, 3), (CursorOrigin::Forward, Some(0)));
    assert_integrity(&conn);
}

#[test]
fn every_market_carries_its_own_exact_triple() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    token(&conn, 1);
    asset(&conn, 1, 1, Some(130));
    market(&conn, 2, CHAIN, Some(400));
    linked_chain(&conn, 2, 295, 300);
    exact_cursor(&conn, 2, 2, 300, 400);
    token(&conn, 2);
    asset(&conn, 2, 2, Some(300));
    market(&conn, 3, CHAIN, Some(900));
    market(&conn, 4, CHAIN, None);
    market(&conn, 5, CHAIN, Some(130));
    linked_chain(&conn, 5, 95, 100);
    exact_cursor(&conn, 5, 5, 100, 130);
    token(&conn, 3);
    asset(&conn, 3, 5, Some(131));
    exchange(&conn, 1, None);
    exchange(&conn, 2, Some(500));

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    assert_forward_cursor(&market_cursor(&conn, 1), 130, hash_at(1, 130));
    assert_forward_cursor(&market_cursor(&conn, 2), 300, hash_at(2, 300));

    let missing_cursor = market_cursor(&conn, 3);
    assert_eq!(missing_cursor.origin, CursorOrigin::Unknown);
    assert_eq!(missing_cursor.height, Some(900));
    assert_eq!(missing_cursor.hash, None);
    assert_migrated_defaults(&missing_cursor);

    let cold_boot = market_cursor(&conn, 4);
    assert_eq!(cold_boot.origin, CursorOrigin::ColdBoot);
    assert_eq!(cold_boot.height, None);
    assert_eq!(cold_boot.hash, None);
    assert_migrated_defaults(&cold_boot);

    let above = market_cursor(&conn, 5);
    assert_eq!(above.origin, CursorOrigin::Unknown);
    assert_eq!(above.height, Some(130));
    assert_eq!(above.hash, None);
    assert_migrated_defaults(&above);
    assert_integrity(&conn);
}

#[test]
fn every_preserved_asset_stamp_sits_at_or_below_its_markets_new_cursor() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    token(&conn, 1);
    asset(&conn, 1, 1, Some(130));
    token(&conn, 2);
    asset(&conn, 2, 1, Some(120));
    token(&conn, 3);
    asset(&conn, 3, 1, None);
    // A second market whose asset stamp sits above its new cursor: the
    // evaluator must leave that market Unknown, not Forward. Its branch anchors
    // occupy disjoint heights from the first market so neither range end is
    // ambiguous.
    market(&conn, 2, CHAIN, Some(230));
    linked_chain(&conn, 2, 195, 230);
    exact_cursor(&conn, 2, 2, 200, 230);
    token(&conn, 4);
    asset(&conn, 4, 2, Some(231));

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    let cursor = market_cursor(&conn, 1);
    assert_eq!(cursor.origin, CursorOrigin::Forward);
    let cursor_height = cursor.height.unwrap();
    assert_eq!(cursor_height, 130, "the forward market keeps its cursor");
    let mut statement = conn
        .prepare(
            "SELECT last_update_block FROM aave_v3_assets \
             WHERE market_id = 1 AND last_update_block IS NOT NULL ORDER BY id",
        )
        .unwrap();
    let stamps: Vec<i64> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(stamps, [130, 120]);
    assert!(stamps.iter().all(|stamp| *stamp <= cursor_height));
    let above = market_cursor(&conn, 2);
    assert_eq!(
        above.origin,
        CursorOrigin::Unknown,
        "an asset stamp above the cursor leaves the market Unknown"
    );
    assert_eq!(above.height, Some(230));
    let above_stamp: Option<i64> = conn
        .query_row(
            "SELECT last_update_block FROM aave_v3_assets WHERE id = 4",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        above_stamp,
        Some(231),
        "the above-cursor asset stamp is preserved with the Unknown market"
    );
    assert_integrity(&conn);
}

#[test]
fn the_cutover_preserves_live_relational_and_registry_rows() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    token(&conn, 1);
    asset(&conn, 1, 1, Some(120));
    user(&conn, 1, 1);
    collateral(&conn, 1, 1, 1);
    exchange(&conn, 1, None);
    exchange(&conn, 2, Some(500));
    registry_row(&conn, "aave:1:1");

    let before = preserved_relational_state(&conn);
    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    assert_eq!(preserved_relational_state(&conn), before);
    let registry_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(registry_rows, 1, "no run history is fabricated");
    assert_integrity(&conn);
}

#[test]
fn the_new_columns_declare_their_types_not_null_contract_and_defaults() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, None);

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    assert_eq!(
        column(&conn, "aave_v3_markets", "last_update_block_hash"),
        ("VARCHAR(66)".to_string(), false, None)
    );
    assert_eq!(
        column(&conn, "aave_v3_markets", "cursor_origin"),
        ("TEXT".to_string(), true, Some("'unknown'".to_string()))
    );
    assert_eq!(
        column(&conn, "aave_v3_markets", "continuous_eligibility"),
        (
            "TEXT".to_string(),
            true,
            Some("'not_evaluated'".to_string())
        )
    );
    assert_eq!(
        column(&conn, "aave_v3_markets", "continuous_observed_finalized"),
        ("INTEGER".to_string(), false, None)
    );
    assert_eq!(
        column(&conn, "aave_v3_markets", "continuous_observed_at_ms"),
        ("INTEGER".to_string(), false, None)
    );
    // Pool exchanges carry no adoption protocol, so an insert that does not state an
    // origin stays unclassified; the cutover writes the classification for stored
    // evidence and the CHECK admits only the two pool origins.
    assert_eq!(
        column(&conn, "exchanges", "cursor_origin"),
        ("TEXT".to_string(), false, None)
    );
    assert_integrity(&conn);
}

#[test]
fn the_new_columns_accept_their_machines_and_refuse_everything_else() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, None);
    exchange(&conn, 1, None);

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    for accepted in ["cold_boot", "forward", "continuous", "unknown"] {
        conn.execute(
            "UPDATE aave_v3_markets SET cursor_origin = ?1 WHERE id = 1",
            params![accepted],
        )
        .unwrap();
    }
    assert!(conn
        .execute(
            "UPDATE aave_v3_markets SET cursor_origin = 'continuous_reset_required' WHERE id = 1",
            [],
        )
        .is_err());
    assert!(conn
        .execute(
            "UPDATE aave_v3_markets SET continuous_eligibility = 'unknown' WHERE id = 1",
            [],
        )
        .is_err());
    assert!(conn
        .execute(
            "UPDATE aave_v3_markets SET last_update_block_hash = '0x1234' WHERE id = 1",
            [],
        )
        .is_err());
    assert!(conn
        .execute(
            "UPDATE exchanges SET cursor_origin = 'unknown' WHERE id = 1",
            [],
        )
        .is_err());
    assert!(conn
        .execute(
            "UPDATE exchanges SET cursor_origin = 'continuous' WHERE id = 1",
            [],
        )
        .is_err());
    assert_integrity(&conn);
}

#[test]
fn a_late_drop_failure_rolls_back_every_column_and_cursor_write() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    token(&conn, 1);
    asset(&conn, 1, 1, Some(120));
    user(&conn, 1, 1);
    collateral(&conn, 1, 1, 1);
    exchange(&conn, 1, None);
    registry_row(&conn, "aave:1:1");
    late_child(&conn, 130);

    let market_columns = columns(&conn, "aave_v3_markets");
    let exchange_columns = columns(&conn, "exchanges");
    let relational = preserved_relational_state(&conn);
    let legacy = legacy_projection_state(&conn);

    let transaction = conn.unchecked_transaction().unwrap();
    let error = apply_cursor_cutover(&transaction).unwrap_err();
    assert!(
        matches!(error, CursorCutoverError::Drop { table, .. } if table == "aave_v3_block_anchors"),
        "the failure must land after every cursor write, got {error:?}"
    );
    assert!(error.to_string().contains("aave_v3_block_anchors"));
    drop(transaction);

    assert_eq!(columns(&conn, "aave_v3_markets"), market_columns);
    assert_eq!(columns(&conn, "exchanges"), exchange_columns);
    assert_eq!(preserved_relational_state(&conn), relational);
    assert_eq!(legacy_projection_state(&conn), legacy);
    assert_integrity(&conn);
}

#[test]
fn the_cutover_refuses_a_connection_that_owns_no_transaction() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    let market_columns = columns(&conn, "aave_v3_markets");

    let error = apply_cursor_cutover(&conn).unwrap_err();
    assert!(matches!(error, CursorCutoverError::Autocommit));
    assert_eq!(columns(&conn, "aave_v3_markets"), market_columns);
    assert_eq!(market_cursor_height(&conn, 1), Some(130));
}

#[test]
fn a_negative_pool_marker_migrates_to_forward_and_keeps_its_value() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    exchange(&conn, 1, Some(-1));
    exchange(&conn, 2, Some(500));

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    assert_eq!(exchange_origin(&conn, 1), (CursorOrigin::Forward, Some(-1)));
    assert_eq!(
        exchange_origin(&conn, 2),
        (CursorOrigin::Forward, Some(500))
    );
    assert_integrity(&conn);
}

#[test]
fn a_write_that_silently_skips_its_market_fails_instead_of_passing() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    conn.execute_batch(
        "CREATE TRIGGER skip_market_cursor BEFORE UPDATE ON aave_v3_markets \
         BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let market_columns = columns(&conn, "aave_v3_markets");

    let transaction = conn.unchecked_transaction().unwrap();
    let error = apply_cursor_cutover(&transaction).unwrap_err();
    assert!(
        matches!(
            error,
            CursorCutoverError::MissingRow {
                table: "aave_v3_markets",
                id: 1
            }
        ),
        "a skipped row must fail rather than pass, got {error:?}"
    );
    drop(transaction);

    assert_eq!(columns(&conn, "aave_v3_markets"), market_columns);
    assert_eq!(market_cursor_height(&conn, 1), Some(130));
}

#[test]
fn the_post_cutover_file_holds_exactly_the_live_schema() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    checkpoint_family(&conn);

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    assert_forward_cursor(&market_cursor(&conn, 1), 130, hash_at(1, 130));
    assert_eq!(tables(&conn), live_schema());
    assert_integrity(&conn);
}

// ── the authority rule: a stated cursor is never reclassified ──────────────

/// A v10 file: the cursor columns already exist (head DDL) beside the legacy
/// projection tables the cutover drops, so every stored origin is a decision a
/// previous run made.
fn v10_database(dir: &Path) -> Connection {
    let path: PathBuf = dir.join("v10.db");
    let conn = frozen_baseline_connection(&path);
    crate::migrations::install_legacy_projection_schema(&conn).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

#[test]
fn a_stated_cursor_survives_stale_legacy_evidence_it_has_already_overtaken() {
    let dir = TempDir::new().unwrap();
    let conn = v10_database(dir.path());
    market(&conn, 1, CHAIN, Some(1_000));
    linked_chain(&conn, 1, 950, 1_000);
    exact_cursor(&conn, 1, 1, 980, 1_000);
    exchange(&conn, 1, None);

    // The live driver has since committed three hundred blocks further, on a
    // branch the retired cursor row never saw, and recorded its own observation.
    let advanced = hash_at(0xbbb, 1_200);
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = 1200, last_update_block_hash = ?1, \
         cursor_origin = 'forward', continuous_eligibility = 'eligible', \
         continuous_observed_finalized = 1190, continuous_observed_at_ms = 7 WHERE id = 1",
        params![rendered(advanced)],
    )
    .unwrap();
    // The pool's origin is stated too, and states the opposite of what its NULL
    // marker alone would classify.
    conn.execute(
        "UPDATE exchanges SET cursor_origin = 'forward' WHERE id = 1",
        [],
    )
    .unwrap();

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    let cursor = market_cursor(&conn, 1);
    assert_eq!(
        (cursor.origin, cursor.height, cursor.hash),
        (CursorOrigin::Forward, Some(1_200), Some(advanced)),
        "the stated triple is authoritative: the stale legacy cursor cannot rewind it"
    );
    assert_eq!(
        (
            cursor.eligibility,
            cursor.observed_finalized,
            cursor.observed_at_ms
        ),
        (ContinuousEligibility::Eligible, Some(1_190), Some(7)),
        "the stated continuous observation is preserved too"
    );
    assert_eq!(
        exchange_origin(&conn, 1),
        (CursorOrigin::Forward, None),
        "a stated pool origin is preserved over its marker's classification"
    );
    assert_eq!(tables(&conn), live_schema());
    assert_integrity(&conn);
}

#[test]
fn a_v9_file_is_classified_from_evidence_before_the_column_exists() {
    let dir = TempDir::new().unwrap();
    let conn = enforced_database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    exchange(&conn, 1, Some(130));

    // The v9 shape has no cursor column at all, so the evaluator must read only
    // the retired evidence and the numeric claim.
    assert!(
        !columns(&conn, "aave_v3_markets")
            .iter()
            .any(|name| name == "cursor_origin"),
        "a v9 file states no cursor origin"
    );
    let plan = evaluate_cursor_migration(&conn).unwrap();
    assert_eq!(
        plan.markets[0].evidence,
        AaveCursorEvidence::Forward {
            height: 130,
            terminal_hash: hash_at(1, 130),
        },
        "the linked range end is proved without a cursor column"
    );

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    assert_forward_cursor(&market_cursor(&conn, 1), 130, hash_at(1, 130));
    assert_eq!(
        exchange_origin(&conn, 1),
        (CursorOrigin::Forward, Some(130)),
        "a non-NULL marker is forward progress"
    );
    assert_eq!(tables(&conn), live_schema());
    assert_integrity(&conn);
}

#[test]
fn a_persisted_unknown_survives_legacy_evidence_that_would_classify_it_forward() {
    let dir = TempDir::new().unwrap();
    let conn = v10_database(dir.path());
    // The legacy evidence is complete and provable: the parent chain reaches the
    // exact cursor's anchor and the numeric claim names that anchor's range end.
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    // An earlier upgrade already decided this market is ambiguous. That decision is
    // a persisted reset requirement, not a blank for the next upgrade to fill.
    conn.execute(
        "UPDATE aave_v3_markets SET cursor_origin = 'unknown' WHERE id = 1",
        [],
    )
    .unwrap();
    // A pool that already states an origin its marker alone would not choose.
    exchange(&conn, 1, Some(130));
    conn.execute(
        "UPDATE exchanges SET cursor_origin = 'cold_boot' WHERE id = 1",
        [],
    )
    .unwrap();

    // The stored evidence alone WOULD prove Forward, so a reclassifying step would
    // silently upgrade the reset requirement into a forward claim.
    let plan = evaluate_cursor_migration(&conn).unwrap();
    assert_eq!(
        plan.markets[0].evidence,
        AaveCursorEvidence::Forward {
            height: 130,
            terminal_hash: hash_at(1, 130),
        },
        "the fixture's legacy evidence is a provable forward position"
    );
    assert_eq!(plan.pools[0].origin(), CursorOrigin::Forward);

    let transaction = conn.unchecked_transaction().unwrap();
    apply_cursor_cutover(&transaction).unwrap();
    transaction.commit().unwrap();

    let cursor = market_cursor(&conn, 1);
    assert_eq!(
        (cursor.origin, cursor.height, cursor.hash),
        (CursorOrigin::Unknown, Some(130), None),
        "a persisted Unknown is a reset requirement and stays one"
    );
    assert_eq!(
        exchange_origin(&conn, 1),
        (CursorOrigin::ColdBoot, Some(130)),
        "a stated pool origin survives its marker's classification"
    );
    assert_eq!(tables(&conn), live_schema());
    assert_integrity(&conn);
}
