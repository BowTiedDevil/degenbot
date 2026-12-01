//! Acceptance for the continuous chunk's post-apply checkpoint capture: the door
//! the apply calls over its own transaction, and the capturing commit that writes
//! the record the apply returns.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use serde_json::Value as JsonValue;
use tempfile::TempDir;

use super::{
    apply_user, at, checkpoint, checkpoints, committed_state, continuous, delta, evidence, fixture,
    follow, frame, hash_at, inject, observed, record, rendered, row, updater, users, CURSOR,
    MARKET, NOW_MS,
};
use crate::sync::backfill::BackfillCommitError;
use crate::sync::continuous::{
    BranchCursor, CheckpointError, CheckpointMetadata, CheckpointRecord, ContinuousChunkApply,
    ContinuousChunkEvidence, EvidenceError, AAVE_MARKET_CHECKPOINT_VERSION,
};
use crate::sync::error::{ChunkRefusal, SyncError};
use crate::sync::registry::RunRegistry;
use crate::DbError;

fn terminal(number: u64) -> CheckpointMetadata {
    CheckpointMetadata::new(
        MARKET,
        number,
        hash_at(number),
        AAVE_MARKET_CHECKPOINT_VERSION,
    )
    .unwrap()
}

fn payload(record: &CheckpointRecord) -> JsonValue {
    serde_json::from_str(record.payload()).unwrap()
}

fn rows_of<'a>(document: &'a JsonValue, table: &str) -> &'a Vec<JsonValue> {
    document["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["table"].as_str() == Some(table))
        .unwrap()["rows"]
        .as_array()
        .unwrap()
}

fn user_ids(document: &JsonValue) -> Vec<i64> {
    rows_of(document, "aave_v3_users")
        .iter()
        .map(|row| row[0].as_i64().unwrap())
        .collect()
}

fn user_addresses(document: &JsonValue) -> Vec<String> {
    rows_of(document, "aave_v3_users")
        .iter()
        .map(|row| row[2].as_str().unwrap().to_string())
        .collect()
}

/// One reserve with its three token identities, committed before the chunk so
/// its closure can write positions against it.
fn seed_reserve(conn: &rusqlite::Connection) {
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

/// The one committed checkpoint row, decoded into its record.
fn stored_checkpoint(db: &Path) -> CheckpointRecord {
    let conn = row(db);
    let stored = checkpoints(&conn);
    assert_eq!(stored.len(), 1, "one chunk writes one checkpoint row");
    let (market, height, hash, version, payload) = &stored[0];
    CheckpointRecord::from_columns(*market, *height, hash, version, payload).unwrap()
}

#[test]
fn a_capturing_chunk_records_the_rows_its_apply_created_modified_and_deleted() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    apply_user(&conn, 8);
    apply_user(&conn, 9);
    seed_reserve(&conn);
    conn.execute(
        "INSERT INTO aave_v3_debt_positions (user_id, asset_id, balance, last_index) \
         VALUES (8, 1, '0', NULL)",
        [],
    )
    .unwrap();
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let (committed, ()) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(
            |apply: &ContinuousChunkApply<'_>| {
                let transaction = apply.fixture_connection();
                apply_user(transaction, 7);
                transaction
                    .execute(
                        "UPDATE aave_v3_users SET address = '0xmodified' WHERE id = 8",
                        [],
                    )
                    .unwrap();
                transaction
                    .execute("DELETE FROM aave_v3_users WHERE id = 9", [])
                    .unwrap();
                transaction
                    .execute(
                        "INSERT INTO aave_v3_collateral_positions \
                         (user_id, asset_id, balance, last_index) VALUES (7, 1, '500', '9')",
                        [],
                    )
                    .unwrap();
                transaction
                    .execute(
                        "DELETE FROM aave_v3_debt_positions WHERE user_id = 8 AND balance = '0'",
                        [],
                    )
                    .unwrap();
                let record = apply.capture_checkpoint(&terminal(1_001), at(CURSOR))?;
                Ok::<_, CheckpointError>(((), Some(record)))
            },
            5_000,
        )
        .unwrap()
        .committed()
        .unwrap();

    assert_eq!(committed.branch(), at(1_001));
    let document = payload(&stored_checkpoint(&db));
    assert_eq!(
        user_ids(&document),
        vec![7, 8],
        "the capture carries the apply's created row and excludes the row it deleted"
    );
    assert_eq!(
        user_addresses(&document)[1],
        "0xmodified",
        "the capture carries the apply's modification, never a pre-apply snapshot"
    );
    assert_eq!(
        users(&row(&db)),
        vec![7, 8],
        "the rows the commit persisted are the rows the capture recorded"
    );
    assert_eq!(
        rows_of(&document, "aave_v3_collateral_positions")
            .iter()
            .map(|row| (
                row[1].as_i64().unwrap(),
                row[3].as_str().unwrap().to_string()
            ))
            .collect::<Vec<_>>(),
        vec![(7, "500".to_string())],
        "the capture carries the position the closure opened"
    );
    assert!(
        rows_of(&document, "aave_v3_debt_positions").is_empty(),
        "a zero-balance position the closure cleaned up is absent from the capture"
    );
    assert_eq!(
        document["anchor"]["block_number"].as_u64(),
        Some(1_001),
        "the payload anchors the frame's terminal, not the parent its cursors still name"
    );
}

