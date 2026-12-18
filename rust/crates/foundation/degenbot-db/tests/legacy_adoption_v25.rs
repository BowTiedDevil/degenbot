//! Schema v25 legacy adoption surface: migration/heal preservation, no-baseline
//! invariants, typed status classification, resolution transitions, and reset
//! purge coverage.
#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use alloy::primitives::B256;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use degenbot_db::discovery_coverage::{
    legacy_adoption_state_on_conn, legacy_baseline_subjects_on_conn,
    mark_legacy_baseline_invalidated_on_conn, record_adopted_baseline_on_conn,
    record_legacy_baseline_subjects_on_conn, record_resnapshot_resolution_on_conn,
    CanonicalVerification, LegacyBaselineSource, LegacySubjectKind,
};
use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::migrations::V1_BASELINE_DDL;
use degenbot_db::ops::{create_new_database, upgrade_database, UpgradeOutcome};
use degenbot_db::pool_lifecycle::PoolLifecycleWriter;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::schema::{RUST_SCHEMA_VERSION, SCHEMA_VERSION_TABLE};
use degenbot_db::{heal_database, read_exchange_status, DiscoveryState, ExchangeStatusSnapshot};

const CHAIN: i64 = 1;
const FACTORY: &str = "0x1F98431c8aD98523631AE4a59f267346ea31F984";

fn hash(byte: u8) -> String {
    format!("0x{}", format!("{byte:02x}").repeat(32))
}

fn address(seed: u8) -> String {
    format!("0x{}", format!("{seed:02x}").repeat(20))
}

fn db_path(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    create_new_database(&path).unwrap();
    path
}

fn conn(path: &Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    connection
}

fn add_exchange(path: &Path, id: i64, name: &str, active: bool) {
    conn(path)
        .execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, CHAIN, name, active, FACTORY],
        )
        .unwrap();
    conn(path)
        .execute_batch(
            "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
                    (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);",
        )
        .unwrap();
}

#[expect(clippy::cast_sign_loss)]
fn add_pool(path: &Path, exchange_id: i64, pool_id: i64, kind: &str) -> i64 {
    let c = conn(path);
    c.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (?1, ?2, ?3, ?4, 1, 2, ?5)",
        params![
            pool_id,
            address((pool_id % 200) as u8 + 10),
            CHAIN,
            kind,
            exchange_id
        ],
    )
    .unwrap();
    pool_id
}

fn add_cursor(
    path: &Path,
    kind: &str,
    id: i64,
    exchange_id: i64,
    state: &str,
    block: Option<i64>,
    hash_byte: u8,
) {
    let c = conn(path);
    let h = block.map(|_| hash(hash_byte));
    c.execute(
        "INSERT INTO pool_sync_cursors \
         (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, \
          synced_through_block, synced_through_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?6)",
        params![kind, id, exchange_id, state, block, h],
    )
    .unwrap();
}

fn set_baseline(path: &Path, exchange_id: i64, block: u64, byte: u8) {
    let c = conn(path);
    record_adopted_baseline_on_conn(
        &c,
        CHAIN,
        exchange_id,
        block,
        B256::repeat_byte(byte),
        LegacyBaselineSource::V25Staging,
        CanonicalVerification::Verified,
    )
    .unwrap();
}

