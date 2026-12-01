//! Acceptance for the writer-scoped idle reaper: bounded recovery evidence taken
//! from a validated observation, with no block, no cursor move, and one fenced
//! transaction (ADR-111 D6).

#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::{acquire, fixture, hash_at, record, rendered, row, updater, NOW_MS};
use crate::read_session::Observation;
use crate::sync::continuous::retained::retained_evidence;
use crate::sync::continuous::{
    CanonicalRound, ContinuousWriter, EvidenceError, ObservationRound, WriterError,
};
use crate::sync::error::{ChunkRefusal, SyncError};
use crate::sync::registry::RunRegistry;
use crate::sync::{Lifecycle, StopReason};
use crate::DbError;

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

fn frame_heights(conn: &Connection) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_frames \
             WHERE market_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    statement
        .query_map(params![MARKET], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn delta_frame_hashes(conn: &Connection) -> Vec<String> {
    let mut statement = conn
        .prepare(
            "SELECT frame_hash FROM aave_v3_continuous_deltas \
             WHERE market_id = ?1 ORDER BY frame_hash",
        )
        .unwrap();
    statement
        .query_map(params![MARKET], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn checkpoint_heights(conn: &Connection) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_checkpoints \
             WHERE market_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    statement
        .query_map(params![MARKET], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn branch_row(conn: &Connection) -> (i64, String) {
    conn.query_row(
        "SELECT block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1",
        params![MARKET],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn mirror_row(conn: &Connection) -> (Option<i64>, Option<String>, String) {
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin \
         FROM aave_v3_markets WHERE id = ?1",
        params![MARKET],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn evidence_counts(conn: &Connection) -> (i64, i64, i64) {
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM aave_v3_continuous_frames WHERE market_id = ?1), \
                (SELECT COUNT(*) FROM aave_v3_continuous_deltas WHERE market_id = ?1), \
                (SELECT COUNT(*) FROM aave_v3_continuous_checkpoints WHERE market_id = ?1)",
        params![MARKET],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

#[test]
fn an_idle_reap_bounds_the_evidence_by_the_observed_watermark_and_moves_no_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);

    let reaped = writer
        .reap_idle(observation(1_020, CHECKPOINT), 5_000)
        .unwrap();

    assert_eq!(reaped.recovery_base(), Some(CHECKPOINT));
    assert_eq!(
        reaped.removed_frames(),
        2,
        "the frames at or below the new base are dropped"
    );
    assert_eq!(reaped.removed_deltas(), 2);
    assert_eq!(
        reaped.removed_checkpoints(),
        1,
        "the baseline checkpoint below the base is dropped"
    );
    assert_eq!(reaped.retained().frames(), 1, "the frame above the base");
    assert_eq!(reaped.retained().deltas(), 1);
    assert_eq!(reaped.retained().checkpoints(), 1);
    assert_eq!(
        reaped.retained().checkpoint(),
        Some((CHECKPOINT, hash_at(CHECKPOINT)))
    );

    assert_eq!(frame_heights(&conn), vec![i64::try_from(BRANCH).unwrap()]);
    assert_eq!(delta_frame_hashes(&conn), vec![rendered(hash_at(BRANCH))]);
    assert_eq!(
        checkpoint_heights(&conn),
        vec![i64::try_from(CHECKPOINT).unwrap()]
    );
    assert_eq!(
        branch_row(&conn),
        (i64::try_from(BRANCH).unwrap(), rendered(hash_at(BRANCH))),
        "an idle reap never moves the branch cursor"
    );
    assert_eq!(
        mirror_row(&conn),
        (
            Some(i64::try_from(BRANCH).unwrap()),
            Some(rendered(hash_at(BRANCH))),
            "continuous".to_string()
        ),
        "an idle reap never moves the numeric mirror"
    );
    assert_eq!(writer.branch().height(), BRANCH);
    assert_eq!(writer.cursor().height(), Some(BRANCH));

    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Following);
    assert_eq!(persisted.cursor, Some(i64::try_from(BRANCH).unwrap()));
    assert_eq!(persisted.observed_head, Some(1_020));
    assert_eq!(
        persisted.observed_finalized,
        Some(i64::try_from(CHECKPOINT).unwrap())
    );
    assert_eq!(persisted.heartbeat_at_ms, Some(5_000));
    assert_eq!(
        persisted.evidence.rows,
        Some(i64::try_from(reaped.retained().rows()).unwrap())
    );
    assert_eq!(
        persisted.evidence.bytes,
        Some(i64::try_from(reaped.retained().bytes()).unwrap())
    );
    assert_eq!(
        persisted.evidence.checkpoint,
        Some(format!("{CHECKPOINT}:{}", rendered(hash_at(CHECKPOINT))))
    );
    assert_eq!(
        persisted.evidence.bytes,
        Some(i64::try_from(retained_evidence(&row(&db), MARKET).unwrap().bytes()).unwrap()),
        "the status usage is a fresh measurement of what survives"
    );
}

#[test]
fn repeated_idle_reaps_are_idempotent() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);

    let first = writer
        .reap_idle(observation(1_020, CHECKPOINT), 5_000)
        .unwrap();
    let evidence = evidence_counts(&conn);
    let second = writer
        .reap_idle(observation(1_020, CHECKPOINT), 6_000)
        .unwrap();

    assert_eq!(second.retained(), first.retained());
    assert_eq!(second.removed_frames(), 0);
    assert_eq!(second.removed_deltas(), 0);
    assert_eq!(second.removed_checkpoints(), 0);
    assert_eq!(evidence_counts(&conn), evidence);
    assert_eq!(record(&db).heartbeat_at_ms, Some(6_000));
}

#[test]
fn a_paused_run_reaps_without_leaving_paused() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    writer
        .advance(ObservationRound::Unavailable, 3_000)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);

    let reaped = writer
        .reap_idle(observation(1_020, CHECKPOINT), 5_000)
        .unwrap();

    assert_eq!(reaped.removed_frames(), 2);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);
    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Paused);
    assert_eq!(
        persisted.observed_finalized,
        Some(i64::try_from(CHECKPOINT).unwrap())
    );
    assert_eq!(persisted.cursor, Some(i64::try_from(BRANCH).unwrap()));
    assert_eq!(
        branch_row(&conn),
        (i64::try_from(BRANCH).unwrap(), rendered(hash_at(BRANCH)))
    );
}

