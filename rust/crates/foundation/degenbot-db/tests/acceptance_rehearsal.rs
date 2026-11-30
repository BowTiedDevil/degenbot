//! Milestone-one acceptance rehearsals on database copies (plan section 11.1).
//!
//! Two operator procedures are rehearsed end to end against a temporary COPY of an
//! operator database, never the operator file: the standing stop-participants
//! procedure that gates every maintenance operation, and guarded compact. Each
//! rehearsal prints the cost it measured (bytes, pages, elapsed) so the acceptance
//! record states a measurement instead of a synthetic claim.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr
)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use degenbot_db::maintenance::{maintenance_lock_path, MaintenanceGuard, ParticipantGuard};
use degenbot_db::ops::{compact_database, create_new_database, upgrade_database, UpgradeOutcome};
use degenbot_db::DbError;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;

/// An operator database with a warm market row and token metadata, checkpointed
/// and copied. Every rehearsal targets the copy; the source is compared byte for
/// byte afterwards.
fn operator_copy(dir: &Path) -> (PathBuf, PathBuf) {
    let source = dir.join("degenbot.db");
    create_new_database(&source).unwrap();
    {
        let conn = Connection::open(&source).unwrap();
        conn.execute(
            "INSERT INTO aave_v3_markets (chain_id, name, active, last_update_block)             VALUES (?1, 'Aave Ethereum Market', 1, 26130445)",
            params![CHAIN],
        )
        .unwrap();
        for index in 0..2_000_i64 {
            let address = format!("0x{:040x}", index + 1);
            conn.execute(
                "INSERT INTO erc20_tokens (chain, address, name, symbol, decimals)                 VALUES (?1, ?2, 'Token', 'TKN', 18)",
                params![CHAIN, address],
            )
            .unwrap();
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let copy = dir.join("degenbot-copy.db");
    std::fs::copy(&source, &copy).unwrap();
    (source, copy)
}

/// The row census a maintenance operation must never move.
fn census(path: &Path) -> Vec<(String, i64)> {
    let conn = Connection::open(path).unwrap();
    ["erc20_tokens", "aave_v3_markets", "aave_v3_contracts"]
        .iter()
        .map(|table| {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            ((*table).to_string(), count)
        })
        .collect()
}

fn pages(path: &Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap()
}

fn integrity(path: &Path) -> String {
    let conn = Connection::open(path).unwrap();
    conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap()
}

fn bytes(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

#[test]
fn the_stop_participants_procedure_gates_maintenance_and_admits_it_after_the_stop() {
    let dir = TempDir::new().unwrap();
    let (source, copy) = operator_copy(dir.path());
    let source_bytes = std::fs::read(&source).unwrap();
    let rows_before = census(&copy);

    let first = ParticipantGuard::acquire(&copy).unwrap();
    let second = ParticipantGuard::acquire(&copy).unwrap();
    let fence = maintenance_lock_path(&copy).display().to_string();
    let Err(refusal) = MaintenanceGuard::acquire(&copy) else {
        panic!("exclusive maintenance must be refused while participants run");
    };
    assert!(
        matches!(&refusal, DbError::MaintenanceHeld { lock_path } if lock_path == &fence),
        "the typed refusal names the held fence: {refusal:?}"
    );
    assert_eq!(
        census(&copy),
        rows_before,
        "a refused maintenance operation writes nothing"
    );
    assert_eq!(integrity(&copy), "ok");

    let started = Instant::now();
    drop(first);
    drop(second);
    let maintenance = MaintenanceGuard::acquire(&copy)
        .expect("the fence is free once every participant has stopped");
    let upgrade_cost = started.elapsed();
    assert_eq!(
        upgrade_database(&maintenance).unwrap(),
        UpgradeOutcome::AlreadyCurrent,
        "a head-stamped copy needs no migration, and the upgrade is the operation that proves it"
    );
    let compact_started = Instant::now();
    compact_database(&maintenance).unwrap();
    let compact_cost = compact_started.elapsed();
    let live_bytes = bytes(&copy);
    let live_pages = pages(&copy);
    drop(maintenance);

    assert_eq!(
        census(&copy),
        rows_before,
        "the maintenance family preserves relational state"
    );
    assert_eq!(integrity(&copy), "ok");
    assert_eq!(
        std::fs::read(&source).unwrap(),
        source_bytes,
        "the rehearsal ran on the copy; the operator file is byte-identical afterwards"
    );

    eprintln!(
        "stop-participants rehearsal: refused under two participants (fence {fence}); upgrade {upgrade_cost:?} (already current); compact {compact_cost:?}; live {live_pages} pages, {live_bytes} bytes"
    );
}

#[test]
fn compact_on_a_copy_reclaims_pages_and_never_moves_relational_state() {
    let dir = TempDir::new().unwrap();
    let (source, copy) = operator_copy(dir.path());
    let source_bytes = std::fs::read(&source).unwrap();

    {
        let conn = Connection::open(&copy).unwrap();
        for index in 0..4_000_i64 {
            let address = format!("0x{:040x}", 100_000 + index);
            conn.execute(
                "INSERT INTO erc20_tokens (chain, address, name, symbol, decimals)                 VALUES (?1, ?2, 'Churn', 'CHN', 18)",
                params![CHAIN, address],
            )
            .unwrap();
        }
        conn.execute("DELETE FROM erc20_tokens WHERE symbol = 'CHN'", [])
            .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    let rows_before = census(&copy);
    let pages_before = pages(&copy);
    let bytes_before = bytes(&copy);

    let maintenance = MaintenanceGuard::acquire(&copy).unwrap();
    let started = Instant::now();
    compact_database(&maintenance).unwrap();
    let compact_cost = started.elapsed();
    drop(maintenance);

    let pages_after = pages(&copy);
    let bytes_after = bytes(&copy);
    assert_eq!(
        census(&copy),
        rows_before,
        "VACUUM moves pages, never rows: the relational census is identical"
    );
    assert_eq!(integrity(&copy), "ok");
    assert!(
        pages_after <= pages_before,
        "compact never grows the page count ({pages_before} -> {pages_after})"
    );
    assert_eq!(
        std::fs::read(&source).unwrap(),
        source_bytes,
        "the operator file is untouched by the copy's compaction"
    );

    eprintln!(
        "compact rehearsal on a copy: {pages_before} -> {pages_after} pages, {bytes_before} -> {bytes_after} bytes, elapsed {compact_cost:?}"
    );
}