#[test]
#[expect(clippy::too_many_lines)]
fn status_classification_total_precedence_and_fields() {
    let dir = TempDir::new().unwrap();
    let path = db_path(dir.path());
    for id in 1..=12 {
        add_exchange(
            &path,
            id,
            if id == 3 { "uniswap_v4" } else { "uniswap_v3" },
            true,
        );
        add_pool(&path, id, id, "uniswap_v3");
    }
    // 1: invalidated baseline outranks a scanned frontier.
    set_baseline(&path, 1, 100, 0x11);
    {
        let c = conn(&path);
        mark_legacy_baseline_invalidated_on_conn(&c, CHAIN, 1).unwrap();
        c.execute(
            "UPDATE exchange_discovery_state SET scanned_block = 200, scanned_hash = ?1, scanned_origin = 'windowed' \
             WHERE exchange_id = 1",
            params![hash(0x21)],
        )
        .unwrap();
    }
    // 2: unadopted staged evidence outranks a scanned frontier too.
    {
        let c = conn(&path);
        c.execute(
            "INSERT INTO legacy_exchange_sync_evidence (exchange_id, captured_at_ms, source, resolution_state) \
             VALUES (2, 1, 'v25_staging', 'unresolved')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exchange_discovery_state (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (2, 200, ?1, 'windowed')",
            params![hash(0x22)],
        )
        .unwrap();
    }
    // 3: baseline_scanned (V4 lookback 5000; B=6000 > lookback; frontier 9000).
    set_baseline(&path, 3, 6000, 0x33);
    {
        let c = conn(&path);
        c.execute(
            "INSERT INTO exchange_discovery_state (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (3, 9000, ?1, 'windowed') \
             ON CONFLICT(exchange_id) DO UPDATE SET scanned_block = 9000, scanned_hash = excluded.scanned_hash, scanned_origin = 'windowed'",
            params![hash(0x23)],
        )
        .unwrap();
    }
    // 4: claim_baseline; 5: baseline_only.
    set_baseline(&path, 4, 100, 0x44);
    {
        let c = conn(&path);
        c.execute(
            "UPDATE exchange_discovery_state SET covered_from_genesis = 1 WHERE exchange_id = 4",
            [],
        )
        .unwrap();
    }
    set_baseline(&path, 5, 100, 0x55);
    // 6: resolved_by_resnapshot outranks a preserved scanned frontier.
    {
        let c = conn(&path);
        c.execute(
            "INSERT INTO exchange_discovery_state (exchange_id, resolved_by_resnapshot, scanned_block, scanned_hash, scanned_origin) \
             VALUES (6, 1, 300, ?1, 'windowed')",
            params![hash(0x26)],
        )
        .unwrap();
    }
    // 7: scanned; 8: claim_only; 9: frontier_unavailable; 10: never_scanned.
    {
        let c = conn(&path);
        c.execute(
            "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
             VALUES (7, 1, 400, ?1, 'genesis'), (8, 1, NULL, NULL, NULL), (9, 0, NULL, NULL, NULL)",
            params![hash(0x27)],
        )
        .unwrap();
    }

    // Null-frontier collisions: blocking legacy states outrank
    // frontier_unavailable (11 invalidated, 12 staged).
    set_baseline(&path, 11, 100, 0xbb);
    {
        let c = conn(&path);
        mark_legacy_baseline_invalidated_on_conn(&c, CHAIN, 11).unwrap();
        c.execute(
            "INSERT INTO legacy_exchange_sync_evidence (exchange_id, captured_at_ms, source, resolution_state) \
             VALUES (12, 1, 'v25_staging', 'unresolved')",
            [],
        )
        .unwrap();
    }

    let snapshot = read_exchange_status(&path, CHAIN, None, 1_000).unwrap();
    let entry = |id: i64| {
        snapshot
            .entries()
            .iter()
            .find(|entry| entry.exchange_id == id)
            .unwrap()
            .exchange_sync
            .as_ref()
            .unwrap()
            .discovery
            .clone()
    };
    let expected = [
        (1, "legacy_baseline_invalidated"),
        (2, "legacy_adoption_required"),
        (3, "baseline_scanned"),
        (4, "claim_baseline"),
        (5, "baseline_only"),
        (6, "resolved_by_resnapshot"),
        (7, "scanned"),
        (8, "claim_only"),
        (9, "frontier_unavailable"),
        (10, "never_scanned"),
        (11, "legacy_baseline_invalidated"),
        (12, "legacy_adoption_required"),
    ];
    for (id, spelling) in expected {
        let discovery = entry(id);
        assert_eq!(discovery.state.as_str(), spelling, "exchange {id}");
    }
    let d1 = entry(1);
    assert_eq!(d1.state, DiscoveryState::LegacyBaselineInvalidated);
    assert!(d1.legacy_baseline_invalidated);
    assert_eq!(d1.legacy_baseline_verification.as_deref(), Some("mismatch"));
    assert!(!d1.baseline_covered);
    assert_eq!(
        d1.text(),
        "legacy_baseline_invalidated (legacy baseline at block 100 invalidated; run degenbot pool adopt-legacy --resnapshot-unresolved)"
    );
    let d2 = entry(2);
    assert!(d2.legacy_adoption_required);
    assert!(!d2.baseline_covered);
    assert_eq!(
        d2.text(),
        "legacy_adoption_required (legacy evidence staged; run degenbot pool adopt-legacy or --resnapshot-unresolved)"
    );
    let d3 = entry(3);
    assert!(d3.baseline_covered);
    assert!(!d3.from_genesis);
    assert_eq!(d3.legacy_baseline_source.as_deref(), Some("v25_staging"));
    assert_eq!(d3.legacy_baseline_verification.as_deref(), Some("verified"));
    assert!(d3
        .text()
        .starts_with("legacy baseline at block 6000; scanned through 9000"));
    assert!(!d3.text().contains("from genesis: yes"));
    let d4 = entry(4);
    assert_eq!(d4.text(), "legacy baseline at block 100; from genesis: yes; scan frontier unavailable (claim retained)");
    assert!(!d4.baseline_covered);
    let d5 = entry(5);
    assert_eq!(d5.text(), "legacy baseline at block 100; from genesis: no; scan frontier unavailable (baseline retained)");
    let d6 = entry(6);
    assert!(d6.resolved_by_resnapshot);
    assert_eq!(
        d6.text(),
        "resolved_by_resnapshot (forward scan may proceed; not genesis coverage)"
    );
    assert_eq!(entry(10).text(), "never scanned");
    // Independent fields are exposed alongside classification.
    assert!(entry(7).from_genesis);
    assert_eq!(entry(9).state, DiscoveryState::FrontierUnavailable);
    let _ = snapshot;
}

