#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use alloy::primitives::{B256, U256};
use rusqlite::{params, Connection, OptionalExtension};
use tempfile::TempDir;

use super::super::coverage::{select_base, validate_chain_from, CoverageError};
use super::super::retained::retained_evidence;
use super::{prune_recovery_evidence, PruneError, PruneOutcome, RetainedDefect};
use crate::sync::continuous::BranchCursor;
use crate::sync::error::SyncError;
use crate::DbError;

const MARKET: i64 = 1;
const OTHER: i64 = 2;
const CHAIN: u64 = 1;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn column(value: u64) -> i64 {
    i64::try_from(value).unwrap()
}

fn fixture(dir: &Path) -> (PathBuf, Connection) {
    let path = dir.join("degenbot.db");
    crate::create_new_database(&path).unwrap();
    let conn = fresh(&path);
    for market in [MARKET, OTHER] {
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, ?2, ?3, 1)",
            params![market, column(CHAIN), format!("market-{market}")],
        )
        .unwrap();
    }
    (path, conn)
}

fn fresh(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn
}

fn branch_cursor(conn: &Connection, market: i64, height: u64) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_cursor (market_id, block_number, block_hash) \
         VALUES (?1, ?2, ?3)",
        params![market, column(height), rendered(hash_at(height))],
    )
    .unwrap();
}

fn checkpoint(conn: &Connection, market: i64, height: u64) {
    checkpoint_at(conn, market, height, hash_at(height));
}

fn checkpoint_at(conn: &Connection, market: i64, height: u64, hash: B256) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_checkpoints \
         (market_id, block_number, block_hash, encoding_version, checkpoint_payload) \
         VALUES (?1, ?2, ?3, 'v1', ?4)",
        params![
            market,
            column(height),
            rendered(hash),
            format!("checkpoint payload {height}")
        ],
    )
    .unwrap();
}

fn frame(conn: &Connection, market: i64, height: u64) {
    frame_at(
        conn,
        market,
        height,
        hash_at(height),
        height - 1,
        hash_at(height - 1),
    );
}

fn frame_at(
    conn: &Connection,
    market: i64,
    height: u64,
    hash: B256,
    parent: u64,
    parent_hash: B256,
) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_frames \
         (market_id, block_number, block_hash, parent_block_number, parent_block_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            market,
            column(height),
            rendered(hash),
            column(parent),
            rendered(parent_hash)
        ],
    )
    .unwrap();
}

fn chain(conn: &Connection, market: i64, from: u64, to: u64) {
    for height in from..=to {
        frame(conn, market, height);
    }
}

fn delta(conn: &Connection, market: i64, height: u64, sequence: u64, payload: &str) {
    conn.execute(
        "INSERT INTO aave_v3_continuous_deltas \
         (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
         VALUES (?1, ?2, ?3, 'v1', ?4)",
        params![market, rendered(hash_at(height)), column(sequence), payload],
    )
    .unwrap();
}

fn deltas(conn: &Connection, market: i64, height: u64, count: u64) {
    for sequence in 0..count {
        delta(conn, market, height, sequence, "delta payload");
    }
}

fn read_branch(conn: &Connection, market: i64) -> Option<BranchCursor> {
    conn.query_row(
        "SELECT block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1",
        params![market],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )
    .optional()
    .unwrap()
    .map(|(height, hash)| BranchCursor::from_columns(market, height, &hash).unwrap())
}

/// The newest checkpoint the market retains after a prune, measured from the
/// evidence the prune left behind.
fn retained_checkpoint(path: &Path) -> Option<u64> {
    retained_evidence(&fresh(path), MARKET)
        .unwrap()
        .checkpoint()
        .map(|(height, _)| height)
}

