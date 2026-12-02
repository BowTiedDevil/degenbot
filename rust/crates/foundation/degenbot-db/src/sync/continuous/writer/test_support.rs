//! One home for the fixture facts the continuous writer's tests seed: a fresh
//! file-backed schema at market one, the branch every case starts from, and the
//! readers that state the rows a case must not move.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection};

use crate::aave_updater::AaveUpdaterDb;
use crate::sync::registry::{RunRecord, RunRegistry, RunStart};
use crate::sync::{Mode, ProjectionId};

pub(crate) const CHAIN: u64 = 1;
pub(crate) const MARKET: i64 = 1;
pub(crate) const NOW_MS: i64 = 1_000;
pub(crate) const BASELINE: u64 = 1_000;
pub(crate) const BRANCH: u64 = 1_003;
pub(crate) const CHECKPOINT: u64 = 1_002;

pub(crate) fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

pub(crate) fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

pub(crate) fn chain_column() -> i64 {
    i64::try_from(CHAIN).unwrap()
}

pub(crate) fn height(number: u64) -> i64 {
    i64::try_from(number).unwrap()
}

pub(crate) fn market(db: &Path) -> ProjectionId {
    ProjectionId::aave_market(db, MARKET).unwrap()
}

/// The run's write handle over the fixture's own file: production's own
/// constructor, so every window a case opens is opened by the capability and
/// never by the test.
pub(crate) fn updater(db: &Path) -> AaveUpdaterDb<'static> {
    AaveUpdaterDb::open(db).unwrap().0
}

pub(crate) fn row(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

/// The persisted record, read through a connection the writer never opened.
pub(crate) fn record(db: &Path) -> RunRecord {
    let conn = row(db);
    RunRegistry::new(db)
        .unwrap()
        .load(&conn, &market(db))
        .unwrap()
        .expect("a registry record")
}

pub(crate) fn request(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms,
    }
}

pub(crate) fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(CHAIN, number, hash_at(number), hash_at(number - 1)).unwrap()
}

pub(crate) fn seed_children(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
           (1, 1, '0x0000000000000000000000000000000000000001', 'Wrapped Ether', 'WETH', 18), \
           (2, 1, '0x0000000000000000000000000000000000000002', 'Aave WETH', 'aWETH', 18), \
           (3, 1, '0x0000000000000000000000000000000000000003', 'Debt WETH', 'variableDebtWETH', 18); \
         INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
           v_token_id, v_token_revision, e_mode_category_id, price_source, last_update_block, \
           liquidity_index, liquidity_rate, borrow_index, borrow_rate) VALUES \
           (1, 1, 1, 2, 1, 3, 1, NULL, NULL, NULL, '1000', '1', '1000', '2'); \
         INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
           isolation_mode_collateral_asset_id, isolation_mode_debt) VALUES \
           (1, 1, '0x00000000000000000000000000000000000000a1', 0, 0, NULL, NULL, '0'); \
         INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
           VALUES (1, 1, 1, '5', '7');",
    )
    .unwrap();
}

/// A fresh file whose market row states one forward cursor and one continuous
/// observation, the state every acquisition classifies.
pub(crate) fn fixture(dir: &Path) -> (PathBuf, Connection) {
    let path = dir.join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let conn = row(&path);
    conn.execute(
        "INSERT INTO aave_v3_markets \
         (id, chain_id, name, active, last_update_block, last_update_block_hash, cursor_origin, \
          continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms) \
         VALUES (?1, ?2, 'market', 1, 1000, ?3, 'forward', 'eligible', 990, 900)",
        params![MARKET, chain_column(), rendered(hash_at(1000))],
    )
    .unwrap();
    (path, conn)
}

/// The fixture's market moved to one continuous branch at [`BRANCH`]: a baseline
/// checkpoint at [`BASELINE`], a checkpoint at [`CHECKPOINT`], a linked frame for
/// every height through the branch, and one delta per frame.
pub(crate) fn branch_fixture(dir: &Path) -> (PathBuf, Connection) {
    let (path, conn) = fixture(dir);
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = ?2, last_update_block_hash = ?3, \
         cursor_origin = 'continuous' WHERE id = ?1",
        params![MARKET, height(BRANCH), rendered(hash_at(BRANCH))],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![MARKET, height(BRANCH), rendered(hash_at(BRANCH))],
    )
    .unwrap();
    for at in BASELINE + 1..=BRANCH {
        conn.execute(
            "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                MARKET,
                height(at),
                rendered(hash_at(at)),
                height(at - 1),
                rendered(hash_at(at - 1))
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_deltas \
             (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
             VALUES (?1, ?2, 0, 'v1', ?3)",
            params![MARKET, rendered(hash_at(at)), format!("delta payload {at}")],
        )
        .unwrap();
    }
    for at in [BASELINE, CHECKPOINT] {
        conn.execute(
            "INSERT INTO aave_v3_continuous_checkpoints \
             (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, ?2, ?3, 'v1', ?4)",
            params![
                MARKET,
                height(at),
                rendered(hash_at(at)),
                format!("checkpoint payload {at}")
            ],
        )
        .unwrap();
    }
    (path, conn)
}
