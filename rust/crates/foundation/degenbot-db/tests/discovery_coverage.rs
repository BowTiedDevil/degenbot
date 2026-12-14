//! The durable discovery-coverage record: schema v21's column, its v22 repair,
//! the two doors a resumed run answers ADR-120's coverage question through, and
//! the reset that retires the claim.
//!
//! The defect these prove fixed is a RESUMED run's, not a unit's: the adapter
//! that holds a scan start in memory is reborn empty with every construction, so
//! the answer has to survive a handle being closed and reopened. The durability
//! test closes the handle, opens a second one over the same file, and reads the
//! fact back — the shape a restarted run takes.
//!
//! The v20 `exchanges` shape is stated verbatim (as the v14 step's tests state
//! the v13 shape), so the migration meets the table that actually shipped rather
//! than a head table it happens to recognize.
#![expect(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};

use degenbot_db::exchange_config::{ExchangeActivationSeed, ExchangeConfigWriter};
use degenbot_db::pool_lifecycle::PoolLifecycleWriter;
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::schema::RUST_SCHEMA_VERSION;
use degenbot_db::{
    create_new_database, upgrade_database, DbError, MaintenanceGuard, UpgradeOutcome,
};
use rusqlite::Connection;
use tempfile::TempDir;

const CHAIN: i64 = 1;
const EXCHANGE: i64 = 7;
const STAMP_TABLE: &str = "_degenbot_db_schema_version";

/// The `exchanges` shape the v20 head stated: no coverage column.
const EXCHANGES_V20: &str = "\
CREATE TABLE exchanges (
\tid INTEGER NOT NULL,
\tchain_id INTEGER NOT NULL,
\tname TEXT NOT NULL,
\tactive BOOLEAN NOT NULL,
\tlast_update_block INTEGER,
\tfactory VARCHAR(42) NOT NULL,
\tdeployer VARCHAR(42),
\tcursor_origin TEXT CHECK (cursor_origin IS NULL OR cursor_origin IN ('cold_boot', 'forward', 'continuous')),
\tlast_update_block_hash VARCHAR(66) CHECK (last_update_block_hash IS NULL OR (substr(last_update_block_hash, 1, 2) = '0x' AND length(last_update_block_hash) = 66)),
\tPRIMARY KEY (id)
);";

/// A database carrying one exchange whose cursor states real progress: the stub
/// the upgrade is handed, with the caller's chosen `exchanges` shape and
/// schema stamp.
fn stamped_database_with(dir: &Path, exchanges_ddl: &str, version: i64) -> PathBuf {
    let path = dir.join(format!("degenbot_v{version}.db"));
    create_new_database(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys = OFF;\nDROP TABLE exchanges;\n{exchanges_ddl}"
    ))
    .unwrap();
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
         cursor_origin) VALUES (?1, ?2, 'uniswap_v3', 1, 6100, '0xf1', 'forward')",
        rusqlite::params![EXCHANGE, CHAIN],
    )
    .unwrap();
    conn.execute_batch(&format!(
        "DELETE FROM {STAMP_TABLE};\nINSERT INTO {STAMP_TABLE} (schema_version) VALUES ({version});"
    ))
    .unwrap();
    path
}

fn v20_database_with(dir: &Path, exchanges_ddl: &str) -> PathBuf {
    stamped_database_with(dir, exchanges_ddl, 20)
}

fn v21_database_with(dir: &Path, exchanges_ddl: &str) -> PathBuf {
    stamped_database_with(dir, exchanges_ddl, 21)
}

fn v20_database(dir: &Path) -> PathBuf {
    v20_database_with(dir, EXCHANGES_V20)
}

/// The shape a plain v21 name-only add left behind: the coverage column exists
/// by name as a bare `BOOLEAN` with no CHECK.
fn plain_boolean_exchanges_ddl() -> String {
    EXCHANGES_V20.replace(
        "\tPRIMARY KEY (id)",
        "\tdiscovered_from_genesis BOOLEAN,\n\tPRIMARY KEY (id)",
    )
}

