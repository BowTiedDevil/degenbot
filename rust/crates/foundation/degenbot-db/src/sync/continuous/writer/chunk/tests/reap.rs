//! Acceptance for the commit-time recovery-evidence reaping: every continuous
//! chunk commit bounds the evidence it wrote, reports what survives, and rolls the
//! whole candidate block back when the bound cannot be proved (ADR-111 D6).

#![expect(clippy::unwrap_used)]

use alloy::primitives::{B256, U256};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::{
    at, checkpoint, committed_state, continuous, delta, fixture, follow, frame, hash_at, inject,
    record, rendered, row, updater, CURSOR, MARKET, NOW_MS,
};
use crate::read_session::Observation;
use crate::sync::continuous::prune::PruneError;
use crate::sync::continuous::retained::retained_evidence;
use crate::sync::continuous::{
    CanonicalDeltaEncoding, CheckpointRecord, ContinuousChunkEvidence, ContinuousWriter,
    CoverageError, RetainedEvidence,
};
use crate::sync::error::SyncError;
use crate::sync::registry::RunRegistry;
use crate::DbError;

const OTHER: i64 = 2;
const CHAIN: u64 = 1;

fn observed_at(finalized: u64) -> Observation {
    Observation::finalized_at(4_000, 1_025, finalized)
}

/// The baseline a continuous run installs at its first finalized block: the one
/// checkpoint a recovery base can be selected from before any chunk commits.
fn seed_baseline(conn: &Connection) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_checkpoints \
         (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
         VALUES (?1, ?2, ?3, 'v1', 'baseline payload')",
        params![
            MARKET,
            i64::try_from(CURSOR).unwrap(),
            rendered(hash_at(CURSOR))
        ],
    )
    .unwrap();
}

/// One chunk's evidence at an explicit finalized watermark.
fn bounded(
    from: u64,
    number: u64,
    deltas: Vec<CanonicalDeltaEncoding>,
    checkpoint: Option<CheckpointRecord>,
    finalized: u64,
) -> ContinuousChunkEvidence {
    ContinuousChunkEvidence::new(
        at(from),
        frame(number),
        deltas,
        checkpoint,
        observed_at(finalized),
    )
    .unwrap()
}

