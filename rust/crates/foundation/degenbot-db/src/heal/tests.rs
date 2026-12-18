//! Tests for the out-of-place heal (ADR-011). See `heal.rs` for the contract.

use rusqlite::Connection;

use super::*;
use crate::migrate::SchemaState;
use crate::ops::create_new_database;
use crate::schema::RUST_SCHEMA_VERSION;

/// The exclusive maintenance hold over `db_path` — what every heal call
/// requires by type.
fn maintenance(db_path: &std::path::Path) -> MaintenanceGuard {
    MaintenanceGuard::acquire(db_path).unwrap()
}

/// Count rows in `table` on `conn`.
fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |r| {
        r.get(0)
    })
    .unwrap()
}

/// `true` if a table named `name` exists in `conn`'s `sqlite_master`.
fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        rusqlite::params![name],
        |r| r.get::<_, i64>(0),
    )
    .unwrap()
        == 1
}

/// Flip a Rust-owned DB to the legacy `alembic_version`-marked shape so
/// `heal_database` has a legacy source to rebuild.
fn mark_legacy(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "DROP TABLE _degenbot_db_schema_version;\n\
         CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\n\
         INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
    )
    .unwrap();
}

/// Populate a head-schema DB with a small, FK-consistent dataset spanning the
/// core parent→child graph: `erc20_tokens` → `exchanges` → `pools` → `v2` subclass +
/// `liquidity_positions`.
fn populate_head_dataset(conn: &Connection) {
    // erc20_tokens (parent of pools). The UNIQUE index is (address, chain).
    for (id, addr) in [
        (1, "0x0000000000000000000000000000000000000001"),
        (2, "0x0000000000000000000000000000000000000002"),
    ] {
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (?1, 1, ?2, 'T', 'T', 18)",
            rusqlite::params![id, addr],
        )
        .unwrap();
    }
    // exchanges (configuration-only target columns).
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, factory, deployer) \
         VALUES (1, 1, 'uniswap_v2', 1, '0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f', NULL)",
        [],
    )
    .unwrap();
    // pools (FK token0_id/token1_id → erc20_tokens, exchange_id → exchanges).
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (1, '0x000000000000000000000000000000000000000a', 1, 'uniswap_v2', 1, 2, 1)",
        [],
    )
    .unwrap();
    // uniswap_v2_pools subclass (FK pool_id → pools; PK pool_id, no AUTOINCREMENT).
    conn.execute(
        "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
         VALUES (1, 3000, 3000, 10000)",
        [],
    )
    .unwrap();
    // liquidity_positions (FK pool_id → pools).
    conn.execute(
        "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) \
         VALUES (1, 1, -100, '1000', '2000')",
        [],
    )
    .unwrap();
}

/// Every `FOREIGN KEY` declaration in the healed DB must resolve: `SQLite`'s own
/// `foreign_key_check` walks each constraint — composite keys and NULL child
/// columns included — and reports one row per violation.
fn assert_fk_intact(conn: &Connection) {
    let violations: Vec<(String, i64, String, i64)> = conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        violations.is_empty(),
        "foreign key violations after heal: {violations:?}"
    );
}

/// Every content table's row count must equal `expected`.
fn assert_row_counts(conn: &Connection, expected: &[(&str, i64)]) {
    for (table, n) in expected {
        assert_eq!(count(conn, table), *n, "row count for {table}");
    }
}

#[test]
fn legacy_to_heal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy.db");
    create_new_database(&db_path).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        populate_head_dataset(&conn);
    }
    mark_legacy(&db_path);
    let expected_counts = [
        ("erc20_tokens", 2),
        ("exchanges", 1),
        ("pools", 1),
        ("uniswap_v2_pools", 1),
        ("liquidity_positions", 1),
    ];

    let report = heal_database(&maintenance(&db_path)).unwrap();

    assert_eq!(
        report.new_state,
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );
    assert!(matches!(report.old_state, SchemaState::LegacyAlembic));
    let probe = Connection::open(&db_path).unwrap();
    assert!(!has_table(&probe, "alembic_version"));
    assert!(has_table(&probe, "_degenbot_db_schema_version"));

    assert_row_counts(&probe, &expected_counts);
    for (t, n) in expected_counts {
        assert_eq!(
            report.rows_copied.get(t).copied(),
            Some(u64::try_from(n).unwrap()),
            "rows_copied for {t}"
        );
    }

    assert_fk_intact(&probe);

    assert!(report.bak_path.exists());
    let bak = Connection::open(&report.bak_path).unwrap();
    assert_row_counts(&bak, &expected_counts);
    assert!(has_table(&bak, "alembic_version"));
}

