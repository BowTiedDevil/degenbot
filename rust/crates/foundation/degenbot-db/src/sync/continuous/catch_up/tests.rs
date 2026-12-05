//! Red-first acceptance for the typed atomic catch-up chunk writer (ADR-111
//! D2/D5/D7, ADR-112 D5) against real post-cutover SQLite files: the exact
//! cursor triple, the refreshed and compare-and-swapped registry mirror, the
//! typed evidence refusals, and the rollback every failure owes.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::Cell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use alloy::primitives::{B256, I256, U256};
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::aave_updater::AaveUpdaterDb;
use crate::sync::continuous::catch_up::{
    CatchUpWriter, ChunkCommitError, ChunkEvidence, RunHolder,
};
use crate::sync::continuous::{
    AavePreparation, AavePreparationTx, ChunkPreparationError, ContinuousDriver, ResumeVerdict,
    StartupObservation,
};
use crate::sync::error::{ChunkRefusal, SyncError};
use crate::sync::registry::{ContinuousObservation, RunOutcome, RunRecord, RunRegistry, RunStart};
use crate::sync::{
    ContinuousEligibility, CursorOrigin, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard,
    StopReason, TerminalDisposition,
};
use crate::DbError;

const CHAIN: u64 = 1;

fn chain_column() -> i64 {
    i64::try_from(CHAIN).unwrap()
}

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn linked(number: u64) -> ChainAnchor {
    ChainAnchor::new(CHAIN, number, hash_at(number), hash_at(number - 1)).unwrap()
}

fn on_chain(chain_id: u64, number: u64) -> ChainAnchor {
    ChainAnchor::new(chain_id, number, hash_at(number), hash_at(number - 1)).unwrap()
}

fn market(db: &Path, market_id: i64) -> ProjectionId {
    ProjectionId::aave_market(db, market_id).unwrap()
}

/// The run's write handle over the fixture's own file: production's own
/// constructor, so every window below is opened by the capability and never by
/// this test.
fn updater(db: &Path) -> AaveUpdaterDb<'static> {
    AaveUpdaterDb::open(db).unwrap().0
}

fn request(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms,
    }
}

/// A fresh post-cutover file: the schema head already carries the cursor columns,
/// so the fixture states the triple the cutover would have classified — a market
/// with no claim is a bootstrap start, and a numeric claim with no exact cursor
/// beside it is the ambiguous migrated state that needs a reset.
fn post_cutover(dir: &Path, market_id: i64, numeric: Option<i64>) -> (PathBuf, Connection) {
    let path = dir.join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    let origin = match numeric {
        None => CursorOrigin::ColdBoot,
        Some(_) => CursorOrigin::Unknown,
    };
    conn.execute(
        "INSERT INTO aave_v3_markets \
         (id, chain_id, name, active, last_update_block, cursor_origin) \
         VALUES (?1, ?2, 'market', 1, ?3, ?4)",
        params![market_id, chain_column(), numeric, origin.as_str()],
    )
    .unwrap();
    (path, conn)
}

fn set_forward(conn: &Connection, market_id: i64, height: u64, hash: B256) {
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = ?2, last_update_block_hash = ?3, \
         cursor_origin = 'forward' WHERE id = ?1",
        params![market_id, i64::try_from(height).unwrap(), rendered(hash)],
    )
    .unwrap();
}

fn acquire<'db>(
    handle: &'db AaveUpdaterDb<'db>,
    registry: &RunRegistry,
    db: &Path,
    market_id: i64,
    now_ms: i64,
) -> CatchUpWriter<'db> {
    let guard = ProjectionWriterGuard::acquire(db, &[market(db, market_id)]).unwrap();
    let holder = RunHolder::admit(handle, registry, guard, &request(now_ms)).unwrap();
    catch_up(holder)
}