#[test]
#[expect(clippy::too_many_lines)]
fn resolution_transition_table_preserves_independent_state() {
    let dir = TempDir::new().unwrap();
    let path = db_path(dir.path());
    add_exchange(&path, 1, "uniswap_v3", true);
    for id in 1..=7 {
        add_pool(&path, 1, id, "uniswap_v3");
    }
    let c = conn(&path);
    c.execute(
        "INSERT INTO exchange_discovery_state \
         (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin) \
         VALUES (1, 1, 50, ?1, 'genesis')",
        params![hash(0x10)],
    )
    .unwrap();
    record_adopted_baseline_on_conn(
        &c,
        CHAIN,
        1,
        100,
        B256::repeat_byte(0x44),
        LegacyBaselineSource::V25Staging,
        CanonicalVerification::Verified,
    )
    .unwrap();
    // Baseline-dependent subjects 1 catching_up, 2 ready, 3 snapshotting.
    add_cursor(&path, "pool", 1, 1, "catching_up", Some(100), 0xaa);
    add_cursor(&path, "pool", 2, 1, "ready", Some(120), 0xbb);
    add_cursor(&path, "pool", 3, 1, "snapshotting", None, 0x00);
    // Independent subjects: 4 pending, 5 catching_up, 6 independent snapshotting, 7 already resnapshot_required.
    add_cursor(&path, "pool", 4, 1, "pending", None, 0x00);
    add_cursor(&path, "pool", 5, 1, "catching_up", Some(200), 0xcc);
    add_cursor(&path, "pool", 6, 1, "snapshotting", None, 0x00);
    add_cursor(&path, "pool", 7, 1, "resnapshot_required", None, 0x00);
    for id in 1..=3 {
        c.execute(
            "INSERT INTO legacy_baseline_subjects (subject_kind, subject_id, exchange_id, adopted_block, adopted_hash) \
             VALUES ('pool', ?1, 1, 100, ?2)",
            params![id, hash(0x44)],
        )
        .unwrap();
    }
    c.execute_batch(
        "INSERT INTO pool_sync_event_receipts (exchange_id, subject_kind, subject_id, block_number, log_index) \
         VALUES (1, 'pool', 1, 99, 0), (1, 'pool', 3, 99, 0), \
                (1, 'pool', 5, 99, 0), (1, 'pool', 6, 99, 0);",
    )
    .unwrap();
    let before5 = {
        let row: (String, Option<i64>, Option<String>) = c
            .query_row(
                "SELECT state, snapshot_block, snapshot_hash FROM pool_sync_cursors WHERE subject_kind='pool' AND subject_id=5",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        row
    };
    let counts = record_resnapshot_resolution_on_conn(&c, CHAIN, 1).unwrap();
    assert_eq!((counts.preserved_count, counts.reset_count), (4, 3));
    assert!(!counts.cleared_staged_evidence);
    assert!(counts.cleared_baseline);
    let state = legacy_adoption_state_on_conn(&c, CHAIN, 1).unwrap();
    assert!(state.baseline.is_none());
    assert!(state.resolved_by_resnapshot);
    assert!(!state.adoption_required);
    let states: Vec<(i64, String)> = c
        .prepare("SELECT subject_id, state FROM pool_sync_cursors ORDER BY subject_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        states,
        vec![
            (1, "resnapshot_required".to_string()),
            (2, "resnapshot_required".to_string()),
            (3, "resnapshot_required".to_string()),
            (4, "pending".to_string()),
            (5, "catching_up".to_string()),
            (6, "snapshotting".to_string()),
            (7, "resnapshot_required".to_string()),
        ]
    );
    let after5: (String, Option<i64>, Option<String>) = c
        .query_row(
            "SELECT state, snapshot_block, snapshot_hash FROM pool_sync_cursors WHERE subject_kind='pool' AND subject_id=5",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        before5, after5,
        "independent live cursor preserved byte-identically"
    );
    let (claim, scanned): (i64, Option<i64>) = c
        .query_row(
            "SELECT covered_from_genesis, scanned_block FROM exchange_discovery_state WHERE exchange_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (claim, scanned),
        (1, Some(50)),
        "independent claim/frontier preserved"
    );
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM legacy_baseline_subjects", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        0
    );
    for (subject, expected) in [(1, 0), (3, 0), (5, 1), (6, 1)] {
        let receipts: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM pool_sync_event_receipts \
                 WHERE subject_kind = 'pool' AND subject_id = ?1",
                params![subject],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            receipts, expected,
            "receipts invalidated only for moved baseline-dependent subjects (subject {subject})"
        );
    }
}

#[test]
fn legacy_baseline_subject_door_binds_membership_and_transaction_exposes_it() {
    let dir = TempDir::new().unwrap();
    let path = db_path(dir.path());
    add_exchange(&path, 1, "uniswap_v3", true);
    add_exchange(&path, 2, "uniswap_v3", true);
    add_pool(&path, 1, 10, "uniswap_v3");
    add_pool(&path, 2, 20, "uniswap_v3");
    {
        let c = conn(&path);
        c.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (5, ?1, 1, 'uniswap_v4', 1)",
            params![address(5)],
        )
        .unwrap();
        c.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (30, 'uniswap_v4', 5)",
            [],
        )
        .unwrap();
        record_adopted_baseline_on_conn(
            &c,
            CHAIN,
            1,
            100,
            B256::repeat_byte(0x44),
            LegacyBaselineSource::V25Staging,
            CanonicalVerification::Verified,
        )
        .unwrap();
        let error =
            record_legacy_baseline_subjects_on_conn(&c, CHAIN, 1, &[(LegacySubjectKind::Pool, 20)])
                .expect_err("a foreign subject is refused before any write");
        assert!(matches!(error, degenbot_db::DbError::MissingRow(_)));
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM legacy_baseline_subjects", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0,
            "a refused batch writes nothing"
        );
    }
    let (updater, _state) = PoolUpdaterDb::open(&path).unwrap();
    updater
        .pool_sync_transaction::<(), degenbot_db::sync::PoolSyncError>(1, |tx| {
            tx.record_legacy_baseline_subjects(
                CHAIN,
                &[
                    (LegacySubjectKind::Pool, 10),
                    (LegacySubjectKind::ManagedPool, 30),
                ],
            )?;
            let members = tx.legacy_baseline_subjects(CHAIN)?;
            assert_eq!(
                members,
                vec![
                    (LegacySubjectKind::ManagedPool, 30),
                    (LegacySubjectKind::Pool, 10)
                ]
            );
            Ok(())
        })
        .unwrap();
    let c = conn(&path);
    assert_eq!(
        legacy_baseline_subjects_on_conn(&c, CHAIN, 1).unwrap(),
        vec![
            (LegacySubjectKind::ManagedPool, 30),
            (LegacySubjectKind::Pool, 10)
        ]
    );
    let (block, stored_hash): (i64, String) = c
        .query_row(
            "SELECT adopted_block, adopted_hash FROM legacy_baseline_subjects \
             WHERE subject_kind = 'pool' AND subject_id = 10",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((block, stored_hash.as_str()), (100, hash(0x44).as_str()));
    // A non-verified/stale baseline refuses membership recording.
    record_adopted_baseline_on_conn(
        &c,
        CHAIN,
        1,
        100,
        B256::repeat_byte(0x44),
        LegacyBaselineSource::V25Staging,
        CanonicalVerification::Verified,
    )
    .unwrap();
    mark_legacy_baseline_invalidated_on_conn(&c, CHAIN, 1).unwrap();
    let error =
        record_legacy_baseline_subjects_on_conn(&c, CHAIN, 1, &[(LegacySubjectKind::Pool, 10)])
            .expect_err("an invalidated baseline refuses provenance membership");
    assert!(matches!(error, degenbot_db::DbError::Decode(_)));
}