#[test]
fn divergent_legacy_to_heal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("stale.db");
    create_new_database(&db_path).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        // Drop a head index to make the old schema divergent from head.
        conn.execute("DROP INDEX ix_erc20_tokens_chain", [])
            .unwrap();
        populate_head_dataset(&conn);
    }
    mark_legacy(&db_path);

    // Pre-condition: the fixture is legacy and the index is absent.
    assert_eq!(
        crate::ops::inspect_schema_state(&db_path).unwrap(),
        SchemaState::LegacyAlembic
    );
    let stale_probe = Connection::open(&db_path).unwrap();
    let ix_before: i64 = stale_probe
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='ix_erc20_tokens_chain'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ix_before, 0);

    let report = heal_database(&maintenance(&db_path)).unwrap();
    assert!(matches!(report.old_state, SchemaState::LegacyAlembic));
    assert_eq!(
        report.new_state,
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );

    let probe = Connection::open(&db_path).unwrap();
    // create_new_database re-applied the head DDL → the index is back.
    let ix_after: i64 = probe
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='ix_erc20_tokens_chain'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ix_after, 1);
    assert!(!has_table(&probe, "alembic_version"));

    assert_row_counts(
        &probe,
        &[
            ("erc20_tokens", 2),
            ("exchanges", 1),
            ("pools", 1),
            ("uniswap_v2_pools", 1),
            ("liquidity_positions", 1),
        ],
    );
    assert_fk_intact(&probe);
}

#[test]
fn unrecognized_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("foreign.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE other (x INTEGER);")
            .unwrap();
    }

    let err = heal_database(&maintenance(&db_path)).unwrap_err();
    assert!(matches!(err, DbError::UnrecognizedSchema));

    assert!(db_path.exists());
    let probe = Connection::open(&db_path).unwrap();
    assert!(has_table(&probe, "other"));
    assert!(!report_bak_exists(&db_path));
    assert!(!dir.path().join("foreign.db.heal-tmp").exists());
}

#[test]
fn already_rustowned_noop() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rustowned.db");
    create_new_database(&db_path).unwrap();
    assert_eq!(
        crate::ops::inspect_schema_state(&db_path).unwrap(),
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );
    // Snapshot the file's mtime to prove it wasn't swapped.
    let mtime_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();

    let report = heal_database(&maintenance(&db_path)).unwrap();
    assert!(matches!(report.old_state, SchemaState::RustOwned { .. }));
    assert!(report.rows_copied.is_empty());
    // bak_path == old_path (no backup taken for the no-op).
    assert_eq!(report.bak_path, db_path);
    assert!(!report_bak_exists(&db_path));

    let mtime_after = std::fs::metadata(&db_path).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after, "RustOwned heal must not swap");
}

#[test]
fn verify_row_counts_detects_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.db");
    let tmp = dir.path().join("tmp.db");
    create_new_database(&old).unwrap();
    create_new_database(&tmp).unwrap();
    {
        let c = Connection::open(&old).unwrap();
        c.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, '0xabc')",
            [],
        )
        .unwrap();
    }
    // tmp has 0 erc20_tokens rows; old has 1 → mismatch.
    let err = super::verify_row_counts(&old, &tmp).unwrap_err();
    assert!(matches!(
        err,
        DbError::HealVerificationFailed {
            table,
            old_count: 1,
            new_count: 0,
        } if table == "erc20_tokens"
    ));
}

