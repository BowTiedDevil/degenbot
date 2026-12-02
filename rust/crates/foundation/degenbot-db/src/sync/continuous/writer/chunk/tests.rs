#![expect(clippy::unwrap_used, clippy::expect_used)]

mod cap;
mod capture;
mod prepare;
mod reap;

use std::cell::Cell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use crate::aave_updater::AaveUpdaterDb;
use crate::read_session::Observation;
use crate::sync::backfill::{write_market_claim, ChunkCommitError};
use crate::sync::continuous::retained::retained_evidence;
use crate::sync::continuous::{
    BlockFrame, BranchCursor, CanonicalDeltaEncoding, CanonicalRound, CheckpointMetadata,
    CheckpointRecord, ContinuousChunkEvidence, ContinuousWriter, EvidenceError, ObservationRound,
    StartingWriter,
};
use crate::sync::error::{ChunkRefusal, CursorClaim, SyncError};
use crate::sync::registry::{RunRecord, RunRegistry, RunStart};
use crate::sync::{
    ContinuousEligibility, CursorOrigin, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard,
    StopReason,
};
use crate::DbError;

const CHAIN: u64 = 1;
const MARKET: i64 = 1;
const NOW_MS: i64 = 1_000;
const CURSOR: u64 = 1_000;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn chain_column() -> i64 {
    i64::try_from(CHAIN).unwrap()
}

fn market(db: &Path) -> ProjectionId {
    ProjectionId::aave_market(db, MARKET).unwrap()
}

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

fn row(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

/// A fresh file whose market states one continuous claim: the numeric/hash mirror
/// and the branch cursor agree exactly, which is the state the conversion proves.
fn fixture(dir: &Path) -> (PathBuf, Connection) {
    let path = dir.join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let conn = row(&path);
    conn.execute(
        "INSERT INTO aave_v3_markets \
         (id, chain_id, name, active, last_update_block, last_update_block_hash, cursor_origin, \
          continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms) \
         VALUES (?1, ?2, 'market', 1, ?3, ?4, 'continuous', 'eligible', 990, 900)",
        params![
            MARKET,
            chain_column(),
            i64::try_from(CURSOR).unwrap(),
            rendered(hash_at(CURSOR))
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![
            MARKET,
            i64::try_from(CURSOR).unwrap(),
            rendered(hash_at(CURSOR))
        ],
    )
    .unwrap();
    (path, conn)
}

fn starting<'db>(
    handle: &'db AaveUpdaterDb<'db>,
    registry: &RunRegistry,
    db: &Path,
    now_ms: i64,
) -> StartingWriter<'db> {
    let guard = ProjectionWriterGuard::acquire(db, &[market(db)]).unwrap();
    StartingWriter::acquire(handle, registry, guard, &request(now_ms)).unwrap()
}

/// The continuous writer over an admitted run whose stored claim is proven.
fn convert(starting: StartingWriter<'_>) -> Result<ContinuousWriter<'_>, SyncError> {
    let branch = ContinuousWriter::proven_branch(&starting)?;
    Ok(ContinuousWriter::from_converted(starting, branch))
}

fn continuous<'db>(
    handle: &'db AaveUpdaterDb<'db>,
    registry: &RunRegistry,
    db: &Path,
    now_ms: i64,
) -> ContinuousWriter<'db> {
    convert(starting(handle, registry, db, now_ms)).unwrap()
}

/// Move the run to `Following`, the lifecycle the first unit is admitted in.
fn follow(writer: &mut ContinuousWriter<'_>) {
    let round = CanonicalRound::new(
        Observation::finalized_at(NOW_MS, i64::try_from(CURSOR).unwrap(), 995),
        i64::try_from(CURSOR).unwrap(),
    )
    .unwrap();
    writer
        .advance(ObservationRound::Canonical(round), 2_000)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Following);
}

fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(CHAIN, number, hash_at(number), hash_at(number - 1)).unwrap()
}

fn frame(number: u64) -> BlockFrame {
    BlockFrame::new(MARKET, anchor(number)).unwrap()
}

fn at(height: u64) -> BranchCursor {
    BranchCursor::new(MARKET, height, hash_at(height)).unwrap()
}

fn delta(version: &str, encoding: &str) -> CanonicalDeltaEncoding {
    CanonicalDeltaEncoding::new(version, encoding).unwrap()
}

