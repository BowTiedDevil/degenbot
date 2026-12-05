//! The pool family's follow-phase evidence, its rewind, and its reaper — and the
//! v14 schema step that gives them their relations (ADR-111 D2/D6/D7, Q11/Q12).
//!
//! The headline is the recovery: an exchange whose committed tail the chain no longer
//! serves rewinds to the deepest retained anchor from the evidence it holds, restores
//! the state that anchor's frames fold to, deletes what the abandoned branch created,
//! and states the anchor's hash on its own row — with NO reset and no manual step.
//! A firewall of the discipline is the typed refusal: an exchange holding only a
//! hash-less marker can prove nothing about lineage, so the rewind refuses before any
//! write. The recovered origin is read before the refusal is classified: a stored
//! `Forward` claim is the one a unified run adopts at startup (ADR-111 D7), so it never
//! reaches for the reset door — only an origin no check can adopt does.

#![expect(clippy::unwrap_used)]

use alloy::primitives::{Address, B256, U256};
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    apply_pool_recovery, plan_pool_recovery, reap_pool_evidence, write_pool_baseline, CursorOrigin,
    DeclaredClear, FinalizedWatermark, PoolRecoveryRefusal, PoolSubject, ProjectionFamily,
    StopReason, SurvivingAnchor,
};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const EXCHANGE: i64 = 1;
const BASE: u64 = 100;
const TAIL: u64 = 101;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number | 0x9000).to_be_bytes::<32>())
}

fn anchor_at(number: u64) -> ChainAnchor {
    ChainAnchor::new(
        u64::try_from(CHAIN).unwrap(),
        number,
        hash_at(number),
        hash_at(number - 1),
    )
    .unwrap()
}