fn build_v23_fixture(path: &Path) {
    let c = Connection::open(path).unwrap();
    c.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    c.execute_batch(V1_BASELINE_DDL).unwrap();
    c.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {SCHEMA_VERSION_TABLE} (schema_version INTEGER NOT NULL); \
         INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (23);"
    ))
    .unwrap();
    c.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
         deployer, cursor_origin, last_update_block_hash, discovered_from_genesis) \
         VALUES (1, 1, 'uniswap_v3', 1, 150, ?1, NULL, 'continuous', ?2, 1), \
                (2, 1, 'uniswap_v2', 1, 120, ?1, NULL, 'forward', ?2, NULL), \
                (3, 1, 'uniswap_v4', 1, 140, ?1, NULL, 'continuous', ?2, NULL), \
                (4, 1, 'inactive_legacy', 0, 99, ?1, NULL, 'cold_boot', ?2, NULL), \
                (5, 1, 'uniswap_v3', 1, NULL, ?1, NULL, NULL, NULL, NULL), \
                (6, 1, 'uniswap_v2', 1, NULL, ?1, NULL, NULL, NULL, NULL)",
        params![FACTORY, hash(0x51)],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
                (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18); \
         INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (10, '0x0000000000000000000000000000000000000010', 1, 'uniswap_v3', 1, 2, 1), \
                (11, '0x0000000000000000000000000000000000000011', 1, 'uniswap_v3', 1, 2, 1), \
                (20, '0x0000000000000000000000000000000000000020', 1, 'uniswap_v2', 1, 2, 2), \
                (50, '0x0000000000000000000000000000000000000050', 1, 'uniswap_v3', 1, 2, 5), \
                (60, '0x0000000000000000000000000000000000000060', 1, 'uniswap_v2', 1, 2, 6); \
         INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) \
         VALUES (10, 60, 140, 0, 500, 500, 1000000), (11, 60, NULL, NULL, 500, 500, 1000000), \
                (50, 60, 145, 0, 500, 500, 1000000); \
         INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
         VALUES (20, 3000, 3000, 10000), (60, 3000, 3000, 10000); \
         INSERT INTO liquidity_positions (pool_id, tick, liquidity_net, liquidity_gross) \
         VALUES (11, 100, '1', '1'); \
         INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
         VALUES (5, '0x0000000000000000000000000000000000000050', 1, 'uniswap_v4', 3); \
         INSERT INTO managed_pools (id, kind, manager_id) VALUES (30, 'uniswap_v4', 5); \
         INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block, liquidity_update_log_index) \
         VALUES (30, '0x0000000000000000000000000000000000000000000000000000000000000030', '0x0000000000000000000000000000000000000000', 1, 2, 0, 0, 1000000, 60, NULL, NULL); \
         INSERT INTO managed_pool_liquidity_positions (managed_pool_id, tick, liquidity_net, liquidity_gross) \
         VALUES (30, 5, '1', '1');",
    )
    .unwrap();
    c.execute(
        "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, last_scanned_hash, origin) \
         VALUES (1, 90, ?1, 'windowed')",
        params![hash(0x61)],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO pool_sync_cursors \
         (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
         VALUES ('pool', 10, 1, 'discovered', NULL, NULL, NULL, NULL), \
                ('pool', 11, 1, 'ready', 80, '0x6161616161616161616161616161616161616161616161616161616161616161', 85, '0x6262626262626262626262626262626262626262626262626262626262626262'), \
                ('pool', 60, 6, 'discovered', NULL, NULL, NULL, NULL); \
         INSERT INTO pool_sync_migration_checkpoints (exchange_id, completed, target, updated_at_ms) \
         VALUES (2, 1, 1, 1000);",
    )
    .unwrap();
}