fn checkpoint(number: u64) -> CheckpointRecord {
    CheckpointRecord::new(
        CheckpointMetadata::new(MARKET, number, hash_at(number), "v1").unwrap(),
        "checkpoint payload",
    )
    .unwrap()
}

fn observed() -> Observation {
    Observation::finalized_at(4_000, 1_005, 995)
}

fn evidence(
    cursor: BranchCursor,
    frame: BlockFrame,
    deltas: Vec<CanonicalDeltaEncoding>,
) -> ContinuousChunkEvidence {
    ContinuousChunkEvidence::new(cursor, frame, deltas, None, observed()).unwrap()
}

fn record(db: &Path) -> RunRecord {
    let conn = row(db);
    RunRegistry::new(db)
        .unwrap()
        .load(&conn, &market(db))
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

/// Every table a continuous chunk writes, plus the relational rows its apply
/// wrote, read as one comparable snapshot.
fn committed_state(conn: &Connection) -> String {
    [
        digest(conn, "SELECT * FROM aave_v3_markets ORDER BY id"),
        digest(
            conn,
            "SELECT * FROM updater_run_registry ORDER BY projection_key",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_cursor ORDER BY market_id",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_frames ORDER BY market_id, block_number",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_deltas ORDER BY market_id, frame_hash, delta_sequence",
        ),
        digest(
            conn,
            "SELECT * FROM aave_v3_continuous_checkpoints ORDER BY market_id, block_number",
        ),
        digest(conn, "SELECT * FROM aave_v3_users ORDER BY id"),
    ]
    .join("\n")
}

type FrameRow = (i64, i64, String, i64, String);
type DeltaRow = (String, i64, String, String);
type CheckpointRow = (i64, i64, String, String, String);
type MarketRow = (
    Option<i64>,
    Option<String>,
    String,
    String,
    Option<i64>,
    Option<i64>,
);

fn frames(conn: &Connection) -> Vec<FrameRow> {
    let mut statement = conn
        .prepare(
            "SELECT market_id, block_number, block_hash, parent_block_number, \
             parent_block_hash FROM aave_v3_continuous_frames \
             ORDER BY market_id, block_number",
        )
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn deltas(conn: &Connection) -> Vec<DeltaRow> {
    let mut statement = conn
        .prepare(
            "SELECT frame_hash, delta_sequence, encoding_version, delta_encoding \
             FROM aave_v3_continuous_deltas ORDER BY frame_hash, delta_sequence",
        )
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn checkpoints(conn: &Connection) -> Vec<CheckpointRow> {
    let mut statement = conn
        .prepare(
            "SELECT market_id, block_number, block_hash, encoding_version, checkpoint_payload \
             FROM aave_v3_continuous_checkpoints ORDER BY market_id, block_number",
        )
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn branch(conn: &Connection) -> (i64, String) {
    conn.query_row(
        "SELECT block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1",
        params![MARKET],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn market_row(conn: &Connection) -> MarketRow {
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin, \
         continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms \
         FROM aave_v3_markets WHERE id = ?1",
        params![MARKET],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )
    .unwrap()
}

fn users(conn: &Connection) -> Vec<i64> {
    let mut statement = conn
        .prepare("SELECT id FROM aave_v3_users ORDER BY id")
        .unwrap();
    let rows = statement.query_map([], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

fn inject(conn: &Connection, trigger: &str) {
    conn.execute_batch(trigger).unwrap();
}

fn apply_user(conn: &Connection, user_id: i64) {
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
         stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (?1, ?2, ?3, 0, 0, NULL, NULL, '0')",
        params![user_id, MARKET, format!("0x{user_id:040x}")],
    )
    .unwrap();
}

/// A fresh connection's view of the first test's committed evidence: the frame,
/// its ordered deltas, both mirrors, and the apply's relational row.
fn assert_mixed_frame_rows(fresh: &Connection) {
    assert_eq!(
        frames(fresh),
        vec![(
            MARKET,
            1_001,
            rendered(hash_at(1_001)),
            1_000,
            rendered(hash_at(1_000))
        )],
        "one frame states its terminal identity and its parent inline"
    );
    assert_eq!(
        deltas(fresh),
        vec![
            (
                rendered(hash_at(1_001)),
                0,
                "v1".to_string(),
                "first".to_string()
            ),
            (
                rendered(hash_at(1_001)),
                1,
                "v1".to_string(),
                "second".to_string()
            ),
            (
                rendered(hash_at(1_001)),
                2,
                "v2".to_string(),
                "third".to_string()
            ),
        ],
        "the commit numbers the caller's deltas 0..n-1 in caller order"
    );
    assert_eq!(
        branch(fresh),
        (1_001, rendered(hash_at(1_001))),
        "the branch cursor is the frame's terminal anchor"
    );
    assert_eq!(
        market_row(fresh),
        (
            Some(1_001),
            Some(rendered(hash_at(1_001))),
            "continuous".to_string(),
            "eligible".to_string(),
            Some(990),
            Some(900)
        ),
        "the numeric mirror advances to the frame's anchor; the projection's own \
         continuous observation is the baseline commit's, not the chunk's"
    );
    assert_eq!(users(fresh), vec![7], "the apply's rows are committed");
}

#[test]
fn a_mixed_delta_frame_commits_its_frame_deltas_and_both_mirrors() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let (committed, ()) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![
                delta("v1", "first"),
                delta("v1", "second"),
                delta("v2", "third"),
            ],
        ))
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Ok(())
            },
            5_000,
        )
        .unwrap()
        .committed()
        .unwrap();

    assert_eq!(committed.branch(), at(1_001));
    assert_eq!(committed.cursor().origin(), CursorOrigin::Continuous);
    assert_eq!(committed.cursor().height(), Some(1_001));
    assert_eq!(committed.cursor().hash(), Some(hash_at(1_001)));
    assert_eq!(writer.branch(), committed.branch());
    assert_eq!(writer.cursor(), committed.cursor());

    assert_mixed_frame_rows(&row(&db));

    let persisted = record(&db);
    assert_eq!(persisted.cursor, Some(1_001));
    assert_eq!(persisted.cursor_hash, Some(rendered(hash_at(1_001))));
    assert_eq!(persisted.cursor_origin, Some(CursorOrigin::Continuous));
    assert_eq!(persisted.observed_head, Some(1_005));
    assert_eq!(persisted.observed_finalized, Some(995));
    assert_eq!(
        persisted.continuous.eligibility,
        ContinuousEligibility::Eligible
    );
    assert_eq!(persisted.continuous.observed_finalized, Some(995));
    assert_eq!(persisted.continuous.observed_at_ms, Some(4_000));
    assert_eq!(
        persisted.evidence.rows,
        Some(4),
        "one frame plus three deltas"
    );
    let retained = retained_evidence(&row(&db), MARKET).unwrap();
    assert_eq!(
        persisted.evidence.bytes,
        Some(i64::try_from(retained.bytes()).unwrap()),
        "the mirror states the retained storage measurement, not the payload the chunk wrote"
    );
    assert!(
        retained.bytes() > 22,
        "storage counts the tables' pages and their indexes, never a payload sum"
    );
    assert_eq!(persisted.evidence.checkpoint, None);
    assert_eq!(persisted.heartbeat_at_ms, Some(5_000));
    assert_eq!(
        persisted.lifecycle,
        Lifecycle::Following,
        "a chunk mirrors the run's own lifecycle; the driver moved it"
    );
}

#[test]
fn an_empty_frame_advances_both_cursors_with_no_delta_rows() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    writer
        .chunk(evidence(at(CURSOR), frame(1_001), Vec::new()))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap();

    let fresh = row(&db);
    assert_eq!(
        frames(&fresh).len(),
        1,
        "an empty block still appends its frame: a delta-only journal cannot name an ancestor"
    );
    assert!(
        deltas(&fresh).is_empty(),
        "an empty frame owns no delta row"
    );
    assert_eq!(branch(&fresh), (1_001, rendered(hash_at(1_001))));
    assert_eq!(market_row(&fresh).0, Some(1_001));
    assert_eq!(record(&db).evidence.rows, Some(1));
    assert_eq!(writer.branch(), at(1_001));
    assert_eq!(writer.cursor().height(), Some(1_001));
}

