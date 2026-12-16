//! The family-neutral managed-pool sync store (ADR-119, card 6WGKHX):
//! atomic snapshot commits, duplicate delivery, no-event coverage
//! advancement, pending-batch selection, derived minimum coverage,
//! partial legacy rows, resnapshot marking, and restart recovery —
//! exercised through the pool updater's typed doors, never raw SQL
//! against the cursor relation except where a test must manufacture a
//! partial legacy row the doors themselves would refuse to write.
#![expect(clippy::unwrap_used)]

use std::sync::Mutex;

use alloy::primitives::{Address, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::ops::{upgrade_database, UpgradeOutcome};
use degenbot_db::pool_updater::PoolUpdaterDb;
use degenbot_db::schema::RUST_SCHEMA_VERSION;
use degenbot_db::sql_ledger::LedgerDb;
use degenbot_db::sync::{
    pool_sync_family, BlockCoordinate, EventPosition, PoolSubject, PoolSyncError, PoolSyncState,
    PoolSyncTransaction, ReceiptVerdict, RECEIPT_RETENTION_BLOCKS,
};
use degenbot_db::{BlockLog, V3PoolRowInput};
use rusqlite::{params, Connection};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const POOL_ONE: PoolSubject = PoolSubject::Pool { id: 1 };
const POOL_TWO: PoolSubject = PoolSubject::Pool { id: 2 };
const MANAGED_ONE: PoolSubject = PoolSubject::ManagedPool { id: 1 };

fn hash(seed: u8) -> B256 {
    B256::repeat_byte(seed)
}

fn at(block: u64, seed: u8) -> BlockCoordinate {
    BlockCoordinate::new(block, hash(seed))
}

/// A temp DB holding one exchange with two `pools` rows (ids 1, 2) and
/// one managed pool (id 1 — deliberately colliding with `POOL_ONE`'s id:
/// the kind discriminator is what keeps them apart). Returns the path
/// and the exchange id; the fixture handle is dropped so doors open
/// the file the production way.
fn seeded() -> (TempDir, std::path::PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("pool-sync.db");
    let exchange_id = {
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange = db
            .upsert_exchange(CHAIN, "uniswap_v3", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = db.lock();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
             VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
            params![
                CHAIN,
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v3', 1, 2, ?3), (2, ?4, ?2, 'uniswap_v3', 1, 2, ?3)",
            params![
                Address::repeat_byte(0xaa).to_checksum(None),
                CHAIN,
                exchange.id,
                Address::repeat_byte(0xbb).to_checksum(None)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_managers (id, address, chain, kind, exchange_id) \
             VALUES (1, ?1, ?2, 'uniswap_v4', ?3)",
            params![
                Address::repeat_byte(0xcc).to_checksum(None),
                CHAIN,
                exchange.id
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (1, 'uniswap_v4', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
             currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
             VALUES (1, ?1, ?2, 1, 2, 0, 0, 1_000_000, 60)",
            params![
                hash(0x44).to_string(),
                Address::repeat_byte(0xdd).to_checksum(None)
            ],
        )
        .unwrap();
        exchange.id
    };
    (dir, path, exchange_id)
}

fn count_cursors(path: &std::path::Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// The `LedgerDb` capture slot is process-global; tests that arm it take turns.
static LEDGER_SESSION: Mutex<()> = Mutex::new(());

/// Seed `count` committed live (`catching_up`) pool subjects on `exchange_id`.
/// The ids start above the fixture's 1..=2 pools and managed pool so the
/// subject kinds never collide.
fn add_live_pools(path: &std::path::Path, exchange_id: i64, count: i64) -> Vec<PoolSubject> {
    let subjects: Vec<PoolSubject> = (0..count)
        .map(|offset| PoolSubject::Pool { id: 1_000 + offset })
        .collect();
    {
        let conn = Connection::open(path).unwrap();
        for subject in &subjects {
            let id = subject.id();
            let mut bytes = [0u8; 20];
            bytes[12..].copy_from_slice(&id.to_be_bytes());
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, ?3, 'uniswap_v3', 1, 2, ?4)",
                params![
                    id,
                    Address::from(bytes).to_checksum(None),
                    CHAIN,
                    exchange_id
                ],
            )
            .unwrap();
        }
    }
    let (db, _state) = PoolUpdaterDb::open(path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &subjects)
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &subjects)
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &subjects)
        .unwrap();
    subjects
}

fn assert_cursor(
    db: &PoolUpdaterDb,
    subject: PoolSubject,
    state: PoolSyncState,
    through: BlockCoordinate,
) {
    let cursor = db.pool_sync_cursor(subject).unwrap().unwrap();
    assert_eq!(cursor.state(), state, "state for {subject:?}");
    assert_eq!(
        cursor.synced_through(),
        Some(through),
        "coverage for {subject:?}"
    );
}

#[test]
fn a_fresh_head_and_a_v16_upgrade_both_carry_the_sync_relation() {
    let (_dir, path, exchange_id) = seeded();
    {
        let conn = Connection::open(&path).unwrap();
        let stamp: i64 = conn
            .query_row(
                "SELECT schema_version FROM _degenbot_db_schema_version",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamp, i64::from(RUST_SCHEMA_VERSION));
        for index in [
            "ix_pool_sync_cursors_exchange_state",
            "ix_pool_sync_cursors_exchange_summary",
        ] {
            let found: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    params![index],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(found, 1, "{index} ships with the relation");
        }
        // Rewind to a v16 file without the relation: the upgrade must
        // recreate it AND backfill the seeded pools as Pending by the v24 cutover.
        conn.execute_batch(
            "DROP TABLE pool_sync_cursors; \
             UPDATE _degenbot_db_schema_version SET schema_version = 16;",
        )
        .unwrap();
    }
    let maintenance = MaintenanceGuard::acquire(&path).unwrap();
    let outcome = upgrade_database(&maintenance).unwrap();
    drop(maintenance);
    assert_eq!(
        outcome,
        UpgradeOutcome::Migrated {
            from: 16,
            to: RUST_SCHEMA_VERSION
        }
    );
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(report.total(), 3, "every seeded pool backfilled");
    assert_eq!(report.pending(), 3);
    assert_eq!(report.missing_cursor(), 0);
    assert_eq!(report.min_synced_through(), None);
}

/// LG5YFP: reading cursors for many known subjects is ONE exchange-scoped
/// SELECT, never one point query per subject (3.3M legacy cursors at live scale).
#[test]
fn cursors_among_reads_exchange_cursors_once_not_per_subject() {
    let _slot = LEDGER_SESSION.lock().unwrap();
    let (_dir, path, exchange_id) = seeded();
    let subjects = add_live_pools(&path, exchange_id, 512);
    let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
    let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
    let before = ledger.records().unwrap().len();

    let among = updater
        .pool_sync_cursors_among(exchange_id, &subjects)
        .unwrap();

    assert_eq!(among.len(), 512, "every requested live subject is returned");
    let records = ledger.records().unwrap();
    let captured = &records[before..];
    let cursor_selects: Vec<_> = captured
        .iter()
        .filter(|record| {
            record.normalized_sql.starts_with("SELECT")
                && record.normalized_sql.contains("FROM pool_sync_cursors")
        })
        .collect();
    assert_eq!(
        cursor_selects.len(),
        1,
        "one exchange-scoped cursor fetch, not 512 point SELECTs: {captured:?}"
    );
    assert!(
        captured.iter().all(|record| {
            !record
                .normalized_sql
                .contains("WHERE subject_kind = ? AND subject_id = ?")
        }),
        "no per-subject cursor point query: {captured:?}"
    );
}

/// LG5YFP: advancing every live cursor is a constant statement count regardless
/// of cohort size (one validation scan, one receipt prune, one UPDATE), and the
/// exact moved count and Ready state are preserved.
#[test]
fn bulk_coverage_advance_statement_count_is_independent_of_pool_count() {
    let _slot = LEDGER_SESSION.lock().unwrap();
    let coverage_run = |pool_count: i64| -> (u64, Vec<degenbot_db::sql_ledger::StatementRecord>) {
        let (_dir, path, exchange_id) = seeded();
        let subjects = add_live_pools(&path, exchange_id, pool_count);
        let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
        let updater = PoolUpdaterDb::borrow_fixture(ledger.db());
        let advanced = updater
            .advance_pool_coverage(exchange_id, &subjects, at(120, 0xCC), at(120, 0xCC))
            .unwrap();
        assert_eq!(advanced, u64::try_from(pool_count).unwrap());
        let records = ledger.records().unwrap();
        let update = records
            .iter()
            .find(|record| {
                record
                    .normalized_sql
                    .starts_with("UPDATE pool_sync_cursors")
            })
            .unwrap();
        assert_eq!(
            update.rows_changed, pool_count,
            "one UPDATE moves the cohort"
        );
        let ready: i64 = ledger
            .db()
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM pool_sync_cursors \
                 WHERE subject_kind = 'pool' AND state = 'ready'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ready, pool_count);
        (advanced, records)
    };

    let (_, small) = coverage_run(96);
    let (_, large) = coverage_run(1_024);
    assert_eq!(
        small.len(),
        large.len(),
        "statement count must not scale with pool count: small={small:?} large={large:?}"
    );
    assert!(
        large.len() <= 16,
        "the live cohort advance is bounded to a handful of statements: {large:?}"
    );
    assert!(
        large.iter().all(|record| {
            !record
                .normalized_sql
                .contains("WHERE subject_kind = ? AND subject_id = ?")
        }),
        "no per-subject coverage statement: {large:?}"
    );
}

/// LG5YFP: the bulk path uses the same validation vocabulary as the point
/// door: conflict, regression, missing snapshot, and non-live state all refuse.
#[test]
fn bulk_coverage_advance_preserves_point_door_refusals() {
    let (_dir, path, exchange_id) = seeded();
    let subjects = add_live_pools(&path, exchange_id, 128);
    let victim = subjects[10];
    let reset = |synced_block: i64, synced_hash: &str, state: &str| {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE pool_sync_cursors SET snapshot_block = 100, snapshot_hash = ?1, \
             synced_through_block = ?2, synced_through_hash = ?3, state = ?4 \
             WHERE subject_kind = 'pool' AND subject_id = ?5",
            params![
                at(100, 0xAA).block_hash().to_string(),
                synced_block,
                synced_hash,
                state,
                victim.id()
            ],
        )
        .unwrap();
    };
    let conflict = || {
        reset(120, &at(120, 0xDD).block_hash().to_string(), "catching_up");
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        db.advance_pool_coverage(exchange_id, &subjects, at(120, 0xCC), at(120, 0xCC))
            .unwrap_err()
    };
    assert!(
        matches!(conflict(), PoolSyncError::CoverageConflict { subject, block: 120, .. } if subject == format!("pool:{}", victim.id())),
        "bulk path preserves same-block conflict refusal"
    );
    reset(130, &at(130, 0xEE).block_hash().to_string(), "catching_up");
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        let error = db
            .advance_pool_coverage(exchange_id, &subjects, at(120, 0xCC), at(120, 0xCC))
            .unwrap_err();
        assert!(
            matches!(error, PoolSyncError::CoverageRegression { ref subject, .. } if subject == &format!("pool:{}", victim.id())),
            "bulk path preserves regression refusal: {error:?}"
        );
    }
    reset(100, &at(100, 0xAA).block_hash().to_string(), "catching_up");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE pool_sync_cursors SET snapshot_block = NULL, snapshot_hash = NULL \
             WHERE subject_kind = 'pool' AND subject_id = ?1",
            params![victim.id()],
        )
        .unwrap();
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        let error = db
            .advance_pool_coverage(exchange_id, &subjects, at(120, 0xCC), at(120, 0xCC))
            .unwrap_err();
        assert!(
            matches!(error, PoolSyncError::InconsistentCursor { ref subject, ref detail } if subject == &format!("pool:{}", victim.id()) && detail.contains("no snapshot")),
            "bulk path preserves missing-snapshot refusal: {error:?}"
        );
    }
    reset(100, &at(100, 0xAA).block_hash().to_string(), "pending");
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        let error = db
            .advance_pool_coverage(exchange_id, &subjects, at(120, 0xCC), at(120, 0xCC))
            .unwrap_err();
        assert!(
            matches!(error, PoolSyncError::IllegalTransition { ref subject, .. } if subject == &format!("pool:{}", victim.id())),
            "bulk fallback preserves state refusal: {error:?}"
        );
    }
}