#[test]
#[expect(clippy::too_many_lines, clippy::type_complexity)]
fn v23_to_v25_preserves_staging_and_never_fabricates_baseline_or_cursors() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("v23.db");
    build_v23_fixture(&path);
    let guard = MaintenanceGuard::acquire(&path).unwrap();
    assert_eq!(
        upgrade_database(&guard).unwrap(),
        UpgradeOutcome::Migrated {
            from: 23,
            to: RUST_SCHEMA_VERSION
        }
    );
    drop(guard);
    let c = conn(&path);
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        0
    );
    // Marker/frontier/claim preserved in staging; no baseline fabricated.
    let staged: Vec<(
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = c
        .prepare(
            "SELECT exchange_id, marker_block, marker_hash, cursor_origin, discovered_from_genesis, \
                    scanned_block, scanned_hash, scanned_origin, cursor_provenance \
             FROM legacy_exchange_sync_evidence ORDER BY exchange_id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        staged.len(),
        5,
        "each legacy exchange carries staged evidence"
    );
    assert_eq!(
        staged[0],
        (
            1,
            Some(150),
            Some(hash(0x51)),
            Some("continuous".to_string()),
            Some(1),
            Some(90),
            Some(hash(0x61)),
            Some("windowed".to_string()),
            Some("count=2;states=discovered,ready".to_string())
        ),
        "exchange 1 marker/frontier/claim/cursor provenance preserved exactly"
    );
    assert_eq!(staged[2].0, 3);
    assert_eq!(staged[2].1, Some(140));
    assert_eq!(
        staged[2].5, None,
        "exchange 3 preserves no fabricated frontier"
    );
    assert_eq!(
        (&staged[4].0, &staged[4].1, &staged[4].2),
        (&5, &None, &None),
        "a v23 exchange with no valid marker preserves explicit unresolved evidence"
    );
    let no_marker = legacy_adoption_state_on_conn(&c, CHAIN, 5).unwrap();
    assert!(no_marker.adoption_required);
    assert!(no_marker.baseline.is_none());
    let inactive = legacy_adoption_state_on_conn(&c, CHAIN, 4).unwrap();
    assert!(
        inactive.staged_evidence,
        "inactive staged evidence is preserved"
    );
    assert!(
        !inactive.adoption_required,
        "legacy_adoption_required is an active-exchange state"
    );
    let clean = legacy_adoption_state_on_conn(&c, CHAIN, 6).unwrap();
    assert!(
        !clean.staged_evidence,
        "placeholder cursors alone are not legacy evidence"
    );
    assert!(!clean.adoption_required);
    assert_eq!(
        c.query_row(
            "SELECT state FROM pool_sync_cursors WHERE subject_kind='pool' AND subject_id=60",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "pending",
        "the brand-new v23 exchange cursor survives and first-syncs normally"
    );
    // No baseline columns written.
    let baselines: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM exchange_discovery_state WHERE legacy_adopted_block IS NOT NULL OR legacy_adopted_hash IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        baselines, 0,
        "migration must not fabricate a legacy baseline"
    );
    // Cursor coordinates preserved; discovered rewritten to pending only.
    let cursors: Vec<(i64, String, Option<i64>, Option<String>)> = c
        .prepare(
            "SELECT subject_id, state, snapshot_block, snapshot_hash FROM pool_sync_cursors ORDER BY subject_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(cursors.len(), 3, "no cursor seeded");
    assert_eq!(cursors[0].0, 10);
    assert_eq!(cursors[0].1, "pending");
    assert_eq!(cursors[0].2, None);
    assert_eq!(cursors[1].0, 11);
    assert_eq!(cursors[1].1, "ready");
    assert_eq!(cursors[1].2, Some(80));
    assert_eq!(cursors[2].0, 60);
    assert_eq!(cursors[2].1, "pending");
    assert_eq!(cursors[2].2, None);
    // legacy_adoption_required observable via typed reader and status view.
    let state = legacy_adoption_state_on_conn(&c, CHAIN, 1).unwrap();
    assert!(state.adoption_required);
    assert!(state.baseline.is_none());
    assert!(state.staged_evidence);
    let snapshot: ExchangeStatusSnapshot = read_exchange_status(&path, CHAIN, None, 1_000).unwrap();
    let d1 = snapshot
        .entries()
        .iter()
        .find(|entry| entry.exchange_id == 1)
        .unwrap()
        .exchange_sync
        .as_ref()
        .unwrap()
        .discovery
        .clone();
    assert_eq!(d1.state, DiscoveryState::LegacyAdoptionRequired);
    assert!(d1.legacy_adoption_required);
    // Schema can represent adoption provenance/invalidation/resolution.
    record_adopted_baseline_on_conn(
        &c,
        CHAIN,
        1,
        150,
        B256::repeat_byte(0x51),
        LegacyBaselineSource::V25Staging,
        CanonicalVerification::Verified,
    )
    .unwrap();
    let after = legacy_adoption_state_on_conn(&c, CHAIN, 1).unwrap();
    assert!(!after.adoption_required);
    assert!(after.baseline.is_some());
    assert!(
        !after.staged_evidence,
        "adoption marks staged evidence adopted"
    );
    assert!(
        c.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, legacy_adopted_block, legacy_adopted_hash) VALUES (4, 100, NULL)",
            [],
        )
        .is_err(),
        "paired baseline CHECK refuses a half pair"
    );
    assert!(
        c.execute(
            "INSERT INTO legacy_exchange_sync_evidence \
             (exchange_id, captured_at_ms, source, resolution_state) VALUES (4, 1, 'v25_staging', 'bogus')",
            [],
        )
        .is_err()
    );
}