#[test]
fn heal_failure_leaves_live_db_untouched_and_cleans_temp() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("dup.db");
    create_new_database(&db_path).unwrap();
    {
        let c = Connection::open(&db_path).unwrap();
        c.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, '0xabc')",
            [],
        )
        .unwrap();
        // Drop the UNIQUE (address, chain) index on the OLD DB so a duplicate
        // can sneak in — the NEW (head-schema) DB still enforces it.
        c.execute("DROP INDEX ix_erc20_tokens_address_chain", [])
            .unwrap();
        c.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (2, 1, '0xabc')",
            [],
        )
        .unwrap();
    }
    mark_legacy(&db_path);
    assert_eq!(
        count(&Connection::open(&db_path).unwrap(), "erc20_tokens"),
        2
    );

    let err = heal_database(&maintenance(&db_path)).unwrap_err();
    // The copy fails mid-table (UNIQUE violation) → `copy_table` propagates the
    // `rusqlite` error immediately as `DbError::Sqlite`.
    assert!(
        matches!(err, DbError::Sqlite(_)),
        "expected Sqlite (copy failure), got {err:?}"
    );
    assert!(
        MaintenanceGuard::acquire(&db_path).is_ok(),
        "the fence is released after the failed heal"
    );

    let probe = Connection::open(&db_path).unwrap();
    assert_eq!(count(&probe, "erc20_tokens"), 2);
    assert!(has_table(&probe, "alembic_version")); // still legacy-owned
    assert!(!report_bak_exists(&db_path));
    assert!(!dir.path().join("dup.db.heal-tmp").exists());
}

#[test]
fn atomic_swap_keeps_bak() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("swap.db");
    create_new_database(&db_path).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        populate_head_dataset(&conn);
    }
    mark_legacy(&db_path);

    let report = heal_database(&maintenance(&db_path)).unwrap();
    assert_eq!(
        report.new_state,
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );

    assert!(report.bak_path.exists());
    let bak = Connection::open(&report.bak_path).unwrap();
    bak.execute_batch("PRAGMA query_only=on;").unwrap();
    assert_row_counts(
        &bak,
        &[
            ("erc20_tokens", 2),
            ("exchanges", 1),
            ("pools", 1),
            ("uniswap_v2_pools", 1),
            ("liquidity_positions", 1),
        ],
    );
    assert!(has_table(&bak, "alembic_version"));
    assert!(!has_table(&bak, "_degenbot_db_schema_version"));

    let live = Connection::open(&db_path).unwrap();
    assert!(!has_table(&live, "alembic_version"));
    assert!(has_table(&live, "_degenbot_db_schema_version"));
}

#[test]
fn heal_leaves_old_db_byte_identical_no_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("old.db");
    create_new_database(&db_path).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        populate_head_dataset(&conn);
    }
    mark_legacy(&db_path);
    // Snapshot the old file's bytes BEFORE heal — the .bak must equal this
    // exactly (proving the copy phase never wrote to or sidecar'd the old DB).
    let old_bytes = std::fs::read(&db_path).unwrap();

    let _ = heal_database(&maintenance(&db_path)).unwrap();

    assert!(
        !db_path.with_extension("db-wal").exists(),
        "old -wal sidecar"
    );
    assert!(
        !db_path.with_extension("db-shm").exists(),
        "old -shm sidecar"
    );

    let bak_path = db_path.with_file_name("old.db.bak");
    assert_eq!(std::fs::read(&bak_path).unwrap(), old_bytes);
}

fn report_bak_exists(db_path: &std::path::Path) -> bool {
    let mut s = db_path.file_name().unwrap().to_owned();
    s.push(".bak");
    db_path.with_file_name(s).exists()
}

fn hash(byte: u8) -> String {
    let byte_hex = format!("{byte:02x}");
    format!("0x{}", byte_hex.repeat(32))
}

#[expect(clippy::uninlined_format_args)]
fn address(n: u8) -> String {
    format!("0x{:040x}", n)
}

/// Build a v23-shaped legacy (Alembic-marked) database from the frozen
/// baseline DDL, optionally dropping the v23 scan-frontier relation to model a
/// v22 shape missing it.
fn build_legacy_v23_fixture(path: &std::path::Path, with_frontier: bool) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    conn.execute_batch(crate::migrations::V1_BASELINE_DDL)
        .unwrap();
    if !with_frontier {
        conn.execute_batch("DROP TABLE exchange_scan_frontiers;")
            .unwrap();
    }
    seed_legacy_population(&conn, with_frontier);
    conn.execute_batch(
        "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\
         INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
    )
    .unwrap();
}