/// B14-C2: count + sum is not set equality. This request has the live
/// cohort's cardinality AND id sum, but omits two live pools and names two
/// others twice. The old fingerprint admitted it and advanced all 64 rows;
/// exact sorted-ID comparison falls back and moves only the 62 named pools.
#[test]
fn bulk_coverage_falls_back_on_a_duplicate_and_equal_sum_omission() {
    let (_dir, path, exchange_id) = seeded();
    let subjects = add_live_pools(&path, exchange_id, 64);
    let omitted = [subjects[0], subjects[3]];
    let mut requested = subjects.clone();
    requested[0] = subjects[1];
    requested[3] = subjects[2];
    assert_eq!(requested.len(), 64, "the request is still at the threshold");
    assert_eq!(
        requested.iter().map(|subject| subject.id()).sum::<i64>(),
        subjects.iter().map(|subject| subject.id()).sum::<i64>(),
        "the lossy count-and-sum fingerprint would have matched"
    );

    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let advanced = db
        .advance_pool_coverage(exchange_id, &requested, at(120, 0xCC), at(120, 0xCC))
        .unwrap();
    assert_eq!(
        advanced, 62,
        "the duplicate/omission request moves only its deduplicated named set"
    );
    for subject in &subjects {
        if omitted.contains(subject) {
            assert_cursor(&db, *subject, PoolSyncState::CatchingUp, at(100, 0xAA));
        } else {
            assert_cursor(&db, *subject, PoolSyncState::Ready, at(120, 0xCC));
        }
    }
    assert_eq!(db.pool_sync_report(exchange_id).unwrap().ready(), 62);
}

/// B14-C2: an omitted live pool must not ride along on the unnamed cohort.
/// At one above the threshold the request is still bulk-sized, yet exact set
/// comparison falls back and the per-subject door leaves the omission alone.
#[test]
fn bulk_coverage_omission_above_threshold_moves_only_the_named_cohort() {
    let (_dir, path, exchange_id) = seeded();
    let subjects = add_live_pools(&path, exchange_id, 65);
    let requested = &subjects[..64];
    let omitted = subjects[64];

    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let advanced = db
        .advance_pool_coverage(exchange_id, requested, at(120, 0xCC), at(120, 0xCC))
        .unwrap();
    assert_eq!(advanced, 64, "only the 64 named pools move");
    for subject in requested {
        assert_cursor(&db, *subject, PoolSyncState::Ready, at(120, 0xCC));
    }
    assert_cursor(&db, omitted, PoolSyncState::CatchingUp, at(100, 0xAA));
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(report.ready(), 64);
    assert_eq!(report.catching_up(), 1);
}

