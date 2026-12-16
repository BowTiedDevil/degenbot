//! Red-first acceptance for the cursor migration evidence evaluator (plan §8.1
//! steps 3-4, ADR-111 D3/D4/D7) against real temporary v9 SQLite databases: every
//! Aave branch, the pool markers, the asset-stamp invariant, mixed markets, and the
//! no-write proof.

#![expect(clippy::unwrap_used)]

mod cutover;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::{
    evaluate_cursor_migration, AaveCursorEvidence, AaveMarketCursorUpdate, CursorMigrationPlan,
    PoolCursorEvidence, UnknownReason, RETIRED_PROJECTION_TABLES,
};
use crate::sync::{ContinuousEligibility, ContinuousObservation, CursorOrigin};

const CHAIN: i64 = 1;

fn hash_at(branch: u64, number: u64) -> B256 {
    B256::from(U256::from(number | (branch << 40)).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

/// A file built from the frozen released baseline rather than the mutable v24
/// head: the historical v10/v11 cursor steps run on the released shape whose
/// `exchanges` still carries `last_update_block`. The head stamp lets the
/// no-write probes assert the step never rewrites the stamp.
fn frozen_baseline_connection(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(crate::migrations::V1_BASELINE_DDL)
        .unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE {table} (schema_version INTEGER NOT NULL); \
         INSERT INTO {table} (schema_version) VALUES ({version});",
        table = crate::schema::SCHEMA_VERSION_TABLE,
        version = crate::schema::RUST_SCHEMA_VERSION,
    ))
    .unwrap();
    conn
}

fn database(dir: &Path) -> Connection {
    let path: PathBuf = dir.join("degenbot.db");
    let conn = frozen_baseline_connection(&path);
    crate::migrations::install_legacy_projection_schema(&conn).unwrap();
    // The evaluator classifies whatever the file holds, and the malformed,
    // missing, and contradicting arms exist precisely for rows the live writer's
    // referential integrity would have refused: the fixture states them directly.
    conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    conn
}

fn market(conn: &Connection, id: i64, chain_id: i64, numeric: Option<i64>) {
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (?1, ?2, 'market', 1, ?3)",
        params![id, chain_id, numeric],
    )
    .unwrap();
}

fn anchor(conn: &Connection, chain_id: i64, number: i64, block_hash: B256, parent_hash: B256) {
    conn.execute(
        "INSERT INTO aave_v3_block_anchors (chain_id, block_number, block_hash, parent_hash) \
         VALUES (?1, ?2, ?3, ?4)",
        params![
            chain_id,
            number,
            rendered(block_hash),
            rendered(parent_hash)
        ],
    )
    .unwrap();
}

fn linked_chain(conn: &Connection, branch: u64, first: u64, last: u64) {
    for number in first..=last {
        anchor(
            conn,
            CHAIN,
            i64::try_from(number).unwrap(),
            hash_at(branch, number),
            hash_at(branch, number - 1),
        );
    }
}

fn cursor_row(
    conn: &Connection,
    market_id: i64,
    chain_id: i64,
    number: i64,
    block_hash: &str,
    parent_hash: &str,
    range_end: i64,
) {
    conn.execute(
        "INSERT INTO aave_v3_projection_cursors (market_id, chain_id, block_number, block_hash, \
         parent_hash, tx_hash, tx_index, log_index, journal_sequence, range_end_block) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 1, ?7)",
        params![
            market_id,
            chain_id,
            number,
            block_hash,
            parent_hash,
            rendered(hash_at(0xfeed, number.unsigned_abs())),
            range_end
        ],
    )
    .unwrap();
}

fn exact_cursor(conn: &Connection, market_id: i64, branch: u64, number: u64, range_end: i64) {
    cursor_row(
        conn,
        market_id,
        CHAIN,
        i64::try_from(number).unwrap(),
        &rendered(hash_at(branch, number)),
        &rendered(hash_at(branch, number - 1)),
        range_end,
    );
}

