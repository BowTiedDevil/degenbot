//! Acceptance for the writer-scoped evidence-cap pause (ADR-111 D6): a run that
//! crosses a hard bound records `Paused` with its observation and retained usage,
//! keeps its fence, branch, cursor, and evidence, and stays alive until a fresh
//! observation or a cancellation decides what happens next.

#![expect(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::{acquire, fixture, hash_at, record, rendered, updater, NOW_MS};
use crate::read_session::Observation;
use crate::sync::continuous::retained::retained_evidence;
use crate::sync::continuous::{
    CanonicalRound, CapPressure, ContinuousWriter, EvidenceCap, EvidenceLimits, ObservationRound,
    WriterError,
};
use crate::sync::error::{ChunkRefusal, SyncError};
use crate::sync::registry::RunRegistry;
use crate::sync::{
    Lifecycle, ProjectionId, ProjectionWriterGuard, StopReason, TerminalDisposition,
};

const MARKET: i64 = 1;
const BRANCH: u64 = 1_003;
const BASELINE: u64 = 1_000;
const CHECKPOINT: u64 = 1_002;

/// The fixture's market moved to one continuous branch at [`BRANCH`]: a baseline
/// checkpoint at [`BASELINE`], a checkpoint at [`CHECKPOINT`], a linked frame for
/// every height through the branch, and one delta per frame.
fn branch_fixture(dir: &Path) -> (PathBuf, Connection) {
    let (path, conn) = fixture(dir);
    conn.execute(
        "UPDATE aave_v3_markets SET last_update_block = ?2, last_update_block_hash = ?3, \
         cursor_origin = 'continuous' WHERE id = ?1",
        params![
            MARKET,
            i64::try_from(BRANCH).unwrap(),
            rendered(hash_at(BRANCH))
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![
            MARKET,
            i64::try_from(BRANCH).unwrap(),
            rendered(hash_at(BRANCH))
        ],
    )
    .unwrap();
    for height in BASELINE + 1..=BRANCH {
        conn.execute(
            "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                MARKET,
                i64::try_from(height).unwrap(),
                rendered(hash_at(height)),
                i64::try_from(height - 1).unwrap(),
                rendered(hash_at(height - 1))
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_deltas \
             (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
             VALUES (?1, ?2, 0, 'v1', ?3)",
            params![
                MARKET,
                rendered(hash_at(height)),
                format!("delta payload {height}")
            ],
        )
        .unwrap();
    }
    for height in [BASELINE, CHECKPOINT] {
        conn.execute(
            "INSERT INTO aave_v3_continuous_checkpoints \
             (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, ?2, ?3, 'v1', ?4)",
            params![
                MARKET,
                i64::try_from(height).unwrap(),
                rendered(hash_at(height)),
                format!("checkpoint payload {height}")
            ],
        )
        .unwrap();
    }
    (path, conn)
}

fn continuous_writer<'db>(
    handle: &'db crate::aave_updater::AaveUpdaterDb<'db>,
    registry: &RunRegistry,
    db: &Path,
) -> ContinuousWriter<'db> {
    let starting = acquire(handle, registry, db, NOW_MS);
    let branch = ContinuousWriter::proven_branch(&starting).unwrap();
    ContinuousWriter::from_converted(starting, branch)
}

fn following(writer: &mut ContinuousWriter<'_>) {
    let round = CanonicalRound::new(
        Observation::finalized_at(NOW_MS, i64::try_from(BRANCH).unwrap(), CHECKPOINT),
        i64::try_from(BRANCH).unwrap(),
    )
    .unwrap();
    writer
        .advance(ObservationRound::Canonical(round), 2_000)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Following);
}

fn observation(head: i64, finalized: u64) -> Observation {
    Observation::finalized_at(9_000, head, finalized)
}