fn checkpoint_heights(conn: &Connection, market: i64) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_checkpoints \
             WHERE market_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    let rows = statement
        .query_map(params![market], |row| row.get(0))
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn frame_heights(conn: &Connection, market: i64) -> Vec<i64> {
    let mut statement = conn
        .prepare(
            "SELECT block_number FROM aave_v3_continuous_frames \
             WHERE market_id = ?1 ORDER BY block_number",
        )
        .unwrap();
    let rows = statement
        .query_map(params![market], |row| row.get(0))
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn delta_rows(conn: &Connection, market: i64) -> Vec<(String, i64)> {
    let mut statement = conn
        .prepare(
            "SELECT d.frame_hash, d.delta_sequence FROM aave_v3_continuous_deltas d \
             JOIN aave_v3_continuous_frames f \
               ON f.market_id = d.market_id AND f.block_hash = d.frame_hash \
             WHERE d.market_id = ?1 ORDER BY f.block_number, d.delta_sequence",
        )
        .unwrap();
    let rows = statement
        .query_map(params![market], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn orphans(conn: &Connection, market: i64) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM aave_v3_continuous_deltas \
         WHERE market_id = ?1 AND frame_hash NOT IN ( \
             SELECT block_hash FROM aave_v3_continuous_frames WHERE market_id = ?1)",
        params![market],
        |row| row.get(0),
    )
    .unwrap()
}

fn digest(conn: &Connection, query: &str, market: i64) -> String {
    let mut statement = conn.prepare(query).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query(params![market]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for index in 0..columns {
            let value: rusqlite::types::Value = row.get(index).unwrap();
            write!(out, "{value:?},").unwrap();
        }
        out.push('\n');
    }
    out
}

fn snapshot(conn: &Connection, market: i64) -> String {
    [
        digest(
            conn,
            "SELECT block_number, block_hash FROM aave_v3_continuous_cursor \
             WHERE market_id = ?1",
            market,
        ),
        digest(
            conn,
            "SELECT block_number, block_hash, parent_block_number, parent_block_hash \
             FROM aave_v3_continuous_frames WHERE market_id = ?1 \
             ORDER BY block_number, block_hash",
            market,
        ),
        digest(
            conn,
            "SELECT frame_hash, delta_sequence, encoding_version, delta_encoding \
             FROM aave_v3_continuous_deltas WHERE market_id = ?1 \
             ORDER BY frame_hash, delta_sequence",
            market,
        ),
        digest(
            conn,
            "SELECT block_number, block_hash, encoding_version, checkpoint_payload \
             FROM aave_v3_continuous_checkpoints WHERE market_id = ?1 \
             ORDER BY block_number, block_hash",
            market,
        ),
    ]
    .join("\n")
}

/// Run the reaper the way the writer will: over one caller-owned transaction
/// that commits only when the reaper returns, and rolls the whole prune back
/// when it does not.
fn prune(path: &Path, market: i64, finalized: u64) -> Result<PruneOutcome, PruneError> {
    let mut conn = fresh(path);
    let transaction = conn.transaction().unwrap();
    let outcome = prune_recovery_evidence(&transaction, market, finalized)?;
    transaction.commit().unwrap();
    Ok(outcome)
}

fn report(outcome: PruneOutcome) -> super::PruneReport {
    match outcome {
        PruneOutcome::Pruned(report) => report,
        PruneOutcome::NoEligibleBase => unreachable!("an eligible base prunes"),
    }
}

/// The evidence one arm expects to survive, stated as exact identities rather
/// than counts.
struct Retained {
    checkpoints: Vec<i64>,
    frames: Vec<i64>,
    deltas: Vec<(String, i64)>,
}

fn evidence(checkpoints: &[u64], frames: &[u64], deltas: &[(u64, u64)]) -> Retained {
    Retained {
        checkpoints: checkpoints.iter().map(|height| column(*height)).collect(),
        frames: frames.iter().map(|height| column(*height)).collect(),
        deltas: deltas
            .iter()
            .map(|(height, sequence)| (rendered(hash_at(*height)), column(*sequence)))
            .collect(),
    }
}

/// Prove from a FRESH connection that the committed evidence covers the branch
/// from the exact finalized recovery base: the reaper's own invariant, restated
/// against the rows a success or failure arm left behind.
fn assert_evidence(path: &Path, market: i64, finalized: u64, base: u64, expected: &Retained) {
    let conn = fresh(path);
    let branch = read_branch(&conn, market).expect("the branch cursor survived");
    let selected = select_base(&conn, market, finalized.min(branch.height()))
        .unwrap()
        .expect("an eligible recovery base");
    assert_eq!(
        selected.height(),
        base,
        "coverage is proved from the exact finalized recovery base"
    );
    validate_chain_from(&conn, market, selected, branch).unwrap();
    let checkpoints = checkpoint_heights(&conn, market);
    assert_eq!(
        checkpoints, expected.checkpoints,
        "exact checkpoints retained"
    );
    assert!(
        checkpoints.len() <= 2,
        "a prune retains at most two checkpoints, found {checkpoints:?}"
    );
    assert_eq!(
        frame_heights(&conn, market),
        expected.frames,
        "exact frames retained"
    );
    assert_eq!(
        delta_rows(&conn, market),
        expected.deltas,
        "exact deltas retained"
    );
    assert_eq!(orphans(&conn, market), 0, "no orphan deltas");
}

fn assert_unchanged(path: &Path, market: i64, before: &str) {
    assert_eq!(
        snapshot(&fresh(path), market),
        before,
        "a refused prune leaves the evidence byte-for-byte"
    );
}

fn inject(conn: &Connection, trigger: &str) {
    conn.execute_batch(trigger).unwrap();
}

/// A layout whose recovery base is 100 and whose unfinalized tail ends at the
/// branch cursor, so an arm's defect is the only thing between the evidence and
/// a prune.
fn sealed_chain(conn: &Connection) {
    branch_cursor(conn, MARKET, 300);
    checkpoint(conn, MARKET, 100);
    chain(conn, MARKET, 101, 300);
}

#[test]
fn a_market_with_no_checkpoint_at_or_below_the_watermark_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    chain(&conn, MARKET, 201, 300);
    checkpoint(&conn, MARKET, 260);
    let before = snapshot(&fresh(&path), MARKET);

    let outcome = prune(&path, MARKET, 200).unwrap();

    assert_eq!(outcome, PruneOutcome::NoEligibleBase);
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn finality_between_two_checkpoints_selects_the_older_checkpoint_as_the_base() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    checkpoint(&conn, MARKET, 200);
    chain(&conn, MARKET, 101, 300);
    deltas(&conn, MARKET, 150, 1);
    deltas(&conn, MARKET, 180, 2);
    deltas(&conn, MARKET, 250, 2);
    deltas(&conn, MARKET, 300, 1);

    let outcome = prune(&path, MARKET, 250).unwrap();

    let report = report(outcome);
    assert_eq!(report.base().height(), 200);
    assert_eq!(retained_checkpoint(&path), Some(200));
    assert_eq!(report.removed_checkpoints(), 1);
    assert_eq!(report.removed_frames(), 100);
    assert_eq!(report.removed_deltas(), 3);
    assert_evidence(
        &path,
        MARKET,
        250,
        200,
        &evidence(
            &[200],
            &(201..=300).collect::<Vec<_>>(),
            &[(250, 0), (250, 1), (300, 0)],
        ),
    );
}