#[test]
fn a_capture_door_proves_the_stored_anchor_is_the_parent_it_states() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let (_, ()) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(
            |apply| {
                let record = apply
                    .capture_checkpoint(&terminal(1_001), at(CURSOR))
                    .expect("the stored branch anchor is the parent the chunk extends");
                assert!(
                    matches!(
                        apply.capture_checkpoint(&terminal(1_001), at(1_001)),
                        Err(CheckpointError::Anchor { .. })
                    ),
                    "a parent the market does not store is refused"
                );
                let other_market = BranchCursor::new(MARKET + 1, CURSOR, hash_at(CURSOR)).unwrap();
                assert!(
                    matches!(
                        apply.capture_checkpoint(&terminal(1_001), other_market),
                        Err(CheckpointError::Anchor { .. })
                    ),
                    "another market's parent is refused"
                );
                let other_checkpoint = CheckpointMetadata::new(
                    MARKET + 1,
                    1_001,
                    hash_at(1_001),
                    AAVE_MARKET_CHECKPOINT_VERSION,
                )
                .unwrap();
                assert!(
                    matches!(
                        apply.capture_checkpoint(&other_checkpoint, at(CURSOR)),
                        Err(CheckpointError::Anchor { .. })
                    ),
                    "a checkpoint naming another market than its parent is refused"
                );
                Ok::<_, CheckpointError>(((), Some(record)))
            },
            5_000,
        )
        .unwrap()
        .committed()
        .unwrap();

    let stored = stored_checkpoint(&db);
    assert_eq!(stored.metadata().height(), 1_001);
    assert_eq!(stored.metadata().hash(), hash_at(1_001));
    assert_eq!(stored.metadata().market_id(), MARKET);
}

#[test]
fn a_capturing_chunk_returns_the_apply_output_beside_the_committed_chunk() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let (committed, output) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(
            |apply| {
                let record = apply.capture_checkpoint(&terminal(1_001), at(CURSOR))?;
                Ok::<_, CheckpointError>(("the apply's own answer", Some(record)))
            },
            5_000,
        )
        .unwrap()
        .committed()
        .unwrap();

    assert_eq!(
        output, "the apply's own answer",
        "the apply's output is returned unchanged"
    );
    assert_eq!(committed.branch(), at(1_001));
    assert_eq!(committed.cursor().height(), Some(1_001));
    assert_eq!(writer.branch(), at(1_001));

    let persisted = record(&db);
    assert_eq!(
        persisted.evidence.rows,
        Some(3),
        "one frame, one delta, and the captured checkpoint"
    );
    assert_eq!(
        persisted.evidence.checkpoint,
        Some(format!("1001:{}", rendered(hash_at(1_001)))),
        "the registry names the captured checkpoint's exact anchor"
    );
}