fn asset(conn: &Connection, id: i64, market_id: i64, stamp: Option<i64>) {
    conn.execute(
        "INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, \
         a_token_revision, v_token_id, v_token_revision, last_update_block, liquidity_index, \
         liquidity_rate, borrow_index, borrow_rate) \
         VALUES (?1, ?2, ?1, ?1, 0, ?1, 0, ?3, '0', '0', '0', '0')",
        params![id, market_id, stamp],
    )
    .unwrap();
}

fn exchange(conn: &Connection, id: i64, marker: Option<i64>) {
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
         VALUES (?1, ?2, 'dex', 1, ?3, '0x0000000000000000000000000000000000000001')",
        params![id, CHAIN, marker],
    )
    .unwrap();
}

fn evaluate(conn: &Connection) -> CursorMigrationPlan {
    evaluate_cursor_migration(conn).unwrap()
}

fn assert_forward(update: &AaveMarketCursorUpdate, height: u64, terminal_hash: B256) {
    assert_eq!(
        update.evidence,
        AaveCursorEvidence::Forward {
            height,
            terminal_hash
        }
    );
    assert_eq!(
        update.last_update_block,
        Some(i64::try_from(height).unwrap())
    );
    assert_eq!(update.last_update_block_hash, Some(terminal_hash));
    assert_eq!(update.origin(), CursorOrigin::Forward);
    assert_eq!(update.observation, ContinuousObservation::default());
    assert_eq!(
        update.observation.eligibility,
        ContinuousEligibility::NotEvaluated
    );
}

fn assert_unknown(update: &AaveMarketCursorUpdate, reason: UnknownReason, retained: Option<i64>) {
    assert_eq!(update.evidence, AaveCursorEvidence::Unknown(reason));
    assert_eq!(update.last_update_block, retained);
    assert_eq!(update.last_update_block_hash, None);
    assert_eq!(update.origin(), CursorOrigin::Unknown);
    assert_eq!(update.observation, ContinuousObservation::default());
}

fn assert_cold_boot(update: &AaveMarketCursorUpdate) {
    assert_eq!(update.evidence, AaveCursorEvidence::ColdBoot);
    assert_eq!(update.last_update_block, None);
    assert_eq!(update.last_update_block_hash, None);
    assert_eq!(update.origin(), CursorOrigin::ColdBoot);
    assert_eq!(update.observation, ContinuousObservation::default());
}

fn snapshot(conn: &Connection) -> String {
    let mut tables = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let names: Vec<String> = tables
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut contents = String::new();
    for name in names {
        contents.push_str(&name);
        contents.push('\n');
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
        let columns = statement.column_count();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for column in 0..columns {
                let value: rusqlite::types::Value = row.get(column).unwrap();
                write!(contents, "{value:?},").unwrap();
            }
            contents.push('\n');
        }
    }
    contents
}

fn schema_stamp(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT schema_version FROM _degenbot_db_schema_version",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn a_linked_range_end_keeps_the_range_end_past_the_markets_last_event() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_eq!(plan.markets.len(), 1);
    assert_forward(&plan.markets[0], 130, hash_at(1, 130));
}

#[test]
fn a_range_end_at_the_event_position_is_forward() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 130, 130);
    let plan = evaluate(&conn);
    assert_forward(&plan.markets[0], 130, hash_at(1, 130));
}

#[test]
fn an_unprovable_range_end_rewinds_to_the_exact_event_position() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 100);
    linked_chain(&conn, 1, 120, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_forward(&plan.markets[0], 100, hash_at(1, 100));
}

#[test]
fn an_ambiguous_range_end_anchor_rewinds_to_the_exact_event_position() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    anchor(&conn, CHAIN, 130, hash_at(2, 130), hash_at(2, 129));
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_forward(&plan.markets[0], 100, hash_at(1, 100));
}

#[test]
fn a_range_end_anchored_on_another_chain_rewinds_to_the_exact_event_position() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    anchor(&conn, 5, 130, hash_at(1, 130), hash_at(1, 129));
    anchor(&conn, CHAIN, 100, hash_at(1, 100), hash_at(1, 99));
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_forward(&plan.markets[0], 100, hash_at(1, 100));
}