#[test]
fn a_watermark_at_the_newest_checkpoint_retains_one_checkpoint_row() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 250);
    chain(&conn, MARKET, 201, 300);

    let outcome = prune(&path, MARKET, 250).unwrap();

    let report = report(outcome);
    assert_eq!(report.base().height(), 250);
    assert_eq!(retained_checkpoint(&path), Some(250));
    assert_eq!(report.removed_checkpoints(), 0);
    assert_eq!(report.removed_frames(), 50);
    assert_evidence(
        &path,
        MARKET,
        250,
        250,
        &evidence(&[250], &(251..=300).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn a_newer_unfinalized_checkpoint_is_retained_beside_the_base() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    for height in [50, 100, 200, 280] {
        checkpoint(&conn, MARKET, height);
    }
    chain(&conn, MARKET, 51, 300);
    deltas(&conn, MARKET, 75, 1);
    deltas(&conn, MARKET, 200, 1);
    deltas(&conn, MARKET, 280, 2);

    let outcome = prune(&path, MARKET, 120).unwrap();

    let report = report(outcome);
    assert_eq!(report.base().height(), 100);
    assert_eq!(
        retained_checkpoint(&path),
        Some(280),
        "the newest overall checkpoint survives even though finality stands below it"
    );
    assert_eq!(report.removed_checkpoints(), 2);
    assert_eq!(report.removed_frames(), 50);
    assert_eq!(report.removed_deltas(), 1);

    let conn = fresh(&path);
    let branch = read_branch(&conn, MARKET).unwrap();
    assert_eq!(
        select_base(&conn, MARKET, branch.height())
            .unwrap()
            .unwrap()
            .height(),
        280,
        "the newest checkpoint the cursor admits is the unfinalized one, which is not the base"
    );
    assert_evidence(
        &path,
        MARKET,
        120,
        100,
        &evidence(
            &[100, 280],
            &(101..=300).collect::<Vec<_>>(),
            &[(200, 0), (280, 0), (280, 1)],
        ),
    );
}

#[test]
fn several_old_checkpoints_are_removed_down_to_the_recovery_base() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 400);
    for height in [50, 100, 150, 200] {
        checkpoint(&conn, MARKET, height);
    }
    chain(&conn, MARKET, 51, 400);

    let outcome = prune(&path, MARKET, 260).unwrap();

    let report = report(outcome);
    assert_eq!(report.base().height(), 200);
    assert_eq!(report.removed_checkpoints(), 3);
    assert_eq!(report.removed_frames(), 150);
    assert_evidence(
        &path,
        MARKET,
        260,
        200,
        &evidence(&[200], &(201..=400).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn empty_frames_are_links_the_prune_keeps() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 101, 300);
    deltas(&conn, MARKET, 110, 2);
    deltas(&conn, MARKET, 300, 1);

    let outcome = prune(&path, MARKET, 200).unwrap();

    let report = report(outcome);
    assert_eq!(report.removed_frames(), 0);
    assert_eq!(report.removed_deltas(), 0);
    assert_eq!(report.removed_checkpoints(), 0);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(
            &[100],
            &(101..=300).collect::<Vec<_>>(),
            &[(110, 0), (110, 1), (300, 0)],
        ),
    );
}