#[test]
fn a_capturing_chunk_without_a_capture_writes_no_checkpoint_row() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);

    let (committed, output) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(|_apply| Ok::<_, CheckpointError>((42, None)), 5_000)
        .unwrap()
        .committed()
        .unwrap();

    assert_eq!(output, 42);
    assert_eq!(committed.branch(), at(1_001));
    assert!(
        checkpoints(&conn).is_empty(),
        "a block that records no checkpoint writes no checkpoint row"
    );
    let persisted = record(&db);
    assert_eq!(persisted.evidence.rows, Some(2), "one frame and one delta");
    assert_eq!(persisted.evidence.checkpoint, None);
}

#[test]
fn a_returned_capture_at_another_anchor_rolls_the_whole_chunk_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let before = committed_state(&conn);

    let wrong_anchor = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                Ok::<_, CheckpointError>(((), Some(checkpoint(1_002))))
            },
            5_000,
        )
        .unwrap_err();
    assert!(
        matches!(
            wrong_anchor,
            BackfillCommitError::Sync(SyncError::Evidence(EvidenceError::CheckpointDisagreement {
                checkpoint_height: 1_002,
                terminal_height: 1_001,
                ..
            }))
        ),
        "a capture at another terminal is refused, got {wrong_anchor:?}"
    );
    assert_eq!(committed_state(&conn), before);

    let wrong_market = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                let record = CheckpointRecord::new(
                    CheckpointMetadata::new(
                        MARKET + 1,
                        1_001,
                        hash_at(1_001),
                        AAVE_MARKET_CHECKPOINT_VERSION,
                    )
                    .unwrap(),
                    "checkpoint payload",
                )
                .unwrap();
                Ok::<_, CheckpointError>(((), Some(record)))
            },
            5_000,
        )
        .unwrap_err();
    assert!(
        matches!(
            wrong_market,
            BackfillCommitError::Sync(SyncError::Evidence(
                EvidenceError::MarketDisagreement {
                    market: MARKET,
                    stated,
                }
            )) if stated == MARKET + 1
        ),
        "a capture naming another market is refused, got {wrong_market:?}"
    );
    assert_eq!(committed_state(&conn), before);

    let (committed, ()) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                let record = apply.capture_checkpoint(&terminal(1_001), at(CURSOR))?;
                Ok::<_, CheckpointError>(((), Some(record)))
            },
            5_000,
        )
        .expect("the same writer commits once the capture anchors its frame")
        .committed()
        .unwrap();
    assert_eq!(committed.branch(), at(1_001));
    assert_eq!(stored_checkpoint(&db).metadata().height(), 1_001);
}

#[test]
fn a_capturing_chunk_refuses_evidence_that_already_states_a_checkpoint() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = continuous(&handle, &registry, &db, NOW_MS);
    follow(&mut writer);
    let stated = ContinuousChunkEvidence::new(
        at(CURSOR),
        frame(1_001),
        vec![delta("v1", "first")],
        Some(checkpoint(1_001)),
        observed(),
    )
    .unwrap();
    let before = committed_state(&conn);

    let error = writer
        .chunk(stated.clone())
        .unwrap()
        .commit_capturing_with(|_apply| Ok::<_, CheckpointError>(((), None)), 5_000)
        .unwrap_err();

    assert!(
        matches!(
            error,
            BackfillCommitError::Sync(SyncError::Refused {
                refusal: ChunkRefusal::CheckpointProvided,
                ..
            })
        ),
        "one chunk writes one checkpoint at its terminal, got {error:?}"
    );
    assert_eq!(committed_state(&conn), before);

    writer
        .chunk(stated)
        .unwrap()
        .commit(|_apply| Ok(()), 5_000)
        .expect("the static checkpoint the evidence states still commits");
    assert_eq!(
        checkpoints(&conn).len(),
        1,
        "the evidence's own checkpoint is the one the chunk writes"
    );
}