#[test]
fn an_optional_checkpoint_is_committed_beside_its_frame() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap();

    let fresh = row(&db);
    assert_eq!(
        checkpoints(&fresh),
        vec![(
            MARKET,
            1_001,
            rendered(hash_at(1_001)),
            "v1".to_string(),
            "checkpoint payload".to_string()
        )]
    );
    let persisted = record(&db);
    assert_eq!(
        persisted.evidence.checkpoint,
        Some(format!("1001:{}", rendered(hash_at(1_001)))),
        "the checkpoint identity names its exact baseline anchor"
    );
    assert_eq!(persisted.evidence.rows, Some(3));
}

#[test]
fn consecutive_chunks_thread_one_branch_cursor_through_each_frame() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let chunks = [
        (1_001_u64, vec![delta("v1", "first"), delta("v1", "second")]),
        (1_002, Vec::new()),
        (1_003, vec![delta("v2", "third")]),
    ];
    for (number, batch) in chunks {
        writer
            .chunk(evidence(at(number - 1), frame(number), batch))
            .unwrap()
            .commit(|_apply| Ok(()), 5_000)
            .unwrap();
        assert_eq!(writer.branch(), at(number));
    }

    let fresh = row(&db);
    assert_eq!(
        frames(&fresh)
            .into_iter()
            .map(|row| (row.1, row.3))
            .collect::<Vec<_>>(),
        vec![(1_001, 1_000), (1_002, 1_001), (1_003, 1_002)],
        "every frame parents the frame before it"
    );
    assert_eq!(
        deltas(&fresh)
            .into_iter()
            .map(|row| (row.0, row.1))
            .collect::<Vec<_>>(),
        vec![
            (rendered(hash_at(1_001)), 0),
            (rendered(hash_at(1_001)), 1),
            (rendered(hash_at(1_003)), 0),
        ],
        "each frame numbers its own deltas from zero"
    );
    assert_eq!(branch(&fresh), (1_003, rendered(hash_at(1_003))));
    assert_eq!(market_row(&fresh).0, Some(1_003));
    assert_eq!(record(&db).cursor, Some(1_003));
}