#[test]
fn multi_delta_frames_keep_their_contiguous_sequences() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    for height in [50, 100, 150] {
        checkpoint(&conn, MARKET, height);
    }
    chain(&conn, MARKET, 51, 300);
    deltas(&conn, MARKET, 75, 2);
    deltas(&conn, MARKET, 120, 3);
    deltas(&conn, MARKET, 150, 2);
    deltas(&conn, MARKET, 200, 1);

    let outcome = prune(&path, MARKET, 120).unwrap();

    let report = report(outcome);
    assert_eq!(report.base().height(), 100);
    assert_eq!(retained_checkpoint(&path), Some(150));
    assert_eq!(report.removed_checkpoints(), 1);
    assert_eq!(report.removed_deltas(), 2);
    let retained = retained_evidence(&fresh(&path), MARKET).unwrap();
    assert_eq!(retained.frames(), 200);
    assert_eq!(retained.deltas(), 6, "six deltas survive above the base");
    assert_eq!(
        retained.checkpoints(),
        2,
        "the recovery base and the newest checkpoint survive"
    );
    assert!(
        retained.bytes() > 138,
        "retained storage is measured, never the payload bytes alone: {}",
        retained.bytes()
    );
    assert_evidence(
        &path,
        MARKET,
        120,
        100,
        &evidence(
            &[100, 150],
            &(101..=300).collect::<Vec<_>>(),
            &[(120, 0), (120, 1), (120, 2), (150, 0), (150, 1), (200, 0)],
        ),
    );
}