/// Populate a v23-shaped fixture with claims/frontiers in every discovery shape
/// and pending/ready/mixed per-pool cursors, receipts, managers and pools.
#[expect(clippy::too_many_lines)]
fn seed_legacy_population(conn: &Connection, with_frontier: bool) {
    for id in [1_i64, 2_i64] {
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (?1, 1, ?2, 'T', 'T', 18)",
            rusqlite::params![id, address(u8::try_from(id).unwrap())],
        )
        .unwrap();
    }
    let exchanges = [
        // id, name, factory, discovered_from_genesis
        (1_i64, "uniswap_v4", "0xf1", Some(1_i64)),
        (2_i64, "uniswap_v3", "0xf2", Some(1_i64)),
        (3_i64, "uniswap_v2", "0xf3", None),
        (4_i64, "aerodrome_v2", "0xf4", None),
    ];
    for (id, name, factory, claim) in exchanges {
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
             last_update_block_hash, cursor_origin, factory, deployer, discovered_from_genesis) \
             VALUES (?1, 1, ?2, 1, 100, ?3, 'continuous', ?4, NULL, ?5)",
            rusqlite::params![id, name, hash(0x11), factory, claim],
        )
        .unwrap();
    }
    if with_frontier {
        conn.execute(
            "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, \
             last_scanned_hash, origin) VALUES (1, 100, ?1, 'genesis')",
            rusqlite::params![hash(0x11)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, \
             last_scanned_hash, origin) VALUES (3, 200, ?1, 'windowed')",
            rusqlite::params![hash(0x22)],
        )
        .unwrap();
    }
    for (id, exchange_id) in [(1_i64, 1_i64), (2_i64, 2_i64), (3_i64, 3_i64)] {
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (?1, ?2, 1, 'uniswap_v2', 1, 2, ?3)",
            rusqlite::params![id, address(u8::try_from(10 + id).unwrap()), exchange_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
             VALUES (?1, 3000, 3000, 10000)",
            rusqlite::params![id],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) \
         VALUES (1, ?1, 1, 'uniswap_v4', NULL, 1)",
        rusqlite::params![address(30)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
         snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
         VALUES ('pool', 1, 1, 'discovered', NULL, NULL, NULL, NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
         snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
         VALUES ('managed_pool', 1, 1, 'catching_up', 90, ?1, 110, ?2)",
        rusqlite::params![hash(0x33), hash(0x44)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
         snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
         VALUES ('pool', 2, 2, 'ready', 100, ?1, 120, ?2)",
        rusqlite::params![hash(0x55), hash(0x66)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
         snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
         VALUES ('pool', 3, 3, 'snapshotting', NULL, NULL, NULL, NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_event_receipts (exchange_id, subject_kind, subject_id, \
         block_number, log_index) VALUES (1, 'pool', 1, 100, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_event_receipts (exchange_id, subject_kind, subject_id, \
         block_number, log_index) VALUES (1, 'managed_pool', 1, 101, 2)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_migration_checkpoints (exchange_id, completed, target, \
         updated_at_ms) VALUES (1, 100, 120, 1000)",
        [],
    )
    .unwrap();
}

#[expect(clippy::type_complexity)]
fn assert_decoded_discovery(conn: &Connection, with_frontier: bool) {
    let rows: Vec<(i64, i64, Option<i64>, Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT exchange_id, covered_from_genesis, scanned_block, scanned_hash, \
             scanned_origin FROM exchange_discovery_state ORDER BY exchange_id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    if with_frontier {
        assert_eq!(
            rows,
            vec![
                (
                    1,
                    1,
                    Some(100),
                    Some(hash(0x11)),
                    Some(String::from("genesis"))
                ),
                (2, 1, None, None, None),
                (
                    3,
                    0,
                    Some(200),
                    Some(hash(0x22)),
                    Some(String::from("windowed"))
                ),
            ],
            "both, claim-only, frontier-only discovery shapes; neither is absent"
        );
    } else {
        assert_eq!(
            rows,
            vec![(1, 1, None, None, None), (2, 1, None, None, None),],
            "absent frontier treats both claims as claim-only; unclaimed exchange is absent"
        );
    }
    let present4: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM exchange_discovery_state WHERE exchange_id = 4",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(present4, 0, "never-scanned exchange has no discovery row");
}

#[expect(clippy::too_many_lines)]
fn assert_populated_heal_result(conn: &Connection, with_frontier: bool) {
    assert!(!has_table(conn, "alembic_version"));
    assert!(!has_table(conn, "exchange_scan_frontiers"));
    assert!(has_table(conn, "_degenbot_db_schema_version"));
    let exchange_columns: Vec<String> = conn
        .prepare("PRAGMA table_info(exchanges)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for legacy in [
        "last_update_block",
        "last_update_block_hash",
        "cursor_origin",
        "discovered_from_genesis",
    ] {
        assert!(
            !exchange_columns.iter().any(|column| column == legacy),
            "legacy column {legacy} must be contracted"
        );
    }
    assert_row_counts(
        conn,
        &[
            ("erc20_tokens", 2),
            ("exchanges", 4),
            ("pools", 3),
            ("pool_managers", 1),
            ("managed_pools", 1),
            ("pool_sync_cursors", 4),
            ("pool_sync_event_receipts", 2),
            ("pool_sync_migration_checkpoints", 1),
        ],
    );
    assert_decoded_discovery(conn, with_frontier);
    let pending: String = conn
        .query_row(
            "SELECT state FROM pool_sync_cursors WHERE subject_kind='pool' AND subject_id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, "pending", "discovered cursor rewritten to pending");
    let ready: (String, i64, String, i64, String) = conn
        .query_row(
            "SELECT state, snapshot_block, snapshot_hash, synced_through_block, \
             synced_through_hash FROM pool_sync_cursors \
             WHERE subject_kind='pool' AND subject_id=2",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        ready,
        (String::from("ready"), 100, hash(0x55), 120, hash(0x66)),
        "ready cursor coordinates survive"
    );
    let catching_up: String = conn
        .query_row(
            "SELECT state FROM pool_sync_cursors \
             WHERE subject_kind='managed_pool' AND subject_id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(catching_up, "catching_up");
    // View reports the two progress dimensions.
    let rows: Vec<(i64, i64, i64, i64, i64)> = conn
        .prepare(
            "SELECT exchange_id, discovery_state_present, discovery_from_genesis, \
             discovery_scanned, total_pools FROM exchange_sync_status ORDER BY exchange_id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    if with_frontier {
        assert_eq!(
            rows,
            vec![
                (1, 1, 1, 1, 2),
                (2, 1, 1, 0, 1),
                (3, 1, 0, 1, 1),
                (4, 0, 0, 0, 0),
            ]
        );
    } else {
        assert_eq!(
            rows,
            vec![
                (1, 1, 1, 0, 2),
                (2, 1, 1, 0, 1),
                (3, 0, 0, 0, 1),
                (4, 0, 0, 0, 0),
            ]
        );
    }
    assert_fk_intact(conn);
    // Normal writer with foreign_keys=ON: the target pending CHECK rejects the
    // retired discovered spelling, and a valid transactional probe writes and
    // reads pool/manager/cursor/receipt/discovery rows.
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    assert!(
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
             VALUES ('pool', 99, 1, 'discovered')",
            [],
        )
        .is_err(),
        "retired discovered state is rejected by the v24 CHECK"
    );
    let tx = conn.unchecked_transaction().unwrap();
    tx.execute(
        "INSERT INTO pool_sync_event_receipts (exchange_id, subject_kind, subject_id, \
         block_number, log_index) VALUES (1, 'pool', 1, 102, 1)",
        [],
    )
    .unwrap();
    tx.execute(
        "UPDATE pool_sync_cursors SET state = 'catching_up' \
         WHERE subject_kind='pool' AND subject_id=1",
        [],
    )
    .unwrap();
    let receipt_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE exchange_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipt_count, 3);
    let manager_exchange: i64 = tx
        .query_row(
            "SELECT exchange_id FROM pool_managers WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(manager_exchange, 1);
    tx.rollback().unwrap();
}

#[test]
fn legacy_heal_transforms_every_discovery_shape_and_cursor_flow() {
    for with_frontier in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(if with_frontier {
            "legacy-both.db"
        } else {
            "legacy-absent-frontier.db"
        });
        build_legacy_v23_fixture(&db_path, with_frontier);
        let expected_counts = [("exchanges", 4), ("pools", 3), ("pool_sync_cursors", 4)];
        let report = heal_database(&maintenance(&db_path)).unwrap();
        assert_eq!(
            report.new_state,
            SchemaState::RustOwned {
                schema_version: RUST_SCHEMA_VERSION,
            }
        );
        assert!(matches!(report.old_state, SchemaState::LegacyAlembic));
        assert_eq!(
            report.rows_copied.get("exchange_discovery_state").copied(),
            Some(if with_frontier { 3 } else { 2 })
        );
        let probe = Connection::open(&db_path).unwrap();
        assert_populated_heal_result(&probe, with_frontier);
        assert_row_counts(&probe, &expected_counts);
        let bak = Connection::open(&report.bak_path).unwrap();
        assert!(has_table(&bak, "alembic_version"));
        if with_frontier {
            assert!(has_table(&bak, "exchange_scan_frontiers"));
        }
    }
}

#[test]
fn legacy_heal_absent_frontier_table_treats_claims_as_claim_only() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("v22-shaped-legacy.db");
    build_legacy_v23_fixture(&db_path, false);
    assert!(!has_table(
        &Connection::open(&db_path).unwrap(),
        "exchange_scan_frontiers"
    ));
    let report = heal_database(&maintenance(&db_path)).unwrap();
    assert!(matches!(report.old_state, SchemaState::LegacyAlembic));
    let probe = Connection::open(&db_path).unwrap();
    assert_populated_heal_result(&probe, false);
}

#[test]
fn legacy_heal_transform_failure_leaves_original_marker_schema_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bad-frontier.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(crate::migrations::V1_BASELINE_DDL)
            .unwrap();
        conn.execute_batch("DROP TABLE exchange_scan_frontiers;")
            .unwrap();
        conn.execute_batch(
            "DROP TABLE pool_sync_cursors;\
             CREATE TABLE pool_sync_cursors (\
             subject_kind TEXT NOT NULL,\
             subject_id INTEGER NOT NULL,\
             exchange_id INTEGER NOT NULL,\
             state TEXT NOT NULL,\
             snapshot_block INTEGER,\
             snapshot_hash VARCHAR(66),\
             synced_through_block INTEGER,\
             synced_through_hash VARCHAR(66),\
             PRIMARY KEY (subject_kind, subject_id),\
             FOREIGN KEY(exchange_id) REFERENCES exchanges (id)\
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, ?1)",
            rusqlite::params![address(1)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, \
             factory, deployer, discovered_from_genesis) \
             VALUES (1, 1, 'uniswap_v2', 1, 10, '0xf1', NULL, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, 1, 'uniswap_v2', 1, 1, 1)",
            rusqlite::params![address(2)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
             VALUES ('pool', 1, 1, 'bogus_state')",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL);\
             INSERT INTO alembic_version (version_num) VALUES ('e0aaad8ad486');",
        )
        .unwrap();
    }
    let before = std::fs::read(&db_path).unwrap();
    let err = heal_database(&maintenance(&db_path)).unwrap_err();
    assert!(matches!(err, DbError::Sqlite(_)), "got {err:?}");
    let probe = Connection::open(&db_path).unwrap();
    assert!(has_table(&probe, "alembic_version"));
    assert!(!has_table(&probe, "_degenbot_db_schema_version"));
    assert_eq!(count(&probe, "exchanges"), 1);
    assert_eq!(count(&probe, "pool_sync_cursors"), 1);
    let stored_state: String = probe
        .query_row("SELECT state FROM pool_sync_cursors", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored_state, "bogus_state");
    assert!(!has_table(&probe, "exchange_discovery_state"));
    drop(probe);
    assert_eq!(std::fs::read(&db_path).unwrap(), before);
    assert!(!report_bak_exists(&db_path));
    assert!(!dir.path().join("bad-frontier.db.heal-tmp").exists());
}

#[test]
fn rust_owned_bare_stamped_v23_shape_is_repaired_by_heal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bare-stamped-v23.db");
    build_legacy_v23_fixture(&db_path, false);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TABLE alembic_version;\
             CREATE TABLE _degenbot_db_schema_version (schema_version INTEGER NOT NULL);\
             INSERT INTO _degenbot_db_schema_version (schema_version) VALUES (23);",
        )
        .unwrap();
    }
    let report = heal_database(&maintenance(&db_path)).unwrap();
    assert_eq!(
        report.old_state,
        SchemaState::RustOwned { schema_version: 23 }
    );
    assert_eq!(
        report.new_state,
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );
    assert!(report.bak_path.exists());
    let probe = Connection::open(&db_path).unwrap();
    assert_populated_heal_result(&probe, false);
    let stamp: i64 = probe
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamp, i64::from(RUST_SCHEMA_VERSION));
    let bak = Connection::open(&report.bak_path).unwrap();
    let bak_stamp: i64 = bak
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(bak_stamp, 23);
}