#[test]
fn a_relational_apply_failure_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Err(DbError::Decode("relational apply failed".to_string()))
            },
            5_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Decode(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
    assert_eq!(writer.cursor().height(), Some(CURSOR));
}

#[test]
fn a_frame_append_failure_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);
    inject(
        &conn,
        "CREATE TRIGGER refuse_frame BEFORE INSERT ON aave_v3_continuous_frames \
         BEGIN SELECT RAISE(ABORT, 'injected frame failure'); END;",
    );

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
    assert_eq!(writer.cursor().height(), Some(CURSOR));
}

#[test]
fn a_delta_append_failure_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);
    inject(
        &conn,
        "CREATE TRIGGER refuse_delta BEFORE INSERT ON aave_v3_continuous_deltas \
         BEGIN SELECT RAISE(ABORT, 'injected delta failure'); END;",
    );

    let error = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first"), delta("v1", "second")],
        ))
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_checkpoint_insert_failure_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);
    inject(
        &conn,
        "CREATE TRIGGER refuse_checkpoint BEFORE INSERT ON aave_v3_continuous_checkpoints \
         BEGIN SELECT RAISE(ABORT, 'injected checkpoint failure'); END;",
    );

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_branch_cursor_write_failure_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);
    inject(
        &conn,
        "CREATE TRIGGER refuse_cursor BEFORE UPDATE ON aave_v3_continuous_cursor \
         BEGIN SELECT RAISE(ABORT, 'injected cursor failure'); END;",
    );

    let error = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_numeric_market_write_failure_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);
    inject(
        &conn,
        "CREATE TRIGGER refuse_market BEFORE UPDATE ON aave_v3_markets \
         BEGIN SELECT RAISE(ABORT, 'injected mirror failure'); END;",
    );

    let error = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
    assert_eq!(writer.cursor().height(), Some(CURSOR));
}

#[test]
fn a_registry_status_write_failure_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);
    inject(
        &conn,
        "CREATE TRIGGER refuse_status BEFORE INSERT ON updater_run_registry \
         BEGIN SELECT RAISE(ABORT, 'injected status failure'); END;",
    );

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_fence_replaced_during_the_apply_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);
    let path = market(&db).lock_path();

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                std::fs::remove_file(&path).unwrap();
                std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(
        matches!(error, SyncError::FenceCompromised { .. }),
        "a fence replaced mid-apply is compromised, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
    assert_eq!(writer.cursor().height(), Some(CURSOR));
}