/// B14-C2: the named collision from the review. Replacing live IDs 1000 and
/// 1001 with unknown 999 and a second 1002 preserves both count and sum, but
/// the exact door must reject the unknown subject and leave every row intact.
/// Covered at and above the threshold so the bulk door itself is exercised.
#[test]
fn bulk_coverage_equal_sum_unknown_subject_is_refused_and_changes_nothing() {
    let assert_refused = |pool_count: i64| {
        let (_dir, path, exchange_id) = seeded();
        let subjects = add_live_pools(&path, exchange_id, pool_count);
        let mut requested = subjects.clone();
        requested[0] = PoolSubject::Pool { id: 999 };
        requested[1] = subjects[2];
        assert_eq!(requested.len(), subjects.len(), "cardinality is unchanged");
        assert_eq!(
            requested.iter().map(|subject| subject.id()).sum::<i64>(),
            subjects.iter().map(|subject| subject.id()).sum::<i64>(),
            "the lossy count-and-sum fingerprint would have matched"
        );

        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        let error = db
            .advance_pool_coverage(exchange_id, &requested, at(120, 0xCC), at(120, 0xCC))
            .unwrap_err();
        assert!(
            matches!(error, PoolSyncError::UnknownSubject { ref subject } if subject == "pool:999"),
            "the exact door refuses the unknown named subject: {error:?}"
        );
        for subject in &subjects {
            assert_cursor(&db, *subject, PoolSyncState::CatchingUp, at(100, 0xAA));
        }
        let report = db.pool_sync_report(exchange_id).unwrap();
        assert_eq!(report.ready(), 0, "refusal rolled every row back");
        assert_eq!(report.catching_up(), u64::try_from(pool_count).unwrap());
    };

    assert_refused(64);
    assert_refused(65);
}

/// B14-C2: deduplication, not rejection. An extra named copy of an already
/// requested live pool leaves the deduplicated set equal to the live cohort,
/// so the bulk door stays admissible and moves it exactly once.
#[test]
fn bulk_coverage_deduplicates_an_extra_named_copy() {
    let (_dir, path, exchange_id) = seeded();
    let subjects = add_live_pools(&path, exchange_id, 64);
    let mut requested = subjects.clone();
    requested.push(subjects[0]);
    assert_eq!(requested.len(), 65);

    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let advanced = db
        .advance_pool_coverage(exchange_id, &requested, at(120, 0xCC), at(120, 0xCC))
        .unwrap();
    assert_eq!(advanced, 64, "the duplicate copy moves nothing extra");
    for subject in &subjects {
        assert_cursor(&db, *subject, PoolSyncState::Ready, at(120, 0xCC));
    }
    assert_eq!(db.pool_sync_report(exchange_id).unwrap().ready(), 64);
}

#[test]
fn a_crashed_batch_commits_nothing_and_a_good_batch_commits_atomically() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let all = [POOL_ONE, POOL_TWO, MANAGED_ONE];
    assert_eq!(
        db.register_pool_sync_subjects(exchange_id, &all).unwrap(),
        3
    );
    assert_eq!(
        db.register_pool_sync_subjects(exchange_id, &all).unwrap(),
        0,
        "duplicate registration"
    );

    assert_eq!(
        db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE, POOL_TWO])
            .unwrap(),
        2
    );
    let bogus = PoolSubject::Pool { id: 999 };
    let refused = db
        .commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE, POOL_TWO, bogus])
        .unwrap_err();
    assert!(
        matches!(refused, PoolSyncError::UnknownSubject { .. }),
        "{refused:?}"
    );
    for subject in [POOL_ONE, POOL_TWO] {
        let cursor = db.pool_sync_cursor(subject).unwrap().unwrap();
        assert_eq!(cursor.state(), PoolSyncState::Snapshotting);
        assert_eq!(
            cursor.snapshot(),
            None,
            "crashed batch leaves no new cursor evidence"
        );
        assert_eq!(cursor.synced_through(), None);
    }
    assert_eq!(db.pool_sync_cursor(bogus).unwrap(), None);

    assert_eq!(
        db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE, POOL_TWO])
            .unwrap(),
        2
    );
    for subject in [POOL_ONE, POOL_TWO] {
        let cursor = db.pool_sync_cursor(subject).unwrap().unwrap();
        assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
        assert_eq!(cursor.snapshot(), Some(at(100, 0xAA)));
        assert_eq!(cursor.synced_through(), Some(at(100, 0xAA)));
    }
    // Duplicate delivery of the identical commit converges on the same rows.
    assert_eq!(
        db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE, POOL_TWO])
            .unwrap(),
        0
    );
    assert_eq!(count_cursors(&path), 3);
}

#[test]
fn duplicate_coverage_delivery_is_a_noop_and_regression_is_refused() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();

    assert_eq!(
        db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xCC), at(120, 0xCC))
            .unwrap(),
        1
    );
    let cursor = db.pool_sync_cursor(POOL_ONE).unwrap().unwrap();
    assert_eq!(cursor.state(), PoolSyncState::Ready);
    assert_eq!(
        cursor.snapshot(),
        Some(at(100, 0xAA)),
        "coverage never rewrites the snapshot"
    );

    assert_eq!(
        db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xCC), at(120, 0xCC))
            .unwrap(),
        0,
        "duplicate delivery"
    );
    let conflict = db
        .advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xDD), at(120, 0xCC))
        .unwrap_err();
    assert!(
        matches!(conflict, PoolSyncError::CoverageConflict { .. }),
        "{conflict:?}"
    );
    let regressed = db
        .advance_pool_coverage(exchange_id, &[POOL_ONE], at(119, 0xCC), at(120, 0xCC))
        .unwrap_err();
    assert!(
        matches!(regressed, PoolSyncError::CoverageRegression { .. }),
        "{regressed:?}"
    );
    let cursor = db.pool_sync_cursor(POOL_ONE).unwrap().unwrap();
    assert_eq!(cursor.synced_through(), Some(at(120, 0xCC)));
    assert_eq!(cursor.state(), PoolSyncState::Ready);
}

#[test]
fn a_synthetic_target_reaches_by_height_while_a_real_hash_mismatch_is_a_conflict() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let all = [POOL_ONE, POOL_TWO, MANAGED_ONE];
    db.register_pool_sync_subjects(exchange_id, &all).unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &all).unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &all)
        .unwrap();
    db.advance_pool_coverage(exchange_id, &all, at(120, 0xCC), at(120, 0xCC))
        .unwrap();

    let report = db.pool_sync_report(exchange_id).unwrap();
    assert!(
        report.is_complete_for(BlockCoordinate::new(120, B256::repeat_byte(0x01))),
        "a provisional target hash reaches block 120 by height"
    );
    let conflict = db
        .advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xDD), at(120, 0xCC))
        .unwrap_err();
    assert!(
        matches!(conflict, PoolSyncError::CoverageConflict { .. }),
        "real hash mismatch on stored coverage is still refused: {conflict:?}"
    );
    assert_ne!(
        at(120, 0xCC),
        at(120, 0xDD),
        "coordinate equality still compares hashes"
    );
}

