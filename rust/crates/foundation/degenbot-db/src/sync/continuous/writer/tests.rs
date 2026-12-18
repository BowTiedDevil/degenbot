#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod cap;
mod reap;
mod recovery;

use std::path::Path;

use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::test_support::{
    fixture, hash_at, market, record, rendered, request, row, updater, CHAIN, MARKET, NOW_MS,
};
use crate::aave_updater::AaveUpdaterDb;
use crate::read_session::Observation;
use crate::sync::continuous::{
    terminate, CanonicalRound, ClosedOutcome, DriverError, ObservationRound, RoundOutcome,
    StartingWriter, WriterError, RETRY_DELAY_MS,
};
use crate::sync::error::{SyncError, SyncField};
use crate::sync::registry::RunRegistry;
use crate::sync::{
    ContinuousEligibility, CursorOrigin, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard,
    RecordedMode, StopOutcome, StopReason, TerminalDisposition,
};

fn acquire<'db>(
    handle: &'db AaveUpdaterDb<'db>,
    registry: &RunRegistry,
    db: &Path,
    now_ms: i64,
) -> StartingWriter<'db> {
    let guard = ProjectionWriterGuard::acquire(db, &[market(db)]).unwrap();
    StartingWriter::acquire(handle, registry, guard, &request(now_ms)).unwrap()
}

fn no_record(db: &Path) -> bool {
    let conn = row(db);
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap();
    count == 0
}

fn cursor_row(conn: &Connection) -> (Option<i64>, Option<String>, String, String) {
    conn.query_row(
        "SELECT last_update_block, last_update_block_hash, cursor_origin, \
         continuous_eligibility FROM aave_v3_markets WHERE id = ?1",
        params![MARKET],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .unwrap()
}

fn canonical(head: i64, cursor: i64, finalized: u64) -> ObservationRound {
    ObservationRound::Canonical(
        CanonicalRound::new(Observation::finalized_at(NOW_MS, head, finalized), cursor).unwrap(),
    )
}

fn following() -> ObservationRound {
    canonical(1000, 1000, 995)
}

fn stopped(outcome: RoundOutcome) -> StopOutcome {
    let RoundOutcome::Stopped(stop) = outcome else {
        panic!("expected a stopped round, got {outcome:?}");
    };
    stop
}

fn failed(outcome: RoundOutcome) -> StopOutcome {
    let RoundOutcome::Failed(stop) = outcome else {
        panic!("expected a failed round, got {outcome:?}");
    };
    stop
}

#[test]
fn acquisition_admits_one_continuous_market_and_mirrors_its_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let writer = acquire(&handle, &registry, &db, NOW_MS);

    assert_eq!(writer.projection(), &market(&db));
    assert_eq!(writer.market_id(), MARKET);
    assert_eq!(writer.database(), db.canonicalize().unwrap());
    assert_eq!(writer.cursor().chain_id(), CHAIN);
    assert_eq!(writer.cursor().height(), Some(1000));
    assert_eq!(writer.cursor().hash(), Some(hash_at(1000)));
    assert_eq!(writer.cursor().origin(), CursorOrigin::Forward);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);
    assert_eq!(
        writer.driver().run_id(),
        writer.run().run_id(),
        "the driver holds the admitted run's identity"
    );

    let admitted = record(&db);
    assert_eq!(
        admitted.mode,
        Some(RecordedMode::Runnable(Mode::Continuous))
    );
    assert_eq!(admitted.lifecycle, Lifecycle::Starting);
    assert_eq!(admitted.run_id, Some(writer.run().run_id()));
    assert_eq!(admitted.writer_epoch, Some(writer.run().writer_epoch()));
    assert_eq!(admitted.cursor, Some(1000));
    assert_eq!(admitted.cursor_hash, Some(rendered(hash_at(1000))));
    assert_eq!(admitted.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(
        admitted.continuous.eligibility,
        ContinuousEligibility::Eligible
    );
    assert_eq!(admitted.continuous.observed_finalized, Some(990));
    assert_eq!(admitted.continuous.observed_at_ms, Some(900));
    assert_eq!(admitted.heartbeat_at_ms, Some(NOW_MS));
    assert_eq!(admitted.started_at_ms, Some(NOW_MS));
    assert_eq!(admitted.fence, writer.fence());
    assert_eq!(
        cursor_row(&conn),
        (
            Some(1000),
            Some(rendered(hash_at(1000))),
            "forward".to_string(),
            "eligible".to_string()
        ),
        "acquisition mirrors the authoritative row and writes none of it"
    );
}