fn pressure(finalized: u64, limits: EvidenceLimits) -> CapPressure {
    CapPressure::unfinalized_blocks(BRANCH + 5, finalized, limits, observation(1_020, finalized))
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

/// Every row a cap pause must leave exactly as it found it: the market mirror,
/// the branch cursor, and the three evidence tables. The registry is excluded on
/// purpose — the pause writes its own status record.
fn evidence_snapshot(conn: &Connection) -> String {
    [
        digest(conn, "SELECT * FROM aave_v3_markets ORDER BY id"),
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
    ]
    .join("\n")
}

#[test]
fn cap_pressure_pauses_the_run_and_records_the_retained_measurement() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    let limits = EvidenceLimits::new(4, 1 << 20).unwrap();
    let measured = retained_evidence(&conn, MARKET).unwrap();
    let before = evidence_snapshot(&conn);

    let recorded = writer.pause(pressure(CHECKPOINT, limits), 5_000).unwrap();

    assert_eq!(
        recorded.cap(),
        EvidenceCap::UnfinalizedBlocks {
            candidate: BRANCH + 5,
            finalized: CHECKPOINT
        }
    );
    assert!(recorded.cap().is_unfinalized_blocks());
    assert_eq!(recorded.cap().unfinalized(), Some(BRANCH + 5 - CHECKPOINT));
    assert_eq!(recorded.limits(), limits);
    assert_eq!(recorded.observation(), observation(1_020, CHECKPOINT));
    assert_eq!(
        recorded.retained(),
        measured,
        "the pause states the retained measurement, never the candidate's projection"
    );

    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);
    assert!(!writer.driver().admits_unit());
    assert_eq!(writer.branch().height(), BRANCH);
    assert_eq!(writer.cursor().height(), Some(BRANCH));

    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Paused);
    assert_eq!(
        persisted.stop_reason, None,
        "cap pressure is no stop reason"
    );
    assert!(persisted.is_active(), "a paused run still holds its fence");
    assert_eq!(persisted.observed_head, Some(1_020));
    assert_eq!(
        persisted.observed_finalized,
        Some(i64::try_from(CHECKPOINT).unwrap())
    );
    assert_eq!(persisted.heartbeat_at_ms, Some(5_000));
    assert_eq!(persisted.cursor, Some(i64::try_from(BRANCH).unwrap()));
    assert_eq!(
        persisted.evidence.rows,
        Some(i64::try_from(measured.rows()).unwrap())
    );
    assert_eq!(
        persisted.evidence.bytes,
        Some(i64::try_from(measured.bytes()).unwrap())
    );
    assert_eq!(
        persisted.evidence.checkpoint,
        Some(format!("{CHECKPOINT}:{}", rendered(hash_at(CHECKPOINT))))
    );

    assert_eq!(
        evidence_snapshot(&conn),
        before,
        "a cap pause moves no cursor, frame, delta, checkpoint, or numeric mirror"
    );

    let projection = ProjectionId::aave_market(&db, MARKET).unwrap();
    assert!(
        ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).is_err(),
        "the paused run keeps its fence"
    );
}

#[test]
fn a_repeated_pressure_stays_paused_and_heartbeats() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    let limits = EvidenceLimits::new(4, 1 << 20).unwrap();

    let first = writer.pause(pressure(CHECKPOINT, limits), 5_000).unwrap();
    let second = writer.pause(pressure(CHECKPOINT, limits), 6_000).unwrap();

    assert_eq!(first.retained(), second.retained());
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);
    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Paused);
    assert_eq!(persisted.heartbeat_at_ms, Some(6_000));
    assert_eq!(persisted.stop_reason, None);
}

#[test]
fn a_starting_run_records_cap_pressure_without_an_established_lifecycle() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);

    writer
        .pause(pressure(CHECKPOINT, EvidenceLimits::DEFAULT), 5_000)
        .expect("a resumed branch above its finality pauses before its first unit");

    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);
    assert_eq!(record(&db).lifecycle, Lifecycle::Paused);
}

#[test]
fn a_stopping_run_takes_no_cap_pressure_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    writer
        .request_stop(StopReason::AdministrativeStop, 4_000)
        .unwrap();
    let before = record(&db);

    let error = writer
        .pause(pressure(CHECKPOINT, EvidenceLimits::DEFAULT), 5_000)
        .unwrap_err();

    assert!(
        matches!(
            error,
            WriterError::Sync(SyncError::Refused {
                refusal: ChunkRefusal::Dormant {
                    lifecycle: Lifecycle::Stopping
                },
                ..
            })
        ),
        "a stopping run records only its requested outcome: {error:?}"
    );
    assert_eq!(record(&db), before);
}

#[test]
fn a_terminal_run_takes_no_cap_pressure() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    writer
        .request_stop(StopReason::InternalFailure, 4_000)
        .unwrap();
    let before = record(&db);

    let error = writer
        .pause(pressure(CHECKPOINT, EvidenceLimits::DEFAULT), 5_000)
        .unwrap_err();

    assert!(
        matches!(
            error,
            WriterError::Terminal {
                lifecycle: Lifecycle::Failed
            }
        ),
        "a terminal run pauses for nothing: {error:?}"
    );
    assert_eq!(record(&db), before);
}

#[test]
fn cancellation_while_paused_records_a_clean_stop_and_releases_the_fence() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    writer
        .pause(pressure(CHECKPOINT, EvidenceLimits::DEFAULT), 5_000)
        .unwrap();

    let outcome = writer
        .request_stop(StopReason::AdministrativeStop, 6_000)
        .unwrap();
    assert!(!outcome.is_terminal());
    let stop = writer.finish(6_000).unwrap();
    assert_eq!(stop.reason(), StopReason::AdministrativeStop);

    let persisted = record(&db);
    assert_eq!(
        persisted.stop_reason,
        Some(StopReason::AdministrativeStop),
        "a cancellation while paused is the operator's stop, not a cap failure"
    );
    assert_eq!(persisted.disposition, TerminalDisposition::Clean);
    assert!(!persisted.is_active());
    let projection = ProjectionId::aave_market(&db, MARKET).unwrap();
    ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection))
        .expect("the released fence admits the next writer");
}