#[test]
fn a_diverging_range_end_branch_rewinds_to_the_exact_event_position() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 2, 100, 130);
    anchor(&conn, CHAIN, 100, hash_at(1, 100), hash_at(1, 99));
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_forward(&plan.markets[0], 100, hash_at(1, 100));
}

#[test]
fn a_cross_branch_parent_link_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(100));
    anchor(&conn, CHAIN, 100, hash_at(1, 100), hash_at(2, 99));
    anchor(&conn, CHAIN, 97, hash_at(2, 99), hash_at(2, 96));
    cursor_row(
        &conn,
        1,
        CHAIN,
        100,
        &rendered(hash_at(1, 100)),
        &rendered(hash_at(2, 99)),
        100,
    );
    let plan = evaluate(&conn);
    assert_unknown(&plan.markets[0], UnknownReason::CrossBranchLink, Some(100));
}

#[test]
fn a_missing_exact_anchor_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_unknown(
        &plan.markets[0],
        UnknownReason::MissingExactAnchor,
        Some(130),
    );
}

#[test]
fn a_contradicting_exact_anchor_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    anchor(&conn, CHAIN, 100, hash_at(1, 100), hash_at(3, 99));
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_unknown(
        &plan.markets[0],
        UnknownReason::ContradictingExactAnchor,
        Some(130),
    );
}

#[test]
fn a_numeric_claim_without_an_exact_cursor_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(120));
    let plan = evaluate(&conn);
    assert_unknown(
        &plan.markets[0],
        UnknownReason::MissingExactCursor,
        Some(120),
    );
}

#[test]
fn an_empty_market_cold_boots_without_normalizing_its_asset_stamps() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, None);
    asset(&conn, 1, 1, Some(500));
    let plan = evaluate(&conn);
    assert_cold_boot(&plan.markets[0]);
}

#[test]
fn malformed_identities_are_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(50));
    cursor_row(
        &conn,
        1,
        CHAIN,
        100,
        "0x1234",
        &rendered(hash_at(1, 99)),
        130,
    );
    market(&conn, 2, CHAIN, Some(60));
    cursor_row(
        &conn,
        2,
        CHAIN,
        100,
        &rendered(B256::ZERO),
        &rendered(hash_at(1, 99)),
        130,
    );
    market(&conn, 3, CHAIN, Some(70));
    cursor_row(
        &conn,
        3,
        5,
        100,
        &rendered(hash_at(1, 100)),
        &rendered(hash_at(1, 99)),
        130,
    );
    market(&conn, 4, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 4, 1, 100, 130);
    asset(&conn, 1, 4, Some(-1));
    let plan = evaluate(&conn);
    assert_eq!(plan.markets.len(), 4);
    assert_unknown(&plan.markets[0], UnknownReason::MalformedIdentity, Some(50));
    assert_unknown(&plan.markets[1], UnknownReason::MalformedIdentity, Some(60));
    assert_unknown(&plan.markets[2], UnknownReason::MalformedIdentity, Some(70));
    assert_unknown(
        &plan.markets[3],
        UnknownReason::MalformedIdentity,
        Some(130),
    );
}

#[test]
fn a_range_end_below_the_event_position_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    // The v9 CHECK forbids a range end below its event position; the arm exists
    // for a file whose constraints were bypassed, so the fixture bypasses them.
    conn.execute_batch("PRAGMA ignore_check_constraints=ON")
        .unwrap();
    market(&conn, 1, CHAIN, Some(200));
    linked_chain(&conn, 1, 95, 200);
    exact_cursor(&conn, 1, 1, 200, 130);
    let plan = evaluate(&conn);
    assert_unknown(
        &plan.markets[0],
        UnknownReason::RangeEndBelowEventPosition,
        Some(200),
    );
}

#[test]
fn asset_stamps_at_or_below_the_new_cursor_are_forward() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    asset(&conn, 1, 1, Some(130));
    asset(&conn, 2, 1, Some(100));
    asset(&conn, 3, 1, None);
    let plan = evaluate(&conn);
    assert_forward(&plan.markets[0], 130, hash_at(1, 130));
}

