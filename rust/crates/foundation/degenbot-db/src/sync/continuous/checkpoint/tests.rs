//! Acceptance for the versioned Aave market checkpoint codec and its
//! transactional restore.
//!
//! Every case seeds a real `SQLite` schema: the ten digest relations under one
//! checkpoint market, a second market holding its own children, a third market
//! holding none, and the global `erc20_tokens` registry those children
//! reference. A capture and its restore are judged by dumping every covered
//! table's rows through the digest serialization's own field encoder, so
//! "exactly restored" is a byte comparison with `NULL` and empty `TEXT`
//! distinct rather than a field spot-check.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use alloy::primitives::{B256, U256};
use rusqlite::Connection;
use serde_json::{json, Value as JsonValue};
use tempfile::TempDir;

use super::{
    capture_market_checkpoint, capture_market_checkpoint_over, CheckpointError, CheckpointTable,
    MarketCheckpointSnapshot, AAVE_MARKET_CHECKPOINT_VERSION,
};
use crate::connection::DegenbotDb;
use crate::digest::{encode_field, MARKET_DIGEST_TABLES};
use crate::sync::continuous::{BranchCursor, CheckpointMetadata, CheckpointRecord};

const MARKET: i64 = 1;
const OTHER_MARKET: i64 = 2;
const EMPTY_MARKET: i64 = 3;
const CHAIN: i64 = 1;
const HEIGHT: u64 = 1_000;

fn hash(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn metadata(market_id: i64, height: u64, value: B256) -> CheckpointMetadata {
    CheckpointMetadata::new(market_id, height, value, AAVE_MARKET_CHECKPOINT_VERSION).unwrap()
}

fn open() -> DegenbotDb {
    let (db, _state) = DegenbotDb::open_in_memory_for_writes().unwrap();
    db.lock().execute_batch("PRAGMA foreign_keys=ON").unwrap();
    db
}

/// The global token registry every Aave child references, plus the two markets
/// whose assets share it.
const REGISTRY_AND_RELATIONS: &str = r"
INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
 (1, 1, '0x0000000000000000000000000000000000000001', 'Wrapped Ether', 'WETH', 18),
 (2, 1, '0x0000000000000000000000000000000000000002', 'USD Coin', 'USDC', 6),
 (3, 1, '0x0000000000000000000000000000000000000003', 'Aave WETH', 'aWETH', 18),
 (4, 1, '0x0000000000000000000000000000000000000004', 'Aave variable debt WETH', 'variableDebtWETH', 18),
 (5, 1, '0x0000000000000000000000000000000000000005', 'Gho Token', 'GHO', 18),
 (6, 1, '0x0000000000000000000000000000000000000006', 'Aave variable debt GHO', 'variableDebtGHO', 18),
 (7, 1, '0x0000000000000000000000000000000000000007', 'Dai Stablecoin', 'DAI', 18),
 (8, 1, '0x0000000000000000000000000000000000000008', 'Aave DAI', 'aDAI', 18),
 (9, 1, '0x0000000000000000000000000000000000000009', 'Aave variable debt DAI', 'variableDebtDAI', 18),
 (10, 1, '0x0000000000000000000000000000000000000010', 'Aave GHO', 'aGHO', 18),
 (11, 1, '0x0000000000000000000000000000000000000011', 'Aave DAI for the second market', 'aDAI2', 18),
 (12, 1, '0x0000000000000000000000000000000000000012', 'Aave variable debt DAI for the second market', 'variableDebtDAI2', 18);

INSERT INTO aave_v3_emode_categories (id, market_id, category_id, label, ltv, liquidation_threshold, liquidation_bonus, price_source) VALUES
 (1, 1, 1, 'Stablecoins', 9000, 9500, 10100, '0x0000000000000000000000000000000000000e01'),
 (2, 1, 2, NULL, 8000, 8500, 10500, NULL),
 (10, 2, 1, 'Dai e-mode · ünïcode', 9000, 9500, 10100, NULL);

INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) VALUES
 (1, 1, 'Pool', '0x0000000000000000000000000000000000000c01', 1),
 (2, 1, '', '0x0000000000000000000000000000000000000c02', NULL),
 (3, 1, 'PoolAddressesProvider · ünïcode', '0x0000000000000000000000000000000000000c03', 7),
 (10, 2, 'Pool', '0x0000000000000000000000000000000000000c10', 1);

INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, v_token_id, v_token_revision, e_mode_category_id, price_source, last_update_block, liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES
 (1, 1, 1, 3, 2, 4, 3, 1, '0x0000000000000000000000000000000000000a01', 1000, '1000000000000000000000000000', '12345678901234567890123456789', '987654321000000000000000000', '1234567890123456789012345678'),
 (2, 1, 5, 10, 1, 6, 1, NULL, NULL, NULL, '1000000000000000000000000001', '1', '1000000000000000000000000002', '2'),
 (10, 2, 7, 8, 1, 9, 1, NULL, NULL, 500, '2000000000000000000000000000', '3', '2000000000000000000000000001', '4'),
 (11, 2, 1, 11, 1, 12, 1, 10, NULL, NULL, '3000000000000000000000000000', '5', '3000000000000000000000000001', '6');

INSERT INTO aave_v3_asset_configs (id, asset_id, ltv, liquidation_threshold, liquidation_bonus, e_mode_category_id, borrowing_enabled, stable_borrowing_enabled, flash_loan_enabled, isolation_mode, borrowable_in_isolation, debt_ceiling) VALUES
 (1, 1, 8000, 8250, 10500, 1, 1, 0, 1, 0, 0, '1000000000000000000000000000'),
 (2, 2, 0, 0, 0, NULL, 0, 0, 1, 0, 1, NULL),
 (10, 10, 8000, 8250, 10500, NULL, 1, 1, 1, 0, 0, NULL),
 (11, 11, 0, 0, 0, 10, 0, 0, 1, 1, 1, '77');

INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES
 (1, 1, '0x00000000000000000000000000000000000000a1', 0, 0, NULL, NULL, '0'),
 (2, 1, '0x00000000000000000000000000000000000000a2', 2, 500, '999999999999999999999999999999', 1, '123456789012345678901234567890'),
 (10, 2, '0x00000000000000000000000000000000000000b1', 0, 0, NULL, NULL, '0');

INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) VALUES
 (1, 1, 1, '1000', NULL),
 (2, 2, 2, '200000000000000000000000000000', '1000000000'),
 (3, 1, 2, '1', '2000000000'),
 (10, 10, 10, '5', '6');

INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance, last_index) VALUES
 (1, 1, 1, '0', '1000000000'),
 (2, 2, 1, '5', NULL),
 (10, 10, 10, '0', NULL);

INSERT INTO aave_v3_user_collateral_configs (id, user_id, asset_id, enabled) VALUES
 (1, 1, 1, 1),
 (2, 2, 2, 0),
 (10, 10, 10, 1);

INSERT INTO aave_gho_tokens (id, token_id, v_token_id, v_gho_discount_rate_strategy, v_gho_discount_token) VALUES
 (1, 5, 6, '0x00000000000000000000000000000000000000f1', '0x00000000000000000000000000000000000000f2'),
 (2, 6, NULL, '0x00000000000000000000000000000000000000f3', NULL),
 (10, 7, 9, '0x00000000000000000000000000000000000000f4', '0x00000000000000000000000000000000000000f5'),
 (11, 1, 12, '0x00000000000000000000000000000000000000f6', '0x00000000000000000000000000000000000000f7'),
 (12, 8, NULL, NULL, NULL);
";

/// The checkpoint market (branch cursor at `HEIGHT`), the unrelated market, and
/// the market a checkpoint covers before it holds any child.
fn seed(conn: &Connection) {
    conn.execute_batch(&format!(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, last_update_block_hash, cursor_origin, continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms) VALUES \
         (1, 1, 'Aave Ethereum Market', 1, 1000, '{h1000}', 'continuous', 'eligible', 990, 900), \
         (2, 1, 'Aave Unrelated Market', 1, 500, '{h500}', 'forward', 'not_evaluated', NULL, NULL), \
         (3, 1, 'Aave Empty Market', 1, NULL, NULL, 'unknown', 'not_evaluated', NULL, NULL); \
         INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) VALUES \
         (1, 1000, '{h1000}'), (2, 500, '{h500}'), (3, 700, '{h700}');",
        h1000 = rendered(hash(HEIGHT)),
        h500 = rendered(hash(500)),
        h700 = rendered(hash(700)),
    ))
    .unwrap();
    conn.execute_batch(REGISTRY_AND_RELATIONS).unwrap();
}

fn capture(conn: &Connection, market_id: i64, height: u64) -> CheckpointRecord {
    capture_market_checkpoint(conn, &metadata(market_id, height, hash(height))).unwrap()
}

/// Seed one child row in every relation for the empty checkpoint market.
fn seed_empty_market_children(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, v_token_id, v_token_revision, e_mode_category_id, price_source, last_update_block, liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES \
           (20, 3, 2, 2, 1, 2, 1, NULL, NULL, NULL, '1', '1', '1', '1'); \
         INSERT INTO aave_v3_asset_configs (id, asset_id, ltv, liquidation_threshold, liquidation_bonus, e_mode_category_id, borrowing_enabled, stable_borrowing_enabled, flash_loan_enabled, isolation_mode, borrowable_in_isolation, debt_ceiling) VALUES \
           (20, 20, 1, 1, 1, NULL, 0, 0, 0, 0, 0, NULL); \
         INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES \
           (20, 3, '0x00000000000000000000000000000000000000c1', 0, 0, NULL, NULL, '0'); \
         INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) VALUES \
           (20, 3, 'Pool', '0x0000000000000000000000000000000000000c20', 1); \
         INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) VALUES (20, 20, 20, '1', NULL); \
         INSERT INTO aave_v3_emode_categories (id, market_id, category_id, label, ltv, liquidation_threshold, liquidation_bonus, price_source) VALUES \
           (20, 3, 1, NULL, 1, 1, 1, NULL); \
         INSERT INTO aave_v3_user_collateral_configs (id, user_id, asset_id, enabled) VALUES (20, 20, 20, 1); \
         INSERT INTO aave_gho_tokens (id, token_id, v_token_id, v_gho_discount_rate_strategy, v_gho_discount_token) VALUES (20, 2, NULL, NULL, NULL);",
    )
    .unwrap();
}