#[test]
fn step_24_evidence_copy_failure_rolls_back_the_whole_upgrade() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("v23-bad-evidence.db");
    build_v23_fixture(&path);
    // A negative marker violates the staging relation CHECK during evidence
    // copy, interrupting step 24 before the legacy tables could be dropped.
    conn(&path)
        .execute(
            "UPDATE exchanges SET last_update_block = -1 WHERE id = 1",
            [],
        )
        .unwrap();
    let guard = MaintenanceGuard::acquire(&path).unwrap();
    let err = upgrade_database(&guard).unwrap_err();
    drop(guard);
    assert!(matches!(
        err,
        degenbot_db::DbError::MigrationStepFailed { version: 24, .. }
    ));
    let c = Connection::open(&path).unwrap();
    let stamp: i64 = c
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamp, 23, "failed step leaves the last-good stamp");
    let columns: Vec<String> = c
        .prepare("PRAGMA table_info(exchanges)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(columns.iter().any(|column| column == "last_update_block"));
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM exchange_scan_frontiers", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        1,
        "legacy frontier preserved on rollback"
    );
    assert_eq!(
        c.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN \
             ('legacy_exchange_sync_evidence','exchange_discovery_state')",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "no partial v24 objects survive rollback"
    );
    // Fixing the bad evidence lets the same upgrade complete cleanly.
    c.execute(
        "UPDATE exchanges SET last_update_block = 150 WHERE id = 1",
        [],
    )
    .unwrap();
    drop(c);
    let guard = MaintenanceGuard::acquire(&path).unwrap();
    assert_eq!(
        upgrade_database(&guard).unwrap(),
        UpgradeOutcome::Migrated {
            from: 23,
            to: RUST_SCHEMA_VERSION
        }
    );
}

#[test]
fn step_25_failure_rolls_back_surface_creation_and_preserves_v24_rows() {
    let dir = TempDir::new().unwrap();
    let path = db_path(dir.path());
    add_exchange(&path, 7, "uniswap_v4", true);
    add_pool(&path, 7, 70, "uniswap_v3");
    {
        let c = conn(&path);
        c.execute(
            "INSERT INTO liquidity_positions (pool_id, tick, liquidity_net, liquidity_gross) VALUES (70, 1, '1', '1')",
            [],
        )
        .unwrap();
        add_cursor(&path, "pool", 70, 7, "pending", None, 0x00);
    }
    downgrade_to_v24(&path, true);
    {
        let c = conn(&path);
        c.execute_batch(
            "CREATE TRIGGER fail_step25_evidence BEFORE INSERT ON legacy_exchange_sync_evidence \
             BEGIN SELECT RAISE(ABORT, 'injected step 25 disposition failure'); END;",
        )
        .unwrap();
    }
    let guard = MaintenanceGuard::acquire(&path).unwrap();
    let err = upgrade_database(&guard).unwrap_err();
    drop(guard);
    assert!(matches!(
        err,
        degenbot_db::DbError::MigrationStepFailed { version: 25, .. }
    ));
    let c = Connection::open(&path).unwrap();
    assert_eq!(
        c.query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        24,
        "failed step 25 leaves the v24 stamp"
    );
    let columns: Vec<String> = c
        .prepare("PRAGMA table_info(exchange_discovery_state)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!columns
        .iter()
        .any(|column| column == "legacy_adopted_block"));
    assert_eq!(
        c.query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors WHERE exchange_id = 7",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1,
        "cursor rows preserved on rollback"
    );
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='legacy_baseline_subjects'", [], |row| row.get::<_, i64>(0)).unwrap(),
        0,
        "no partial v25 provenance table survives rollback"
    );
    c.execute_batch("DROP TRIGGER fail_step25_evidence;")
        .unwrap();
    drop(c);
    let guard = MaintenanceGuard::acquire(&path).unwrap();
    assert_eq!(
        upgrade_database(&guard).unwrap(),
        UpgradeOutcome::Migrated {
            from: 24,
            to: RUST_SCHEMA_VERSION
        }
    );
    let c = conn(&path);
    let state = legacy_adoption_state_on_conn(&c, CHAIN, 7).unwrap();
    assert!(state.adoption_required);
}

fn downgrade_to_v24(path: &Path, keep_evidence_table: bool) {
    let c = conn(path);
    c.execute_batch("DROP VIEW IF EXISTS exchange_sync_status;")
        .unwrap();
    c.execute_batch(
        "CREATE TABLE exchange_discovery_state__v24 (
            exchange_id INTEGER NOT NULL,
            covered_from_genesis INTEGER NOT NULL DEFAULT 0 CHECK (covered_from_genesis IN (0, 1)),
            scanned_block INTEGER,
            scanned_hash TEXT,
            scanned_origin TEXT CHECK (scanned_origin IN ('genesis', 'windowed')),
            PRIMARY KEY (exchange_id),
            FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
            CHECK ((scanned_block IS NULL) = (scanned_hash IS NULL)),
            CHECK ((scanned_block IS NULL) = (scanned_origin IS NULL)),
            CHECK (scanned_block IS NULL OR scanned_block >= 0),
            CHECK (scanned_hash IS NULL OR (substr(scanned_hash, 1, 2) = '0x' AND length(scanned_hash) = 66))
        );
        INSERT INTO exchange_discovery_state__v24 (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)
            SELECT exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin FROM exchange_discovery_state;
        DROP TABLE exchange_discovery_state;
        ALTER TABLE exchange_discovery_state__v24 RENAME TO exchange_discovery_state;",
    )
    .unwrap();
    c.execute_batch("DROP TABLE IF EXISTS legacy_baseline_subjects;")
        .unwrap();
    if !keep_evidence_table {
        c.execute_batch("DROP TABLE IF EXISTS legacy_exchange_sync_evidence;")
            .unwrap();
    }
    let v24 = include_str!("../src/schema_v24.sql");
    c.execute_batch(v24).unwrap();
    c.execute_batch(&format!(
        "UPDATE {SCHEMA_VERSION_TABLE} SET schema_version = 24;"
    ))
    .unwrap();
}