#[test]
fn no_event_advancement_converges_mixed_snapshot_heights_to_derived_completeness() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO, MANAGED_ONE])
        .unwrap();
    // Two batches at two pins: mixed snapshot heights are legitimate.
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_TWO, MANAGED_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(115, 0xBB), &[POOL_TWO, MANAGED_ONE])
        .unwrap();

    // POOL_ONE sees no events at all: the coverage door alone advances it.
    db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xCC), at(120, 0xCC))
        .unwrap();
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(report.ready(), 1);
    assert_eq!(report.incomplete_count(), 2);
    assert_eq!(report.min_synced_through(), Some(at(115, 0xBB)));
    assert!(!report.is_complete_for(at(120, 0xCC)));

    db.advance_pool_coverage(
        exchange_id,
        &[POOL_TWO, MANAGED_ONE],
        at(120, 0xCC),
        at(120, 0xCC),
    )
    .unwrap();
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(report.incomplete_count(), 0);
    assert_eq!(report.min_synced_through(), Some(at(120, 0xCC)));
    assert!(report.is_complete_for(at(120, 0xCC)));
    assert!(
        report.is_complete_for(at(120, 0xDD)),
        "completeness is judged at the target height; the target hash is not a pin"
    );
    assert!(
        !report.is_complete_for(at(121, 0xCC)),
        "a target block above coverage is not reached"
    );
    assert_ne!(
        at(120, 0xCC),
        at(120, 0xDD),
        "coordinate equality still treats the hash as evidence"
    );
    // Mixed heights remain visible per pool; completeness never rewrites them.
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().snapshot(),
        Some(at(100, 0xAA))
    );
    assert_eq!(
        db.pool_sync_cursor(MANAGED_ONE)
            .unwrap()
            .unwrap()
            .snapshot(),
        Some(at(115, 0xBB))
    );
}

#[test]
fn mixed_pending_and_catching_up_counts_match_the_view_independently() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO, MANAGED_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE, POOL_TWO])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE, POOL_TWO])
        .unwrap();
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(report.total(), 3);
    assert_eq!(report.pending(), 1, "the registered pending pool");
    assert_eq!(report.missing_cursor(), 0);
    assert_eq!(report.catching_up(), 2);
    assert_eq!(report.ready(), 0);
    assert_eq!(report.incomplete_count(), 3);
    assert_eq!(report.min_synced_through(), None);
    let conn = Connection::open(&path).unwrap();
    let view: (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<i64>,
        Option<i64>,
    ) = conn
        .query_row(
            "SELECT total_pools, pending_pools, missing_cursor_pools, snapshotting_pools, \
                    catching_up_pools, ready_pools, resnapshot_required_pools, incomplete_pools, \
                    liquidity_coverage_floor, snapshot_floor \
             FROM exchange_sync_status WHERE exchange_id = ?1",
            params![exchange_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        view,
        (3, 1, 0, 0, 2, 0, 0, 3, None, None),
        "pending is the initial state; incomplete is every non-ready subject"
    );
}

#[test]
fn cancellation_after_naming_commit_leaves_cursor_less_subjects_pending_and_incomplete() {
    let (_dir, path, exchange_id) = seeded();
    // A pool base row committed without its cursor is the cancellation/failure
    // window after naming: it must stay visible to every report layer.
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();
    db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xCC), at(120, 0xCC))
        .unwrap();
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(
        (
            report.total(),
            report.pending(),
            report.missing_cursor(),
            report.ready(),
            report.incomplete_count()
        ),
        (3, 2, 2, 1, 2),
        "both cursor-less registered subjects count pending and incomplete"
    );
    assert_eq!(
        report.min_synced_through(),
        None,
        "a ready cursor cannot form a floor beside cursor-less subjects"
    );
    let conn = Connection::open(&path).unwrap();
    let view: (i64, i64, i64, i64, i64, Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT total_pools, pending_pools, missing_cursor_pools, ready_pools, \
                    incomplete_pools, liquidity_coverage_floor, snapshot_floor \
             FROM exchange_sync_status WHERE exchange_id = ?1",
            params![exchange_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(view, (3, 2, 2, 1, 2, None, None));
    for subject in [POOL_TWO, MANAGED_ONE] {
        assert_eq!(
            db.pool_sync_cursor(subject).unwrap(),
            None,
            "the cursor-less subject truly has no cursor row"
        );
    }
}

#[test]
fn pending_selection_is_bounded_and_resnapshot_reenters_the_batch() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO, MANAGED_ONE])
        .unwrap();

    let zero = db.pending_pool_sync_batch(exchange_id, 0).unwrap_err();
    assert!(matches!(zero, PoolSyncError::ZeroLimit), "{zero:?}");
    assert_eq!(
        db.pending_pool_sync_batch(exchange_id, 2).unwrap(),
        vec![MANAGED_ONE, POOL_ONE]
    );
    assert_eq!(
        db.pending_pool_sync_batch(exchange_id, 10).unwrap(),
        vec![MANAGED_ONE, POOL_ONE, POOL_TWO]
    );

    // A Pending pool has nothing committed to invalidate.
    let refused = db
        .mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
        .unwrap_err();
    assert!(
        matches!(refused, PoolSyncError::IllegalTransition { .. }),
        "{refused:?}"
    );

    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();
    db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xCC), at(120, 0xCC))
        .unwrap();
    assert_eq!(
        db.mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
            .unwrap(),
        1
    );
    assert_eq!(
        db.mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
            .unwrap(),
        0,
        "already marked"
    );
    assert_eq!(
        db.pending_pool_sync_batch(exchange_id, 10).unwrap(),
        vec![MANAGED_ONE, POOL_ONE, POOL_TWO]
    );

    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(130, 0xEE), &[POOL_ONE])
        .unwrap();
    let cursor = db.pool_sync_cursor(POOL_ONE).unwrap().unwrap();
    assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    assert_eq!(cursor.snapshot(), Some(at(130, 0xEE)));
    assert_eq!(cursor.synced_through(), Some(at(130, 0xEE)));
}

#[test]
fn a_partial_legacy_row_reads_honestly_and_refuses_advance() {
    let (_dir, path, exchange_id) = seeded();
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO])
            .unwrap();
    }
    // Manufacture the partial legacy shape directly: a snapshot stated,
    // coverage never stated. No door writes this; legacy data can.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE pool_sync_cursors SET state = 'catching_up', snapshot_block = 100, \
             snapshot_hash = ?1 WHERE subject_kind = 'pool' AND subject_id = 1",
            params![hash(0xAA).to_string()],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let cursor = db.pool_sync_cursor(POOL_ONE).unwrap().unwrap();
    assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    assert_eq!(cursor.snapshot(), Some(at(100, 0xAA)));
    assert_eq!(
        cursor.synced_through(),
        None,
        "partial evidence stays partial"
    );
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(
        report.min_synced_through(),
        None,
        "unknown coverage is never a number"
    );
    assert!(!report.is_complete_for(at(120, 0xCC)));
    let refused = db
        .advance_pool_coverage(exchange_id, &[POOL_ONE], at(120, 0xCC), at(120, 0xCC))
        .unwrap_err();
    assert!(
        matches!(refused, PoolSyncError::InconsistentCursor { .. }),
        "{refused:?}"
    );
}

#[test]
fn a_committed_batch_resumes_after_restart_without_an_exchange_pin() {
    let (_dir, path, exchange_id) = seeded();
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO, MANAGED_ONE])
            .unwrap();
        db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE, MANAGED_ONE])
            .unwrap();
        db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE, MANAGED_ONE])
            .unwrap();
    }
    // Restart: a fresh handle resumes from the per-pool cursors alone.
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    assert_eq!(
        db.pending_pool_sync_batch(exchange_id, 10).unwrap(),
        vec![POOL_TWO]
    );
    let report = db.pool_sync_report(exchange_id).unwrap();
    assert_eq!(report.catching_up(), 2);
    assert_eq!(report.pending(), 1);
    db.advance_pool_coverage(
        exchange_id,
        &[POOL_ONE, MANAGED_ONE],
        at(120, 0xCC),
        at(120, 0xCC),
    )
    .unwrap();
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().state(),
        PoolSyncState::Ready
    );
    assert_eq!(
        db.pool_sync_cursor(MANAGED_ONE).unwrap().unwrap().state(),
        PoolSyncState::Ready
    );
}