/// Leave the checkpoint market divergent in every direction a restore must
/// overwrite: identity, asset values, a renamed contract, a removed and an added
/// position and collateral configuration, an extra asset, an extra GHO row, a
/// moved branch cursor, and the continuous evidence the codec must not touch.
fn diverge(conn: &Connection) {
    conn.execute_batch(&format!(
        "UPDATE aave_v3_markets SET name = 'Diverged Market', active = 0, last_update_block = 1400, \
             last_update_block_hash = '{h1400}', cursor_origin = 'forward', \
             continuous_eligibility = 'continuous_reset_required', continuous_observed_finalized = NULL, \
             continuous_observed_at_ms = NULL WHERE id = 1; \
         UPDATE aave_v3_continuous_cursor SET block_number = 1400, block_hash = '{h1400}' WHERE market_id = 1; \
         UPDATE aave_v3_assets SET liquidity_index = '9', borrow_rate = '9' WHERE id = 1; \
         UPDATE aave_v3_contracts SET name = 'Renamed' WHERE id = 1; \
         DELETE FROM aave_v3_collateral_positions WHERE id = 3; \
         DELETE FROM aave_v3_user_collateral_configs WHERE id = 2; \
         INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) VALUES (99, 2, 1, '999', '999'); \
         INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, v_token_id, v_token_revision, e_mode_category_id, price_source, last_update_block, liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES \
           (98, 1, 2, 2, 1, 2, 1, 1, NULL, NULL, '1', '1', '1', '1'); \
         INSERT INTO aave_gho_tokens (id, token_id, v_token_id, v_gho_discount_rate_strategy, v_gho_discount_token) VALUES (99, 5, NULL, NULL, NULL); \
         INSERT INTO aave_v3_continuous_checkpoints (market_id, block_number, block_hash, encoding_version, checkpoint_payload) VALUES \
           (1, 1400, '{h1400}', '{version}', '{{\"version\":\"diverged\"}}');",
        h1400 = rendered(hash(1400)),
        version = AAVE_MARKET_CHECKPOINT_VERSION,
    ))
    .unwrap();
}

fn dump_columns(
    conn: &Connection,
    table: CheckpointTable,
    columns: &[&str],
    predicate: &str,
) -> String {
    let projection = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let filter = if predicate.is_empty() {
        String::new()
    } else {
        format!(" WHERE {predicate}")
    };
    let mut statement = conn
        .prepare(&format!(
            "SELECT {projection} FROM \"{}\"{filter} ORDER BY \"id\" ASC",
            table.name()
        ))
        .unwrap();
    let mut rows = statement.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for (position, column) in columns.iter().enumerate() {
            if position > 0 {
                out.push('|');
            }
            encode_field(
                row.get_ref(position).unwrap(),
                table.name(),
                column,
                &mut out,
            )
            .unwrap();
        }
        out.push('\n');
    }
    out
}

/// Every column of every row of a covered table.
fn dump_table(conn: &Connection, table: CheckpointTable) -> String {
    let mut statement = conn
        .prepare(&format!(
            "SELECT * FROM \"{}\" ORDER BY \"id\" ASC",
            table.name()
        ))
        .unwrap();
    let columns: Vec<String> = statement.column_names().map(str::to_string).collect();
    let mut rows = statement.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for (position, column) in columns.iter().enumerate() {
            if position > 0 {
                out.push('|');
            }
            encode_field(
                row.get_ref(position).unwrap(),
                table.name(),
                column,
                &mut out,
            )
            .unwrap();
        }
        out.push('\n');
    }
    out
}

/// Every covered table, encoded through the digest serialization, so identical
/// bytes mean identical rows with `NULL` and empty `TEXT` distinct.
fn dump(conn: &Connection) -> String {
    let mut out = String::new();
    for table in CheckpointTable::ALL {
        out.push_str("-- ");
        out.push_str(table.name());
        out.push('\n');
        // Markets carries mutable cursor/eligibility columns the codec
        // deliberately does not restore (the same filter as
        // `MUTABLE_MARKET_COLUMNS` in `checkpoint.rs`), so only its declared
        // projection participates in the restore comparison.
        out.push_str(&match table {
            CheckpointTable::Markets => dump_columns(conn, table, table.columns(), ""),
            _ => dump_table(conn, table),
        });
    }
    out
}

/// The market row's mutable columns, as one encoded line.
fn market_state(conn: &Connection, market_id: i64) -> String {
    dump_columns(
        conn,
        CheckpointTable::Markets,
        &[
            "last_update_block",
            "last_update_block_hash",
            "cursor_origin",
            "continuous_eligibility",
            "continuous_observed_finalized",
            "continuous_observed_at_ms",
        ],
        &format!("id = {market_id}"),
    )
}

fn int_column(
    conn: &Connection,
    table: CheckpointTable,
    column: &str,
    predicate: &str,
) -> Vec<i64> {
    dump_columns(conn, table, &[column], predicate)
        .lines()
        .map(|line| line.parse::<i64>().unwrap())
        .collect()
}

fn gho_ids(conn: &Connection) -> Vec<i64> {
    int_column(conn, CheckpointTable::GhoTokens, "id", "")
}

/// The global registry's rows, which a checkpoint never carries.
fn registry_dump(conn: &Connection) -> String {
    let mut statement = conn
        .prepare("SELECT * FROM erc20_tokens ORDER BY id ASC")
        .unwrap();
    let columns: Vec<String> = statement.column_names().map(str::to_string).collect();
    let mut rows = statement.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for (position, column) in columns.iter().enumerate() {
            if position > 0 {
                out.push('|');
            }
            encode_field(
                row.get_ref(position).unwrap(),
                "erc20_tokens",
                column,
                &mut out,
            )
            .unwrap();
        }
        out.push('\n');
    }
    out
}

fn evidence_rows(conn: &Connection) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_checkpoints ORDER BY block_number ASC",
        )
        .unwrap();
    let mut rows = statement.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        out.push(row.get(0).unwrap());
    }
    out
}

fn foreign_key_violations(conn: &Connection) -> usize {
    let mut statement = conn.prepare("PRAGMA foreign_key_check").unwrap();
    let mut rows = statement.query([]).unwrap();
    let mut count = 0;
    while rows.next().unwrap().is_some() {
        count += 1;
    }
    count
}

fn document(record: &CheckpointRecord) -> JsonValue {
    serde_json::from_str(record.payload()).unwrap()
}

fn reencoded(document: &JsonValue) -> String {
    serde_json::to_string(document).unwrap()
}

fn tables(document: &JsonValue) -> &Vec<JsonValue> {
    document["tables"].as_array().unwrap()
}

fn table_entry(document: &JsonValue, table: CheckpointTable) -> &JsonValue {
    tables(document)
        .iter()
        .find(|entry| entry["table"].as_str() == Some(table.name()))
        .unwrap()
}