/// A temp database with one V3 exchange at a hash-less `Forward` marker, one pool, and
/// that pool's map at the baseline block.
fn seeded(dir: &TempDir) -> FixtureDb {
    let path = dir.path().join("pool-evidence.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let exchange = db
        .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf1), None)
        .unwrap();
    let conn = db.lock();
    conn.execute(
        "UPDATE exchanges SET active = 1, last_update_block = 99, cursor_origin = 'forward' \
         WHERE id = ?1",
        params![exchange.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
        params![
            CHAIN,
            Address::repeat_byte(0x01).to_checksum(None),
            Address::repeat_byte(0x02).to_checksum(None)
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (1, ?1, ?2, 'uniswap_v3', 1, 2, ?3)",
        params![
            Address::repeat_byte(0xaa).to_checksum(None),
            CHAIN,
            exchange.id
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, liquidity_update_block, \
         liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) \
         VALUES (1, 60, ?1, 0, 3000, 3000, 1_000_000)",
        params![i64::try_from(BASE).unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) \
         VALUES (1, 1, -120, '5', '5'), (2, 1, 120, '-5', '5')",
        [],
    )
    .unwrap();
    drop(conn);
    db
}

fn ticks(conn: &Connection) -> Vec<(i64, String, String)> {
    let mut statement = conn
        .prepare(
            "SELECT tick, liquidity_net, liquidity_gross FROM liquidity_positions \
                  WHERE pool_id = 1 ORDER BY tick",
        )
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn anchor_row(conn: &Connection) -> (Option<i64>, Option<String>, Option<String>) {
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin \
         FROM exchanges WHERE id = ?1",
        params![EXCHANGE],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn the_step_gives_the_pool_family_its_relations_and_the_exchange_its_anchor() {
    let dir = TempDir::new().unwrap();
    let db = seeded(&dir);
    let conn = db.lock();

    assert_eq!(count(&conn, "pool_exchange_continuous_frames"), 0);
    assert_eq!(count(&conn, "pool_exchange_continuous_deltas"), 0);
    assert_eq!(count(&conn, "pool_exchange_continuous_checkpoints"), 0);
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        sql.contains("last_update_block_hash"),
        "the exchange states its anchor hash: {sql}"
    );
    assert!(
        sql.contains("'continuous'"),
        "a pool exchange can state the proven-lineage origin: {sql}"
    );
    let stamp: i64 = conn
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamp, i64::from(degenbot_db::schema::RUST_SCHEMA_VERSION));
}

#[test]
fn a_hashless_marker_adopts_through_the_first_baseline_and_reaps_its_base() {
    let dir = TempDir::new().unwrap();
    let db = seeded(&dir);
    let conn = db.lock();

    let subjects = write_pool_baseline(&conn, EXCHANGE, anchor_at(BASE)).unwrap();
    assert_eq!(subjects, 1, "the baseline captures the exchange's pool");
    assert_eq!(
        anchor_row(&conn),
        (
            Some(i64::try_from(BASE).unwrap()),
            Some(hash_at(BASE).to_string()),
            Some("continuous".to_string())
        ),
        "the first baseline mints the first hash-bearing anchor"
    );

    let reap = reap_pool_evidence(&conn, EXCHANGE, FinalizedWatermark::observed(BASE)).unwrap();
    assert_eq!(reap.recovery_base(), Some(BASE));
    assert_eq!(count(&conn, "pool_exchange_continuous_checkpoints"), 1);
    assert_eq!(
        count(&conn, "pool_exchange_continuous_frames"),
        0,
        "no frame sits at or below the recovery base"
    );
}

#[test]
fn a_severed_tail_rewinds_to_the_surviving_anchor_without_a_reset() {
    let dir = TempDir::new().unwrap();
    let db = seeded(&dir);
    let conn = db.lock();
    write_pool_baseline(&conn, EXCHANGE, anchor_at(BASE)).unwrap();

    // The abandoned branch: block 101 moved the pool's map, created a second pool, and
    // its frame recorded the post-state the chunk's apply wrote.
    conn.execute(
        "UPDATE liquidity_positions SET liquidity_net = '9' WHERE pool_id = 1 AND tick = -120",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE uniswap_v3_pools SET liquidity_update_block = ?1 WHERE pool_id = 1",
        params![i64::try_from(TAIL).unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (2, ?1, ?2, 'uniswap_v3', 1, 2, ?3)",
        params![
            Address::repeat_byte(0xbb).to_checksum(None),
            CHAIN,
            EXCHANGE
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_exchange_continuous_frames \
         (exchange_id, chain_id, block_number, block_hash, parent_block_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            EXCHANGE,
            CHAIN,
            i64::try_from(TAIL).unwrap(),
            hash_at(TAIL).to_string(),
            hash_at(BASE).to_string()
        ],
    )
    .unwrap();

    // The chain no longer serves block 101: the surviving anchor is the baseline.
    let plan = plan_pool_recovery(
        &conn,
        EXCHANGE,
        SurvivingAnchor::new(anchor_at(BASE)),
        FinalizedWatermark::observed(BASE),
    )
    .unwrap();
    assert_eq!(plan.anchor(), anchor_at(BASE));
    assert_eq!(plan.replayed_frames(), 0, "the base states this anchor");
    assert_eq!(plan.removed_frames(), 1, "the abandoned frame goes");
    assert_eq!(
        plan.abandoned(),
        &[PoolSubject::Pool { id: 2 }],
        "the pool the abandoned branch created is named, never left as a phantom"
    );

    let report = apply_pool_recovery(&conn, plan).unwrap();
    assert_eq!(report.anchor(), anchor_at(BASE));
    assert_eq!(report.restored(), 1);
    assert_eq!(report.abandoned(), 1);
    assert_eq!(
        anchor_row(&conn),
        (
            Some(i64::try_from(BASE).unwrap()),
            Some(hash_at(BASE).to_string()),
            Some("continuous".to_string())
        ),
        "the exchange resumes from the surviving anchor, not a reset"
    );
    assert_eq!(
        ticks(&conn),
        vec![
            (-120, "5".to_string(), "5".to_string()),
            (120, "-5".to_string(), "5".to_string())
        ],
        "the map is the state the surviving anchor's evidence states"
    );
    assert_eq!(count(&conn, "pools"), 1, "the abandoned creation is gone");
    assert_eq!(count(&conn, "pool_exchange_continuous_frames"), 0);
}

#[test]
fn a_hashless_marker_cannot_rewind_and_a_rewind_never_resets_an_adoptable_origin() {
    let dir = TempDir::new().unwrap();
    let db = seeded(&dir);
    let conn = db.lock();

    let refusal = plan_pool_recovery(
        &conn,
        EXCHANGE,
        SurvivingAnchor::new(anchor_at(99)),
        FinalizedWatermark::observed(99),
    )
    .unwrap_err();

    assert!(
        matches!(refusal, PoolRecoveryRefusal::NoAnchor { .. }),
        "{refusal}"
    );
    assert_eq!(
        refusal.stop_reason(),
        StopReason::InternalFailure,
        "a stored Forward claim is adopted at startup (ADR-111 D7), so a rewind \
         that meets one is a skipped classification, never the reset door"
    );
    assert_eq!(
        refusal
            .stop_reason()
            .declared_clear(ProjectionFamily::PoolExchange {
                chain_id: CHAIN,
                exchange_id: EXCHANGE,
            }),
        DeclaredClear::ClearUpdater,
        "a forward-origin record never declares the pool reset"
    );
    for unadoptable in [CursorOrigin::ColdBoot, CursorOrigin::Unknown] {
        assert_eq!(
            PoolRecoveryRefusal::NoAnchor {
                origin: unadoptable
            }
            .stop_reason(),
            StopReason::ResetRequired,
            "the reset door is the answer for an origin no check can adopt"
        );
    }
    assert_eq!(
        anchor_row(&conn),
        (Some(99), None, Some("forward".to_string())),
        "the refusal wrote nothing"
    );
}

/// The v13 `exchanges` shape: the two-meaning origin CHECK and no anchor column.
const EXCHANGES_V13: &str = "\
CREATE TABLE exchanges_v13 (
\tid INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tname TEXT NOT NULL,
\tactive BOOLEAN NOT NULL,
\tlast_update_block INTEGER,
\tfactory VARCHAR(42) NOT NULL,
\tdeployer VARCHAR(42),
\tcursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward')),
\tPRIMARY KEY (id)
);";

/// Rewind a head file to the shape the v13 step left behind: no pool evidence
/// relations, no anchor column, the pre-continuous origin CHECK.
fn as_v13(path: &std::path::Path) {
    let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
    let conn = db.lock();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    for name in [
        "pool_exchange_continuous_checkpoints",
        "pool_exchange_continuous_deltas",
        "pool_exchange_continuous_frames",
    ] {
        conn.execute_batch(&format!("DROP TABLE {name};")).unwrap();
    }
    conn.execute_batch(EXCHANGES_V13).unwrap();
    conn.execute_batch(
        "INSERT INTO exchanges_v13 (id, chain_id, name, active, last_update_block, factory, \
         deployer, cursor_origin) SELECT id, chain_id, name, active, last_update_block, factory, \
         deployer, cursor_origin FROM exchanges;",
    )
    .unwrap();
    conn.execute_batch("DROP TABLE exchanges;").unwrap();
    conn.execute_batch("ALTER TABLE exchanges_v13 RENAME TO exchanges;")
        .unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    conn.execute(
        "UPDATE _degenbot_db_schema_version SET schema_version = 13",
        [],
    )
    .unwrap();
}

#[test]
fn a_thirteen_shaped_file_upgrades_to_the_pool_evidence_head() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("chain.db");
    {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
             cursor_origin) VALUES (?1, ?2, 'uniswap_v3', 1, 99, '0xf1', 'forward')",
            params![EXCHANGE, CHAIN],
        )
        .unwrap();
    }
    as_v13(&path);

    let maintenance = degenbot_db::maintenance::MaintenanceGuard::acquire(&path).unwrap();
    let outcome = degenbot_db::ops::upgrade_database(&maintenance).unwrap();
    drop(maintenance);

    assert_eq!(
        outcome,
        degenbot_db::ops::UpgradeOutcome::Migrated {
            from: 13,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION
        },
        "the pre-bump file proves the 13 -> head chain"
    );
    let conn = Connection::open(&path).unwrap();
    let stamp: i64 = conn
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stamp,
        i64::from(degenbot_db::schema::RUST_SCHEMA_VERSION),
        "the upgrade lands on the head the binary states"
    );
    assert_eq!(
        anchor_row(&conn),
        (Some(99), None, Some("forward".to_string())),
        "the adopted marker survives the upgrade unanchored, to be minted by its next run"
    );
    for table in [
        "pool_exchange_continuous_frames",
        "pool_exchange_continuous_deltas",
        "pool_exchange_continuous_checkpoints",
    ] {
        assert_eq!(count(&conn, table), 0, "{table} arrives with the step");
    }
}