/// The catch-up capability over one admitted holder, with the startup evidence a
/// baseline states: the cases below drive the chunk, its preparation, and the
/// terminal stop, none of which read that evidence.
fn catch_up(holder: RunHolder<'_>) -> CatchUpWriter<'_> {
    let finalized = holder.cursor.height().unwrap_or(0) + 2;
    let startup = StartupObservation::new(
        crate::read_session::Observation::finalized_at(
            1_000,
            i64::try_from(finalized).unwrap(),
            finalized,
        ),
        linked(finalized),
        ResumeVerdict::Canonical,
    )
    .unwrap();
    let driver = ContinuousDriver::new(holder.run.run_id());
    CatchUpWriter::over(holder, driver, startup)
}

fn cursor_row(conn: &Connection, market_id: i64) -> (Option<i64>, Option<String>, String) {
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin \
         FROM aave_v3_markets WHERE id = ?1",
        params![market_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn continuous_row(conn: &Connection, market_id: i64) -> (String, Option<i64>, Option<i64>) {
    conn.query_row(
        "SELECT continuous_eligibility, continuous_observed_finalized, \
         continuous_observed_at_ms FROM aave_v3_markets WHERE id = ?1",
        params![market_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn record(registry: &RunRegistry, conn: &Connection, db: &Path, market_id: i64) -> RunRecord {
    registry
        .load(conn, &market(db, market_id))
        .unwrap()
        .expect("a registry record")
}

fn digest(conn: &Connection, query: &str) -> String {
    let mut statement = conn.prepare(query).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for column in 0..columns {
            let value: rusqlite::types::Value = row.get(column).unwrap();
            write!(out, "{value:?},").unwrap();
        }
        out.push('\n');
    }
    out
}

/// Every row a chunk may touch: the market cursor, the run registry, and the
/// relational table the tests' closures write.
fn committed_state(conn: &Connection) -> String {
    [
        digest(conn, "SELECT * FROM aave_v3_markets ORDER BY id"),
        digest(
            conn,
            "SELECT * FROM updater_run_registry ORDER BY projection_key",
        ),
        digest(conn, "SELECT * FROM aave_v3_users ORDER BY id"),
    ]
    .join("\n")
}

fn apply_user(conn: &Connection, user_id: i64, market_id: i64) {
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
         stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (?1, ?2, ?3, 0, 0, NULL, NULL, '0')",
        params![user_id, market_id, format!("0x{user_id:040x}")],
    )
    .unwrap();
}

#[test]
fn a_cold_boot_chunk_commits_the_range_end_triple_and_the_registry_mirror() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();

    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    assert_eq!(writer.cursor().origin(), CursorOrigin::ColdBoot);
    assert_eq!(writer.cursor().height(), None);
    assert_eq!(writer.cursor().chain_id(), CHAIN);

    let committed = writer
        .chunk(ChunkEvidence::new(linked(1000), linked(1010)))
        .unwrap()
        .commit(|_conn| Ok(()), 1_500)
        .unwrap();

    assert_eq!(committed.cursor().origin(), CursorOrigin::Forward);
    assert_eq!(committed.cursor().height(), Some(1010));
    assert_eq!(committed.cursor().hash(), Some(hash_at(1010)));
    assert_eq!(writer.cursor(), committed.cursor());

    assert_eq!(
        cursor_row(&conn, 1),
        (
            Some(1010),
            Some(rendered(hash_at(1010))),
            "forward".to_string()
        ),
        "the numeric range end is the terminal height, never a last event position"
    );

    let mirrored = record(&registry, &conn, &db, 1);
    assert_eq!(mirrored.cursor, Some(1010));
    assert_eq!(mirrored.cursor_hash, Some(rendered(hash_at(1010))));
    assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(mirrored.lifecycle, Lifecycle::CatchingUp);
    assert_eq!(mirrored.heartbeat_at_ms, Some(1_500));
    assert_eq!(mirrored.run_id, Some(committed.record().run_id.unwrap()));
    assert_eq!(mirrored.evidence.rows, None, "backfill writes no evidence");
    assert_eq!(mirrored.evidence.checkpoint, None);
    assert_eq!(
        continuous_row(&conn, 1),
        ("not_evaluated".to_string(), None, None),
        "backfill claims no continuous eligibility"
    );
    assert_eq!(
        mirrored.continuous.eligibility,
        ContinuousEligibility::NotEvaluated
    );
}

#[test]
fn a_forward_chunk_continues_the_stored_terminal_hash() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();

    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    assert_eq!(writer.cursor().origin(), CursorOrigin::Forward);
    assert_eq!(writer.cursor().height(), Some(1000));

    writer
        .chunk(ChunkEvidence::new(linked(1001), linked(1030)))
        .unwrap()
        .commit(|_conn| Ok(()), 2_000)
        .unwrap();

    assert_eq!(
        cursor_row(&conn, 1),
        (
            Some(1030),
            Some(rendered(hash_at(1030))),
            "forward".to_string()
        )
    );
    let mirrored = record(&registry, &conn, &db, 1);
    assert_eq!(mirrored.cursor, Some(1030));
    assert_eq!(mirrored.cursor_hash, Some(rendered(hash_at(1030))));
    assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Forward));
}

#[test]
fn an_empty_relational_chunk_commits_and_needs_no_legacy_evidence() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    writer
        .chunk(ChunkEvidence::new(linked(500), linked(500)))
        .unwrap()
        .commit(|_conn| Ok(()), 1_100)
        .unwrap();

    assert_eq!(cursor_row(&conn, 1).0, Some(500));
}

#[test]
fn the_relational_apply_shares_the_chunk_transaction() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let applied = Cell::new(false);

    writer
        .chunk(ChunkEvidence::new(linked(700), linked(720)))
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 1, 1);
                applied.set(true);
                Ok(())
            },
            1_200,
        )
        .unwrap();

    assert!(applied.get());
    let users: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |row| row.get(0))
        .unwrap();
    assert_eq!(users, 1, "the apply committed with the cursor");
    assert_eq!(cursor_row(&conn, 1).0, Some(720));
}

#[test]
fn acquisition_repairs_a_stale_registry_mirror_from_the_market_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(130));
    set_forward(&conn, 1, 130, hash_at(130));
    conn.execute(
        "UPDATE aave_v3_markets SET continuous_eligibility = 'eligible', \
         continuous_observed_finalized = 128, continuous_observed_at_ms = 999 WHERE id = 1",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO updater_run_registry (projection_key, database_identity, lifecycle, \
         stop_reason, cursor, cursor_hash, cursor_origin, heartbeat_at_ms, disposition, \
         continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms, \
         record_origin, record_version) \
         VALUES (?1, 'identity', 'stopped', 'target_complete', 99, ?2, 'forward', 10, \
         'clean', 'continuous_reset_required', NULL, NULL, 'run_owned', 4)",
        params!["aave-market:1", rendered(hash_at(99))],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();

    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    assert_eq!(writer.cursor().height(), Some(130));
    assert_eq!(
        writer.cursor().continuous(),
        &ContinuousObservation {
            eligibility: ContinuousEligibility::Eligible,
            observed_finalized: Some(128),
            observed_at_ms: Some(999),
        }
    );
    let mirrored = record(&registry, &conn, &db, 1);
    assert_eq!(
        mirrored.cursor,
        Some(130),
        "the mirror is refreshed from the authoritative row, not the previous mirror"
    );
    assert_eq!(mirrored.cursor_hash, Some(rendered(hash_at(130))));
    assert_eq!(mirrored.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(
        mirrored.continuous,
        ContinuousObservation {
            eligibility: ContinuousEligibility::Eligible,
            observed_finalized: Some(128),
            observed_at_ms: Some(999),
        },
        "the mirror carries the row's continuous observation too"
    );
    assert_eq!(mirrored.predecessor_run_id, None);

    writer
        .chunk(ChunkEvidence::new(linked(131), linked(140)))
        .unwrap()
        .commit(|_conn| Ok(()), 1_500)
        .unwrap();
    assert_eq!(
        continuous_row(&conn, 1),
        ("eligible".to_string(), Some(128), Some(999)),
        "backfill never rewrites the market's continuous columns"
    );
}

#[test]
fn an_unknown_origin_refuses_toward_reset() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = post_cutover(dir.path(), 1, Some(120));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    assert_eq!(writer.cursor().origin(), CursorOrigin::Unknown);

    let error = writer
        .chunk(ChunkEvidence::new(linked(121), linked(130)))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::ResetRequired,
            ..
        }
    ));
    assert_eq!(
        ChunkRefusal::ResetRequired.stop_reason(),
        StopReason::ResetRequired
    );
}