#[test]
fn a_moved_branch_cursor_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let chunk = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap();
    conn.execute(
        "UPDATE aave_v3_continuous_cursor SET block_number = 1_200, block_hash = ?1 \
         WHERE market_id = ?2",
        params![rendered(hash_at(1_200)), MARKET],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(1_000)
                    && moved.current.height == Some(1_200)
                    && moved.expected.origin == Some(CursorOrigin::Continuous)
        ),
        "a moved branch cursor is a moved cursor, got {error:?}"
    );
    assert!(!applied.get(), "the apply must not run on a moved cursor");
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_moved_numeric_mirror_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let chunk = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap();
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = 1_200, last_update_block_hash = ?1 \
         WHERE id = ?2",
        params![rendered(hash_at(1_200)), MARKET],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(1_000) && moved.current.height == Some(1_200)
        ),
        "the numeric mirror is the authoritative claim, got {error:?}"
    );
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_superseded_run_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let chunk = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242",
        [],
    )
    .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::StaleWriter { .. }));
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_moved_registry_mirror_rolls_back_without_applying() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let chunk = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap();
    conn.execute("UPDATE updater_run_registry SET cursor = 1_200", [])
        .unwrap();
    let before = committed_state(&conn);
    let applied = Cell::new(false);

    let error = chunk
        .commit(
            |_apply| {
                applied.set(true);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved) if moved.expected.height == Some(1_000)
        ),
        "the registry mirror is compare-and-swapped, got {error:?}"
    );
    assert!(!applied.get());
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_duplicate_frame_is_refused_and_rolls_back_every_continuous_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    conn.execute(
        "INSERT INTO aave_v3_continuous_frames \
         (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
         VALUES (?1, 1_001, ?2, 1_000, ?3)",
        params![MARKET, rendered(hash_at(1_001)), rendered(hash_at(1_000))],
    )
    .unwrap();
    let before = committed_state(&conn);

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_duplicate_checkpoint_is_refused_and_rolls_back_the_frame_before_it() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    conn.execute(
        "INSERT INTO aave_v3_continuous_checkpoints \
         (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
         VALUES (?1, 1_001, ?2, 'v1', 'earlier payload')",
        params![MARKET, rendered(hash_at(1_001))],
    )
    .unwrap();
    let before = committed_state(&conn);

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap_err();

    assert!(matches!(error, SyncError::Db(DbError::Sqlite(_))));
    assert_eq!(
        committed_state(&conn),
        before,
        "the frame appended before the refused checkpoint is rolled back with it"
    );
}

#[test]
fn a_paused_or_stopping_run_admits_no_chunk() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    writer
        .advance(ObservationRound::Unavailable, 2_500)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);
    let before = committed_state(&conn);

    let error = writer
        .chunk(evidence(at(CURSOR), frame(1_001), Vec::new()))
        .unwrap_err();
    assert!(
        matches!(
            error,
            SyncError::Refused {
                refusal: ChunkRefusal::Dormant {
                    lifecycle: Lifecycle::Paused
                },
                ..
            }
        ),
        "a paused run admits no unit, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);

    let round = CanonicalRound::new(
        Observation::finalized_at(NOW_MS, i64::try_from(CURSOR).unwrap(), 999),
        i64::try_from(CURSOR).unwrap(),
    )
    .unwrap();
    writer
        .advance(ObservationRound::Canonical(round), 3_000)
        .unwrap();
    writer
        .request_stop(StopReason::AdministrativeStop, 3_500)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Stopping);
    let before = committed_state(&conn);

    let error = writer
        .chunk(evidence(at(CURSOR), frame(1_001), Vec::new()))
        .unwrap_err();
    assert!(
        matches!(
            error,
            SyncError::Refused {
                refusal: ChunkRefusal::Dormant {
                    lifecycle: Lifecycle::Stopping
                },
                ..
            }
        ),
        "a stopping run admits no unit, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_frame_that_does_not_extend_the_branch_cursor_is_refused_before_any_write() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);

    let error = writer
        .chunk(evidence(at(990), frame(991), vec![delta("v1", "first")]))
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(1_000) && moved.current.height == Some(990)
        ),
        "a frame on another position never reaches the apply, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_chunk_naming_another_market_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);

    let other = BranchCursor::new(2, CURSOR, hash_at(CURSOR)).unwrap();
    let other_frame = BlockFrame::new(2, anchor(1_001)).unwrap();
    let error = writer
        .chunk(evidence(other, other_frame, Vec::new()))
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::Refused {
                refusal: ChunkRefusal::MarketMismatch {
                    evidence: 2,
                    market: MARKET
                },
                ..
            }
        ),
        "evidence for another market cannot advance this writer, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);
}