#[test]
fn a_missing_frame_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    sealed_chain(&conn);
    conn.execute(
        "DELETE FROM aave_v3_continuous_frames WHERE market_id = ?1 AND block_number = 150",
        params![MARKET],
    )
    .unwrap();
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::FrameMissing { height: 150 })
        ),
        "a skipped height is a missing frame, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_forked_frame_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    sealed_chain(&conn);
    frame_at(&conn, MARKET, 150, hash_at(1_150), 149, hash_at(149));
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::FrameFork { height: 150 })
        ),
        "two frames at one height fork the evidence, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_broken_parent_link_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    sealed_chain(&conn);
    conn.execute(
        "UPDATE aave_v3_continuous_frames SET parent_block_hash = ?1 \
         WHERE market_id = ?2 AND block_number = 150",
        params![rendered(hash_at(999)), MARKET],
    )
    .unwrap();
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::BrokenLink { height: 150, .. })
        ),
        "a frame that names another parent breaks the chain, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_delta_gap_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    sealed_chain(&conn);
    delta(&conn, MARKET, 150, 0, "first");
    delta(&conn, MARKET, 150, 2, "third");
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::DeltaGap {
                height: 150,
                expected: 1,
                found: 2
            })
        ),
        "a skipped sequence leaves the frame incomplete, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

/// The delta table's own primary key makes a repeated sequence unwritable, so the
/// arm is proved against a database whose delta table admits one: the shape a
/// corrupted or hand-edited file has.
fn duplicate_sequences_admitted(conn: &Connection) {
    conn.execute_batch(
        "DROP TABLE aave_v3_continuous_deltas;
         CREATE TABLE aave_v3_continuous_deltas (
             market_id INTEGER NOT NULL,
             frame_hash VARCHAR(66) NOT NULL,
             delta_sequence INTEGER NOT NULL,
             encoding_version TEXT NOT NULL,
             delta_encoding TEXT NOT NULL,
             FOREIGN KEY(market_id) REFERENCES aave_v3_markets (id) ON DELETE CASCADE,
             FOREIGN KEY(market_id, frame_hash)
                 REFERENCES aave_v3_continuous_frames (market_id, block_hash)
                 ON DELETE CASCADE,
             CHECK (delta_sequence >= 0),
             CHECK (length(encoding_version) > 0),
             CHECK (length(delta_encoding) > 0),
             CHECK (substr(frame_hash, 1, 2) = '0x' AND length(frame_hash) = 66)
         );",
    )
    .unwrap();
}

#[test]
fn a_repeated_delta_sequence_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    sealed_chain(&conn);
    duplicate_sequences_admitted(&conn);
    delta(&conn, MARKET, 150, 0, "first");
    delta(&conn, MARKET, 150, 0, "first again");
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::DeltaDuplicate {
                height: 150,
                sequence: 0
            })
        ),
        "a repeated sequence cannot be replayed exactly once, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_checkpoint_that_names_another_block_at_the_cursor_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint_at(&conn, MARKET, 300, hash_at(299));
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 300).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::CheckpointMismatch { height: 300, .. })
        ),
        "a checkpoint at the cursor must state the cursor's block, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn frames_that_end_at_another_block_prune_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 101, 299);
    frame_at(&conn, MARKET, 300, hash_at(1_300), 299, hash_at(299));
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::CursorMismatch { .. })
        ),
        "the linked frames must reach the branch cursor's block, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_frame_beyond_the_branch_cursor_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    sealed_chain(&conn);
    frame(&conn, MARKET, 301);
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::FrameBeyondCursor { cursor: 300 })
        ),
        "evidence past the cursor is not this branch, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_delta_delete_failure_rolls_back_the_surrounding_transaction() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    deltas(&conn, MARKET, 75, 1);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER refuse_delta_delete BEFORE DELETE ON aave_v3_continuous_deltas \
         BEGIN SELECT RAISE(ABORT, 'injected delta delete failure'); END;",
    );

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(error, PruneError::Sync(SyncError::Db(DbError::Sqlite(_)))),
        "a refused delete is a database failure, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[100], &(51..=300).collect::<Vec<_>>(), &[(75, 0)]),
    );
}