#[test]
fn a_continuous_origin_is_not_a_catch_up_claim() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    set_forward(&conn, 1, 100, hash_at(100));
    conn.execute(
        "UPDATE aave_v3_markets SET cursor_origin = 'continuous' WHERE id = 1",
        [],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let error = writer
        .chunk(ChunkEvidence::new(linked(101), linked(110)))
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::Unknown { field, .. } if field == "aave_v3_markets.cursor_origin"
        ),
        "a continuous claim is not a catch-up claim, got {error:?}"
    );
    assert_eq!(cursor_row(&conn, 1).0, Some(100), "nothing moved");
}

#[test]
fn a_chunk_that_does_not_advance_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let overlap = writer
        .chunk(ChunkEvidence::new(linked(1000), linked(1010)))
        .unwrap_err();
    assert!(matches!(
        overlap,
        SyncError::Refused {
            refusal: ChunkRefusal::NotForward {
                first: 1000,
                stored: 1000
            },
            ..
        }
    ));
    assert_eq!(
        ChunkRefusal::NotForward {
            first: 1000,
            stored: 1000
        }
        .stop_reason(),
        StopReason::InternalFailure
    );
}

#[test]
fn a_chunk_on_another_chain_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let first = writer
        .chunk(ChunkEvidence::new(on_chain(5, 1001), linked(1010)))
        .unwrap_err();
    assert!(matches!(
        first,
        SyncError::Refused {
            refusal: ChunkRefusal::FirstChain {
                chain: 5,
                market: 1
            },
            ..
        }
    ));

    let terminal = writer
        .chunk(ChunkEvidence::new(linked(1001), on_chain(5, 1010)))
        .unwrap_err();
    assert!(matches!(
        terminal,
        SyncError::Refused {
            refusal: ChunkRefusal::TerminalChain {
                chain: 5,
                market: 1
            },
            ..
        }
    ));
}

#[test]
fn a_chunk_that_does_not_build_on_the_stored_hash_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let forked = ChainAnchor::new(CHAIN, 1001, hash_at(1001), hash_at(999)).unwrap();
    let error = writer
        .chunk(ChunkEvidence::new(forked, linked(1010)))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::ParentMismatch { parent, expected },
            ..
        } if parent == hash_at(999) && expected == hash_at(1000)
    ));
}

#[test]
fn a_forward_claim_without_its_terminal_hash_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block_hash = NULL WHERE id = 1",
        [],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let error = writer
        .chunk(ChunkEvidence::new(linked(1001), linked(1010)))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::ForwardClaim {
                height: Some(1000),
                hash: None
            },
            ..
        }
    ));
}

#[test]
fn the_activation_stamp_beside_a_cold_boot_origin_is_inert_and_the_commit_replaces_it() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = 40 WHERE id = 1",
        [],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    assert_eq!(writer.cursor().origin(), CursorOrigin::ColdBoot);

    writer
        .chunk(ChunkEvidence::new(linked(1000), linked(1010)))
        .unwrap()
        .commit(|_conn| Ok(()), 1_500)
        .unwrap();

    assert_eq!(
        cursor_row(&conn, 1),
        (
            Some(1010),
            Some(rendered(hash_at(1010))),
            "forward".to_string()
        ),
        "the deployment stamp is not a completeness claim: the first chunk commits over it"
    );
}

#[test]
fn a_terminal_hash_beside_a_cold_boot_origin_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    conn.execute(
        &format!(
            "UPDATE aave_v3_markets SET last_update_block_hash = '{}' WHERE id = 1",
            rendered(hash_at(40))
        ),
        [],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let error = writer
        .chunk(ChunkEvidence::new(linked(1000), linked(1010)))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::ColdBootClaim {
                height: None,
                hash: Some(_)
            },
            ..
        }
    ));
}

#[test]
fn a_terminal_block_below_the_first_block_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let error = writer
        .chunk(ChunkEvidence::new(linked(900), linked(800)))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::TerminalBelowFirst {
                first: 900,
                terminal: 800
            },
            ..
        }
    ));
}

#[test]
fn a_failing_apply_rolls_back_the_relational_and_cursor_writes() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = committed_state(&conn);

    let error = writer
        .chunk(ChunkEvidence::new(linked(600), linked(610)))
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7, 1);
                Err(DbError::Decode("relational apply failed".to_string()))
            },
            1_400,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Decode(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.cursor().height(), None);
}

#[test]
fn a_moved_market_cursor_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(1001), linked(1010)))
        .unwrap();
    set_forward(&conn, 1, 1200, hash_at(1200));
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_conn| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(1000)
                    && moved.expected.origin == Some(CursorOrigin::Forward)
                    && moved.current.height == Some(1200)
                    && moved.current.origin == Some(CursorOrigin::Forward)
        ),
        "a moved cursor is distinct from a superseded writer, got {error:?}"
    );
    assert!(!applied.get(), "the apply must not run on a moved cursor");
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.cursor().height(), Some(1000));
}