#[test]
fn a_typed_apply_failure_reaches_its_caller_unchanged() {
    #[derive(Debug, PartialEq, Eq)]
    struct ApplyRefusal(u64);

    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);

    let error = writer
        .chunk(
            ContinuousChunkEvidence::new(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
                Some(checkpoint(1_001)),
                observed(),
            )
            .unwrap(),
        )
        .unwrap()
        .commit_with(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Err::<(), ApplyRefusal>(ApplyRefusal(1_001))
            },
            5_000,
        )
        .unwrap_err();

    assert!(matches!(
        error,
        ChunkCommitError::Apply(ApplyRefusal(1_001))
    ));
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn a_branch_move_during_the_apply_rolls_back_and_reports_a_moved_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);

    let error = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                apply
                    .fixture_connection()
                    .execute(
                        "UPDATE aave_v3_continuous_cursor SET block_number = 1_200, block_hash = ?1 \
                         WHERE market_id = ?2",
                        params![rendered(hash_at(1_200)), MARKET],
                    )
                    .unwrap();
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(1_000) && moved.current.height == Some(1_200)
        ),
        "a branch the apply moved is never overwritten, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
    assert_eq!(writer.cursor().height(), Some(CURSOR));
}

#[test]
fn a_branch_removed_during_the_apply_rolls_back_and_reports_it_missing() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);

    let error = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                apply
                    .fixture_connection()
                    .execute("DELETE FROM aave_v3_continuous_cursor", [])
                    .unwrap();
                Ok(())
            },
            5_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::Refused {
                refusal: ChunkRefusal::BranchMissing,
                ..
            }
        ),
        "a vanished branch cursor cannot be recreated by a chunk, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);
    assert_eq!(writer.branch(), at(CURSOR));
}

#[test]
fn evidence_refuses_an_observation_without_a_finalized_watermark() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = continuous(&handle, &registry, &db, NOW_MS);
    let before = committed_state(&conn);

    let error = ContinuousChunkEvidence::new(
        at(CURSOR),
        frame(1_001),
        vec![delta("v1", "first")],
        None,
        Observation::at(4_000, 1_005),
    )
    .unwrap_err();

    assert!(
        matches!(error, EvidenceError::NotFinalized),
        "eligibility is recorded with the watermark it observed, got {error:?}"
    );
    assert_eq!(
        writer.branch(),
        at(CURSOR),
        "the writer was never handed evidence, so nothing moved"
    );
    assert_eq!(committed_state(&conn), before);

    assert!(
        ContinuousChunkEvidence::new(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
            None,
            observed(),
        )
        .is_ok(),
        "a finalized observation remains valid evidence"
    );
}

#[test]
fn a_market_claim_with_an_unstorable_chain_is_refused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let claim = CursorClaim {
        chain: Some(u64::MAX),
        height: Some(i64::try_from(CURSOR).unwrap()),
        hash: Some(rendered(hash_at(CURSOR))),
        origin: Some(CursorOrigin::Continuous),
    };

    let error = write_market_claim(
        &conn,
        &market(&db),
        MARKET,
        &claim,
        1_001,
        hash_at(1_001),
        CursorOrigin::Continuous,
    )
    .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::Unknown {
                field: "aave_v3_markets.chain_id",
                ..
            }
        ),
        "an unstorable chain is a refusal, never a claim on no chain, got {error:?}"
    );
    assert_eq!(
        market_row(&conn).0,
        Some(i64::try_from(CURSOR).unwrap()),
        "a refused claim writes nothing"
    );
}

#[test]
fn a_non_continuous_market_cannot_be_converted() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    conn.execute(
        "UPDATE aave_v3_markets SET cursor_origin = 'forward' WHERE id = ?1",
        params![MARKET],
    )
    .unwrap();

    let error =
        ContinuousWriter::proven_branch(&starting(&handle, &registry, &db, NOW_MS)).unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::Refused {
                refusal: ChunkRefusal::NotContinuous {
                    origin: CursorOrigin::Forward
                },
                ..
            }
        ),
        "only a continuous claim converts, got {error:?}"
    );
    assert_eq!(
        branch(&conn),
        (i64::try_from(CURSOR).unwrap(), rendered(hash_at(CURSOR))),
        "a refused conversion writes nothing"
    );
}