#[test]
fn acquisition_refuses_a_pool_scope_without_a_record() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    let pool = ProjectionId::pool_exchange(&db, 1, 1).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[pool]).unwrap();
    let error = StartingWriter::acquire(&handle, &registry, guard, &request(NOW_MS)).unwrap_err();
    assert!(
        matches!(error, SyncError::ScopeShape { .. }),
        "a pool scope is not one Aave market, got {error:?}"
    );
    assert!(no_record(&db), "a refused scope writes no record");
}

#[test]
fn a_rolled_back_acquisition_leaves_no_active_record() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);

    conn.execute("DELETE FROM aave_v3_markets", []).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db)]).unwrap();
    let error = StartingWriter::acquire(&handle, &registry, guard, &request(NOW_MS)).unwrap_err();
    assert!(
        matches!(error, SyncError::Db(crate::DbError::MissingRow(_))),
        "a market with no row cannot be acquired, got {error:?}"
    );
    assert!(no_record(&db), "a failed market read rolls the run back");

    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block, cursor_origin) \
         VALUES (?1, ?2, 'market', 1, -1, 'cold_boot')",
        params![MARKET, i64::try_from(CHAIN).unwrap()],
    )
    .unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db)]).unwrap();
    let error = StartingWriter::acquire(&handle, &registry, guard, &request(NOW_MS)).unwrap_err();
    assert!(
        matches!(
            error,
            SyncError::Unknown {
                field: SyncField::AaveMarketsLastUpdateBlock,
                ..
            }
        ),
        "a height that is not a chain height refuses the cursor, got {error:?}"
    );
    assert!(no_record(&db), "a failed cursor decode rolls the run back");
}

#[test]
fn a_canonical_round_mirrors_the_observed_head_and_watermark() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);

    assert_eq!(
        writer.advance(following(), 2_000).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Following);

    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Following);
    assert_eq!(persisted.observed_head, Some(1000));
    assert_eq!(persisted.observed_finalized, Some(995));
    assert_eq!(persisted.heartbeat_at_ms, Some(2_000));
    assert_eq!(persisted.run_id, Some(writer.run().run_id()));
    assert_eq!(persisted.cursor, Some(1000), "a round moves no cursor");
    assert_eq!(persisted.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(cursor_row(&conn).0, Some(1000));
}

#[test]
fn a_watermark_beyond_the_column_rolls_the_round_back() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    let before = record(&db);

    let error = writer
        .advance(canonical(1000, 1000, u64::MAX), 2_000)
        .unwrap_err();
    assert!(
        matches!(
            error,
            WriterError::Sync(SyncError::Unknown {
                field: SyncField::ObservedFinalized,
                ..
            })
        ),
        "a watermark that is not a column is refused, got {error:?}"
    );
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);
    assert_eq!(record(&db), before);
    assert_eq!(cursor_row(&conn).0, Some(1000));
}

#[test]
fn a_paused_run_heartbeats_without_moving_its_lifecycle_or_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();
    let following_record = record(&db);

    let paused = writer
        .advance(ObservationRound::Unavailable, 2_500)
        .unwrap();
    assert_eq!(paused.retry_delay_ms(), Some(RETRY_DELAY_MS));
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Paused);
    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Paused);
    assert_eq!(persisted.run_id, following_record.run_id);
    assert_eq!(persisted.fence, following_record.fence);
    assert_eq!(persisted.cursor, following_record.cursor);
    assert_eq!(persisted.heartbeat_at_ms, Some(2_500));

    writer.heartbeat(3_000).unwrap();
    let heartbeaten = record(&db);
    assert_eq!(heartbeaten.lifecycle, Lifecycle::Paused);
    assert_eq!(heartbeaten.cursor, following_record.cursor);
    assert_eq!(heartbeaten.heartbeat_at_ms, Some(3_000));
    assert_eq!(heartbeaten.record_version, persisted.record_version + 1);
    assert_eq!(
        cursor_row(&conn).0,
        Some(1000),
        "a heartbeat moves no cursor"
    );

    assert_eq!(
        writer.advance(canonical(1000, 1000, 999), 4_000).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(record(&db).lifecycle, Lifecycle::Following);
}