#[test]
fn well_formed_rust_owned_v23_behind_heal_refuses_migration_required_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("wellformed-v23.db");
    build_legacy_v23_fixture(&db_path, true);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TABLE alembic_version;\
             CREATE TABLE _degenbot_db_schema_version (schema_version INTEGER NOT NULL);\
             INSERT INTO _degenbot_db_schema_version (schema_version) VALUES (23);",
        )
        .unwrap();
    }
    let before = std::fs::read(&db_path).unwrap();
    let err = heal_database(&maintenance(&db_path)).unwrap_err();
    assert!(
        matches!(
            err,
            DbError::MigrationRequired {
                current: 23,
                required: RUST_SCHEMA_VERSION
            }
        ),
        "got {err:?}"
    );
    assert_eq!(std::fs::read(&db_path).unwrap(), before);
    assert!(!report_bak_exists(&db_path));
}

#[test]
fn malformed_current_stamped_heal_returns_shape_mismatch_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("malformed-current.db");
    create_new_database(&db_path).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP VIEW exchange_sync_status;")
            .unwrap();
    }
    let before = std::fs::read(&db_path).unwrap();
    let err = heal_database(&maintenance(&db_path)).unwrap_err();
    assert!(
        matches!(err, DbError::SchemaShapeMismatch { .. }),
        "got {err:?}"
    );
    assert_eq!(std::fs::read(&db_path).unwrap(), before);
    let probe = Connection::open(&db_path).unwrap();
    let stamp: i64 = probe
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stamp, i64::from(RUST_SCHEMA_VERSION));
}