#[test]
fn a_superseded_run_identity_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(1001), linked(1010)))
        .unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242 \
         WHERE projection_key = 'aave-market:1'",
        [],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_conn| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::StaleWriter { .. }));
    assert!(
        !applied.get(),
        "the apply must not run for a superseded run"
    );
    assert_eq!(committed_state(&conn), before);
    assert_eq!(cursor_row(&conn, 1).0, Some(1000));
}

#[test]
fn a_replaced_fence_rolls_back_every_write() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(800), linked(810)))
        .unwrap();
    let path = market(&db, 1).lock_path();
    std::fs::remove_file(&path).unwrap();
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)
        .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_conn| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::FenceCompromised { .. }),
        "a recreated fence is compromised, got {error:?}"
    );
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_missing_fence_rolls_back_every_write() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(800), linked(810)))
        .unwrap();
    std::fs::remove_file(market(&db, 1).lock_path()).unwrap();
    let before = committed_state(&conn);

    let error = chunk.commit(|_conn| Ok(()), 2_000).unwrap_err();

    assert!(matches!(error, SyncError::FenceCompromised { .. }));
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_clean_terminal_stop_lands_the_outcome_and_releases_the_fence() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    writer
        .chunk(ChunkEvidence::new(linked(100), linked(110)))
        .unwrap()
        .commit(|_conn| Ok(()), 1_500)
        .unwrap();

    let records = writer
        .stop(
            RunOutcome {
                reason: StopReason::TargetComplete,
                last_error: None,
            },
            3_000,
        )
        .unwrap();

    assert_eq!(records.len(), 1);
    let stopped = &records[0];
    assert_eq!(stopped.lifecycle, Lifecycle::Stopped);
    assert_eq!(stopped.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(stopped.disposition, TerminalDisposition::Clean);
    assert_eq!(stopped.stopped_at_ms, Some(3_000));
    assert_eq!(stopped.cursor, Some(110));
    assert_eq!(stopped.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(record(&registry, &conn, &db, 1), *stopped);
    assert_eq!(cursor_row(&conn, 1).0, Some(110), "a stop moves no cursor");

    ProjectionWriterGuard::acquire_with_retry(&db, &[market(&db, 1)], Duration::ZERO)
        .expect("the writer's fence is released when it stops");
}

#[test]
fn a_guard_that_is_not_one_aave_market_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();

    let pool = ProjectionId::pool_exchange(&db, 1, 1).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[pool]).unwrap();
    let error = RunHolder::admit(&updater(&db), &registry, guard, &request(1_000)).unwrap_err();
    assert!(matches!(error, SyncError::ScopeShape { .. }));

    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1), market(&db, 2)]).unwrap();
    let error = RunHolder::admit(&updater(&db), &registry, guard, &request(1_000)).unwrap_err();
    assert!(matches!(error, SyncError::ScopeShape { .. }));

    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a refused acquisition writes no run record");
}

#[test]
fn a_backward_or_replayed_whole_chunk_is_already_advanced() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let replayed = writer
        .chunk(ChunkEvidence::new(linked(1000), linked(1000)))
        .unwrap_err();
    assert!(matches!(
        replayed,
        SyncError::Refused {
            refusal: ChunkRefusal::AlreadyAdvanced {
                terminal: 1000,
                stored: 1000
            },
            ..
        }
    ));

    let backward = writer
        .chunk(ChunkEvidence::new(linked(900), linked(950)))
        .unwrap_err();
    assert!(matches!(
        backward,
        SyncError::Refused {
            refusal: ChunkRefusal::AlreadyAdvanced {
                terminal: 950,
                stored: 1000
            },
            ..
        }
    ));
    assert_eq!(
        ChunkRefusal::AlreadyAdvanced {
            terminal: 950,
            stored: 1000
        }
        .stop_reason(),
        StopReason::AlreadyAdvanced
    );
}

#[test]
fn the_stored_height_plus_one_is_a_forward_chunk() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    writer
        .chunk(ChunkEvidence::new(linked(1001), linked(1001)))
        .unwrap()
        .commit(|_conn| Ok(()), 2_000)
        .unwrap();

    assert_eq!(cursor_row(&conn, 1).0, Some(1001));
}

#[test]
fn a_height_gap_with_the_matching_parent_hash_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    let gap = ChainAnchor::new(CHAIN, 1002, hash_at(1002), hash_at(1000)).unwrap();
    let error = writer
        .chunk(ChunkEvidence::new(gap, linked(1010)))
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Refused {
            refusal: ChunkRefusal::Gap {
                first: 1002,
                stored: 1000
            },
            ..
        }
    ));
}

#[test]
fn a_zero_stored_forward_hash_is_malformed() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block_hash = ?1 WHERE id = 1",
        params![rendered(B256::ZERO)],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();

    let error = RunHolder::admit(&updater(&db), &registry, guard, &request(1_000)).unwrap_err();

    assert!(
        matches!(error, SyncError::Unknown { field, .. } if field == "aave_v3_markets.last_update_block_hash"),
        "the zero hash names no block, got {error:?}"
    );
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a refused acquisition leaves no run record");
}

#[test]
fn a_chain_move_after_chunk_creation_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(600), linked(610)))
        .unwrap();
    conn.execute("UPDATE aave_v3_markets SET chain_id = 5 WHERE id = 1", [])
        .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_conn| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.chain == Some(CHAIN) && moved.current.chain == Some(5)
        ),
        "a chain move is a moved cursor, got {error:?}"
    );
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_chain_move_during_the_apply_rolls_the_chunk_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(700), linked(710)))
        .unwrap();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply
                    .fixture_connection()
                    .execute("UPDATE aave_v3_markets SET chain_id = 5 WHERE id = 1", [])
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::CursorMoved(_)));
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn an_origin_move_during_the_apply_rolls_the_chunk_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(1000));
    set_forward(&conn, 1, 1000, hash_at(1000));
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(1001), linked(1010)))
        .unwrap();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply
                    .fixture_connection()
                    .execute(
                        "UPDATE aave_v3_markets SET cursor_origin = 'continuous' WHERE id = 1",
                        [],
                    )
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::CursorMoved(_)),
        "an origin the apply moved is a moved cursor, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the origin-conditioned compare-and-swap rolls the apply back too"
    );
}