#[test]
fn an_asset_stamp_above_the_new_cursor_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    asset(&conn, 1, 1, Some(131));
    let plan = evaluate(&conn);
    assert_unknown(
        &plan.markets[0],
        UnknownReason::AssetStampAboveCursor,
        Some(130),
    );
}

#[test]
fn a_chain_zero_cursor_identity_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, 0, Some(130));
    cursor_row(
        &conn,
        1,
        0,
        100,
        &rendered(hash_at(1, 100)),
        &rendered(hash_at(1, 99)),
        130,
    );
    let plan = evaluate(&conn);
    assert_unknown(
        &plan.markets[0],
        UnknownReason::MalformedIdentity,
        Some(130),
    );
}

#[test]
fn the_matching_numeric_claim_is_forward_on_the_rewind_branch() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 100);
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_forward(&plan.markets[0], 100, hash_at(1, 100));
}

#[test]
fn a_mismatched_numeric_claim_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(120));
    exact_cursor(&conn, 1, 1, 100, 130);
    market(&conn, 2, CHAIN, Some(999));
    exact_cursor(&conn, 2, 1, 100, 130);
    linked_chain(&conn, 1, 95, 130);
    let plan = evaluate(&conn);
    assert_eq!(plan.markets.len(), 2);
    assert_unknown(
        &plan.markets[0],
        UnknownReason::NumericCursorMismatch,
        Some(120),
    );
    assert_unknown(
        &plan.markets[1],
        UnknownReason::NumericCursorMismatch,
        Some(999),
    );
}

#[test]
fn a_null_numeric_claim_beside_an_exact_cursor_is_unknown() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, None);
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    let plan = evaluate(&conn);
    assert_unknown(&plan.markets[0], UnknownReason::NumericCursorMismatch, None);
}

#[test]
fn multiple_markets_classify_independently() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    market(&conn, 2, CHAIN, Some(300));
    exact_cursor(&conn, 2, 1, 100, 300);
    market(&conn, 3, CHAIN, Some(900));
    market(&conn, 4, CHAIN, None);
    market(&conn, 5, CHAIN, Some(130));
    exact_cursor(&conn, 5, 1, 130, 130);
    asset(&conn, 1, 5, Some(131));
    let plan = evaluate(&conn);
    assert_eq!(
        plan.markets
            .iter()
            .map(|update| update.market_id)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert_forward(&plan.markets[0], 130, hash_at(1, 130));
    assert_forward(&plan.markets[1], 100, hash_at(1, 100));
    assert_unknown(
        &plan.markets[2],
        UnknownReason::MissingExactCursor,
        Some(900),
    );
    assert_cold_boot(&plan.markets[3]);
    assert_unknown(
        &plan.markets[4],
        UnknownReason::AssetStampAboveCursor,
        Some(130),
    );
}

#[test]
fn pool_markers_classify_by_presence() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    exchange(&conn, 1, None);
    exchange(&conn, 2, Some(500));
    exchange(&conn, 3, Some(-1));
    let plan = evaluate(&conn);
    assert_eq!(plan.markets, []);
    assert_eq!(plan.pools.len(), 3);
    assert_eq!(plan.pools[0].evidence, PoolCursorEvidence::ColdBoot);
    assert_eq!(plan.pools[0].last_update_block, None);
    assert_eq!(plan.pools[0].origin(), CursorOrigin::ColdBoot);
    assert_eq!(plan.pools[1].evidence, PoolCursorEvidence::Forward);
    assert_eq!(plan.pools[1].last_update_block, Some(500));
    assert_eq!(plan.pools[1].origin(), CursorOrigin::Forward);
    assert_eq!(plan.pools[2].evidence, PoolCursorEvidence::Forward);
    assert_eq!(plan.pools[2].last_update_block, Some(-1));
    assert_eq!(plan.pools[2].origin(), CursorOrigin::Forward);
}