#[test]
fn a_frame_delete_failure_rolls_back_the_surrounding_transaction() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    deltas(&conn, MARKET, 75, 1);
    deltas(&conn, MARKET, 250, 1);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER refuse_frame_delete BEFORE DELETE ON aave_v3_continuous_frames \
         BEGIN SELECT RAISE(ABORT, 'injected frame delete failure'); END;",
    );

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(error, PruneError::Sync(SyncError::Db(DbError::Sqlite(_)))),
        "a refused delete is a database failure, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(
            &[100],
            &(51..=300).collect::<Vec<_>>(),
            &[(75, 0), (250, 0)],
        ),
    );
}

#[test]
fn a_checkpoint_delete_failure_rolls_back_the_surrounding_transaction() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 50);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER refuse_checkpoint_delete BEFORE DELETE ON aave_v3_continuous_checkpoints \
         BEGIN SELECT RAISE(ABORT, 'injected checkpoint delete failure'); END;",
    );

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(error, PruneError::Sync(SyncError::Db(DbError::Sqlite(_)))),
        "a refused delete is a database failure, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[50, 100], &(51..=300).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn a_post_prune_coverage_failure_rolls_back_the_surrounding_transaction() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER break_retained_frame AFTER DELETE ON aave_v3_continuous_frames \
         BEGIN UPDATE aave_v3_continuous_frames SET parent_block_hash =                  '0x0000000000000000000000000000000000000000000000000000000000000000' \
               WHERE market_id = 1 AND block_number = 250; END;",
    );

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Retained(RetainedDefect::Coverage(CoverageError::BrokenLink {
                height: 250,
                ..
            }))
        ),
        "the post-prune chain must still prove the branch, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[100], &(51..=300).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn a_repeated_prune_removes_nothing_and_keeps_the_same_identities() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    for height in [50, 100, 200, 280] {
        checkpoint(&conn, MARKET, height);
    }
    chain(&conn, MARKET, 51, 300);
    deltas(&conn, MARKET, 120, 2);

    let first = prune(&path, MARKET, 120).unwrap();
    let after_first = snapshot(&fresh(&path), MARKET);
    let second = prune(&path, MARKET, 120).unwrap();

    assert!(matches!(first, PruneOutcome::Pruned(_)));
    let report = report(second);
    assert_eq!(report.removed_checkpoints(), 0);
    assert_eq!(report.removed_frames(), 0);
    assert_eq!(report.removed_deltas(), 0);
    assert_eq!(report.base().height(), 100);
    assert_eq!(retained_checkpoint(&path), Some(280));
    assert_eq!(
        snapshot(&fresh(&path), MARKET),
        after_first,
        "a repeated prune writes nothing"
    );
    assert_evidence(
        &path,
        MARKET,
        120,
        100,
        &evidence(
            &[100, 280],
            &(101..=300).collect::<Vec<_>>(),
            &[(120, 0), (120, 1)],
        ),
    );
}

#[test]
fn another_markets_evidence_is_never_pruned() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 50);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    deltas(&conn, MARKET, 75, 1);

    branch_cursor(&conn, OTHER, 400);
    checkpoint(&conn, OTHER, 50);
    chain(&conn, OTHER, 51, 400);
    deltas(&conn, OTHER, 75, 1);
    let other_before = snapshot(&fresh(&path), OTHER);

    let outcome = prune(&path, MARKET, 200).unwrap();

    assert!(matches!(outcome, PruneOutcome::Pruned(_)));
    assert_eq!(
        snapshot(&fresh(&path), OTHER),
        other_before,
        "the reaper is one market's: no other market loses a row"
    );
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[100], &(101..=300).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn a_stale_checkpoint_that_survives_a_delete_is_a_retained_defect() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 50);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER keep_stale_checkpoint BEFORE DELETE ON aave_v3_continuous_checkpoints \
         WHEN OLD.block_number = 50 BEGIN SELECT RAISE(IGNORE); END;",
    );

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Retained(RetainedDefect::StaleCheckpoint {
                height: 50,
                base: 100,
                newest: 100
            })
        ),
        "a checkpoint older than the base must not survive, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[50, 100], &(51..=300).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn a_missing_retained_checkpoint_is_a_retained_defect() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 50);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER drop_retained_checkpoint AFTER DELETE ON aave_v3_continuous_checkpoints \
         BEGIN DELETE FROM aave_v3_continuous_checkpoints \
               WHERE market_id = 1 AND block_number = 100; END;",
    );

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Retained(RetainedDefect::MissingCheckpoint { height: 100, .. })
        ),
        "the recovery base must survive the prune, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[50, 100], &(51..=300).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn a_stale_frame_that_survives_a_delete_is_a_retained_defect() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER keep_stale_frame BEFORE DELETE ON aave_v3_continuous_frames \
         WHEN OLD.block_number = 75 BEGIN SELECT RAISE(IGNORE); END;",
    );

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Retained(RetainedDefect::StaleFrame {
                height: 75,
                base: 100
            })
        ),
        "a frame at or below the base must not survive, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[100], &(51..=300).collect::<Vec<_>>(), &[]),
    );
}