#[test]
fn a_registry_only_cursor_move_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(400), linked(410)))
        .unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET cursor = 399, cursor_hash = ?1 WHERE projection_key = 'aave-market:1'",
        params![rendered(hash_at(399))],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_conn| {
                applied.set(true);
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.chain.is_none()
                    && moved.expected.height.is_none()
                    && moved.current.height == Some(399)
        ),
        "a moved mirror is a moved cursor, got {error:?}"
    );
    assert!(!applied.get(), "a mismatched mirror never advances");
    assert_eq!(committed_state(&conn), before);
    assert_eq!(cursor_row(&conn, 1), (None, None, "cold_boot".to_string()));
}

#[test]
fn a_registry_cursor_move_during_the_apply_rolls_the_chunk_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(400), linked(410)))
        .unwrap();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply
                    .fixture_connection()
                    .execute(
                        "UPDATE updater_run_registry SET cursor = 399, cursor_hash = ?1 \
                         WHERE projection_key = 'aave-market:1'",
                        params![rendered(hash_at(399))],
                    )
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved) if moved.current.height == Some(399)
        ),
        "the last-before-commit registry write catches the move, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the closure's registry move rolls back with the chunk"
    );
    assert_eq!(cursor_row(&conn, 1), (None, None, "cold_boot".to_string()));
}

#[test]
fn a_run_identity_move_during_the_apply_rolls_the_chunk_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(450), linked(460)))
        .unwrap();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply
                    .fixture_connection()
                    .execute(
                        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242 \
                         WHERE projection_key = 'aave-market:1'",
                        [],
                    )
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::StaleWriter { .. }),
        "the last-before-commit registry write catches the supersession, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the closure's identity move rolls back with the chunk"
    );
}

#[test]
fn a_fence_replacement_during_the_apply_rolls_back_every_write() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(800), linked(810)))
        .unwrap();
    let path = market(&db, 1).lock_path();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 3, 1);
                std::fs::remove_file(&path).unwrap();
                std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::FenceCompromised { .. }),
        "a fence replaced during the apply is compromised, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the relational and registry writes roll back with the fence refusal"
    );
}

#[test]
fn a_mirror_refresh_failure_rolls_back_the_new_run_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, Some(130));
    set_forward(&conn, 1, 130, hash_at(130));
    conn.execute_batch(
        "CREATE TRIGGER refuse_mirror_refresh BEFORE INSERT ON updater_run_registry
         WHEN NEW.cursor IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'mirror refresh refused'); END;",
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();

    let error = RunHolder::admit(&updater(&db), &registry, guard, &request(1_000)).unwrap_err();

    assert!(matches!(error, SyncError::Db(_)), "got {error:?}");
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "the admitted run row rolls back with the refresh");
}

#[test]
fn a_cursor_that_moves_during_the_apply_rolls_the_chunk_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(300), linked(310)))
        .unwrap();
    let before = committed_state(&conn);

    let error = chunk
        .commit(
            |apply| {
                apply
                    .fixture_connection()
                    .execute(
                        "UPDATE aave_v3_markets SET last_update_block = 250 WHERE id = 1",
                        [],
                    )
                    .unwrap();
                Ok(())
            },
            2_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::CursorMoved(_)),
        "a cursor the apply moved is a moved cursor, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the compare-and-swap failure rolls the apply back too"
    );
    assert_eq!(writer.cursor().height(), None);
}

/// A protocol apply that refuses after writing keeps its OWN error type through
/// the typed commit form, and the refusal rolls the chunk back: the concrete
/// protocol failure is preserved instead of being flattened into a database
/// sentinel the caller would have to decode again.
#[test]
fn a_typed_apply_refusal_keeps_its_own_error_and_rolls_the_chunk_back() {
    #[derive(Debug, PartialEq, Eq)]
    enum ProtocolRefusal {
        VerificationFailed(u64),
    }

    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = committed_state(&conn);

    let error = writer
        .chunk(ChunkEvidence::new(linked(800), linked(810)))
        .unwrap()
        .commit_with(
            |apply| {
                apply_user(apply.fixture_connection(), 1, 1);
                Err::<(), ProtocolRefusal>(ProtocolRefusal::VerificationFailed(810))
            },
            1_200,
        )
        .unwrap_err();

    match error {
        ChunkCommitError::Apply(ProtocolRefusal::VerificationFailed(height)) => {
            assert_eq!(
                height, 810,
                "the protocol's own refusal survives the commit"
            );
        }
        other => panic!("a refused apply must keep the protocol's error, got {other:?}"),
    }
    assert_eq!(
        committed_state(&conn),
        before,
        "a refused apply rolls its relational writes back with the chunk"
    );
    assert_eq!(writer.cursor().height(), None, "the cursor never moved");
}

/// The capability's own refusals stay `SyncError` through the typed commit: a
/// cursor the chunk expected that has moved is coordination, never a protocol
/// apply failure, and the closure never runs.
#[test]
fn a_coordination_refusal_stays_a_sync_error_and_never_runs_the_apply() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let chunk = writer
        .chunk(ChunkEvidence::new(linked(400), linked(410)))
        .unwrap();
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = 380 WHERE id = 1",
        [],
    )
    .unwrap();
    let applied = Cell::new(false);

    let error = chunk
        .commit_with(
            |_transaction| {
                applied.set(true);
                Ok::<(), std::convert::Infallible>(())
            },
            1_300,
        )
        .unwrap_err();

    assert!(
        matches!(error, ChunkCommitError::Sync(SyncError::CursorMoved(_))),
        "a moved cursor is the capability's own refusal, got {error:?}"
    );
    assert!(!applied.get(), "a stale chunk never reaches the apply");
}