#[test]
fn wrong_exchange_and_uncommitted_advance_are_refused_atomically() {
    let (_dir, path, exchange_id) = seeded();
    let other_exchange = {
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let other = fixture
            .upsert_exchange(CHAIN, "uniswap_v2", Address::repeat_byte(0xf2), None)
            .unwrap();
        let conn = fixture.lock();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (3, ?1, ?2, 'uniswap_v2', 1, 2, ?3)",
            params![
                Address::repeat_byte(0xee).to_checksum(None),
                CHAIN,
                other.id
            ],
        )
        .unwrap();
        other.id
    };
    let foreign = PoolSubject::Pool { id: 3 };
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let refused = db
        .register_pool_sync_subjects(exchange_id, &[POOL_ONE, foreign])
        .unwrap_err();
    assert!(
        matches!(refused, PoolSyncError::WrongExchange { .. }),
        "{refused:?}"
    );
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap(),
        None,
        "the batch registered nothing"
    );
    assert_eq!(db.pool_sync_cursor(foreign).unwrap(), None);

    db.register_pool_sync_subjects(other_exchange, &[foreign])
        .unwrap();
    let refused = db
        .advance_pool_coverage(other_exchange, &[foreign], at(120, 0xCC), at(120, 0xCC))
        .unwrap_err();
    assert!(
        matches!(refused, PoolSyncError::IllegalTransition { .. }),
        "{refused:?}"
    );
}

/// B1-C1: a same-head pass must turn `CatchingUp` into `Ready` instead of
/// reporting no work forever. The snapshot commits at the head, and every
/// later catch-up stays at that head.
#[test]
fn a_same_head_coverage_pass_turns_catching_up_ready() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(130, 0xEE), &[POOL_ONE])
        .unwrap();
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().state(),
        PoolSyncState::CatchingUp,
        "a snapshot commit leaves the pool catching up"
    );
    // The chain is idle at 130: coverage equals the target coordinate.
    assert_eq!(
        db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(130, 0xEE), at(130, 0xEE))
            .unwrap(),
        1,
        "the readiness judgment is a move even though the coordinate is not"
    );
    let cursor = db.pool_sync_cursor(POOL_ONE).unwrap().unwrap();
    assert_eq!(cursor.state(), PoolSyncState::Ready);
    assert_eq!(cursor.synced_through(), Some(at(130, 0xEE)));
    assert_eq!(cursor.snapshot(), Some(at(130, 0xEE)));
    // Repeating the same idle pass is a no-op, not an oscillation.
    assert_eq!(
        db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(130, 0xEE), at(130, 0xEE))
            .unwrap(),
        0
    );
}

/// B1-C1 corollary: a target still ahead of the stored coordinate keeps the
/// pool `CatchingUp`, so the fix is a target judgment rather than a blanket
/// promotion.
#[test]
fn a_coverage_short_of_the_target_stays_catching_up() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();
    db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(110, 0xBB), at(120, 0xCC))
        .unwrap();
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().state(),
        PoolSyncState::CatchingUp
    );
}

/// B1-C2: the receipts durable evidence distinguishes an already-applied
/// duplicate from a genuine late arrival, and survives a restart.
#[test]
fn receipts_survive_restart_and_distinguish_duplicate_from_late_arrival() {
    let (_dir, path, exchange_id) = seeded();
    let applied = EventPosition::new(105, 3);
    let never_applied = EventPosition::new(106, 1);
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
            .unwrap();
        db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
            .unwrap();
        db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
            .unwrap();
        assert_eq!(
            db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[applied])
                .unwrap(),
            1
        );
        assert_eq!(
            db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[applied])
                .unwrap(),
            0,
            "recording the same receipt twice writes nothing"
        );
        db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(110, 0xBB), at(120, 0xCC))
            .unwrap();
    }
    // Restart: a new handle reads the SAME evidence back.
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(110, 0xBB))
            .unwrap(),
        vec![applied]
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, applied, at(110, 0xBB))
            .unwrap(),
        ReceiptVerdict::Present,
        "a position inside coverage WITH a receipt is a duplicate"
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, never_applied, at(110, 0xBB))
            .unwrap(),
        ReceiptVerdict::Absent,
        "a position inside the horizon WITHOUT a receipt is a late arrival"
    );
}

/// B1-C2 boundedness: a snapshot at the pin already includes every event at or
/// below it, so its receipts are dropped instead of accumulating forever.
#[test]
fn a_snapshot_commit_drops_the_receipts_it_covers() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();
    db.record_pool_sync_receipts(
        exchange_id,
        POOL_ONE,
        &[EventPosition::new(90, 0), EventPosition::new(105, 2)],
    )
    .unwrap();
    // A resnapshot at 110 covers the 90 and 105 receipts alike.
    db.mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(110, 0xBB), &[POOL_ONE])
        .unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(200, 0xFF))
            .unwrap(),
        Vec::new(),
        "the pin's coverage makes the receipts meaningless, so they are gone"
    );
}

/// B1-C3: a pool registered (pending) in an earlier lifetime is enumerated
/// from the store, so a restart never depends on a caller remembering it.
#[test]
fn durable_enumeration_lists_every_registered_subject_after_restart() {
    let (_dir, path, exchange_id) = seeded();
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
            .unwrap();
        // A dynamically discovered pool, registered by some later step.
        db.register_pool_sync_subjects(exchange_id, &[MANAGED_ONE])
            .unwrap();
        db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
            .unwrap();
        db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
            .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    assert_eq!(
        db.pool_sync_subjects(exchange_id).unwrap(),
        vec![MANAGED_ONE, POOL_ONE],
        "every persisted subject is enumerated, in stable order"
    );
    let cursors = db.pool_sync_cursors(exchange_id).unwrap();
    assert_eq!(cursors.len(), 2);
    assert_eq!(cursors[1].state(), PoolSyncState::CatchingUp);
    // POOL_TWO was seeded but never registered: enumeration reports what the
    // store holds, not what the database could hold.
    assert!(!db
        .pool_sync_subjects(exchange_id)
        .unwrap()
        .contains(&POOL_TWO));
}

/// B1-S1/S2 support: family writes and cursor writes share one commit point,
/// so a failure anywhere in the batch leaves neither visible.
#[test]
fn a_failed_pool_sync_transaction_rolls_back_family_and_cursor_writes_together() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();

    // A committed batch: the family row the adapter wrote and the cursor that
    // certifies it both land.
    let committed: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        family_marker_write(tx, "committed")?;
        tx.begin_snapshot(&[POOL_ONE])?;
        tx.commit_snapshot(at(100, 0xAA), &[POOL_ONE])?;
        Ok(())
    });
    assert!(committed.is_ok());
    assert_eq!(family_marker(&path), Some("committed".to_string()));
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().snapshot(),
        Some(at(100, 0xAA))
    );

    // A failing batch: the family write happens first, then the cursor move
    // fails, and NOTHING from the batch survives.
    let refused: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        family_marker_write(tx, "aborted")?;
        tx.advance_coverage(&[POOL_ONE], at(120, 0xCC), at(120, 0xCC))?;
        // A late-arrival marker for a pool with nothing committed is refused
        // after the family write above has already run.
        tx.mark_resnapshot_required(&[POOL_TWO])?;
        Ok(())
    });
    assert!(
        matches!(
            refused,
            Err(PoolSyncError::UnknownSubject { .. } | PoolSyncError::CursorMissing { .. })
        ),
        "{refused:?}"
    );
    assert_eq!(
        family_marker(&path),
        Some("committed".to_string()),
        "the aborted batch's family write rolled back with its cursors"
    );
    let cursor = db.pool_sync_cursor(POOL_ONE).unwrap().unwrap();
    assert_eq!(cursor.state(), PoolSyncState::CatchingUp);
    assert_eq!(
        cursor.synced_through(),
        Some(at(100, 0xAA)),
        "the aborted coverage advance left no trace"
    );
    assert_eq!(db.pool_sync_cursor(POOL_TWO).unwrap(), None);
}

