//! The durable verification passes: the v15 relation, its write door, and the
//! trust mark a previously backfilled database earns (ADR-111 D13/D14, Q16).
//!
//! The trust mark is the answer an operator checks, so it is pinned here at the
//! storage boundary: which pass, at which block, over which scope, and when —
//! readable from a read-only handle, and unearnable by a divergent pass.
#![expect(clippy::unwrap_used)]

use degenbot_db::fixture::FixtureDb;
use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::ops::{upgrade_database, UpgradeOutcome};
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::schema::RUST_SCHEMA_VERSION;
use degenbot_db::{VerificationPass, VerificationPassKind, VerificationPassOutcome};
use rusqlite::Connection;
use tempfile::TempDir;

const CHAIN: i64 = 1;

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        rusqlite::params![name],
        |row| row.get::<_, i64>(0),
    )
    .unwrap()
        == 1
}

fn stamp(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT schema_version FROM _degenbot_db_schema_version",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn green() -> VerificationPass {
    VerificationPass {
        chain_id: CHAIN,
        kind: VerificationPassKind::FirstRunInherited,
        scope: VerificationPass::chain_scope(CHAIN),
        block_number: 21_000_000,
        verified_at_ms: 1_700_000_000_000,
        outcome: VerificationPassOutcome::Green,
        divergence_count: 0,
        report: None,
    }
}

#[test]
fn a_fresh_head_carries_the_verification_relation() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("head.db");
    let (_db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(stamp(&conn), i64::from(RUST_SCHEMA_VERSION));
    assert!(table_exists(&conn, "liquidity_verification_passes"));
    assert!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
             AND name = 'ix_liquidity_verification_passes_scope'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
            == 1,
        "the scope index ships with the relation"
    );
}

#[test]
fn a_fourteen_stamped_file_upgrades_to_the_verification_relation() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("chain.db");
    {
        let (_db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE liquidity_verification_passes; \
             UPDATE _degenbot_db_schema_version SET schema_version = 14;",
        )
        .unwrap();
    }
    let maintenance = MaintenanceGuard::acquire(&path).unwrap();
    let outcome = upgrade_database(&maintenance).unwrap();
    drop(maintenance);
    assert_eq!(
        outcome,
        UpgradeOutcome::Migrated {
            from: 14,
            to: RUST_SCHEMA_VERSION
        },
        "the pre-bump file proves the pending chain from 14 to the head"
    );
    let conn = Connection::open(&path).unwrap();
    assert_eq!(stamp(&conn), i64::from(RUST_SCHEMA_VERSION));
    assert!(
        table_exists(&conn, "liquidity_verification_passes"),
        "the upgraded file carries the relation the head DDL states"
    );
}

#[test]
fn the_write_door_records_a_pass_and_the_trust_mark_reads_it_back() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("run.db");
    {
        let (_db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    }
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        let pass = green();
        assert_eq!(db.record_verification_pass(&pass).unwrap(), 1);
        assert_eq!(
            db.latest_verification_pass(CHAIN, VerificationPassKind::FirstRunInherited)
                .unwrap(),
            Some(pass.clone())
        );
        assert_eq!(
            db.trust_mark(CHAIN).unwrap(),
            Some(pass),
            "the green first-run pass is the trust mark"
        );
    }
    let (reader, _state) = PoolUpdaterDb::open_read_only(&path).unwrap();
    assert_eq!(
        reader
            .trust_mark(CHAIN)
            .unwrap()
            .map(|pass| pass.block_number),
        Some(21_000_000),
        "a read-only handle answers the mark without writing"
    );
    assert_eq!(reader.trust_mark(CHAIN + 1).unwrap(), None);
}

#[test]
fn a_divergent_pass_records_the_differences_and_earns_no_trust_mark() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("suspect.db");
    {
        let (_db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let divergent = VerificationPass {
        outcome: VerificationPassOutcome::Divergent,
        divergence_count: 2,
        report: Some("0xpool: TickGross { tick: -120 }".to_string()),
        ..green()
    };
    db.record_verification_pass(&divergent).unwrap();
    assert_eq!(db.trust_mark(CHAIN).unwrap(), None);
    let recorded = db
        .latest_verification_pass(CHAIN, VerificationPassKind::FirstRunInherited)
        .unwrap()
        .unwrap();
    assert_eq!(recorded.divergence_count, 2);
    assert!(recorded.report.unwrap().contains("TickGross"));
    let periodic = VerificationPass {
        kind: VerificationPassKind::PeriodicFull,
        outcome: VerificationPassOutcome::Green,
        divergence_count: 0,
        report: None,
        ..green()
    };
    db.record_verification_pass(&periodic).unwrap();
    assert_eq!(
        db.trust_mark(CHAIN).unwrap(),
        None,
        "a periodic pass is not the inherited map's trust mark"
    );
}