fn exchanges_ddl(path: &Path) -> String {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn stamp(path: &Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        &format!("SELECT schema_version FROM {STAMP_TABLE}"),
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn column_names(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn.prepare("PRAGMA table_info(exchanges)").unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// One exchange row, created through the configuration capability so its
/// identity is the one a real registration writes.
fn activate(path: &Path) -> i64 {
    ExchangeConfigWriter::open(path)
        .unwrap()
        .activate(&ExchangeActivationSeed {
            chain_id: CHAIN,
            name: "uniswap_v3",
            factory: "0x1F98431c8aD98523631AE4a59f267346ea31F984"
                .parse()
                .unwrap(),
            deployer: None,
            pool_manager: None,
        })
        .unwrap()
        .exchange_id
}

/// A pre-v21 file is brought forward by the registry, gains the column, and keeps
/// every row it held — including the cursor facts a resume claim is made of.
#[test]
fn a_v20_file_gains_the_coverage_column_and_keeps_its_rows() {
    let dir = TempDir::new().unwrap();
    let path = v20_database(dir.path());
    assert!(
        !column_names(&path)
            .iter()
            .any(|name| name == "discovered_from_genesis"),
        "the stub predates the column"
    );

    let outcome = upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap();
    assert_eq!(
        outcome,
        UpgradeOutcome::Migrated {
            from: 20,
            to: RUST_SCHEMA_VERSION
        }
    );
    assert_eq!(stamp(&path), i64::from(RUST_SCHEMA_VERSION));
    assert!(
        column_names(&path)
            .iter()
            .any(|name| name == "discovered_from_genesis"),
        "the upgraded file states the coverage column"
    );

    let conn = Connection::open(&path).unwrap();
    let preserved: (i64, String, Option<String>) = conn
        .query_row(
            "SELECT last_update_block, cursor_origin, discovered_from_genesis \
             FROM exchanges WHERE id = ?1",
            rusqlite::params![EXCHANGE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        preserved,
        (6_100, String::from("forward"), None),
        "the row survives the upgrade, and the new column claims nothing"
    );
    assert!(
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = ?1",
            rusqlite::params![EXCHANGE],
        )
        .is_err(),
        "the upgraded column enforces the head's CHECK"
    );
}

/// A pre-v21 file already carrying `discovered_from_genesis` as a plain BOOLEAN
/// (no CHECK) is not skipped: the step rebuilds the table to the head shape,
/// keeps the row, and enforces the CHECK on the upgrade path.
#[test]
fn a_v20_file_with_a_plain_boolean_column_is_rebuilt_and_checked() {
    let dir = TempDir::new().unwrap();
    let plain_ddl = plain_boolean_exchanges_ddl();
    let path = v20_database_with(dir.path(), &plain_ddl);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 1 WHERE id = ?1",
            rusqlite::params![EXCHANGE],
        )
        .unwrap();
    }

    let outcome = upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap();
    assert_eq!(
        outcome,
        UpgradeOutcome::Migrated {
            from: 20,
            to: RUST_SCHEMA_VERSION
        }
    );
    assert_eq!(stamp(&path), i64::from(RUST_SCHEMA_VERSION));

    let conn = Connection::open(&path).unwrap();
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exchanges'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        ddl.contains("CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis = 1)"),
        "the rebuilt table carries the head's checked definition"
    );
    let preserved: (i64, Option<bool>) = conn
        .query_row(
            "SELECT last_update_block, discovered_from_genesis \
             FROM exchanges WHERE id = ?1",
            rusqlite::params![EXCHANGE],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(preserved, (6_100, Some(true)));
    assert!(
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = ?1",
            rusqlite::params![EXCHANGE],
        )
        .is_err(),
        "the rebuilt column refuses the non-claim"
    );
}