/// The typed apply is the chunk's own view of its transaction: a write through
/// one door is readable through another before the commit, and lands with it.
#[test]
fn a_typed_apply_reads_its_own_uncommitted_writes() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, '0xu1')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_assets \
            (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
             v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
             borrow_index, borrow_rate) \
         VALUES (1, 1, 1, 1, 1, 1, 1, '0', '0', '1', '0')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
         stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (1, 1, '0xuser', 0, 0, NULL, NULL, '0')",
        [],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let read_back = Cell::new(None);

    writer
        .chunk(ChunkEvidence::new(linked(500), linked(510)))
        .unwrap()
        .commit(
            |apply| {
                let position_id = apply.get_or_create_collateral_position(1, 1)?;
                let (balance, last_index) = apply.apply_scaled_token_balance_delta_with_current(
                    crate::schema::ScaledTokenPosition::Collateral,
                    position_id,
                    U256::ZERO,
                    None,
                    I256::try_from(500_u64).unwrap(),
                    U256::from(7),
                )?;
                assert_eq!(balance, U256::from(500_u64));
                assert_eq!(last_index, Some(U256::from(7)));
                read_back.set(
                    apply.position_state(
                        crate::schema::ScaledTokenPosition::Collateral,
                        position_id,
                    )?,
                );
                Ok(())
            },
            1_100,
        )
        .unwrap();

    assert_eq!(
        read_back.take(),
        Some((Some("500".to_string()), Some("7".to_string()))),
        "a typed read sees the write its own apply just made"
    );
    let stored: (String, Option<String>) = conn
        .query_row(
            "SELECT balance, last_index FROM aave_v3_collateral_positions WHERE user_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, ("500".to_string(), Some("7".to_string())));
}

/// A typed door's own refusal is the protocol's, and it rolls the chunk's
/// relational writes and cursor back together — including the writes the same
/// apply already made successfully.
#[test]
fn a_typed_door_refusal_rolls_the_chunk_back_with_its_own_error() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = committed_state(&conn);

    let error = writer
        .chunk(ChunkEvidence::new(linked(600), linked(610)))
        .unwrap()
        .commit_with(
            |apply| {
                let token = apply.get_or_create_erc20_token(1, "0xrolledback", None, None, None)?;
                assert!(token > 0, "the apply's first typed write lands");
                apply.apply_contract_revision_updated(1, "POOL", 2)
            },
            1_200,
        )
        .unwrap_err();

    assert!(
        matches!(error, ChunkCommitError::Apply(DbError::MissingRow(_))),
        "the typed door's own refusal reaches the caller unchanged, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "a refused typed write leaves the cursor and the registry where they were"
    );
    let rolled_back: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM erc20_tokens WHERE address = '0xrolledback'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        rolled_back, 0,
        "the apply's successful typed write rolls back with the refused one"
    );
    assert_eq!(writer.cursor().height(), None);
}

/// The verification read seam on the chunk's own transaction sees the rows the
/// apply has written and not yet committed.
#[test]
fn the_typed_apply_serves_the_verification_reads_its_own_writes() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
         stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (1, 1, '0xuser', 0, 0, NULL, NULL, '0')",
        [],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let observed = Cell::new(None);

    writer
        .chunk(ChunkEvidence::new(linked(700), linked(710)))
        .unwrap()
        .commit(
            |apply| {
                let underlying =
                    apply.get_or_create_erc20_token(1, "0xunderlying", None, None, None)?;
                let a_token = apply.get_or_create_erc20_token(1, "0xatoken", None, None, None)?;
                let v_token = apply.get_or_create_erc20_token(1, "0xvtoken", None, None, None)?;
                apply
                    .apply_reserve_initialized(1, underlying, a_token, 1, v_token, 1, None, None)?;
                apply.get_or_create_collateral_position(1, 1)?;
                let rows = apply.verification_position_rows(
                    1,
                    crate::schema::ScaledTokenPosition::Collateral,
                    None,
                )?;
                observed.set(Some(
                    rows.into_iter()
                        .map(|row| (row.user_address, row.token_address, row.balance))
                        .collect::<Vec<_>>(),
                ));
                Ok(())
            },
            1_100,
        )
        .unwrap();

    assert_eq!(
        observed.take(),
        Some(vec![(
            "0xuser".to_string(),
            "0xatoken".to_string(),
            "0".to_string()
        )]),
        "the verification read sees the chunk's uncommitted position row"
    );
}

/// The typed commit form renders its halves as they are: a protocol refusal
/// states its own message, and a coordination refusal states the capability's.
#[test]
fn the_typed_commit_error_states_the_half_that_failed() {
    let apply: ChunkCommitError<&str> = ChunkCommitError::Apply("diverged at 810");
    assert_eq!(apply.to_string(), "diverged at 810");
    let sync: ChunkCommitError<&str> = ChunkCommitError::Sync(SyncError::NoScopes);
    assert_eq!(sync.to_string(), SyncError::NoScopes.to_string());
    assert!(std::error::Error::source(&apply).is_none());
}

// ── the preparation phase (M1.8d) ─────────────────────────────────────────
//
// A chunk's seed reads and interns in a short transaction of its own, minted by
// the writer and closed before the driver returns to its chain reads. These
// tests hold that capability to its contract: it commits what it interned and
// nothing else, it refuses rather than write on stale state, and every refusal
// rolls the interning back whole.

fn user_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM aave_v3_users", [], |row| row.get(0))
        .unwrap()
}

fn token_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM erc20_tokens", [], |row| row.get(0))
        .unwrap()
}

fn asset_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM aave_v3_assets", [], |row| row.get(0))
        .unwrap()
}