#[test]
#[expect(clippy::too_many_lines)]
fn preexisting_v24_upgrade_flags_only_unresolved_legacy_exchanges() {
    for keep_evidence_table in [true, false] {
        let dir = TempDir::new().unwrap();
        let path = db_path(dir.path());
        // Before downgrade, populate v25-shaped data? Start from fresh v25, add exchanges/pools/cursors, then downgrade.
        add_exchange(&path, 7, "uniswap_v4", true);
        add_exchange(&path, 8, "uniswap_v4", true);
        add_exchange(&path, 9, "uniswap_v2", true);
        add_exchange(&path, 10, "uniswap_v3", true);
        add_pool(&path, 7, 70, "uniswap_v3");
        add_pool(&path, 8, 80, "uniswap_v3");
        add_pool(&path, 9, 90, "uniswap_v2");
        add_pool(&path, 10, 100, "uniswap_v3");
        let c = conn(&path);
        // Exchange 7: active V4 all-pending + surviving family stamp (eligible disposition).
        c.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) VALUES (7, ?1, 1, 'uniswap_v4', 7)",
            params![address(7)],
        )
        .unwrap();
        c.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (71, 'uniswap_v4', 7)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block, liquidity_update_log_index)              VALUES (71, '0x0000000000000000000000000000000000000000000000000000000000000071', '0x0000000000000000000000000000000000000000', 1, 2, 0, 0, 1000000, 60, 50, 0)",
            [],
        )
        .unwrap();
        add_cursor(&path, "managed_pool", 71, 7, "pending", None, 0x00);
        // Exchange 8: Base V4 with authoritative ready cursor + discovery frontier.
        c.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) VALUES (8, ?1, 1, 'uniswap_v4', 8)",
            params![address(8)],
        )
        .unwrap();
        c.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (81, 'uniswap_v4', 8)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing, liquidity_update_block, liquidity_update_log_index)              VALUES (81, '0x0000000000000000000000000000000000000000000000000000000000000081', '0x0000000000000000000000000000000000000000', 1, 2, 0, 0, 1000000, 60, 50, 0)",
            [],
        )
        .unwrap();
        add_cursor(&path, "managed_pool", 81, 8, "ready", Some(100), 0x88);
        c.execute(
            "INSERT INTO exchange_discovery_state (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)              VALUES (8, 1, 100, ?1, 'windowed')",
            params![hash(0x88)],
        )
        .unwrap();
        // Exchange 9: brand-new never-scanned all-pending exchange with NO legacy evidence.
        add_cursor(&path, "pool", 90, 9, "pending", None, 0x00);
        // Exchange 10: active all-pending with a legacy liquidity map row (flagged).
        c.execute("INSERT INTO liquidity_positions (pool_id, tick, liquidity_net, liquidity_gross) VALUES (100, 1, '1', '1')", []).unwrap();
        add_cursor(&path, "pool", 100, 10, "pending", None, 0x00);
        drop(c);

        downgrade_to_v24(&path, keep_evidence_table);
        let guard = MaintenanceGuard::acquire(&path).unwrap();
        assert_eq!(
            upgrade_database(&guard).unwrap(),
            UpgradeOutcome::Migrated {
                from: 24,
                to: RUST_SCHEMA_VERSION
            }
        );
        drop(guard);
        let c = conn(&path);
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
        let flagged: Vec<i64> = c
            .prepare("SELECT exchange_id FROM legacy_exchange_sync_evidence WHERE resolution_state='unresolved' ORDER BY exchange_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            flagged,
            vec![7, 10],
            "only eligible legacy exchanges are flagged"
        );
        for (id, expected) in [
            (7, "legacy_adoption_required"),
            (8, "scanned"),
            (9, "never_scanned"),
            (10, "legacy_adoption_required"),
        ] {
            let state = legacy_adoption_state_on_conn(&c, CHAIN, id).unwrap();
            assert_eq!(
                state.adoption_required,
                expected == "legacy_adoption_required"
            );
            assert!(
                state.baseline.is_none(),
                "no baseline fabricated for exchange {id}"
            );
        }
        // Existing ready cursor/discovery rows survived untouched.
        let ready: (String, Option<i64>) = c
            .query_row(
                "SELECT state, snapshot_block FROM pool_sync_cursors WHERE subject_kind='managed_pool' AND subject_id=81",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(ready, ("ready".to_string(), Some(100)));
        // All discovery/cursor rows preserved.
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            4
        );
    }
}