/// The old v21 name-only guard stamped a file carrying a plain unconstrained
/// `BOOLEAN` column. The v22 repair cannot rely on replaying v21 (the stamp is
/// already behind the old target), so the repair step itself rebuilds the table
/// to the head's checked shape, keeps the row, and enforces the CHECK.
#[test]
fn a_v21_file_with_a_plain_boolean_column_is_rebuilt_by_the_v22_repair() {
    let dir = TempDir::new().unwrap();
    let path = v21_database_with(dir.path(), &plain_boolean_exchanges_ddl());
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 1 WHERE id = ?1",
            rusqlite::params![EXCHANGE],
        )
        .unwrap();
    }
    assert_eq!(
        stamp(&path),
        21,
        "fixture is stamped at the old v21 version"
    );

    let outcome = upgrade_database(&MaintenanceGuard::acquire(&path).unwrap()).unwrap();
    assert_eq!(
        outcome,
        UpgradeOutcome::Migrated {
            from: 21,
            to: RUST_SCHEMA_VERSION
        }
    );
    assert_eq!(stamp(&path), i64::from(RUST_SCHEMA_VERSION));

    let ddl = exchanges_ddl(&path);
    assert!(
        ddl.contains("CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis = 1)"),
        "the rebuilt table carries the head's checked definition: {ddl}"
    );
    let conn = Connection::open(&path).unwrap();
    let preserved: (i64, Option<bool>) = conn
        .query_row(
            "SELECT last_update_block, discovered_from_genesis \
             FROM exchanges WHERE id = ?1",
            rusqlite::params![EXCHANGE],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(preserved, (6_100, Some(true)));
    assert!(
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = ?1",
            rusqlite::params![EXCHANGE],
        )
        .is_err(),
        "the rebuilt column refuses the non-claim"
    );
}

/// A v21-stamped plain column already storing `0` cannot enter the checked
/// shape: the v22 rebuild refuses instead of rewriting history, and its failed
/// transaction leaves the v21 stamp, row, and table shape untouched.
#[test]
fn a_v21_plain_boolean_storing_zero_fails_the_v22_repair_and_rolls_back() {
    let dir = TempDir::new().unwrap();
    let path = v21_database_with(dir.path(), &plain_boolean_exchanges_ddl());
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = ?1",
            rusqlite::params![EXCHANGE],
        )
        .unwrap();
    }
    let before = exchanges_ddl(&path);

    let maintenance = MaintenanceGuard::acquire(&path).unwrap();
    let err = upgrade_database(&maintenance).unwrap_err();
    drop(maintenance);
    match err {
        DbError::MigrationStepFailed {
            version, name, at, ..
        } => {
            assert_eq!(version, 22);
            assert_eq!(name, "exchange_discovery_coverage_repair");
            assert_eq!(at, 21, "the error names the last-good v21 stamp");
        }
        other => panic!("expected MigrationStepFailed, got {other:?}"),
    }
    assert_eq!(stamp(&path), 21, "the failed repair rolls back to v21");
    assert_eq!(
        exchanges_ddl(&path),
        before,
        "the failed rebuild rolled back the table shape"
    );
    let conn = Connection::open(&path).unwrap();
    let stored: Option<i64> = conn
        .query_row(
            "SELECT discovered_from_genesis FROM exchanges WHERE id = ?1",
            rusqlite::params![EXCHANGE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, Some(0), "the refused value is not rewritten");
    let leftover: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = 'exchanges_rebuild'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        leftover, 0,
        "the failed rebuild's scratch table rolled back"
    );
}