#[test]
fn a_registry_transition_refusal_leaves_both_sides_unchanged() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(canonical(1000, 997, 995), 2_000).unwrap();
    assert_eq!(writer.driver().lifecycle(), Lifecycle::CatchingUp);

    conn.execute(
        "UPDATE updater_run_registry SET lifecycle = 'recovering'",
        [],
    )
    .unwrap();
    let injected = record(&db);

    let error = writer
        .advance(canonical(1000, 1000, 999), 3_000)
        .unwrap_err();
    assert!(
        matches!(
            error,
            WriterError::Sync(SyncError::Transition {
                from: Lifecycle::Recovering,
                to: Lifecycle::Following
            })
        ),
        "the registry's continuous machine refuses recovering-to-following, got {error:?}"
    );
    assert_eq!(
        writer.driver().lifecycle(),
        Lifecycle::CatchingUp,
        "the in-memory driver did not move"
    );
    assert_eq!(record(&db), injected, "the persisted record did not move");
}

/// The one door: a clean stop writes the terminal record once and frees the fence.
#[test]
fn termination_records_exactly_one_outcome_then_releases_the_fence() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let writer = acquire(&handle, &registry, &db, NOW_MS);

    let ClosedOutcome::Recorded(stop) = terminate(writer, StopReason::TargetComplete, None, 2_000)
    else {
        panic!("a clean stop records its outcome");
    };
    assert_eq!(stop.reason(), StopReason::TargetComplete);

    let persisted = record(&db);
    assert_eq!(persisted.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(persisted.lifecycle, Lifecycle::Stopped);
    assert_eq!(persisted.stopped_at_ms, Some(2_000));
    assert!(!persisted.is_active(), "the run is closed");

    let _successor = acquire(&handle, &registry, &db, 3_000);
}

/// A run whose record already states its end owes no second write: the third
/// strike's own terminal write is the only one.
#[test]
fn a_third_strike_records_its_outcome_without_a_second_finish() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);

    let stop = failed(
        writer
            .request_stop(
                StopReason::FenceCompromised,
                Some("a lost fence".to_string()),
                2_000,
            )
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::FenceCompromised);
    let struck = record(&db);
    assert_eq!(struck.lifecycle, Lifecycle::Failed);

    assert!(matches!(
        terminate(
            writer,
            StopReason::FenceCompromised,
            Some("the same strike again".to_string()),
            3_000
        ),
        ClosedOutcome::AlreadyTerminal {
            held: Lifecycle::Failed
        }
    ));
    assert_eq!(record(&db), struck, "the terminal fact is written once");
}

/// A stop whose terminal write is refused reports the refusal as a value instead
/// of swallowing it, and writes nothing.
#[test]
fn a_clean_stop_whose_record_fails_is_reported_not_swallowed() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242",
        [],
    )
    .unwrap();
    let successor = record(&db);

    match terminate(writer, StopReason::TargetComplete, None, 3_000) {
        ClosedOutcome::Refused(WriterError::Sync(SyncError::StaleWriter { .. })) => {}
        other => panic!("a refused terminal write is a refused outcome, got {other:?}"),
    }
    assert_eq!(
        record(&db),
        successor,
        "a refused terminal write writes nothing"
    );
}

#[test]
fn a_superseded_writer_propagates_stale_without_writing() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242",
        [],
    )
    .unwrap();
    let successor = record(&db);

    assert!(matches!(
        writer.advance(following(), 3_000),
        Err(WriterError::Sync(SyncError::StaleWriter { .. }))
    ));
    assert!(matches!(
        writer.heartbeat(3_000),
        Err(WriterError::Sync(SyncError::StaleWriter { .. }))
    ));
    assert!(matches!(
        writer.request_stop(StopReason::AdministrativeStop, None, 3_000),
        Err(WriterError::Sync(SyncError::StaleWriter { .. }))
    ));
    assert_eq!(
        writer.driver().lifecycle(),
        Lifecycle::Following,
        "no operation moved the in-memory driver"
    );
    assert_eq!(record(&db), successor, "no operation wrote the record");
}

#[test]
fn a_finish_never_overwrites_a_successors_record() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer
        .request_stop(StopReason::AdministrativeStop, None, 2_000)
        .unwrap();
    conn.execute(
        "UPDATE updater_run_registry SET run_id = 424242, writer_epoch = 424242",
        [],
    )
    .unwrap();
    let successor = record(&db);

    assert!(matches!(
        writer.finish(3_000),
        Err(WriterError::Sync(SyncError::StaleWriter { .. }))
    ));
    assert_eq!(record(&db), successor, "a refused finish writes nothing");
}

#[test]
fn a_database_failure_leaves_the_driver_unchanged() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);

    conn.execute("DROP TABLE updater_run_registry", []).unwrap();
    let error = writer.advance(following(), 2_000).unwrap_err();
    assert!(
        matches!(error, WriterError::Sync(SyncError::Db(_))),
        "a failed write is a database refusal, got {error:?}"
    );
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Starting);
}