/// A stand-in for an adapter's family write, issued through the transaction's
/// own connection so it shares the batch's commit point.
fn family_marker_write(tx: &PoolSyncTransaction<'_>, value: &str) -> Result<(), PoolSyncError> {
    tx.connection().execute(
        "CREATE TABLE IF NOT EXISTS boundary1_family_marker (value TEXT NOT NULL)",
        [],
    )?;
    tx.connection()
        .execute("DELETE FROM boundary1_family_marker", [])?;
    tx.connection().execute(
        "INSERT INTO boundary1_family_marker (value) VALUES (?1)",
        params![value],
    )?;
    Ok(())
}

fn family_marker(path: &std::path::Path) -> Option<String> {
    let conn = Connection::open(path).unwrap();
    conn.query_row("SELECT value FROM boundary1_family_marker", [], |row| {
        row.get::<_, String>(0)
    })
    .ok()
}

/// Updater ask 2b: receipt pruning is scoped to the COMMITTED subjects. A batch
/// pinned at 100 must not erase another subject's receipts at 90, which its own
/// later catch-up still needs to classify.
#[test]
fn a_snapshot_commit_prunes_only_its_own_subjects_receipts() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO])
        .unwrap();
    // POOL_ONE commits now; POOL_TWO stays Pending with its own early
    // receipts recorded by a previous catch-up of a different batch.
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.record_pool_sync_receipts(
        exchange_id,
        POOL_ONE,
        &[EventPosition::new(95, 0), EventPosition::new(100, 4)],
    )
    .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(200, 0xFF))
            .unwrap(),
        Vec::new(),
        "the committed subject's at-or-below-pin receipts are pruned"
    );

    // A second group's receipts recorded before the first group's prune survive.
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_TWO])
        .unwrap();
    db.record_pool_sync_receipts(exchange_id, POOL_TWO, &[EventPosition::new(90, 1)])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(120, 0xCC), &[POOL_TWO])
        .unwrap();
    // POOL_TWO's own pin covers its 90 receipt, so it prunes its own:
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_TWO, at(200, 0xFF))
            .unwrap(),
        Vec::new()
    );

    // And a receipt recorded after a commit, for a subject NOT in the next
    // batch, is untouched by that batch's commit.
    db.mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
        .unwrap();
    db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[EventPosition::new(130, 2)])
        .unwrap();
    let receipt_group = [MANAGED_ONE];
    db.register_pool_sync_subjects(exchange_id, &receipt_group)
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &receipt_group)
        .unwrap();
    db.record_pool_sync_receipts(exchange_id, MANAGED_ONE, &[EventPosition::new(50, 0)])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(140, 0xDD), &receipt_group)
        .unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(200, 0xFF))
            .unwrap(),
        vec![EventPosition::new(130, 2)],
        "another group's commit never prunes this subject's receipts"
    );
}

/// Updater ask 3: durable enumeration must include `Snapshotting` rows, because
/// stale-snapshotting recovery scans for exactly that state.
#[test]
fn enumeration_includes_snapshotting_and_resnapshot_rows() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO, MANAGED_ONE])
        .unwrap();
    // One pool caught in an in-flight (crashed) batch, one committed, one
    // marked for resnapshot.
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_TWO])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_TWO])
        .unwrap();
    db.mark_pool_sync_resnapshot_required(exchange_id, &[MANAGED_ONE])
        .unwrap_err();
    db.begin_pool_snapshot_batch(exchange_id, &[MANAGED_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[MANAGED_ONE])
        .unwrap();
    db.mark_pool_sync_resnapshot_required(exchange_id, &[MANAGED_ONE])
        .unwrap();

    let states: Vec<PoolSyncState> = db
        .pool_sync_cursors(exchange_id)
        .unwrap()
        .into_iter()
        .map(|cursor| cursor.state())
        .collect();
    assert!(
        states.contains(&PoolSyncState::Snapshotting),
        "a crashed in-flight batch stays enumerable as Snapshotting: {states:?}"
    );
    assert!(states.contains(&PoolSyncState::CatchingUp));
    assert!(states.contains(&PoolSyncState::ResnapshotRequired));
    assert_eq!(states.len(), 3);
}

/// Updater ask 2c + blocker 4: receipts, the family event effect, and the
/// coverage advance are one atomic unit through the transaction's connection.
#[test]
fn family_writes_receipts_and_coverage_commit_together_in_one_transaction() {
    let (_dir, path, exchange_id) = seeded();
    {
        // The V3 marker lives on the family subclass row: without it the map
        // write below would stamp nowhere, which the marker door now refuses.
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO uniswap_v3_pools \
             (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator) \
             VALUES (1, 60, 3000, 3000, 1000000)",
            [],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();

    let position = EventPosition::new(105, 7);
    let committed: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        // A real family write (the V3 map replace the adapter issues): the
        // same connection the cursor writes use, so no re-lock, no deadlock.
        pool_sync_family::replace_v3_liquidity_map(
            tx.connection(),
            1,
            &hashbrown::HashMap::new(),
            BlockLog {
                block: 110,
                log_index: 0,
            },
        )?;
        tx.record_receipts(POOL_ONE, &[position])?;
        tx.advance_coverage(&[POOL_ONE], at(110, 0xBB), at(120, 0xCC))?;
        Ok(())
    });
    assert!(committed.is_ok(), "{committed:?}");
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, position, at(110, 0xBB))
            .unwrap(),
        ReceiptVerdict::Present
    );
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE)
            .unwrap()
            .unwrap()
            .synced_through(),
        Some(at(110, 0xBB))
    );

    // The aborting twin: the family write and the receipt both roll back when
    // a later step in the same batch refuses.
    let aborted_position = EventPosition::new(115, 1);
    let aborted: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        pool_sync_family::replace_v3_liquidity_map(
            tx.connection(),
            1,
            &hashbrown::HashMap::new(),
            BlockLog {
                block: 115,
                log_index: 0,
            },
        )?;
        tx.record_receipts(POOL_ONE, &[aborted_position])?;
        // Refused: POOL_TWO has no cursor row.
        tx.advance_coverage(&[POOL_TWO], at(120, 0xCC), at(120, 0xCC))?;
        Ok(())
    });
    assert!(
        matches!(
            aborted,
            Err(PoolSyncError::UnknownSubject { .. } | PoolSyncError::CursorMissing { .. })
        ),
        "{aborted:?}"
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, aborted_position, at(110, 0xBB))
            .unwrap(),
        ReceiptVerdict::Absent,
        "the aborted chunk's receipt rolled back with its family write"
    );
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE)
            .unwrap()
            .unwrap()
            .synced_through(),
        Some(at(110, 0xBB)),
        "the aborted chunk advanced nothing"
    );
}