#[test]
fn a_capture_refusal_rolls_back_the_apply_and_leaves_the_writer_usable() {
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
        .commit_capturing_with(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                let record = apply.capture_checkpoint(&terminal(1_001), at(1_001))?;
                Ok::<_, CheckpointError>(((), Some(record)))
            },
            5_000,
        )
        .unwrap_err();

    assert!(
        matches!(
            error,
            BackfillCommitError::Apply(CheckpointError::Anchor { .. })
        ),
        "the capture's own refusal reaches the caller unchanged, got {error:?}"
    );
    assert_eq!(
        committed_state(&conn),
        before,
        "the refused capture takes its apply with it"
    );
    assert_eq!(writer.branch(), at(CURSOR));

    let (committed, ()) = writer
        .chunk(evidence(
            at(CURSOR),
            frame(1_001),
            vec![delta("v1", "first")],
        ))
        .unwrap()
        .commit_capturing_with(
            |apply| {
                apply_user(apply.fixture_connection(), 7);
                let record = apply.capture_checkpoint(&terminal(1_001), at(CURSOR))?;
                Ok::<_, CheckpointError>(((), Some(record)))
            },
            5_000,
        )
        .expect("the corrected capture commits the same chunk")
        .committed()
        .unwrap();
    assert_eq!(committed.branch(), at(1_001));
    assert_eq!(users(&row(&db)), vec![7]);
}

#[test]
fn a_capture_is_rolled_back_by_every_later_stage_and_the_writer_stays_usable() {
    for (stage, trigger, statement) in [
        (
            "the checkpoint insert",
            "refuse_checkpoint",
            "CREATE TRIGGER refuse_checkpoint BEFORE INSERT ON aave_v3_continuous_checkpoints \
             BEGIN SELECT RAISE(ABORT, 'injected checkpoint failure'); END;",
        ),
        (
            "the branch cursor write",
            "refuse_branch",
            "CREATE TRIGGER refuse_branch BEFORE UPDATE ON aave_v3_continuous_cursor \
             BEGIN SELECT RAISE(ABORT, 'injected branch failure'); END;",
        ),
        (
            "the numeric mirror write",
            "refuse_mirror",
            "CREATE TRIGGER refuse_mirror BEFORE UPDATE ON aave_v3_markets \
             BEGIN SELECT RAISE(ABORT, 'injected mirror failure'); END;",
        ),
        (
            "the registry status write",
            "refuse_status",
            "CREATE TRIGGER refuse_status BEFORE INSERT ON updater_run_registry \
             BEGIN SELECT RAISE(ABORT, 'injected status failure'); END;",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let (db, conn) = fixture(dir.path());
        let registry = RunRegistry::new(&db).unwrap();
        let handle = updater(&db);
        let mut writer = continuous(&handle, &registry, &db, NOW_MS);
        follow(&mut writer);
        inject(&conn, statement);
        let before = committed_state(&conn);

        let error = writer
            .chunk(evidence(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
            ))
            .unwrap()
            .commit_capturing_with(
                |apply| {
                    apply_user(apply.fixture_connection(), 7);
                    let record = apply.capture_checkpoint(&terminal(1_001), at(CURSOR))?;
                    Ok::<_, CheckpointError>(((), Some(record)))
                },
                5_000,
            )
            .unwrap_err();

        assert!(
            matches!(
                error,
                BackfillCommitError::Sync(SyncError::Db(DbError::Sqlite(_)))
            ),
            "{stage} refused the chunk, got {error:?}"
        );
        assert_eq!(
            committed_state(&conn),
            before,
            "a {stage} fault rolls the capture back with the apply, both cursors, and the status"
        );
        assert!(checkpoints(&conn).is_empty());
        assert!(users(&conn).is_empty());
        assert_eq!(writer.branch(), at(CURSOR));
        assert_eq!(writer.cursor().height(), Some(CURSOR));

        conn.execute_batch(&format!("DROP TRIGGER {trigger}"))
            .unwrap();
        let (committed, ()) = writer
            .chunk(evidence(
                at(CURSOR),
                frame(1_001),
                vec![delta("v1", "first")],
            ))
            .unwrap()
            .commit_capturing_with(
                |apply| {
                    apply_user(apply.fixture_connection(), 7);
                    let record = apply.capture_checkpoint(&terminal(1_001), at(CURSOR))?;
                    Ok::<_, CheckpointError>(((), Some(record)))
                },
                5_000,
            )
            .expect("the same writer commits once the fault is removed")
            .committed()
            .unwrap();
        assert_eq!(committed.branch(), at(1_001));
        assert_eq!(
            stored_checkpoint(&db).metadata().height(),
            1_001,
            "the retried chunk writes the capture it could not write before"
        );
    }
}