#[test]
fn evaluation_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    market(&conn, 1, CHAIN, Some(130));
    linked_chain(&conn, 1, 95, 130);
    exact_cursor(&conn, 1, 1, 100, 130);
    market(&conn, 2, CHAIN, Some(300));
    exact_cursor(&conn, 2, 1, 100, 300);
    asset(&conn, 1, 1, Some(120));
    exchange(&conn, 1, None);
    exchange(&conn, 2, Some(500));
    let before = snapshot(&conn);
    let plan = evaluate(&conn);
    let readonly = Connection::open(dir.path().join("degenbot.db")).unwrap();
    readonly.execute_batch("PRAGMA query_only=on").unwrap();
    assert_eq!(evaluate(&readonly), plan);
    assert_eq!(snapshot(&conn), before);
    assert_eq!(
        schema_stamp(&conn),
        i64::from(crate::schema::RUST_SCHEMA_VERSION)
    );
    assert_eq!(schema_stamp(&readonly), schema_stamp(&conn));
}

#[test]
fn the_retire_list_targets_the_fifteen_present_projection_tables() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    assert_eq!(RETIRED_PROJECTION_TABLES.len(), 15);
    let mut unique: Vec<&str> = RETIRED_PROJECTION_TABLES.to_vec();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), 15);
    for name in RETIRED_PROJECTION_TABLES {
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                params![name],
                |row| row.get(0),
            )
            .unwrap();
        assert!(present, "{name} is not part of the v9 schema");
    }
    for preserved in [
        "updater_run_registry",
        "aave_v3_markets",
        "aave_v3_assets",
        "aave_v3_users",
        "aave_v3_collateral_positions",
        "exchanges",
    ] {
        assert!(!RETIRED_PROJECTION_TABLES.contains(&preserved));
    }
}

/// One projection-cursor row with an explicit transaction/log identity, on an
/// otherwise complete branch: the block identity and numeric claim are valid, so
/// the transaction and log coordinates are the fixture's only variable.
fn exact_cursor_with_identity(
    conn: &Connection,
    market_id: i64,
    number: i64,
    tx_hash: &str,
    tx_index: i64,
    log_index: i64,
    range_end: i64,
) {
    conn.execute(
        "INSERT INTO aave_v3_projection_cursors (market_id, chain_id, block_number, block_hash, \
         parent_hash, tx_hash, tx_index, log_index, journal_sequence, range_end_block) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9)",
        params![
            market_id,
            CHAIN,
            number,
            rendered(hash_at(1, number.unsigned_abs())),
            rendered(hash_at(1, number.unsigned_abs() - 1)),
            tx_hash,
            tx_index,
            log_index,
            range_end
        ],
    )
    .unwrap();
}

#[test]
fn a_malformed_transaction_or_log_identity_is_unknown_evidence() {
    let dir = TempDir::new().unwrap();
    let conn = database(dir.path());
    // The block evidence is complete and provable for every market: the stored
    // parent chain reaches the exact cursor's anchor and the numeric claim names
    // that anchor's range end. Only the transaction/log identity is defective, so
    // a classification that accepted the row on its block fields would answer
    // Forward — the retired reader decoded the whole position and answered
    // MalformedIdentity. The v9 CHECK forbids a negative transaction or log index,
    // so the fixture bypasses the constraints the arm exists for.
    conn.execute_batch("PRAGMA ignore_check_constraints=ON")
        .unwrap();
    linked_chain(&conn, 1, 95, 130);
    let valid_tx = rendered(hash_at(0xfeed, 100));
    let probes: [(i64, &str, i64, i64); 3] = [
        (1, "0x1234", 0, 0),
        (2, &valid_tx, -1, 0),
        (3, &valid_tx, 0, -1),
    ];
    for (id, tx_hash, tx_index, log_index) in probes {
        market(&conn, id, CHAIN, Some(130));
        exact_cursor_with_identity(&conn, id, 100, tx_hash, tx_index, log_index, 130);
    }

    let plan = evaluate(&conn);
    assert_eq!(plan.markets.len(), probes.len());
    for (update, (id, ..)) in plan.markets.iter().zip(probes) {
        assert_eq!(update.market_id, id);
        assert_unknown(update, UnknownReason::MalformedIdentity, Some(130));
    }
}