#[test]
fn a_delta_left_without_its_frame_is_a_retained_defect() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 51, 300);
    deltas(&conn, MARKET, 75, 1);
    let before = snapshot(&fresh(&path), MARKET);
    inject(
        &conn,
        "CREATE TRIGGER keep_orphan_delta BEFORE DELETE ON aave_v3_continuous_deltas \
         BEGIN SELECT RAISE(IGNORE); END;",
    );

    // Foreign keys off is the state in which a removed frame leaves its deltas
    // behind: the cascade that would have taken them never runs.
    let mut lax = Connection::open(&path).unwrap();
    lax.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    let transaction = lax.transaction().unwrap();
    let error = prune_recovery_evidence(&transaction, MARKET, 200).unwrap_err();
    drop(transaction);

    assert!(
        matches!(
            error,
            PruneError::Retained(RetainedDefect::OrphanDelta { .. })
        ),
        "a delta whose frame the prune removed must not survive, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_evidence(
        &path,
        MARKET,
        200,
        100,
        &evidence(&[100], &(51..=300).collect::<Vec<_>>(), &[(75, 0)]),
    );
}

#[test]
fn a_pre_existing_orphan_delta_above_the_base_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    chain(&conn, MARKET, 101, 300);
    let malformed = Connection::open(&path).unwrap();
    malformed.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    malformed
        .execute(
            "INSERT INTO aave_v3_continuous_deltas \
             (market_id, frame_hash, delta_sequence, encoding_version, delta_encoding) \
             VALUES (?1, ?2, 0, 'v1', 'orphan payload')",
            params![MARKET, rendered(hash_at(9_999))],
        )
        .unwrap();
    drop(malformed);
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::DeltaOrphan { .. })
        ),
        "a delta above the base that no frame owns is a refusal, not a cleanup, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
    assert_eq!(
        orphans(&fresh(&path), MARKET),
        1,
        "the malformed row survives a refused prune"
    );
}

#[test]
fn a_newest_checkpoint_above_the_branch_cursor_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    checkpoint(&conn, MARKET, 350);
    chain(&conn, MARKET, 101, 300);
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::CheckpointBeyondCursor {
                height: 350,
                cursor: 300
            })
        ),
        "a checkpoint above the branch cannot be retained beside it, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_newest_checkpoint_that_names_another_block_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    checkpoint_at(&conn, MARKET, 250, hash_at(9_250));
    chain(&conn, MARKET, 101, 300);
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::CheckpointOffBranch { height: 250, .. })
        ),
        "a checkpoint inside the branch must state the frame's block, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}

#[test]
fn a_newest_checkpoint_at_the_cursor_that_names_another_block_prunes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, conn) = fixture(dir.path());
    branch_cursor(&conn, MARKET, 300);
    checkpoint(&conn, MARKET, 100);
    checkpoint_at(&conn, MARKET, 300, hash_at(9_300));
    chain(&conn, MARKET, 101, 300);
    let before = snapshot(&fresh(&path), MARKET);

    let error = prune(&path, MARKET, 200).unwrap_err();

    assert!(
        matches!(
            error,
            PruneError::Coverage(CoverageError::CheckpointMismatch { height: 300, .. })
        ),
        "a checkpoint at the cursor must state the cursor's block, got {error:?}"
    );
    assert_unchanged(&path, MARKET, &before);
}