fn table_entry_mut(document: &mut JsonValue, table: CheckpointTable) -> &mut JsonValue {
    let name = table.name();
    document["tables"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["table"].as_str() == Some(name))
        .unwrap()
}

fn table_rows(document: &JsonValue, table: CheckpointTable) -> &Vec<JsonValue> {
    table_entry(document, table)["rows"].as_array().unwrap()
}

fn row_ids(document: &JsonValue, table: CheckpointTable) -> Vec<i64> {
    table_rows(document, table)
        .iter()
        .map(|row| row[0].as_i64().unwrap())
        .collect()
}

fn restore(conn: &Connection, snapshot: &MarketCheckpointSnapshot) {
    let transaction = conn.unchecked_transaction().unwrap();
    snapshot.restore_on(&transaction).unwrap();
    transaction.commit().unwrap();
}

fn refused(payload: &str) -> CheckpointError {
    MarketCheckpointSnapshot::decode(payload).expect_err("a refused payload decoded")
}

#[test]
fn capture_covers_every_digest_relation_deterministically() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    let first = capture(&conn, MARKET, HEIGHT);
    let second = capture(&conn, MARKET, HEIGHT);
    assert_eq!(
        first.payload(),
        second.payload(),
        "capturing the same market twice must write the same bytes"
    );

    let snapshot = MarketCheckpointSnapshot::decode(first.payload()).unwrap();
    assert_eq!(snapshot.market_id(), MARKET);
    assert_eq!(snapshot.chain_id(), CHAIN);
    assert_eq!(snapshot.anchor_height(), HEIGHT);
    assert_eq!(snapshot.anchor_hash(), hash(HEIGHT));

    let document = document(&first);
    assert_eq!(
        document["version"].as_str(),
        Some(AAVE_MARKET_CHECKPOINT_VERSION)
    );
    assert_eq!(document["market"]["id"].as_i64(), Some(MARKET));
    assert_eq!(document["market"]["chain_id"].as_i64(), Some(CHAIN));
    assert_eq!(document["anchor"]["block_number"].as_u64(), Some(HEIGHT));
    assert_eq!(
        document["anchor"]["block_hash"].as_str(),
        Some(rendered(hash(HEIGHT)).as_str())
    );

    let names: Vec<&str> = tables(&document)
        .iter()
        .map(|entry| entry["table"].as_str().unwrap())
        .collect();
    let expected: Vec<&str> = CheckpointTable::ALL
        .iter()
        .map(|table| table.name())
        .collect();
    assert_eq!(names, expected, "the payload names every covered relation");
    assert_eq!(
        expected,
        MARKET_DIGEST_TABLES.to_vec(),
        "the checkpoint covers exactly the digest relations"
    );

    for table in CheckpointTable::ALL {
        let entry = table_entry(&document, table);
        let columns: Vec<&str> = entry["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|column| column.as_str().unwrap())
            .collect();
        assert_eq!(columns, table.columns(), "{} columns", table.name());
        let ids = row_ids(&document, table);
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ids, sorted, "{} rows ascend by surrogate id", table.name());
    }

    assert_eq!(row_ids(&document, CheckpointTable::Markets), [MARKET]);
    assert_eq!(row_ids(&document, CheckpointTable::Assets), [1, 2]);
    assert_eq!(row_ids(&document, CheckpointTable::AssetConfigs), [1, 2]);
    assert_eq!(row_ids(&document, CheckpointTable::Contracts), [1, 2, 3]);
    assert_eq!(row_ids(&document, CheckpointTable::EmodeCategories), [1, 2]);
    assert_eq!(row_ids(&document, CheckpointTable::Users), [1, 2]);
    assert_eq!(
        row_ids(&document, CheckpointTable::CollateralPositions),
        [1, 2, 3]
    );
    assert_eq!(row_ids(&document, CheckpointTable::DebtPositions), [1, 2]);
    assert_eq!(
        row_ids(&document, CheckpointTable::UserCollateralConfigs),
        [1, 2]
    );
    assert_eq!(
        row_ids(&document, CheckpointTable::GhoTokens),
        [1, 2],
        "only the market's own GHO rows are captured"
    );
}

#[test]
fn capture_preserves_value_kinds_and_unicode_text() {
    let db = open();
    let conn = db.lock();
    seed(&conn);
    let record = capture(&conn, MARKET, HEIGHT);
    let document = document(&record);

    let contracts = table_rows(&document, CheckpointTable::Contracts);
    assert_eq!(
        contracts[1][2],
        json!(""),
        "empty TEXT stays distinct from NULL"
    );
    assert_eq!(contracts[1][4], json!(null), "a NULL revision stays NULL");
    assert_eq!(
        contracts[2][2],
        json!("PoolAddressesProvider · ünïcode"),
        "Unicode text round trips verbatim"
    );
    let assets = table_rows(&document, CheckpointTable::Assets);
    assert_eq!(
        assets[0][12],
        json!("987654321000000000000000000"),
        "an integer-text rate stays TEXT across the full width"
    );
    assert_eq!(assets[1][8], json!(null), "a NULL price source stays NULL");
    assert_eq!(
        assets[0][9],
        json!(1000),
        "assets.last_update_block is captured"
    );
    let emode = table_rows(&document, CheckpointTable::EmodeCategories);
    assert_eq!(emode[1][3], json!(null));
    assert_eq!(
        table_rows(&document, CheckpointTable::Markets)[0],
        json!([MARKET, CHAIN, "Aave Ethereum Market", 1])
    );
}