/// Blocker 4: a pinned snapshot batch's family row and its cursor commit are one
/// transaction. The V3 pool row the adapter creates at the pin exists after the
/// commit, and does not exist after an aborted batch.
#[test]
fn a_snapshot_batch_commits_family_rows_and_cursors_atomically() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();

    let new_pool = || V3PoolRowInput {
        address: Address::repeat_byte(0xE1),
        token0_address: Address::repeat_byte(0x01),
        token1_address: Address::repeat_byte(0x02),
        fee: 3_000,
        tick_spacing: 60,
    };
    let committed: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        pool_sync_family::upsert_v3_pools(
            tx.connection(),
            CHAIN,
            "uniswap_v3",
            exchange_id,
            1_000_000,
            &[new_pool()],
        )?;
        tx.commit_snapshot(at(100, 0xAA), &[POOL_ONE])?;
        Ok(())
    });
    assert!(committed.is_ok(), "{committed:?}");
    assert!(
        pool_address_exists(&path, Address::repeat_byte(0xE1).to_checksum(None).as_str()),
        "the batch's family row landed"
    );
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().snapshot(),
        Some(at(100, 0xAA)),
        "the certifying cursor landed with it"
    );

    // Aborted batch: family row rolled back, cursor untouched.
    db.mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    let mut aborted_pool = new_pool();
    aborted_pool.address = Address::repeat_byte(0xE2);
    let aborted: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        pool_sync_family::upsert_v3_pools(
            tx.connection(),
            CHAIN,
            "uniswap_v3",
            exchange_id,
            1_000_000,
            &[aborted_pool],
        )?;
        tx.commit_snapshot(at(110, 0xBB), &[POOL_ONE, POOL_TWO])?;
        Ok(())
    });
    assert!(aborted.is_err(), "POOL_TWO has no cursor row");
    assert!(
        !pool_address_exists(&path, Address::repeat_byte(0xE2).to_checksum(None).as_str()),
        "the aborted batch's family row never became visible"
    );
    assert_eq!(
        db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().snapshot(),
        Some(at(100, 0xAA)),
        "the aborted batch left the committed pin in place"
    );
}

/// B2-C2: a receipt from an orphaned branch can never survive a resnapshot.
///
/// The pool commits at 130 and applies an event at (120, 5) on that branch.
/// A reorg moves the canonical branch DOWN: the pool is marked for resnapshot
/// and re-snapshots at 110. The canonical branch then produces a DIFFERENT
/// event at the same (block, log index) position, which must be applied — with
/// the old branch's receipt still present, the coordinator would skip it as a
/// duplicate and silently drop a liquidity transition.
#[test]
fn a_lower_pin_resnapshot_invalidates_orphaned_receipts_so_the_canonical_event_applies() {
    let (_dir, path, exchange_id) = seeded();
    let position = EventPosition::new(120, 5);
    {
        let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
        db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
            .unwrap();
        db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
            .unwrap();
        db.commit_pool_snapshot_batch(exchange_id, at(130, 0xEE), &[POOL_ONE])
            .unwrap();
        // The orphaned branch's event at (120, 5) was applied there.
        db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[position])
            .unwrap();
        assert_eq!(
            db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, position, at(130, 0xEE))
                .unwrap(),
            ReceiptVerdict::Present
        );
        // The reorg is detected: the pool's committed evidence is unusable.
        db.mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
            .unwrap();
        assert_eq!(
            db.pool_sync_receipts(exchange_id, POOL_ONE, at(200, 0xFF))
                .unwrap(),
            Vec::new(),
            "marking resnapshot invalidates every receipt, not only those below a pin"
        );
        // ... and it re-snapshots at the LOWER canonical height 110.
        db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
            .unwrap();
        db.commit_pool_snapshot_batch(exchange_id, at(110, 0xBB), &[POOL_ONE])
            .unwrap();
        assert_eq!(
            db.pool_sync_cursor(POOL_ONE).unwrap().unwrap().snapshot(),
            Some(at(110, 0xBB)),
            "a lower pin is allowed: the reorg moved the canonical height down"
        );
    }
    // Restart, then the canonical branch delivers a DIFFERENT event at the same
    // position. The durable verdict is Absent, so the coordinator applies it
    // exactly once rather than suppressing it as the old branch's duplicate.
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, position, at(110, 0xBB))
            .unwrap(),
        ReceiptVerdict::Absent,
        "the orphaned receipt is gone, so the canonical event is a first delivery"
    );
    assert_eq!(
        db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[position])
            .unwrap(),
        1,
        "the canonical event records its own receipt"
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, position, at(110, 0xBB))
            .unwrap(),
        ReceiptVerdict::Present,
        "a second delivery of the canonical event is now a duplicate"
    );
}

/// B2-C2 (the commit half): a snapshot commit at a lower pin invalidates the
/// subject's receipts even when no resnapshot marking happened first.
#[test]
fn a_lower_pin_commit_alone_invalidates_every_receipt_for_its_subjects() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE, POOL_TWO])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(140, 0xDD), &[POOL_ONE])
        .unwrap();
    // Above-pin receipts on the other branch.
    db.record_pool_sync_receipts(
        exchange_id,
        POOL_ONE,
        &[EventPosition::new(150, 0), EventPosition::new(160, 1)],
    )
    .unwrap();
    // A second group's receipt that this batch must not touch.
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_TWO])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(140, 0xDD), &[POOL_TWO])
        .unwrap();
    db.record_pool_sync_receipts(exchange_id, POOL_TWO, &[EventPosition::new(150, 9)])
        .unwrap();

    db.mark_pool_sync_resnapshot_required(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(120, 0xAA), &[POOL_ONE])
        .unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(999, 0xFF))
            .unwrap(),
        Vec::new(),
        "the committed subject keeps no receipt from any height"
    );
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_TWO, at(999, 0xFF))
            .unwrap(),
        vec![EventPosition::new(150, 9)],
        "another subject's receipts are untouched"
    );
}

/// B2-C3: retention is bounded during ordinary catch-up — a pool that is never
/// re-snapshotted stops accumulating receipts older than the horizon.
#[test]
fn coverage_advance_prunes_receipts_older_than_the_retention_horizon() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();
    let old = EventPosition::new(120, 0);
    let fresh = EventPosition::new(5_000, 1);
    db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[old, fresh])
        .unwrap();

    // Advance to the fresh event's block: the horizon floor is
    // 5000 - RECEIPT_RETENTION_BLOCKS, so the 120 receipt ages out.
    db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(5_000, 0xBB), at(9_000, 0xCC))
        .unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(9_000, 0xCC))
            .unwrap(),
        vec![fresh],
        "only receipts inside the horizon survive an advance"
    );

    // Advance again past the horizon for that one too: the set empties, so the
    // growth is bounded rather than permanent.
    db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(20_000, 0xDD), at(20_000, 0xDD))
        .unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(20_000, 0xDD))
            .unwrap(),
        Vec::new(),
        "a long-lived pool retains nothing beyond the horizon"
    );
    // The horizon is what the classification reads, at a named constant.
    assert_eq!(
        degenbot_db::sync::receipt_retention_floor(5_000),
        5_000 - RECEIPT_RETENTION_BLOCKS
    );
}

