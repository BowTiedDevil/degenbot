//! Benchmark-selected v24 sync-status shape: target indexes, the
//! restructured subject-union view, query-plan evidence, and the v23 upgrade.

#![expect(clippy::unwrap_used)]

use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::migrations::V1_BASELINE_DDL;
use degenbot_db::ops::{upgrade_database, UpgradeOutcome};
use degenbot_db::schema::SCHEMA_HEAD;
use rusqlite::{params, Connection};
use tempfile::TempDir;

fn cursor_index_names(conn: &Connection) -> Vec<String> {
    let mut statement = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'index' AND tbl_name = 'pool_sync_cursors'
               AND name NOT LIKE 'sqlite_autoindex%'
             ORDER BY name",
        )
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn index_exists(conn: &Connection, name: &str) -> bool {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
            params![name],
            |row| row.get(0),
        )
        .unwrap();
    count == 1
}

#[test]
fn fresh_head_carries_the_selected_index_shape() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA_HEAD).unwrap();
    assert_eq!(
        cursor_index_names(&conn),
        vec![
            "ix_pool_sync_cursors_exchange_state".to_string(),
            "ix_pool_sync_cursors_exchange_summary".to_string(),
        ],
        "the benchmark-selected cursor index shape replaces the redundant coverage index"
    );
    assert!(index_exists(&conn, "ix_pools_exchange_id"));
    assert!(index_exists(&conn, "ix_pool_managers_exchange_id"));
    assert!(index_exists(&conn, "ix_managed_pools_manager_id"));
}

#[test]
#[expect(clippy::too_many_lines, clippy::type_complexity)]
fn selected_view_plan_avoids_full_scans_and_preserves_subject_union_semantics() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA_HEAD).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         INSERT INTO exchanges (id, chain_id, name, active, factory)
         VALUES (10, 8453, 'uniswap_v4', 1, '0xf1'),
                (11, 8453, 'uniswap_v3', 1, '0xf2'),
                (12, 1, 'empty', 0, '0xf3');
         INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals)
         VALUES (1, 8453, '0x01', 'A', 'A', 18), (2, 8453, '0x02', 'B', 'B', 18);
         INSERT INTO pool_managers (id, address, chain, kind, exchange_id)
         VALUES (1, '0xaa', 8453, 'uniswap_v4', 10);
         INSERT INTO managed_pools (id, kind, manager_id)
         VALUES (1, 'uniswap_v4', 1), (2, 'uniswap_v4', 1), (3, 'uniswap_v4', 1);
         INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)
         VALUES (1, '0xbb', 8453, 'uniswap_v3', 1, 2, 11),
                (2, '0xcc', 8453, 'uniswap_v3', 1, 2, 11);
         INSERT INTO pool_sync_cursors
            (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
             synced_through_block, synced_through_hash)
         VALUES ('managed_pool', 1, 10, 'ready', 50, '0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 100, '0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'),
                ('managed_pool', 2, 10, 'catching_up', 40, '0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 90, '0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'),
                ('managed_pool', 3, 10, 'pending', NULL, NULL, NULL, NULL),
                ('pool', 1, 11, 'ready', 30, '0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 70, '0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb');
         INSERT INTO exchange_discovery_state
            (exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)
         VALUES (10, 1, 100, '0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'windowed'),
                (11, 1, NULL, NULL, NULL);
         INSERT INTO updater_run_registry
            (projection_key, database_identity, lifecycle, disposition, record_origin, record_version)
         VALUES ('pool-exchange:8453:10', 'test', 'stopped', 'clean', 'diagnostic', 1);",
    )
    .unwrap();
    let status_sql = "SELECT exchange_id, chain_id, name, active, discovery_state_present,
        discovery_scanned_block, discovery_scanned_hash, discovery_origin,
        discovery_from_genesis, discovery_scanned, total_pools, pending_pools,
        missing_cursor_pools, snapshotting_pools, catching_up_pools, ready_pools,
        resnapshot_required_pools, incomplete_pools, liquidity_coverage_floor,
        snapshot_floor, run_lifecycle FROM exchange_sync_status ORDER BY exchange_id";
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {status_sql}"))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let plan_text = plan.join("\n");
    assert!(
        plan_text.contains("ix_pool_sync_cursors_exchange_summary"),
        "cursor summary must come from the covering index:\n{plan_text}"
    );
    assert!(
        plan_text.contains("ix_pools_exchange_id"),
        "pool subjects must use the exchange attribution index:\n{plan_text}"
    );
    assert!(
        plan_text.contains("ix_pool_managers_exchange_id"),
        "managed-pool managers must use the exchange attribution index:\n{plan_text}"
    );
    assert!(
        plan_text.contains("ix_managed_pools_manager_id"),
        "managed-pool subjects must use the manager index:\n{plan_text}"
    );
    assert!(
        plan_text.contains("SEARCH d USING INTEGER PRIMARY KEY")
            && plan_text.contains("updater_run_registry"),
        "the plan covers discovery and run joins:\n{plan_text}"
    );
    for line in &plan {
        if let Some(rest) = line.split("SCAN ").nth(1) {
            let token = rest.split_whitespace().next().unwrap_or("");
            assert!(
                !matches!(
                    token,
                    "p" | "pools"
                        | "m"
                        | "managed_pools"
                        | "pm"
                        | "pool_managers"
                        | "c"
                        | "pool_sync_cursors"
                ),
                "full table scan of target table {token:?}:\n{plan_text}"
            );
        }
    }

    let rows: Vec<(i64, i64, i64, i64, i64, Option<i64>, Option<i64>)> = conn
        .prepare(
            "SELECT total_pools, pending_pools, missing_cursor_pools, ready_pools,
                    incomplete_pools, liquidity_coverage_floor, snapshot_floor
             FROM exchange_sync_status WHERE exchange_id IN (10, 11, 12) ORDER BY exchange_id",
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
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (3, 1, 0, 1, 2, None, None),
            (2, 1, 1, 1, 1, None, None),
            (0, 0, 0, 0, 0, None, None),
        ],
        "subject union counts, cursor-less pending+incomplete, and sticky NULL floors"
    );
}

#[test]
fn v23_upgrade_lands_the_selected_shape() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("upgrade.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V1_BASELINE_DDL).unwrap();
        conn.execute_batch(
            "CREATE TABLE _degenbot_db_schema_version (schema_version INTEGER NOT NULL);
             INSERT INTO _degenbot_db_schema_version (schema_version) VALUES (23);",
        )
        .unwrap();
    }
    let guard = MaintenanceGuard::acquire(&path).unwrap();
    assert_eq!(
        upgrade_database(&guard).unwrap(),
        UpgradeOutcome::Migrated {
            from: 23,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION
        }
    );
    drop(guard);
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        cursor_index_names(&conn),
        vec![
            "ix_pool_sync_cursors_exchange_state".to_string(),
            "ix_pool_sync_cursors_exchange_summary".to_string(),
        ]
    );
    assert!(index_exists(&conn, "ix_pools_exchange_id"));
    assert!(index_exists(&conn, "ix_pool_managers_exchange_id"));
    let stamp: i64 = conn
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamp, i64::from(degenbot_db::schema::RUST_SCHEMA_VERSION));
}