#[test]
fn capture_runs_on_a_query_only_handle() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let payload = {
        let (db, _state) = DegenbotDb::open_for_writes(&path).unwrap();
        let conn = db.lock();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        seed(&conn);
        capture(&conn, MARKET, HEIGHT).payload().to_string()
    };

    let (reader, _state) = DegenbotDb::open(&path).unwrap();
    let conn = reader.lock();
    assert_eq!(
        capture(&conn, MARKET, HEIGHT).payload(),
        payload,
        "capture is a read path: a query_only handle states the same bytes"
    );
}

#[test]
fn capture_requires_the_markets_exact_anchor() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    assert!(matches!(
        capture_market_checkpoint(&conn, &metadata(MARKET, HEIGHT + 1, hash(HEIGHT))),
        Err(CheckpointError::Anchor { .. })
    ));
    assert!(matches!(
        capture_market_checkpoint(&conn, &metadata(MARKET, HEIGHT, hash(HEIGHT + 1))),
        Err(CheckpointError::Anchor { .. })
    ));
    assert!(matches!(
        capture_market_checkpoint(&conn, &metadata(99, HEIGHT, hash(HEIGHT))),
        Err(CheckpointError::Anchor { .. })
    ));
    let foreign =
        CheckpointMetadata::new(MARKET, HEIGHT, hash(HEIGHT), "aave.market-checkpoint/v2").unwrap();
    assert!(matches!(
        capture_market_checkpoint(&conn, &foreign),
        Err(CheckpointError::Version { .. })
    ));
}

#[test]
fn capture_uses_a_forward_markets_numeric_mirror_as_its_anchor() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    conn.execute_batch("DELETE FROM aave_v3_continuous_cursor WHERE market_id = 2")
        .unwrap();
    let mirrored = capture(&conn, OTHER_MARKET, 500);
    assert_eq!(
        row_ids(&document(&mirrored), CheckpointTable::Markets),
        [OTHER_MARKET],
        "a forward market's numeric mirror is its anchor"
    );
}

#[test]
fn capture_refuses_a_numeric_mirror_that_is_null() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    conn.execute_batch(
        "DELETE FROM aave_v3_continuous_cursor WHERE market_id = 2; \
         UPDATE aave_v3_markets SET last_update_block = NULL, last_update_block_hash = NULL \
         WHERE id = 2",
    )
    .unwrap();
    assert!(matches!(
        capture_market_checkpoint(&conn, &metadata(OTHER_MARKET, 500, hash(500))),
        Err(CheckpointError::Anchor { .. })
    ));
}

#[test]
fn capture_accepts_an_empty_market_at_its_branch_block() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    assert!(capture_market_checkpoint(&conn, &metadata(EMPTY_MARKET, 700, hash(700))).is_ok());
}

/// The market's stored branch position.
fn branch(height: u64) -> BranchCursor {
    BranchCursor::new(MARKET, height, hash(height)).unwrap()
}

fn set_cursor(conn: &Connection, market: i64, height: u64) {
    conn.execute_batch(&format!(
        "UPDATE aave_v3_continuous_cursor SET block_number = {height}, block_hash = '{}' WHERE market_id = {market}",
        rendered(hash(height)),
    ))
    .unwrap();
}

fn set_market_mirror(conn: &Connection, market: i64, height: u64) {
    conn.execute_batch(&format!(
        "UPDATE aave_v3_markets SET last_update_block = {height}, last_update_block_hash = '{}' WHERE id = {market}",
        rendered(hash(height)),
    ))
    .unwrap();
}

/// Capture over `parent`, recording the checkpoint at the block above it.
fn capture_over(conn: &Connection, parent: u64) -> Result<CheckpointRecord, CheckpointError> {
    let terminal = parent + 1;
    capture_market_checkpoint_over(
        conn,
        &metadata(MARKET, terminal, hash(terminal)),
        branch(parent),
    )
}

#[test]
fn capture_over_reads_the_rows_behind_the_parent_anchor() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    let behind = capture(&conn, MARKET, HEIGHT);
    let ahead = capture_over(&conn, HEIGHT).expect("the stored anchor is the parent");

    assert_eq!(
        tables(&document(&ahead)),
        tables(&document(&behind)),
        "a capture over the stored anchor reads exactly the rows a capture at it reads"
    );
    let document = document(&ahead);
    assert_eq!(
        document["anchor"]["block_number"].as_u64(),
        Some(HEIGHT + 1),
        "the record anchors the block it records, not the parent its cursors still state"
    );
    assert_eq!(
        document["anchor"]["block_hash"].as_str(),
        Some(rendered(hash(HEIGHT + 1)).as_str())
    );
    assert_eq!(
        evidence_rows(&conn),
        Vec::<i64>::new(),
        "a capture writes no evidence of its own"
    );
}

#[test]
fn capture_over_proves_the_branch_half_of_the_parent_anchor() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    assert!(matches!(
        capture_over(&conn, HEIGHT + 1),
        Err(CheckpointError::Anchor { .. })
    ));
    let wrong_hash = BranchCursor::new(MARKET, HEIGHT, hash(HEIGHT + 1)).unwrap();
    assert!(matches!(
        capture_market_checkpoint_over(
            &conn,
            &metadata(MARKET, HEIGHT + 1, hash(HEIGHT + 1)),
            wrong_hash
        ),
        Err(CheckpointError::Anchor { .. })
    ));

    set_cursor(&conn, MARKET, HEIGHT + 5);
    assert!(
        matches!(
            capture_over(&conn, HEIGHT),
            Err(CheckpointError::Anchor { .. })
        ),
        "a branch row the mirror still agrees with is proved on its own"
    );

    conn.execute_batch(&format!(
        "DELETE FROM aave_v3_continuous_cursor WHERE market_id = {MARKET}"
    ))
    .unwrap();
    assert!(matches!(
        capture_over(&conn, HEIGHT),
        Err(CheckpointError::Anchor { .. })
    ));
}