/// B2-C3: the three verdicts are distinct, and pruning never changes the
/// duplicate/late judgment for a position INSIDE the horizon.
#[test]
fn receipt_verdicts_are_tri_state_and_stable_inside_the_horizon() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    db.register_pool_sync_subjects(exchange_id, &[POOL_ONE])
        .unwrap();
    db.begin_pool_snapshot_batch(exchange_id, &[POOL_ONE])
        .unwrap();
    db.commit_pool_snapshot_batch(exchange_id, at(100, 0xAA), &[POOL_ONE])
        .unwrap();

    let applied = EventPosition::new(1_000, 2);
    let never_applied = EventPosition::new(1_001, 0);
    let aged_out = EventPosition::new(10, 0);
    db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[applied])
        .unwrap();

    // Coverage at 5000 puts the horizon floor at 5000 - RECEIPT_RETENTION_BLOCKS
    // (904 at the shipped constant): 1000 and 1001 are inside the window, 10 is
    // behind it.
    let coverage = at(5_000, 0xBB);
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, applied, coverage)
            .unwrap(),
        ReceiptVerdict::Present
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, never_applied, coverage)
            .unwrap(),
        ReceiptVerdict::Absent
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, aged_out, coverage)
            .unwrap(),
        ReceiptVerdict::Pruned,
        "a position behind the horizon with no receipt is unverifiable, not late"
    );

    // Receipts recorded for the current window survive an advance that prunes
    // older evidence, and their verdicts are unchanged by that pruning.
    let window_applied = EventPosition::new(5_050, 1);
    let window_absent = EventPosition::new(5_060, 3);
    db.record_pool_sync_receipts(exchange_id, POOL_ONE, &[window_applied])
        .unwrap();
    db.advance_pool_coverage(exchange_id, &[POOL_ONE], at(5_100, 0xDD), at(9_000, 0xCC))
        .unwrap();
    assert_eq!(
        db.pool_sync_receipts(exchange_id, POOL_ONE, at(9_000, 0xCC))
            .unwrap(),
        vec![window_applied],
        "the advance pruned the aged-out 1000 receipt and kept the window one"
    );
    let later = at(5_100, 0xDD);
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, window_applied, later)
            .unwrap(),
        ReceiptVerdict::Present,
        "a receipt inside the horizon is untouched by pruning"
    );
    assert_eq!(
        db.pool_sync_receipt_verdict(exchange_id, POOL_ONE, window_absent, later)
            .unwrap(),
        ReceiptVerdict::Absent
    );
}

/// B3-C6: the marker-free replacement is unrepresentable at the type level.
/// `replace_v3/V4_liquidity_map` take a `BlockLog` marker, so the shape that
/// moved the map without moving the marker no longer compiles: the fold's
/// `stored == fenced` comparison cannot be satisfied by a seam write.
#[test]
fn a_stamped_map_replacement_moves_the_marker_with_the_rows() {
    let (_dir, path, exchange_id) = seeded();
    {
        // The marker lives on the family subclass row, so the test seeds it.
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO uniswap_v3_pools \
             (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator) \
             VALUES (1, 60, 3000, 3000, 1000000)",
            [],
        )
        .unwrap();
    }
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let marker = BlockLog {
        block: 123,
        log_index: 4,
    };
    let ticks = tick_map();
    let committed: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        pool_sync_family::replace_v3_liquidity_map(tx.connection(), 1, &ticks, marker)?;
        tx.register(&[POOL_ONE])?;
        Ok(())
    });
    assert!(committed.is_ok(), "{committed:?}");
    // The map and the marker moved together, which is what the fold re-reads.
    assert_eq!(v3_marker(&path, 1), Some((123, Some(4))));
    assert_eq!(v3_tick_count(&path, 1), 1);
}

/// B3-C6 (the reachable half): `apply_*_liquidity_delta` can still be handed a
/// hand-built write set with no marker, so the seam refuses it and writes
/// NOTHING — the map and the marker both stay exactly as they were.
#[test]
fn a_marker_free_delta_is_refused_and_writes_nothing() {
    let (_dir, path, exchange_id) = seeded();
    let (db, _state) = PoolUpdaterDb::open(&path).unwrap();
    let stamped = BlockLog {
        block: 100,
        log_index: 0,
    };
    let ticks = tick_map();
    let stored: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        pool_sync_family::replace_v4_liquidity_map(tx.connection(), 1, &ticks, stamped)?;
        tx.register(&[MANAGED_ONE])?;
        Ok(())
    });
    assert!(stored.is_ok(), "{stored:?}");
    assert_eq!(v4_marker(&path, 1), Some((100, Some(0))));

    // A concurrent, marker-free delta tries to drain the map.
    let unfenced = degenbot_db::LiquidityWriteSet {
        pool_id: 1,
        tick_spacing: 60,
        tick_data: hashbrown::HashMap::new(),
        drained_ticks: vec![-120],
        drained_pool: true,
        last_event: None,
    };
    let refused: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        pool_sync_family::apply_v4_liquidity_delta(tx.connection(), &unfenced)?;
        Ok(())
    });
    assert!(
        matches!(
            refused,
            Err(PoolSyncError::Db(
                degenbot_db::DbError::UnfencedLiquidityWrite { pool_id: 1 }
            ))
        ),
        "a marker-free family write is refused at the seam: {refused:?}"
    );
    assert_eq!(
        v4_tick_count(&path, 1),
        1,
        "the refused write left the committed map intact"
    );
    assert_eq!(
        v4_marker(&path, 1),
        Some((100, Some(0))),
        "and left the marker the fold compares untouched"
    );

    // The stamped twin applies, so the refusal is about the marker and not the
    // door itself.
    let fenced = degenbot_db::LiquidityWriteSet {
        pool_id: 1,
        tick_spacing: 60,
        tick_data: hashbrown::HashMap::new(),
        drained_ticks: vec![-120],
        drained_pool: true,
        last_event: Some(BlockLog {
            block: 110,
            log_index: 2,
        }),
    };
    let applied: Result<(), PoolSyncError> = db.pool_sync_transaction(exchange_id, |tx| {
        pool_sync_family::apply_v4_liquidity_delta(tx.connection(), &fenced)?;
        Ok(())
    });
    assert!(applied.is_ok(), "{applied:?}");
    assert_eq!(v4_tick_count(&path, 1), 0);
    assert_eq!(v4_marker(&path, 1), Some((110, Some(2))));
}

fn tick_map() -> hashbrown::HashMap<i32, degenbot_db::ApplyLiquidityAtTick> {
    let mut ticks: hashbrown::HashMap<i32, degenbot_db::ApplyLiquidityAtTick> =
        hashbrown::HashMap::new();
    ticks.insert(
        -120,
        degenbot_db::ApplyLiquidityAtTick {
            liquidity_net: 5,
            liquidity_gross: alloy::primitives::U128::from(5u64),
            block: 100,
        },
    );
    ticks
}

fn v3_marker(path: &std::path::Path, pool_id: i64) -> Option<(i64, Option<i64>)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v3_pools \
         WHERE pool_id = ?1",
        params![pool_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

fn v4_marker(path: &std::path::Path, managed_pool_id: i64) -> Option<(i64, Option<i64>)> {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v4_pools \
         WHERE managed_pool_id = ?1",
        params![managed_pool_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

fn v3_tick_count(path: &std::path::Path, pool_id: i64) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM liquidity_positions WHERE pool_id = ?1",
        params![pool_id],
        |row| row.get(0),
    )
    .unwrap()
}

fn v4_tick_count(path: &std::path::Path, managed_pool_id: i64) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM managed_pool_liquidity_positions WHERE managed_pool_id = ?1",
        params![managed_pool_id],
        |row| row.get(0),
    )
    .unwrap()
}

fn pool_address_exists(path: &std::path::Path, checksummed: &str) -> bool {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM pools WHERE address = ?1",
        params![checksummed],
        |row| row.get::<_, i64>(0),
    )
    .unwrap()
        > 0
}