#[test]
fn a_continuous_market_without_a_branch_cursor_cannot_be_converted() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    conn.execute("DELETE FROM aave_v3_continuous_cursor", [])
        .unwrap();

    let error =
        ContinuousWriter::proven_branch(&starting(&handle, &registry, &db, NOW_MS)).unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::Refused {
                refusal: ChunkRefusal::BranchMissing,
                ..
            }
        ),
        "a continuous claim without a branch cursor is incomplete recovery evidence, got {error:?}"
    );
}

#[test]
fn a_branch_cursor_that_disagrees_with_the_mirror_cannot_be_converted() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    conn.execute(
        "UPDATE aave_v3_continuous_cursor SET block_number = 1_200, block_hash = ?1 \
         WHERE market_id = ?2",
        params![rendered(hash_at(1_200)), MARKET],
    )
    .unwrap();

    let error =
        ContinuousWriter::proven_branch(&starting(&handle, &registry, &db, NOW_MS)).unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::CursorMoved(ref moved)
                if moved.expected.height == Some(1_200) && moved.current.height == Some(1_000)
        ),
        "the exact anchor is the numeric mirror's, got {error:?}"
    );
}

#[test]
fn evidence_refuses_a_frame_that_does_not_extend_its_cursor() {
    let error = ContinuousChunkEvidence::new(at(990), frame(1_001), Vec::new(), None, observed())
        .unwrap_err();

    assert!(
        matches!(
            error,
            EvidenceError::ParentDisagreement {
                observed_height: 990,
                parent_height: 1_000,
                ..
            }
        ),
        "a frame extends the cursor it observed, got {error:?}"
    );
}

#[test]
fn evidence_refuses_a_checkpoint_that_is_not_the_frame_terminal() {
    let error = ContinuousChunkEvidence::new(
        at(CURSOR),
        frame(1_001),
        Vec::new(),
        Some(checkpoint(1_002)),
        observed(),
    )
    .unwrap_err();

    assert!(
        matches!(
            error,
            EvidenceError::CheckpointDisagreement {
                checkpoint_height: 1_002,
                terminal_height: 1_001,
                ..
            }
        ),
        "a checkpoint anchors the block it captures, got {error:?}"
    );
}

#[test]
fn evidence_refuses_parts_that_name_different_markets() {
    let other = BranchCursor::new(2, CURSOR, hash_at(CURSOR)).unwrap();
    let error = ContinuousChunkEvidence::new(other, frame(1_001), Vec::new(), None, observed())
        .unwrap_err();
    assert!(
        matches!(
            error,
            EvidenceError::MarketDisagreement {
                market: MARKET,
                stated: 2
            }
        ),
        "evidence is one market's, got {error:?}"
    );
}

#[test]
fn the_writer_delegates_the_run_lifecycle_and_releases_the_fence_when_finished() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let admitted = starting(&handle, &registry, &db, NOW_MS);
    let run_id = admitted.run().run_id();
    let epoch = admitted.run().writer_epoch();
    let fence = admitted.fence();
    let mut writer = convert(admitted).unwrap();

    assert_eq!(writer.projection(), &market(&db));
    assert_eq!(writer.market_id(), MARKET);
    assert_eq!(writer.database(), db.canonicalize().unwrap());
    assert_eq!(writer.run().run_id(), run_id);
    assert_eq!(writer.run().writer_epoch(), epoch);
    assert_eq!(writer.fence(), fence);
    assert_eq!(writer.driver().run_id(), run_id);
    assert_eq!(writer.branch(), at(CURSOR));

    follow(&mut writer);
    writer.heartbeat(2_500).unwrap();
    let heartbeaten = record(&db);
    assert_eq!(heartbeaten.heartbeat_at_ms, Some(2_500));
    assert_eq!(heartbeaten.cursor, Some(i64::try_from(CURSOR).unwrap()));
    assert_eq!(
        heartbeaten.evidence.rows, None,
        "a heartbeat writes no evidence usage"
    );

    writer
        .request_stop(StopReason::AdministrativeStop, 3_000)
        .unwrap();
    let stop = writer.finish(3_500).unwrap();
    assert_eq!(stop.reason(), StopReason::AdministrativeStop);
    assert_eq!(record(&db).lifecycle, Lifecycle::Stopped);

    let successor = continuous(&handle, &registry, &db, 4_000);
    assert_ne!(successor.run().run_id(), run_id);
    let _ = conn;
}