/// Two healers, one file: the one global maintenance hold admits exactly one.
/// The second acquisition is refused with the typed contention error rather
/// than queued behind the running dump-and-restore (ADR-112 D9); the fence file
/// persists, the temp build is cleaned up, and the healed file with its `.bak`
/// carries every row with foreign keys intact.
#[test]
fn one_global_maintenance_hold_admits_exactly_one_healer() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("race.db");
    create_new_database(&db_path).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        populate_head_dataset(&conn);
    }
    mark_legacy(&db_path);

    let expected_counts = [
        ("erc20_tokens", 2),
        ("exchanges", 1),
        ("pools", 1),
        ("uniswap_v2_pools", 1),
        ("liquidity_positions", 1),
    ];

    let maintenance = maintenance(&db_path);
    let contender_path = db_path.clone();
    let contender = std::thread::spawn(move || MaintenanceGuard::acquire(&contender_path));

    let report = heal_database(&maintenance).unwrap();
    assert!(matches!(report.old_state, SchemaState::LegacyAlembic));
    assert!(
        !report.rows_copied.is_empty(),
        "the admitted heal copied rows"
    );
    assert_eq!(
        report.new_state,
        SchemaState::RustOwned {
            schema_version: RUST_SCHEMA_VERSION,
        }
    );

    let refused = contender.join().unwrap().err();
    assert!(
        matches!(refused, Some(DbError::MaintenanceHeld { .. })),
        "the competing heal must be refused, got {refused:?}"
    );
    drop(maintenance);

    assert!(
        crate::maintenance::maintenance_lock_path(&db_path).exists(),
        "the one global fence file persists across the heal"
    );
    assert!(!dir.path().join("race.db.heal-tmp").exists());
    let live = Connection::open(&db_path).unwrap();
    assert!(!has_table(&live, "alembic_version"));
    assert!(has_table(&live, "_degenbot_db_schema_version"));
    assert_row_counts(&live, &expected_counts);
    assert_fk_intact(&live);

    assert!(report_bak_exists(&db_path));
    let bak = Connection::open(dir.path().join("race.db.bak")).unwrap();
    assert_row_counts(&bak, &expected_counts);
    assert!(has_table(&bak, "alembic_version"));
}
