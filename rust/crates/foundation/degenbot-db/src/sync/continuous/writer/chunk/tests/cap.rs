//! Acceptance for the continuous run's evidence byte cap (ADR-111 D6): a
//! candidate whose projected post-reaper evidence crosses the run's byte bound
//! rolls back whole, the writer records the `Paused` that rollback obligates
//! before it returns, and the same candidate commits once a larger bound admits
//! it.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use rusqlite::Connection;
use tempfile::TempDir;

use super::{
    apply_user, at, checkpoint, continuous, delta, digest, evidence, fixture, follow, frame,
    observed, record, updater, users, CURSOR, MARKET, NOW_MS,
};
use crate::sync::continuous::retained::retained_evidence;
use crate::sync::continuous::AaveChunkApply;
use crate::sync::continuous::{
    ContinuousChunkEvidence, ContinuousWriter, EvidenceCap, EvidenceLimits, EvidencePressure,
    RetainedEvidence,
};
use crate::sync::error::SyncError;
use crate::sync::registry::RunRegistry;
use crate::sync::Lifecycle;
use crate::DbError;

/// The apply's relational writes: one user and one collateral balance, the pair a
/// rolled-back candidate must leave behind no trace of.
fn write_balances(apply: &AaveChunkApply<'_>) -> Result<(), DbError> {
    let transaction = apply.fixture_connection();
    apply_user(transaction, 7);
    transaction.execute(
        "INSERT INTO aave_v3_collateral_positions \
         (user_id, asset_id, balance, last_index) VALUES (7, 1, '500', '9')",
        [],
    )?;
    Ok(())
}

/// One reserve with its three token identities, committed before the chunk so the
/// apply can write a balance row against it.
fn seed_reserve(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES \
           (1, 1, '0x0000000000000000000000000000000000000001', 'Wrapped Ether', 'WETH', 18), \
           (2, 1, '0x0000000000000000000000000000000000000002', 'Aave WETH', 'aWETH', 18), \
           (3, 1, '0x0000000000000000000000000000000000000003', 'Aave variable debt WETH', \
            'variableDebtWETH', 18); \
         INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, \
           a_token_revision, v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
           borrow_index, borrow_rate) \
         VALUES (1, 1, 1, 2, 1, 3, 1, '1000000000000000000000000000', '1', \
           '1000000000000000000000000001', '2');",
    )
    .unwrap();
}

fn balances(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM aave_v3_collateral_positions",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// One candidate's evidence: its frame, one delta, and a static checkpoint, so a
/// rolled-back candidate would have written every kind of evidence row.
fn candidate() -> ContinuousChunkEvidence {
    ContinuousChunkEvidence::new(
        at(1_001),
        frame(1_002),
        vec![delta("v1", "second")],
        Some(checkpoint(1_002)),
        observed(),
    )
    .unwrap()
}

/// Every row a capped candidate must leave exactly as it found it: the market
/// mirror, the branch cursor, the evidence tables, and the relational rows its
/// apply wrote. The registry is excluded on purpose — the capped commit writes the
/// run's own `Paused` status there.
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
        digest(conn, "SELECT * FROM aave_v3_users ORDER BY id"),
        digest(conn, "SELECT * FROM aave_v3_collateral_positions"),
    ]
    .join("\n")
}

/// The persisted pause a capped commit must leave behind: the `Paused` lifecycle
/// beside the heartbeat, the unchanged cursor, and the measurement the commit
/// took, on a run that still holds its fence and names no stop reason.
fn assert_pause_recorded(db: &Path, measured: RetainedEvidence, heartbeat_ms: i64, cursor: i64) {
    let paused = record(db);
    assert_eq!(
        paused.lifecycle,
        Lifecycle::Paused,
        "the writer records the pause the rollback obligates before it returns"
    );
    assert_eq!(paused.stop_reason, None, "cap pressure is no stop reason");
    assert!(paused.is_active(), "the paused run keeps its fence");
    assert_eq!(paused.heartbeat_at_ms, Some(heartbeat_ms));
    assert_eq!(paused.cursor, Some(cursor), "the pause moves no cursor");
    assert_eq!(
        paused.evidence.rows,
        Some(i64::try_from(measured.rows()).unwrap()),
        "the paused record states the retained measurement the commit took"
    );
    assert_eq!(
        paused.evidence.bytes,
        Some(i64::try_from(measured.bytes()).unwrap())
    );
}

/// One committed first chunk over the fixture's cursor, so every capped candidate
/// below extends a real branch rather than the fixture's lone claim.
fn first_chunk(writer: &mut ContinuousWriter<'_>) {
    writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap()
        .committed()
        .expect("the first chunk commits");
}