fn position_count(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM aave_v3_collateral_positions",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// The writer's coordination progress: the authoritative market row and the run
/// registry. A preparation may move neither.
fn progress_state(conn: &Connection) -> String {
    [
        digest(conn, "SELECT * FROM aave_v3_markets ORDER BY id"),
        digest(
            conn,
            "SELECT * FROM updater_run_registry ORDER BY projection_key",
        ),
    ]
    .join("\n")
}

/// One seed-shaped preparation: a reserve's three token rows and asset row, a
/// demanded user, and that user's collateral position — the identities the chunk
/// seed interns, in its own order.
fn interning_preparation(prepare: &AavePreparationTx<'_>) -> Result<(), DbError> {
    let underlying =
        prepare.intern_erc20_token(chain_column(), "0xunderlying", None, None, None)?;
    let a_token = prepare.intern_erc20_token(chain_column(), "0xatoken", None, None, None)?;
    let v_token = prepare.intern_erc20_token(chain_column(), "0xvtoken", None, None, None)?;
    let asset = prepare.intern_reserve(crate::sync::ReserveIdentity {
        market_id: 1,
        underlying_id: underlying,
        a_token_id: a_token,
        a_token_revision: 1,
        v_token_id: v_token,
        v_token_revision: 1,
        gho_link_token_id: None,
    })?;
    let user = prepare.intern_user(1, "0xuser")?;
    prepare.intern_position(crate::schema::ScaledTokenPosition::Collateral, user, asset)?;
    Ok(())
}

/// The market's contract rows as stored, ordered by role name.
fn contract_rows(conn: &Connection) -> Vec<(String, String, Option<i64>)> {
    let mut statement = conn
        .prepare("SELECT name, address, revision FROM aave_v3_contracts ORDER BY name")
        .unwrap();
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap();
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

/// The cold boot's interning: the two proxy roles `bootstrap_pool_contracts`
/// resolves over RPC, then interns in one preparation window.
fn bootstrap_interning(prepare: &AavePreparationTx<'_>) -> Result<(), DbError> {
    prepare.intern_contract_role(1, "POOL", "0xpool", Some(11))?;
    prepare.intern_contract_role(1, "POOL_CONFIGURATOR", "0xconfigurator", Some(8))?;
    Ok(())
}

#[test]
fn a_preparation_interns_the_bootstrap_roles_once_and_never_rewrites_them() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = progress_state(&conn);

    writer
        .prepare(bootstrap_interning)
        .expect("the bootstrap preparation commits");
    assert_eq!(
        contract_rows(&conn),
        vec![
            ("POOL".to_string(), "0xpool".to_string(), Some(11)),
            (
                "POOL_CONFIGURATOR".to_string(),
                "0xconfigurator".to_string(),
                Some(8)
            ),
        ],
        "the resolved roles are interned with the revisions resolution read"
    );

    // The chunk loop re-encounters the same ProxyCreated events and interns them
    // again in its own window: nothing lands twice, and the first resolution's
    // revisions stay canonical.
    let inserted = writer
        .prepare(|prepare| {
            Ok::<Vec<bool>, DbError>(vec![
                prepare.intern_contract_role(1, "POOL", "0xpool", Some(99))?,
                prepare.intern_contract_role(1, "POOL_CONFIGURATOR", "0xrotated", Some(99))?,
            ])
        })
        .expect("the re-encounter preparation commits");
    assert_eq!(
        inserted,
        vec![false, true],
        "the same role is found; a different address is a new row"
    );
    assert_eq!(
        contract_rows(&conn),
        vec![
            ("POOL".to_string(), "0xpool".to_string(), Some(11)),
            (
                "POOL_CONFIGURATOR".to_string(),
                "0xconfigurator".to_string(),
                Some(8)
            ),
            (
                "POOL_CONFIGURATOR".to_string(),
                "0xrotated".to_string(),
                Some(99)
            ),
        ],
        "a pre-existing role keeps its stored revision"
    );
    assert_eq!(
        cursor_row(&conn, 1),
        (None, None, "cold_boot".to_string()),
        "interning a bootstrap role advances no cursor"
    );
    assert_eq!(progress_state(&conn), before, "the market row is untouched");
}

#[test]
fn a_refused_bootstrap_preparation_rolls_back_every_resolved_role() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = progress_state(&conn);

    let error = writer
        .prepare(|prepare| {
            bootstrap_interning(prepare)?;
            Err::<(), DbError>(DbError::Decode(
                "the bootstrap refused after its interning".to_string(),
            ))
        })
        .unwrap_err();

    assert!(
        matches!(error, ChunkPreparationError::Prepare(DbError::Decode(_))),
        "the bootstrap's own failure is the body's, got {error:?}"
    );
    assert!(
        contract_rows(&conn).is_empty(),
        "a refused window inserts none of the resolved roles"
    );
    assert_eq!(progress_state(&conn), before);
}

#[test]
fn a_preparation_commits_its_identities_and_leaves_progress_alone() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = progress_state(&conn);
    let before_record = record(&registry, &conn, &db, 1);

    writer
        .prepare(interning_preparation)
        .expect("the interning preparation commits");

    assert_eq!(user_count(&conn), 1, "the demanded user is interned");
    assert_eq!(asset_count(&conn), 1, "the reserve's asset row is interned");
    assert_eq!(
        token_count(&conn),
        3,
        "the reserve's token rows are interned"
    );
    assert_eq!(position_count(&conn), 1, "the user's position is interned");
    assert_eq!(
        cursor_row(&conn, 1),
        (None, None, "cold_boot".to_string()),
        "a preparation never advances the cursor"
    );
    let after_record = record(&registry, &conn, &db, 1);
    assert_eq!(
        after_record.record_version, before_record.record_version,
        "a preparation writes no registry record"
    );
    assert_eq!(after_record.cursor, before_record.cursor);
    assert_eq!(after_record.cursor_origin, before_record.cursor_origin);
    assert_eq!(after_record.lifecycle, before_record.lifecycle);
    assert_eq!(progress_state(&conn), before, "the market row is untouched");

    // The transaction committed BEFORE the phase returned: a second connection to
    // the same file sees the interned rows.
    let observer = Connection::open(&db).unwrap();
    assert_eq!(user_count(&observer), 1);
    assert_eq!(asset_count(&observer), 1);
}