#[test]
fn no_eligible_base_reaps_nothing_and_still_states_the_observation() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    let before = evidence_counts(&conn);

    let reaped = writer
        .reap_idle(observation(1_020, BASELINE - 1), 5_000)
        .unwrap();

    assert_eq!(reaped.recovery_base(), None);
    assert_eq!(reaped.removed_rows(), 0);
    assert_eq!(evidence_counts(&conn), before);
    let persisted = record(&db);
    assert_eq!(
        persisted.observed_finalized,
        Some(i64::try_from(BASELINE - 1).unwrap())
    );
    assert_eq!(persisted.heartbeat_at_ms, Some(5_000));
}

#[test]
fn an_idle_reap_without_a_finalized_watermark_is_refused_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    let before = record(&db);
    let evidence = evidence_counts(&conn);

    let error = writer
        .reap_idle(Observation::at(9_000, 1_020), 5_000)
        .unwrap_err();

    assert!(
        matches!(
            error,
            WriterError::Sync(SyncError::Evidence(EvidenceError::NotFinalized))
        ),
        "a reap is bounded by a finalized watermark, got {error:?}"
    );
    assert_eq!(evidence_counts(&conn), evidence);
    assert_eq!(record(&db), before);
}

#[test]
fn an_idle_reap_fault_moves_no_cursor_status_or_evidence() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    conn.execute_batch(
        "CREATE TRIGGER refuse_status BEFORE INSERT ON updater_run_registry \
         BEGIN SELECT RAISE(ABORT, 'injected status failure'); END;",
    )
    .unwrap();
    let before = record(&db);
    let evidence = evidence_counts(&conn);

    let error = writer
        .reap_idle(observation(1_020, CHECKPOINT), 5_000)
        .unwrap_err();

    assert!(
        matches!(error, WriterError::Sync(SyncError::Db(DbError::Sqlite(_)))),
        "{error:?}"
    );
    assert_eq!(
        evidence_counts(&conn),
        evidence,
        "the prune is rolled back with the status write it accompanied"
    );
    assert_eq!(record(&db), before);
    assert_eq!(frame_heights(&conn).len(), 3);
    assert_eq!(
        branch_row(&conn),
        (i64::try_from(BRANCH).unwrap(), rendered(hash_at(BRANCH)))
    );
}

#[test]
fn a_terminal_run_takes_no_idle_reap() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    writer
        .request_stop(StopReason::InternalFailure, 4_000)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Failed);
    let before = record(&db);
    let evidence = evidence_counts(&conn);

    let error = writer
        .reap_idle(observation(1_020, CHECKPOINT), 5_000)
        .unwrap_err();

    assert!(
        matches!(
            error,
            WriterError::Terminal {
                lifecycle: Lifecycle::Failed
            }
        ),
        "a terminal run takes no reap, got {error:?}"
    );
    assert_eq!(evidence_counts(&conn), evidence);
    assert_eq!(record(&db), before);
}

#[test]
fn a_stopping_run_takes_no_idle_reap_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    following(&mut writer);
    writer
        .request_stop(StopReason::AdministrativeStop, 4_000)
        .unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Stopping);
    let before = record(&db);
    let evidence = evidence_counts(&conn);

    let error = writer
        .reap_idle(observation(1_020, CHECKPOINT), 5_000)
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
        "a stopping run admits no reap, got {error:?}"
    );
    assert_eq!(
        evidence_counts(&conn),
        evidence,
        "a refused reap prunes nothing"
    );
    assert_eq!(record(&db), before, "a refused reap writes no status");
}

#[test]
fn a_starting_run_takes_no_idle_reap() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = branch_fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous_writer(&handle, &registry, &db);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);
    let before = record(&db);
    let evidence = evidence_counts(&conn);

    let error = writer
        .reap_idle(observation(1_020, CHECKPOINT), 5_000)
        .unwrap_err();

    assert!(
        matches!(
            error,
            WriterError::Sync(SyncError::Refused {
                refusal: ChunkRefusal::Dormant {
                    lifecycle: Lifecycle::Starting
                },
                ..
            })
        ),
        "a starting run admits no reap, got {error:?}"
    );
    assert_eq!(evidence_counts(&conn), evidence);
    assert_eq!(record(&db), before);
}