/// A valid v21 file — head-shaped or carrying the checked column an earlier v21
/// upgrade added — is stamped forward to v22 without rebuilding or changing its
/// `exchanges` DDL, and a second upgrade is already current.
#[test]
fn a_valid_v21_file_is_stamped_forward_without_rebuilding() {
    let dir = TempDir::new().unwrap();

    let head_path = dir.path().join("head_v21.db");
    create_new_database(&head_path).unwrap();
    let head_exchange = activate(&head_path);
    {
        let conn = Connection::open(&head_path).unwrap();
        conn.execute(
            "UPDATE exchanges SET discovered_from_genesis = 1 WHERE id = ?1",
            rusqlite::params![head_exchange],
        )
        .unwrap();
        conn.execute_batch(&format!(
            "DELETE FROM {STAMP_TABLE};\n\
             INSERT INTO {STAMP_TABLE} (schema_version) VALUES (21);"
        ))
        .unwrap();
    }

    let altered_path = dir.path().join("altered_v21.db");
    create_new_database(&altered_path).unwrap();
    {
        let conn = Connection::open(&altered_path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys = OFF;\nDROP TABLE exchanges;\n{EXCHANGES_V20}\n\
             ALTER TABLE exchanges ADD COLUMN discovered_from_genesis BOOLEAN \
             CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis = 1);"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
             cursor_origin, discovered_from_genesis) \
             VALUES (?1, ?2, 'uniswap_v3', 1, 6100, '0xf1', 'forward', 1)",
            rusqlite::params![EXCHANGE, CHAIN],
        )
        .unwrap();
        conn.execute_batch(&format!(
            "DELETE FROM {STAMP_TABLE};\n\
             INSERT INTO {STAMP_TABLE} (schema_version) VALUES (21);"
        ))
        .unwrap();
    }

    for (path, exchange) in [(&head_path, head_exchange), (&altered_path, EXCHANGE)] {
        let before = exchanges_ddl(path);
        let outcome = upgrade_database(&MaintenanceGuard::acquire(path).unwrap()).unwrap();
        assert_eq!(
            outcome,
            UpgradeOutcome::Migrated {
                from: 21,
                to: RUST_SCHEMA_VERSION
            }
        );
        assert_eq!(stamp(path), i64::from(RUST_SCHEMA_VERSION));
        assert_eq!(
            exchanges_ddl(path),
            before,
            "the v22 repair leaves a valid checked v21 table untouched"
        );

        let conn = Connection::open(path).unwrap();
        let preserved: Option<bool> = conn
            .query_row(
                "SELECT discovered_from_genesis FROM exchanges WHERE id = ?1",
                rusqlite::params![exchange],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preserved, Some(true));
        assert!(
            conn.execute(
                "UPDATE exchanges SET discovered_from_genesis = 0 WHERE id = ?1",
                rusqlite::params![exchange],
            )
            .is_err(),
            "the valid v21 checked column refuses the non-claim"
        );
        drop(conn);

        assert_eq!(
            upgrade_database(&MaintenanceGuard::acquire(path).unwrap()).unwrap(),
            UpgradeOutcome::AlreadyCurrent,
            "a v22 file is already current on a second upgrade"
        );
    }
}

/// The claim is recorded through the write door and answered by the read door
/// from a LATER handle: the fact is the file's, not the process's.
#[test]
fn the_claim_survives_the_handle_that_recorded_it() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("degenbot.db");
    create_new_database(&path).unwrap();
    let exchange = activate(&path);

    {
        let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
        assert!(
            !handle
                .exchange_discovered_from_genesis(CHAIN, exchange)
                .unwrap(),
            "a row that never recorded the fact claims nothing"
        );
        handle
            .mark_exchange_discovered_from_genesis(CHAIN, exchange)
            .unwrap();
        assert!(handle
            .exchange_discovered_from_genesis(CHAIN, exchange)
            .unwrap());
    }

    let (restarted, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
    assert!(
        restarted
            .exchange_discovered_from_genesis(CHAIN, exchange)
            .unwrap(),
        "a resumed process reads the coverage its predecessor recorded"
    );
}

/// Both doors name an exchange that is not there instead of answering for it.
#[test]
fn a_missing_exchange_is_refused_by_both_doors() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("degenbot.db");
    create_new_database(&path).unwrap();
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();

    for absent in [99, 100] {
        assert!(matches!(
            handle.mark_exchange_discovered_from_genesis(CHAIN, absent),
            Err(DbError::MissingRow(_))
        ));
        assert!(matches!(
            handle.exchange_discovered_from_genesis(CHAIN, absent),
            Err(DbError::MissingRow(_))
        ));
    }
}

/// A pool exchange reset retires the claim with the rows it purges: the coverage
/// fact described a registry that no longer exists, and a standing claim would
/// let the next run report complete over it (ADR-120 P1).
#[test]
fn a_pool_reset_retires_the_coverage_claim() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("degenbot.db");
    create_new_database(&path).unwrap();
    let exchange = activate(&path);
    {
        let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
        handle
            .mark_exchange_discovered_from_genesis(CHAIN, exchange)
            .unwrap();
    }

    let writer = PoolLifecycleWriter::open(&path).unwrap();
    writer
        .reset_exchange(exchange, "pool reset", 4_000)
        .unwrap();
    drop(writer);

    let (handle, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
    assert!(
        !handle
            .exchange_discovered_from_genesis(CHAIN, exchange)
            .unwrap(),
        "the reset's purge removed the rows the claim was about"
    );
}