#[test]
#[expect(clippy::type_complexity)]
fn heal_derives_staging_without_certifying_a_baseline_or_seeding_cursors() {
    for with_frontier in [true, false] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(if with_frontier {
            "legacy.db"
        } else {
            "legacy-no-frontier.db"
        });
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
            c.execute_batch(V1_BASELINE_DDL).unwrap();
            if !with_frontier {
                c.execute_batch("DROP TABLE exchange_scan_frontiers;")
                    .unwrap();
            }
            c.execute(
                "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
                 deployer, cursor_origin, last_update_block_hash, discovered_from_genesis) \
                 VALUES (1, 1, 'uniswap_v3', 1, 150, ?1, NULL, 'continuous', ?2, 1), \
                        (2, 1, 'uniswap_v2', 1, NULL, ?1, NULL, 'cold_boot', NULL, NULL)",
                params![FACTORY, hash(0x51)],
            )
            .unwrap();
            c.execute_batch(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                 VALUES (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18), \
                        (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18); \
                 INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (10, '0x0000000000000000000000000000000000000010', 1, 'uniswap_v3', 1, 2, 1); \
                 INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) \
                 VALUES (10, 60, 140, 0, 500, 500, 1000000); \
                 CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL PRIMARY KEY); \
                 INSERT INTO alembic_version (version_num) VALUES ('legacy');",
            )
            .unwrap();
            if with_frontier {
                c.execute(
                    "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, last_scanned_hash, origin) \
                     VALUES (1, 90, ?1, 'windowed')",
                    params![hash(0x61)],
                )
                .unwrap();
            }
            c.execute_batch(
                "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
                 VALUES ('pool', 10, 1, 'discovered');",
            )
            .unwrap();
        }
        let guard = MaintenanceGuard::acquire(&path).unwrap();
        let report = heal_database(&guard).unwrap();
        drop(guard);
        assert_eq!(
            report.new_state,
            degenbot_db::migrate::SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION
            }
        );
        let c = conn(&path);
        let staged: (Option<i64>, Option<String>, Option<String>, Option<i64>, Option<i64>, Option<String>, Option<String>) = c
            .query_row(
                "SELECT marker_block, marker_hash, cursor_origin, discovered_from_genesis, scanned_block, \
                        scanned_hash, cursor_provenance FROM legacy_exchange_sync_evidence WHERE exchange_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
            )
            .unwrap();
        assert_eq!(staged.0, Some(150));
        assert_eq!(staged.1.as_deref(), Some(hash(0x51).as_str()));
        assert_eq!(staged.2.as_deref(), Some("continuous"));
        assert_eq!(staged.3, Some(1));
        if with_frontier {
            assert_eq!(staged.4, Some(90));
            assert_eq!(staged.5.as_deref(), Some(hash(0x61).as_str()));
        } else {
            assert_eq!(staged.4, None);
            assert_eq!(staged.5, None);
        }
        assert_eq!(staged.6.as_deref(), Some("count=1;states=discovered"));
        // No baseline written; no cursor seeded beyond the copied row.
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM exchange_discovery_state WHERE legacy_adopted_block IS NOT NULL", [], |row| row.get::<_, i64>(0)).unwrap(),
            0
        );
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        let state = legacy_adoption_state_on_conn(&c, CHAIN, 1).unwrap();
        assert!(state.adoption_required);
        assert!(state.baseline.is_none());
    }
}

#[test]
fn reset_purges_staged_adopted_invalidated_and_resolved_state() {
    for mode in ["staged", "adopted", "invalidated", "resolved"] {
        let dir = TempDir::new().unwrap();
        let path = db_path(dir.path());
        add_exchange(&path, 1, "uniswap_v3", true);
        add_pool(&path, 1, 10, "uniswap_v3");
        add_cursor(&path, "pool", 10, 1, "catching_up", Some(100), 0xaa);
        {
            let c = conn(&path);
            match mode {
                "staged" => {
                    c.execute(
                        "INSERT INTO legacy_exchange_sync_evidence (exchange_id, marker_block, marker_hash, captured_at_ms, source, resolution_state) \
                         VALUES (1, 100, ?1, 1, 'v25_staging', 'unresolved')",
                        params![hash(0x44)],
                    )
                    .unwrap();
                }
                "adopted" => {
                    record_adopted_baseline_on_conn(
                        &c,
                        CHAIN,
                        1,
                        100,
                        B256::repeat_byte(0x44),
                        LegacyBaselineSource::V25Staging,
                        CanonicalVerification::Verified,
                    )
                    .unwrap();
                    c.execute(
                        "INSERT INTO legacy_baseline_subjects (subject_kind, subject_id, exchange_id, adopted_block, adopted_hash) \
                         VALUES ('pool', 10, 1, 100, ?1)",
                        params![hash(0x44)],
                    )
                    .unwrap();
                }
                "invalidated" => {
                    record_adopted_baseline_on_conn(
                        &c,
                        CHAIN,
                        1,
                        100,
                        B256::repeat_byte(0x44),
                        LegacyBaselineSource::V25Staging,
                        CanonicalVerification::Verified,
                    )
                    .unwrap();
                    mark_legacy_baseline_invalidated_on_conn(&c, CHAIN, 1).unwrap();
                    c.execute(
                        "INSERT INTO legacy_baseline_subjects (subject_kind, subject_id, exchange_id, adopted_block, adopted_hash) \
                         VALUES ('pool', 10, 1, 100, ?1)",
                        params![hash(0x44)],
                    )
                    .unwrap();
                }
                "resolved" => {
                    record_resnapshot_resolution_on_conn(&c, CHAIN, 1).unwrap();
                }
                _ => unreachable!(),
            }
        }
        let reset = PoolLifecycleWriter::open(&path)
            .unwrap()
            .reset_exchange(1, "reset", 1_000)
            .unwrap();
        assert!(!reset.facts.discovery_state_present);
        assert_eq!(reset.facts.legacy_evidence_remaining, 0, "{mode}");
        assert_eq!(reset.facts.legacy_subjects_remaining, 0, "{mode}");
        let c = conn(&path);
        for table in [
            "legacy_exchange_sync_evidence",
            "legacy_baseline_subjects",
            "exchange_discovery_state",
            "pool_sync_cursors",
        ] {
            let count: i64 = c
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{mode}: {table} must be purged");
        }
        assert!(
            c.query_row("SELECT COUNT(*) FROM exchanges WHERE id = 1", [], |row| row
                .get::<_, i64>(0))
                .unwrap()
                == 1,
            "exchange configuration row survives"
        );
    }
}
