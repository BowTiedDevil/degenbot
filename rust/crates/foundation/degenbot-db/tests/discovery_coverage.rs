//! The durable discovery-coverage record: schema v21's column, the two doors a
//! resumed run answers ADR-120's coverage question through, and the reset that
//! retires the claim.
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
#![expect(clippy::unwrap_used)]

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

/// A v20 file carrying one exchange whose cursor states real progress: the stub
/// the upgrade is handed.
fn v20_database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    create_new_database(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys = OFF;\nDROP TABLE exchanges;\n{EXCHANGES_V20}"
    ))
    .unwrap();
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, \
         cursor_origin) VALUES (?1, ?2, 'uniswap_v3', 1, 6100, '0xf1', 'forward')",
        rusqlite::params![EXCHANGE, CHAIN],
    )
    .unwrap();
    conn.execute_batch(&format!(
        "DELETE FROM {STAMP_TABLE};\nINSERT INTO {STAMP_TABLE} (schema_version) VALUES (20);"
    ))
    .unwrap();
    path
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