#[test]
fn a_refused_preparation_rolls_back_every_identity_it_interned() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = progress_state(&conn);

    let error = writer
        .prepare(|prepare| {
            interning_preparation(prepare)?;
            Err::<(), DbError>(DbError::Decode(
                "the seed refused after its interning".to_string(),
            ))
        })
        .unwrap_err();

    assert!(
        matches!(error, ChunkPreparationError::Prepare(DbError::Decode(_))),
        "the seed's own failure is the body's, got {error:?}"
    );
    assert_eq!(token_count(&conn), 0, "the interned tokens roll back");
    assert_eq!(asset_count(&conn), 0, "the interned reserve rolls back");
    assert_eq!(user_count(&conn), 0, "the interned user rolls back");
    assert_eq!(position_count(&conn), 0, "the interned position rolls back");
    assert_eq!(progress_state(&conn), before);
}

#[test]
fn a_fence_replaced_during_a_preparation_rolls_back_its_interning() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    let before = progress_state(&conn);

    let error = writer
        .prepare(|prepare| {
            interning_preparation(prepare)?;
            let path = market(&db, 1).lock_path();
            std::fs::remove_file(&path).unwrap();
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&path)
                .unwrap();
            Ok::<(), DbError>(())
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            ChunkPreparationError::Sync(SyncError::FenceCompromised { .. })
        ),
        "a recreated fence is compromised, got {error:?}"
    );
    assert_eq!(
        user_count(&conn),
        0,
        "the fence refusal rolls the interning back"
    );
    assert_eq!(token_count(&conn), 0);
    assert_eq!(progress_state(&conn), before);
}

#[test]
fn a_moved_cursor_refuses_the_preparation_before_its_body_runs() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    set_forward(&conn, 1, 1_000, hash_at(1_000));
    let before = progress_state(&conn);
    let ran = Cell::new(false);

    let error = writer
        .prepare(|_prepare| {
            ran.set(true);
            Ok::<(), DbError>(())
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            ChunkPreparationError::Sync(SyncError::CursorMoved(_))
        ),
        "a moved authoritative cursor refuses the phase, got {error:?}"
    );
    assert!(!ran.get(), "a stale preparation never runs its body");
    assert_eq!(progress_state(&conn), before);
}

#[test]
fn a_moved_registry_mirror_refuses_the_preparation_before_its_body_runs() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    conn.execute(
        "UPDATE updater_run_registry SET cursor = 399, cursor_hash = ?1 \
         WHERE projection_key = 'aave-market:1'",
        params![rendered(hash_at(399))],
    )
    .unwrap();
    let before = progress_state(&conn);
    let ran = Cell::new(false);

    let error = writer
        .prepare(|_prepare| {
            ran.set(true);
            Ok::<(), DbError>(())
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            ChunkPreparationError::Sync(SyncError::CursorMoved(_))
        ),
        "a moved mirror is a moved cursor, got {error:?}"
    );
    assert!(!ran.get(), "a mismatched mirror never runs the body");
    assert_eq!(progress_state(&conn), before);
}

#[test]
fn a_superseded_run_refuses_the_preparation_before_its_body_runs() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242 \
         WHERE projection_key = 'aave-market:1'",
        [],
    )
    .unwrap();
    let before = progress_state(&conn);
    let ran = Cell::new(false);

    let error = writer
        .prepare(|_prepare| {
            ran.set(true);
            Ok::<(), DbError>(())
        })
        .unwrap_err();

    assert!(
        matches!(
            error,
            ChunkPreparationError::Sync(SyncError::StaleWriter { .. })
        ),
        "a superseded run is a stale writer, got {error:?}"
    );
    assert!(!ran.get());
    assert_eq!(progress_state(&conn), before);
}

#[test]
fn prepared_identities_survive_a_later_refused_chunk() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = post_cutover(dir.path(), 1, None);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, 1, 1_000);

    writer
        .prepare(interning_preparation)
        .expect("the seed preparation commits");

    let error = writer
        .chunk(ChunkEvidence::new(linked(800), linked(810)))
        .unwrap()
        .commit(
            |_apply| Err::<(), DbError>(DbError::Decode("the chunk refused".to_string())),
            1_500,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::Db(_)),
        "the chunk's refusal is a database refusal, got {error:?}"
    );
    assert_eq!(
        user_count(&conn),
        1,
        "prepared identities are inert, not provisional"
    );
    assert_eq!(asset_count(&conn), 1);
    assert_eq!(token_count(&conn), 3);
    assert_eq!(
        cursor_row(&conn, 1),
        (None, None, "cold_boot".to_string()),
        "the refused chunk advanced nothing"
    );
}

/// The typed preparation error renders its halves as they are: a body refusal
/// states its own message, and a coordination refusal states the capability's.
#[test]
fn the_typed_preparation_error_states_the_half_that_failed() {
    let body: ChunkPreparationError<&str> = ChunkPreparationError::Prepare("the seed refused");
    assert_eq!(body.to_string(), "the seed refused");
    let sync: ChunkPreparationError<&str> = ChunkPreparationError::Sync(SyncError::NoScopes);
    assert_eq!(sync.to_string(), SyncError::NoScopes.to_string());
    assert!(std::error::Error::source(&body).is_none());
    assert!(matches!(
        ChunkPreparationError::Prepare(DbError::Decode("boom".to_string())).into_sync(),
        SyncError::Db(_)
    ));
}