#[test]
fn a_byte_capped_candidate_rolls_back_whole_and_records_the_pause() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_reserve(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    first_chunk(&mut writer);

    let measured = retained_evidence(&conn, MARKET).unwrap();
    let limits = EvidenceLimits::new(256, measured.bytes() / 2).unwrap();
    writer = writer.with_limits(limits);
    let before = evidence_snapshot(&conn);
    let users_before = users(&conn);

    let outcome = writer
        .chunk(candidate())
        .unwrap()
        .commit(write_balances, 6_000)
        .unwrap();

    assert!(outcome.is_capped());
    let pressure = outcome
        .pressure()
        .expect("a candidate past the run's byte bound reports its pressure instead of committing");
    assert!(
        matches!(
            pressure.cap(),
            EvidenceCap::EvidenceBytes { projected } if projected > limits.max_evidence_bytes()
        ),
        "the pressure names the projection that crossed the bound: {:?}",
        pressure.cap()
    );
    assert_eq!(pressure.limits(), limits);
    assert_eq!(
        pressure.observation().finalized(),
        Some(995),
        "the pressure carries the observation it was judged under"
    );
    assert_eq!(
        pressure.retained(),
        measured,
        "the capped outcome carries the retained measurement the writer's own pause took"
    );
    assert!(
        outcome.committed().is_none(),
        "a capped candidate reports no committed chunk"
    );

    assert_eq!(
        evidence_snapshot(&conn),
        before,
        "the capped candidate rolls back its apply, frame, deltas, checkpoint, both cursors, and the numeric mirror"
    );
    assert_eq!(users(&conn), users_before, "the apply's rows are gone");
    assert_eq!(balances(&conn), 0, "the apply's balance row is gone");
    assert_eq!(
        writer.branch(),
        at(1_001),
        "the branch stays where the candidate found it"
    );
    assert_eq!(writer.cursor().height(), Some(1_001));

    assert_pause_recorded(&db, measured, 6_000, i64::from(1_001));
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);
    assert!(
        !writer.driver().admits_unit(),
        "a paused run admits no unit until a fresh canonical round resumes it"
    );

    follow(&mut writer);
    let projected = pressure.cap().projected().expect("the byte bound fired");
    writer = writer.with_limits(EvidenceLimits::new(256, projected).unwrap());
    let (committed, ()) = writer
        .chunk(candidate())
        .unwrap()
        .commit(write_balances, 7_000)
        .unwrap()
        .committed()
        .expect("the same candidate commits once the bound admits its projection");
    assert_eq!(committed.branch(), at(1_002));
    assert_eq!(
        users(&conn),
        vec![7],
        "the admitted retry writes its user row"
    );
    assert_eq!(
        balances(&conn),
        1,
        "the admitted retry writes the balance row the rollback discarded"
    );
}

#[test]
fn a_refused_pause_write_is_the_commit_failure_not_a_cap() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_reserve(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    first_chunk(&mut writer);

    let measured = retained_evidence(&conn, MARKET).unwrap();
    writer = writer.with_limits(EvidenceLimits::new(256, measured.bytes() / 2).unwrap());
    let before = record(&db);
    let evidence_before = evidence_snapshot(&conn);
    let users_before = users(&conn);

    conn.execute_batch(
        "CREATE TRIGGER refuse_capped_pause BEFORE INSERT ON updater_run_registry \
         WHEN NEW.lifecycle = 'paused' \
         BEGIN SELECT RAISE(ABORT, 'injected pause-write failure'); END;",
    )
    .unwrap();

    let error = writer
        .chunk(candidate())
        .unwrap()
        .commit(write_balances, 6_000)
        .expect_err("a pause the database refuses is the commit's failure, never a cap");

    assert!(
        matches!(error, SyncError::Db(_)),
        "the pause write's own refusal reaches the caller unerased: {error:?}"
    );
    assert_eq!(
        record(&db),
        before,
        "a refused pause leaves the run where the candidate found it"
    );
    assert_eq!(
        writer.driver().lifecycle(),
        Lifecycle::Following,
        "the writer adopts no lifecycle the database refused"
    );
    assert_eq!(
        evidence_snapshot(&conn),
        evidence_before,
        "the candidate rolled back whole"
    );
    assert_eq!(users(&conn), users_before);
    assert_eq!(balances(&conn), 0);
}

#[test]
fn the_byte_bound_admits_its_exact_projection_and_refuses_the_byte_below() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    first_chunk(&mut writer);
    let before = evidence_snapshot(&conn);

    writer = writer.with_limits(EvidenceLimits::new(256, 1).unwrap());
    let refused = writer
        .chunk(candidate())
        .unwrap()
        .commit(|_apply| Ok(()), 6_000)
        .unwrap();
    let projected = refused
        .pressure()
        .expect("a one-byte bound refuses the candidate")
        .cap()
        .projected()
        .expect("the byte bound is the one that fired");
    assert_eq!(evidence_snapshot(&conn), before);

    follow(&mut writer);
    writer = writer.with_limits(EvidenceLimits::new(256, projected - 1).unwrap());
    let below = writer
        .chunk(candidate())
        .unwrap()
        .commit(|_apply| Ok(()), 7_000)
        .unwrap();
    assert_eq!(
        below.pressure().map(EvidencePressure::cap),
        Some(EvidenceCap::EvidenceBytes { projected }),
        "the same candidate projects the same bytes after a rollback"
    );
    assert_eq!(evidence_snapshot(&conn), before);
    assert_eq!(record(&db).lifecycle, Lifecycle::Paused);

    follow(&mut writer);
    writer = writer.with_limits(EvidenceLimits::new(256, projected).unwrap());
    let (committed, ()) = writer
        .chunk(candidate())
        .unwrap()
        .commit(|_apply| Ok(()), 8_000)
        .unwrap()
        .committed()
        .expect("the boundary itself is admitted");
    assert_eq!(
        committed.retained().bytes(),
        projected,
        "the committed retained storage is the projection the bound admitted"
    );
    assert_eq!(committed.branch(), at(1_002));
}