#[test]
fn capture_over_proves_the_numeric_half_of_the_parent_anchor() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    set_market_mirror(&conn, MARKET, HEIGHT + 5);
    assert!(
        matches!(
            capture_over(&conn, HEIGHT),
            Err(CheckpointError::Anchor { .. })
        ),
        "a numeric mirror the branch no longer describes is proved on its own"
    );

    conn.execute_batch(&format!(
        "UPDATE aave_v3_markets SET last_update_block = NULL, last_update_block_hash = NULL          WHERE id = {MARKET}"
    ))
    .unwrap();
    assert!(matches!(
        capture_over(&conn, HEIGHT),
        Err(CheckpointError::Anchor { .. })
    ));
}

#[test]
fn capture_over_refuses_a_checkpoint_of_another_market() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    assert!(matches!(
        capture_market_checkpoint_over(
            &conn,
            &metadata(OTHER_MARKET, HEIGHT + 1, hash(HEIGHT + 1)),
            branch(HEIGHT)
        ),
        Err(CheckpointError::Anchor { .. })
    ));
    let foreign = CheckpointMetadata::new(
        MARKET,
        HEIGHT + 1,
        hash(HEIGHT + 1),
        "aave.market-checkpoint/v2",
    )
    .unwrap();
    assert!(matches!(
        capture_market_checkpoint_over(&conn, &foreign, branch(HEIGHT)),
        Err(CheckpointError::Version { .. })
    ));
}

#[test]
fn capture_refuses_a_relation_whose_declared_columns_drifted() {
    let db = open();
    let conn = db.lock();
    seed(&conn);
    conn.execute_batch("ALTER TABLE aave_v3_assets ADD COLUMN archived_at INTEGER")
        .unwrap();
    assert!(matches!(
        capture_market_checkpoint(&conn, &metadata(MARKET, HEIGHT, hash(HEIGHT))),
        Err(CheckpointError::Columns { table, .. }) if table == "aave_v3_assets"
    ));
}

#[test]
fn restore_round_trips_every_covered_row_exactly() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    let original = dump(&conn);
    let record = capture(&conn, MARKET, HEIGHT);
    diverge(&conn);
    let diverged_state = market_state(&conn, MARKET);
    assert_ne!(dump(&conn), original, "the fixture must actually diverge");

    let snapshot = MarketCheckpointSnapshot::decode(record.payload()).unwrap();
    restore(&conn, &snapshot);

    assert_eq!(
        dump(&conn),
        original,
        "every covered row is restored exactly"
    );
    assert_eq!(foreign_key_violations(&conn), 0, "the restore is FK-safe");
    assert_eq!(
        int_column(&conn, CheckpointTable::Assets, "id", "market_id = 1"),
        [1, 2],
        "the checkpoint market's own reserves are restored with their surrogate ids"
    );
    assert_eq!(
        int_column(
            &conn,
            CheckpointTable::CollateralPositions,
            "id",
            "user_id IN (SELECT id FROM aave_v3_users WHERE market_id = 1)"
        ),
        [1, 2, 3]
    );
    assert_eq!(
        market_state(&conn, MARKET),
        diverged_state,
        "the cursor, origin, and eligibility columns keep their current values"
    );
    assert_eq!(
        evidence_rows(&conn),
        [1400],
        "the continuous evidence tables are neither captured nor restored"
    );
}

#[test]
fn restore_removes_current_market_gho_rows_and_keeps_unrelated_ones() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    let record = capture(&conn, MARKET, HEIGHT);
    let snapshot = MarketCheckpointSnapshot::decode(record.payload()).unwrap();
    assert_eq!(
        row_ids(&document(&record), CheckpointTable::GhoTokens),
        [1, 2]
    );
    let registry = registry_dump(&conn);

    diverge(&conn);
    assert_eq!(gho_ids(&conn), [1, 2, 10, 11, 12, 99]);

    restore(&conn, &snapshot);

    assert_eq!(
        gho_ids(&conn),
        [1, 2, 10, 11, 12],
        "the market's current GHO row is removed; unrelated and shared rows survive"
    );
    assert_eq!(
        registry_dump(&conn),
        registry,
        "the global registry is neither captured nor restored"
    );
}

#[test]
fn restore_replaces_only_the_checkpoint_markets_children() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    let record = capture(&conn, MARKET, HEIGHT);
    let snapshot = MarketCheckpointSnapshot::decode(record.payload()).unwrap();
    let unrelated = unrelated_rows(&conn);

    diverge(&conn);
    restore(&conn, &snapshot);

    assert_eq!(unrelated_rows(&conn), unrelated);
}

/// Every row the checkpoint market does not own: the other markets' children and
/// the GHO rows they share with it.
fn unrelated_rows(conn: &Connection) -> String {
    let not_market = format!("id <> {MARKET}");
    let other_market = format!("market_id <> {MARKET}");
    let other_assets =
        format!("asset_id IN (SELECT id FROM aave_v3_assets WHERE market_id <> {MARKET})");
    let other_users =
        format!("user_id IN (SELECT id FROM aave_v3_users WHERE market_id <> {MARKET})");
    let mut out = String::new();
    out.push_str(&dump_columns(
        conn,
        CheckpointTable::Markets,
        CheckpointTable::Markets.columns(),
        &not_market,
    ));
    out.push_str(&dump_columns(
        conn,
        CheckpointTable::Assets,
        CheckpointTable::Assets.columns(),
        &other_market,
    ));
    out.push_str(&dump_columns(
        conn,
        CheckpointTable::AssetConfigs,
        CheckpointTable::AssetConfigs.columns(),
        &other_assets,
    ));
    out.push_str(&dump_columns(
        conn,
        CheckpointTable::Contracts,
        CheckpointTable::Contracts.columns(),
        &other_market,
    ));
    out.push_str(&dump_columns(
        conn,
        CheckpointTable::EmodeCategories,
        CheckpointTable::EmodeCategories.columns(),
        &other_market,
    ));
    out.push_str(&dump_columns(
        conn,
        CheckpointTable::Users,
        CheckpointTable::Users.columns(),
        &other_market,
    ));
    for table in [
        CheckpointTable::CollateralPositions,
        CheckpointTable::DebtPositions,
        CheckpointTable::UserCollateralConfigs,
    ] {
        out.push_str(&dump_columns(conn, table, table.columns(), &other_users));
    }
    // GHO rows 10..=12 belong to the other markets in this fixture.
    out.push_str(&dump_columns(
        conn,
        CheckpointTable::GhoTokens,
        CheckpointTable::GhoTokens.columns(),
        "id >= 10",
    ));
    out.push_str(&registry_dump(conn));
    out
}