#[test]
fn the_third_consecutive_finalized_unsupported_round_lands_the_terminal_record() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();

    for (strikes, now_ms) in [(1_u32, 2_500_i64), (2, 3_000)] {
        let paused = writer
            .advance(ObservationRound::FinalizedUnsupported, now_ms)
            .unwrap();
        assert_eq!(paused.retry_delay_ms(), Some(RETRY_DELAY_MS));
        let persisted = record(&db);
        assert_eq!(persisted.lifecycle, Lifecycle::Paused);
        assert_eq!(persisted.stop_reason, None);
        assert_eq!(persisted.stopped_at_ms, None);
        assert_eq!(persisted.heartbeat_at_ms, Some(now_ms));
        assert_eq!(writer.driver().finalized_unsupported_strikes(), strikes);
    }

    let stop = stopped(
        writer
            .advance(ObservationRound::FinalizedUnsupported, 4_000)
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::FinalizedUnsupported);
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
    let terminal = record(&db);
    assert_eq!(terminal.lifecycle, Lifecycle::Stopped);
    assert_eq!(terminal.stop_reason, Some(StopReason::FinalizedUnsupported));
    assert_eq!(
        terminal.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(terminal.stopped_at_ms, Some(4_000));
    assert_eq!(terminal.heartbeat_at_ms, Some(4_000));
    assert_eq!(cursor_row(&conn).0, Some(1000), "no round moves the cursor");

    assert!(matches!(
        writer.advance(following(), 4_500),
        Err(WriterError::Driver(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Stopped
        }))
    ));
    assert!(matches!(
        writer.heartbeat(4_500),
        Err(WriterError::Terminal {
            lifecycle: Lifecycle::Stopped
        })
    ));
    assert_eq!(
        record(&db),
        terminal,
        "no later round or heartbeat is admitted"
    );
}

#[test]
fn a_graceful_stop_records_stopping_finishes_and_releases_the_fence() {
    let dir = TempDir::new().unwrap();
    let (db, conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();
    let run_id = writer.run().run_id();

    assert_eq!(
        writer
            .request_stop(StopReason::AdministrativeStop, None, 2_500)
            .unwrap(),
        RoundOutcome::Stopping(StopReason::AdministrativeStop)
    );
    assert!(!writer.driver().admits_unit());
    let stopping = record(&db);
    assert_eq!(stopping.lifecycle, Lifecycle::Stopping);
    assert_eq!(stopping.stop_reason, None);
    assert_eq!(stopping.run_id, Some(run_id));
    assert_eq!(stopping.heartbeat_at_ms, Some(2_500));

    assert!(matches!(
        writer.advance(following(), 3_000),
        Err(WriterError::Driver(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Stopping
        }))
    ));
    assert_eq!(record(&db), stopping, "a refused round writes nothing");

    let stop = writer.finish(4_000).unwrap();
    assert_eq!(stop.reason(), StopReason::AdministrativeStop);
    assert_eq!(stop.disposition(), TerminalDisposition::Clean);
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
    let finished = record(&db);
    assert_eq!(finished.lifecycle, Lifecycle::Stopped);
    assert_eq!(finished.stop_reason, Some(StopReason::AdministrativeStop));
    assert_eq!(finished.disposition, TerminalDisposition::Clean);
    assert_eq!(finished.stopped_at_ms, Some(4_000));
    assert_eq!(finished.cursor, Some(1000));

    let successor = acquire(&handle, &registry, &db, 5_000);
    assert_ne!(successor.run().run_id(), run_id);
    assert_eq!(record(&db).run_id, Some(successor.run().run_id()));
    assert_eq!(cursor_row(&conn).0, Some(1000));
}

#[test]
fn a_pending_refusal_finishes_into_its_own_disposition() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);

    assert_eq!(
        writer
            .request_stop(StopReason::ModeMismatch, None, 2_000)
            .unwrap(),
        RoundOutcome::Stopping(StopReason::ModeMismatch)
    );
    let stopping = record(&db);
    assert_eq!(stopping.lifecycle, Lifecycle::Stopping);
    assert_eq!(stopping.stop_reason, None);

    let stop = writer.finish(3_000).unwrap();
    assert_eq!(stop.reason(), StopReason::ModeMismatch);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::OperatorActionRequired
    );
    let finished = record(&db);
    assert_eq!(finished.lifecycle, Lifecycle::Stopped);
    assert_eq!(finished.stop_reason, Some(StopReason::ModeMismatch));
    assert_eq!(
        finished.disposition,
        TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(finished.stopped_at_ms, Some(3_000));
}

