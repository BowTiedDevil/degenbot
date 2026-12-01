//! Acceptance for the continuous run's evidence byte cap (ADR-111 D6): a
//! candidate whose projected post-reaper evidence crosses the run's byte bound
//! rolls back whole and reports its pressure, and the same candidate commits once
//! a larger bound admits it.

#![expect(clippy::unwrap_used)]

use rusqlite::Connection;
use tempfile::TempDir;

use super::{
    apply_user, at, checkpoint, committed_state, continuous, delta, evidence, fixture, follow,
    frame, observed, record, updater, users, CURSOR, NOW_MS,
};
use crate::sync::backfill::AaveChunkApply;
use crate::sync::continuous::{CapPressure, ContinuousChunkEvidence, EvidenceCap, EvidenceLimits};
use crate::sync::registry::RunRegistry;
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

#[test]
fn a_byte_capped_candidate_rolls_back_whole_and_reports_its_pressure() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    seed_reserve(&conn);
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let (first, ()) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap()
        .committed()
        .unwrap();
    let retained = first.retained();

    let limits = EvidenceLimits::new(256, retained.bytes() / 2).unwrap();
    writer = writer.with_limits(limits);
    let before = committed_state(&conn);
    let users_before = users(&conn);

    let outcome = writer
        .chunk(candidate())
        .unwrap()
        .commit(write_balances, 6_000)
        .unwrap();

    let pressure = outcome
        .pressure()
        .expect("a candidate past the run's byte bound reports its pressure instead of committing");
    assert!(outcome.is_capped());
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
        committed_state(&conn),
        before,
        "the capped candidate rolls back its apply, frame, deltas, checkpoint, both cursors, and the status"
    );
    assert_eq!(users(&conn), users_before, "the apply's rows are gone");
    assert_eq!(balances(&conn), 0, "the apply's balance row is gone");
    assert_eq!(writer.branch(), at(1_001));
    assert_eq!(writer.cursor().height(), Some(1_001));
    assert_eq!(
        record(&db).evidence.rows,
        Some(i64::try_from(retained.rows()).unwrap()),
        "the run's mirrored usage is the retained measurement, unchanged by the refusal"
    );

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
fn the_byte_bound_admits_its_exact_projection_and_refuses_the_byte_below() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .unwrap();
    let before = committed_state(&conn);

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
    assert_eq!(committed_state(&conn), before);

    writer = writer.with_limits(EvidenceLimits::new(256, projected - 1).unwrap());
    let below = writer
        .chunk(candidate())
        .unwrap()
        .commit(|_apply| Ok(()), 7_000)
        .unwrap();
    assert_eq!(
        below.pressure().map(CapPressure::cap),
        Some(EvidenceCap::EvidenceBytes { projected }),
        "the same candidate projects the same bytes after a rollback"
    );
    assert_eq!(committed_state(&conn), before);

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