#[test]
fn empty_market_snapshot_round_trips() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    let original = dump(&conn);
    let record = capture(&conn, EMPTY_MARKET, 700);
    let document = document(&record);
    assert_eq!(row_ids(&document, CheckpointTable::Markets), [EMPTY_MARKET]);
    for table in CheckpointTable::ALL {
        if table != CheckpointTable::Markets {
            assert!(
                row_ids(&document, table).is_empty(),
                "{} is empty",
                table.name()
            );
        }
    }

    seed_empty_market_children(&conn);
    assert_ne!(dump(&conn), original);

    let snapshot = MarketCheckpointSnapshot::decode(record.payload()).unwrap();
    restore(&conn, &snapshot);

    assert_eq!(dump(&conn), original, "an empty market restores to empty");
}

#[test]
fn restore_rolls_back_after_an_injected_write_failure() {
    let db = open();
    let conn = db.lock();
    seed(&conn);

    let record = capture(&conn, MARKET, HEIGHT);
    let snapshot = MarketCheckpointSnapshot::decode(record.payload()).unwrap();
    diverge(&conn);
    let diverged = dump(&conn);
    let diverged_state = market_state(&conn, MARKET);

    conn.execute_batch(
        "CREATE TRIGGER refuse_debt_insert BEFORE INSERT ON aave_v3_debt_positions \
         BEGIN SELECT RAISE(ABORT, 'injected restore failure'); END;",
    )
    .unwrap();

    let transaction = conn.unchecked_transaction().unwrap();
    let refused_restore = snapshot.restore_on(&transaction);
    assert!(
        matches!(refused_restore, Err(CheckpointError::Sqlite(_))),
        "{refused_restore:?}"
    );
    drop(transaction);

    assert_eq!(
        dump(&conn),
        diverged,
        "a failed restore leaves every row as it was"
    );
    assert_eq!(market_state(&conn, MARKET), diverged_state);
    assert_eq!(foreign_key_violations(&conn), 0);
}

#[test]
fn restore_requires_the_checkpoint_markets_row() {
    let db = open();
    let conn = db.lock();
    seed(&conn);
    let record = capture(&conn, MARKET, HEIGHT);
    let snapshot = MarketCheckpointSnapshot::decode(record.payload()).unwrap();

    let other = open();
    let other_conn = other.lock();
    other_conn
        .execute_batch(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active) \
             VALUES (2, 1, 'Aave Unrelated Market', 1);",
        )
        .unwrap();
    let before = dump(&other_conn);

    let transaction = other_conn.unchecked_transaction().unwrap();
    let refused_restore = snapshot.restore_on(&transaction);
    assert!(
        matches!(refused_restore, Err(CheckpointError::Anchor { .. })),
        "{refused_restore:?}"
    );
    drop(transaction);

    assert_eq!(
        dump(&other_conn),
        before,
        "a refused restore writes nothing"
    );
    assert_eq!(foreign_key_violations(&other_conn), 0);
}

#[test]
fn decode_refuses_a_payload_outside_the_codec() {
    let db = open();
    let conn = db.lock();
    seed(&conn);
    let record = capture(&conn, MARKET, HEIGHT);
    let document = document(&record);

    let mut foreign_version = document.clone();
    foreign_version["version"] = json!("aave.market-checkpoint/v2");
    assert!(matches!(
        refused(&reencoded(&foreign_version)),
        CheckpointError::Version { .. }
    ));

    assert!(matches!(
        refused("not a checkpoint"),
        CheckpointError::Malformed { .. }
    ));

    let mut unknown_key = document.clone();
    unknown_key["extra"] = json!(1);
    assert!(matches!(
        refused(&reencoded(&unknown_key)),
        CheckpointError::Malformed { .. }
    ));

    let mut missing_table = document.clone();
    missing_table["tables"].as_array_mut().unwrap().pop();
    assert!(matches!(
        refused(&reencoded(&missing_table)),
        CheckpointError::Incomplete { .. }
    ));

    let mut unknown_table = document.clone();
    table_entry_mut(&mut unknown_table, CheckpointTable::GhoTokens)["table"] =
        json!("aave_v3_pool_cursors");
    assert!(matches!(
        refused(&reencoded(&unknown_table)),
        CheckpointError::UnknownTable { .. }
    ));

    let mut duplicate_table = document.clone();
    let first_table = table_entry(&duplicate_table, CheckpointTable::GhoTokens).clone();
    duplicate_table["tables"]
        .as_array_mut()
        .unwrap()
        .push(first_table);
    assert!(matches!(
        refused(&reencoded(&duplicate_table)),
        CheckpointError::DuplicateTable { .. }
    ));

    let mut foreign_column = document.clone();
    table_entry_mut(&mut foreign_column, CheckpointTable::Assets)["columns"][1] = json!("pool_id");
    assert!(matches!(
        refused(&reencoded(&foreign_column)),
        CheckpointError::Columns { table, .. } if table == "aave_v3_assets"
    ));

    let mut short_row = document.clone();
    table_entry_mut(&mut short_row, CheckpointTable::Assets)["rows"][0]
        .as_array_mut()
        .unwrap()
        .pop();
    assert!(matches!(
        refused(&reencoded(&short_row)),
        CheckpointError::Value { .. }
    ));

    let mut real_cell = document.clone();
    table_entry_mut(&mut real_cell, CheckpointTable::Assets)["rows"][0][1] = json!(1.5);
    assert!(matches!(
        refused(&reencoded(&real_cell)),
        CheckpointError::Value { .. }
    ));

    let mut boolean_cell = document.clone();
    table_entry_mut(&mut boolean_cell, CheckpointTable::Assets)["rows"][0][1] = json!(true);
    assert!(matches!(
        refused(&reencoded(&boolean_cell)),
        CheckpointError::Value { .. }
    ));

    let mut duplicate_row = document.clone();
    let first_row = table_entry(&duplicate_row, CheckpointTable::Assets)["rows"][0].clone();
    table_entry_mut(&mut duplicate_row, CheckpointTable::Assets)["rows"]
        .as_array_mut()
        .unwrap()
        .push(first_row);
    assert!(matches!(
        refused(&reencoded(&duplicate_row)),
        CheckpointError::DuplicateRow { table, id } if table == "aave_v3_assets" && id == 1
    ));

    let mut malformed_anchor = document.clone();
    malformed_anchor["anchor"]["block_hash"] = json!("0x00");
    assert!(matches!(
        refused(&reencoded(&malformed_anchor)),
        CheckpointError::Malformed { .. }
    ));
}