#[test]
fn finish_without_a_requested_stop_is_refused_and_keeps_the_record() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();
    let before = record(&db);

    assert!(matches!(
        writer.finish(3_000),
        Err(WriterError::Driver(DriverError::NotStopping {
            lifecycle: Lifecycle::Following
        }))
    ));
    assert_eq!(record(&db), before);
}

#[test]
fn a_compromised_fence_refuses_the_write_and_ends_the_run_failed() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();
    let before = record(&db);
    let path = market(&db).lock_path();
    std::fs::remove_file(&path).unwrap();

    let error = writer.advance(following(), 3_000).unwrap_err();
    assert!(
        matches!(error, WriterError::Sync(SyncError::FenceCompromised { .. })),
        "a removed fence is compromised, got {error:?}"
    );
    assert_eq!(error.stop_reason(), StopReason::FenceCompromised);
    assert_eq!(
        StopReason::FenceCompromised.terminal_lifecycle(),
        Lifecycle::Failed
    );
    assert_eq!(record(&db), before);
    assert_eq!(writer.driver().lifecycle(), Lifecycle::Following);

    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(
        matches!(
            writer.heartbeat(3_500),
            Err(WriterError::Sync(SyncError::FenceCompromised { .. }))
        ),
        "a recreated inode is never adopted"
    );
    assert_eq!(record(&db), before);

    let stop = failed(
        writer
            .request_stop(StopReason::FenceCompromised, None, 4_000)
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::FenceCompromised);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    let failed_record = record(&db);
    assert_eq!(failed_record.lifecycle, Lifecycle::Failed);
    assert_eq!(
        failed_record.stop_reason,
        Some(StopReason::FenceCompromised)
    );
    assert_eq!(
        failed_record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(failed_record.stopped_at_ms, Some(4_000));
    assert_eq!(failed_record.heartbeat_at_ms, Some(4_000));
    assert_eq!(
        failed_record.fence, before.fence,
        "the failed record keeps the fence it could not reconcile"
    );
    assert!(writer.driver().is_terminal());
    drop(writer);

    let cleared = registry
        .acknowledge_updater(&market(&db), "operator cleared the compromise", 5_000)
        .unwrap();
    assert_eq!(
        cleared.acknowledgement().record_version,
        failed_record.record_version + 1,
        "the guarded clear is the compromised fence's recovery path"
    );
    let successor = acquire(&handle, &registry, &db, 6_000);
    assert_ne!(successor.run().run_id(), failed_record.run_id.unwrap());
}

#[test]
fn a_finish_under_a_compromised_fence_refuses_and_keeps_the_record() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();
    writer
        .request_stop(StopReason::AdministrativeStop, None, 2_500)
        .unwrap();
    let stopping = record(&db);
    std::fs::remove_file(market(&db).lock_path()).unwrap();

    let error = writer
        .finish(3_000)
        .expect_err("a terminal write proves the fence it holds");
    assert!(
        matches!(error, WriterError::Sync(SyncError::FenceCompromised { .. })),
        "only a stop that reports a fence already gone skips the reconciliation, got {error:?}"
    );
    assert_eq!(
        record(&db),
        stopping,
        "the refused finish leaves the stopping record as it was"
    );
}

#[test]
fn an_internal_failure_lands_failed_immediately() {
    let dir = TempDir::new().unwrap();
    let (db, _conn) = fixture(dir.path());
    let registry = RunRegistry::new(&db).unwrap();
    let handle = updater(&db);
    let mut writer = acquire(&handle, &registry, &db, NOW_MS);
    writer.advance(following(), 2_000).unwrap();

    let stop = failed(
        writer
            .request_stop(StopReason::InternalFailure, None, 3_000)
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::InternalFailure);
    assert_eq!(stop.lifecycle(), Lifecycle::Failed);
    assert_eq!(writer.driver().stopping_reason(), None);
    let persisted = record(&db);
    assert_eq!(persisted.lifecycle, Lifecycle::Failed);
    assert_eq!(persisted.stop_reason, Some(StopReason::InternalFailure));
    assert_eq!(
        persisted.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(persisted.stopped_at_ms, Some(3_000));
    assert!(matches!(
        writer.advance(following(), 4_000),
        Err(WriterError::Driver(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Failed
        }))
    ));
}