fn commit(
    writer: &mut ContinuousWriter<'_>,
    evidence: ContinuousChunkEvidence,
) -> RetainedEvidence {
    let (committed, ()) = writer
        .chunk(evidence)
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap()
        .committed()
        .expect("a candidate inside the run's byte bound commits");
    committed.retained()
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

fn frame_heights(conn: &Connection, market: i64) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_frames \
             WHERE market_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    statement
        .query_map(params![market], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn checkpoints_of(conn: &Connection, market: i64) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_checkpoints \
             WHERE market_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    statement
        .query_map(params![market], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn delta_heights(conn: &Connection, market: i64) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT f.block_number FROM aave_v3_continuous_deltas d \
             JOIN aave_v3_continuous_frames f \
               ON f.market_id = d.market_id AND f.block_hash = d.frame_hash \
             WHERE d.market_id = ?1 ORDER BY f.block_number, d.delta_sequence",
        )
        .unwrap();
    statement
        .query_map(params![market], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn heights(from: u64, to: u64) -> Vec<i64> {
    (from..=to)
        .map(|height| i64::try_from(height).unwrap())
        .collect()
}

/// Measure the retained evidence of `market` on a fresh connection, the way an
/// operator's report does.
fn measured(db: &std::path::Path, market: i64) -> RetainedEvidence {
    retained_evidence(&row(db), market).unwrap()
}

#[test]
fn each_commit_bounds_its_evidence_to_the_newest_checkpoint_at_or_below_finality() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_baseline(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let mut created = vec![CURSOR];
    for (number, finalized, checkpointed) in [
        (1_001_u64, 1_000_u64, false),
        (1_002, 1_002, true),
        (1_003, 1_002, false),
        (1_004, 1_003, true),
        (1_005, 1_004, false),
        (1_006, 1_005, true),
    ] {
        let retained = commit(
            &mut writer,
            bounded(
                number - 1,
                number,
                vec![delta("v1", "delta payload")],
                checkpointed.then(|| checkpoint(number)),
                finalized,
            ),
        );
        if checkpointed {
            created.push(number);
        }
        let base = created
            .iter()
            .copied()
            .filter(|height| *height <= finalized)
            .max()
            .unwrap_or(CURSOR);

        let retained_checkpoints = checkpoint_heights(&conn);
        assert!(
            retained_checkpoints.len() <= 2,
            "block {number} retains at most two checkpoints, got {retained_checkpoints:?}"
        );
        assert!(
            retained_checkpoints
                .iter()
                .all(|height| u64::try_from(*height).unwrap() >= base.min(finalized)),
            "block {number} keeps no checkpoint below its base"
        );
        let expected_frames = heights(base + 1, number);
        assert_eq!(
            frame_heights(&conn, MARKET),
            expected_frames,
            "block {number} retains exactly the frames after its recovery base {base}"
        );
        assert_eq!(
            delta_heights(&conn, MARKET).len(),
            expected_frames.len(),
            "block {number} retains exactly the deltas of those frames"
        );
        assert_eq!(
            retained.frames(),
            u64::try_from(expected_frames.len()).unwrap(),
            "the commit reports the frames it retains, not the rows it wrote"
        );
        assert_eq!(
            retained.checkpoints(),
            u64::try_from(retained_checkpoints.len()).unwrap()
        );
        assert_eq!(
            retained.rows(),
            retained.frames() + retained.deltas() + retained.checkpoints()
        );
        assert!(
            retained.bytes() > 0,
            "storage is measured, never assumed zero"
        );
        assert_eq!(
            retained,
            measured(&db, MARKET),
            "the committed report is the retained measurement, not a delta"
        );
    }

    let mirrored = record(&db).evidence;
    let fresh = measured(&db, MARKET);
    assert_eq!(mirrored.rows, Some(i64::try_from(fresh.rows()).unwrap()));
    assert_eq!(mirrored.bytes, Some(i64::try_from(fresh.bytes()).unwrap()));
    assert_eq!(
        mirrored.checkpoint,
        fresh
            .checkpoint()
            .map(|(height, hash)| format!("{height}:{}", rendered(hash)))
    );
}

#[test]
fn an_empty_block_retains_its_frame_and_no_delta() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_baseline(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let retained = commit(
        &mut writer,
        bounded(CURSOR, 1_001, Vec::new(), None, CURSOR),
    );

    assert_eq!(retained.frames(), 1);
    assert_eq!(retained.deltas(), 0);
    assert_eq!(
        retained.checkpoints(),
        1,
        "the baseline checkpoint survives"
    );
    assert_eq!(retained.rows(), 2);
    assert_eq!(frame_heights(&conn, MARKET), heights(1_001, 1_001));
    assert_eq!(delta_heights(&conn, MARKET).len(), 0);
}

#[test]
fn no_checkpoint_at_or_below_the_finalized_watermark_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_baseline(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    for number in [1_001_u64, 1_002] {
        let retained = commit(
            &mut writer,
            bounded(
                number - 1,
                number,
                vec![delta("v1", "delta payload")],
                None,
                999,
            ),
        );
        assert_eq!(
            retained.frames(),
            number - CURSOR,
            "a market with no eligible base keeps every frame it wrote"
        );
    }

    assert_eq!(frame_heights(&conn, MARKET), heights(1_001, 1_002));
    assert_eq!(checkpoint_heights(&conn), heights(CURSOR, CURSOR));
}

#[test]
fn a_prune_fault_rolls_back_the_whole_candidate_block() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_baseline(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    commit(
        &mut writer,
        bounded(
            CURSOR,
            1_001,
            vec![delta("v1", "delta payload")],
            None,
            CURSOR,
        ),
    );
    inject(
        &conn,
        "CREATE TRIGGER refuse_prune BEFORE DELETE ON aave_v3_continuous_frames \
         BEGIN SELECT RAISE(ABORT, 'injected prune failure'); END;",
    );
    let before = committed_state(&conn);

    let error = writer
        .chunk(bounded(
            1_001,
            1_002,
            vec![delta("v1", "delta payload")],
            Some(checkpoint(1_002)),
            1_002,
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap_err();

    assert!(
        matches!(error, SyncError::Db(DbError::Sqlite(_))),
        "{error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the refused prune rolls back the frame, deltas, checkpoint, branch, mirror, and status"
    );
    assert_eq!(writer.branch(), at(1_001));
    assert_eq!(frame_heights(&conn, MARKET), heights(1_001, 1_001));
}

#[test]
fn a_coverage_defect_refuses_the_commit_and_repairs_nothing() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_baseline(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    commit(
        &mut writer,
        bounded(
            CURSOR,
            1_001,
            vec![delta("v1", "delta payload")],
            None,
            CURSOR,
        ),
    );
    conn.execute(
        "DELETE FROM aave_v3_continuous_deltas WHERE frame_hash = ?1",
        params![rendered(hash_at(1_001))],
    )
    .unwrap();
    conn.execute(
        "DELETE FROM aave_v3_continuous_frames WHERE block_hash = ?1",
        params![rendered(hash_at(1_001))],
    )
    .unwrap();
    let before = committed_state(&conn);

    let error = writer
        .chunk(bounded(
            1_001,
            1_002,
            vec![delta("v1", "delta payload")],
            None,
            1_002,
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap_err();

    assert!(
        matches!(
            error,
            SyncError::RecoveryEvidence(ref refusal)
                if matches!(
                    **refusal,
                    PruneError::Coverage(CoverageError::FrameMissing { height: 1_001 })
                )
        ),
        "a chain the evidence cannot prove is a typed refusal, never a silent prune: {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "nothing was pruned, appended, or mirrored"
    );
    assert_eq!(writer.branch(), at(1_001));
}

#[test]
fn a_second_markets_evidence_survives_this_markets_prune() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_baseline(&conn);
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, ?2, 'other', 1)",
        params![OTHER, i64::try_from(CHAIN).unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![OTHER, 2_000, rendered(B256::from(U256::from(2_000)))],
    )
    .unwrap();
    for height in 2_000..2_004 {
        conn.execute(
            "INSERT INTO aave_v3_continuous_frames \
             (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                OTHER,
                height,
                rendered(B256::from(U256::from(height))),
                height - 1,
                rendered(B256::from(U256::from(height - 1)))
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aave_v3_continuous_checkpoints \
             (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
             VALUES (?1, ?2, ?3, 'v1', 'other payload')",
            params![OTHER, height, rendered(B256::from(U256::from(height)))],
        )
        .unwrap();
    }
    let other_frames = frame_heights(&conn, OTHER);
    let other_checkpoints = checkpoints_of(&conn, OTHER);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let retained = commit(
        &mut writer,
        bounded(
            CURSOR,
            1_001,
            vec![delta("v1", "delta payload")],
            Some(checkpoint(1_001)),
            1_001,
        ),
    );

    assert_eq!(
        frame_heights(&conn, OTHER),
        other_frames,
        "one market's prune never deletes another market's frames"
    );
    assert_eq!(
        checkpoints_of(&conn, OTHER),
        other_checkpoints,
        "one market's prune never deletes another market's checkpoints"
    );
    assert_eq!(
        retained.checkpoints(),
        1,
        "this market's own checkpoint count stays its own"
    );
    assert!(
        retained.bytes()
            >= u64::try_from(
                conn.query_row(
                    "SELECT COALESCE(SUM(length(encoding_version) + length(checkpoint_payload)), 0) \
                     FROM aave_v3_continuous_checkpoints",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
            )
            .unwrap(),
        "shared evidence tables are attributed whole, so no market's rows are undercounted"
    );
}