#[test]
fn decode_refuses_rows_outside_the_checkpoint_markets_scope() {
    let db = open();
    let conn = db.lock();
    seed(&conn);
    let record = capture(&conn, MARKET, HEIGHT);
    let document = document(&record);

    let mut foreign_asset = document.clone();
    table_entry_mut(&mut foreign_asset, CheckpointTable::Assets)["rows"][0][1] =
        json!(OTHER_MARKET);
    assert!(matches!(
        refused(&reencoded(&foreign_asset)),
        CheckpointError::Scope { .. }
    ));

    let mut foreign_market_row = document.clone();
    table_entry_mut(&mut foreign_market_row, CheckpointTable::Markets)["rows"][0][0] =
        json!(OTHER_MARKET);
    assert!(matches!(
        refused(&reencoded(&foreign_market_row)),
        CheckpointError::Scope { .. }
    ));

    let mut two_market_rows = document.clone();
    let mut other_row = table_entry(&two_market_rows, CheckpointTable::Markets)["rows"][0].clone();
    other_row[0] = json!(OTHER_MARKET);
    table_entry_mut(&mut two_market_rows, CheckpointTable::Markets)["rows"]
        .as_array_mut()
        .unwrap()
        .push(other_row);
    assert!(matches!(
        refused(&reencoded(&two_market_rows)),
        CheckpointError::Malformed { .. }
    ));

    let mut dangling_user = document.clone();
    table_entry_mut(&mut dangling_user, CheckpointTable::CollateralPositions)["rows"][0][1] =
        json!(999);
    assert!(matches!(
        refused(&reencoded(&dangling_user)),
        CheckpointError::Scope { .. }
    ));

    let mut dangling_asset = document.clone();
    table_entry_mut(&mut dangling_asset, CheckpointTable::AssetConfigs)["rows"][0][1] = json!(999);
    assert!(matches!(
        refused(&reencoded(&dangling_asset)),
        CheckpointError::Scope { .. }
    ));

    let mut dangling_category = document.clone();
    table_entry_mut(&mut dangling_category, CheckpointTable::Assets)["rows"][0][7] = json!(999);
    assert!(matches!(
        refused(&reencoded(&dangling_category)),
        CheckpointError::Scope { .. }
    ));
}

#[test]
fn decode_refuses_gho_and_asset_config_rows_outside_the_markets_scope() {
    let db = open();
    let conn = db.lock();
    seed(&conn);
    let record = capture(&conn, MARKET, HEIGHT);
    let document = document(&record);
    assert!(
        MarketCheckpointSnapshot::decode(&reencoded(&document)).is_ok(),
        "the captured payload is inside its own scope"
    );

    let mut unrelated_gho = document.clone();
    table_entry_mut(&mut unrelated_gho, CheckpointTable::GhoTokens)["rows"][0] =
        json!([1, 7, null, null, null]);
    assert!(
        matches!(
            refused(&reencoded(&unrelated_gho)),
            CheckpointError::Scope { .. }
        ),
        "a GHO row no checkpoint asset token relates to must be refused before any restore"
    );

    let mut variable_only = document.clone();
    table_entry_mut(&mut variable_only, CheckpointTable::GhoTokens)["rows"][0] =
        json!([1, 999, 6, null, null]);
    assert!(
        MarketCheckpointSnapshot::decode(&reencoded(&variable_only)).is_ok(),
        "a GHO row related through its variable-debt token alone is inside the scope"
    );

    let mut dangling_config_category = document.clone();
    table_entry_mut(&mut dangling_config_category, CheckpointTable::AssetConfigs)["rows"][0][5] =
        json!(999);
    assert!(
        matches!(
            refused(&reencoded(&dangling_config_category)),
            CheckpointError::Scope { .. }
        ),
        "an asset configuration naming an uncarried e-mode category must be refused"
    );

    let mut carried_config_category = document.clone();
    table_entry_mut(&mut carried_config_category, CheckpointTable::AssetConfigs)["rows"][0][5] =
        json!(2);
    assert!(
        MarketCheckpointSnapshot::decode(&reencoded(&carried_config_category)).is_ok(),
        "an asset configuration naming a carried e-mode category stays inside the scope"
    );
}
