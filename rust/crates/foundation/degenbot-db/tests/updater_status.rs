//! The whole-database updater status read (ADR-112 D11): every registered
//! projection with its authoritative cursor state, its current run record, and
//! the fence-derived health, read as one snapshot that takes no chain
//! observation and no exclusive maintenance hold.
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use tempfile::TempDir;

use degenbot_db::sync::{
    ContinuousEligibility, CursorOrigin, DiagnosticWrite, FenceProbe, Lifecycle, Mode,
    PreviewGuard, ProjectionFamily, ProjectionId, ProjectionWriterGuard, RecordOrigin,
    RecordedMode, RunOutcome, RunRegistry, RunStart, StartedRun, StatusUpdate, StopReason,
    HEARTBEAT_STALE_MS,
};
use degenbot_db::{
    read_updater_status, ContinuousEvidence, DbError, FenceIdentity, Health, MaintenanceGuard,
    ParticipantGuard, ReadError, RunRecord, TerminalDisposition, UpdaterStatus,
    UpdaterStatusSnapshot,
};

const RUN_MS: i64 = 1_000;
const STOP_MS: i64 = 2_000;

fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    degenbot_db::create_new_database(&path).unwrap();
    path
}

fn projection(db: &Path, family: ProjectionFamily) -> ProjectionId {
    match family {
        ProjectionFamily::AaveMarket(market_id) => {
            ProjectionId::aave_market(db, market_id).unwrap()
        }
        ProjectionFamily::PoolExchange {
            chain_id,
            exchange_id,
        } => ProjectionId::pool_exchange(db, chain_id, exchange_id).unwrap(),
    }
}

fn read(db: &Path, now_ms: i64) -> UpdaterStatusSnapshot {
    read_updater_status(db, now_ms).unwrap()
}

fn entry(db: &Path, family: ProjectionFamily, now_ms: i64) -> UpdaterStatus {
    read(db, now_ms)
        .find(family)
        .unwrap_or_else(|| panic!("{family:?} is missing from the snapshot"))
        .clone()
}

/// A registered Aave market row, inserted the way a migration or a
/// registration leaves it: the cursor columns carry their declared defaults.
fn register_market(db: &Path, market_id: i64, chain_id: i64, name: &str, active: bool) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active) VALUES (?1, ?2, ?3, ?4)",
            params![market_id, chain_id, name, active],
        )
        .unwrap();
}

/// A registered pool-exchange row. Unlike a market's, an exchange's
/// `cursor_origin` is nullable: a row that has never classified a cursor
/// carries none.
fn register_exchange(db: &Path, exchange_id: i64, chain_id: i64, name: &str, active: bool) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                exchange_id,
                chain_id,
                name,
                active,
                "0x0000000000000000000000000000000000000001"
            ],
        )
        .unwrap();
}

struct MarketCursor<'a> {
    origin: CursorOrigin,
    block: Option<i64>,
    hash: Option<&'a str>,
    eligibility: ContinuousEligibility,
    observed_finalized: Option<i64>,
    observed_at_ms: Option<i64>,
}

fn write_market_cursor(db: &Path, market_id: i64, cursor: &MarketCursor<'_>) {
    Connection::open(db)
        .unwrap()
        .execute(
            "UPDATE aave_v3_markets SET cursor_origin = ?2, last_update_block = ?3, \
             last_update_block_hash = ?4, continuous_eligibility = ?5, \
             continuous_observed_finalized = ?6, continuous_observed_at_ms = ?7 WHERE id = ?1",
            params![
                market_id,
                cursor.origin.as_str(),
                cursor.block,
                cursor.hash,
                cursor.eligibility.as_str(),
                cursor.observed_finalized,
                cursor.observed_at_ms
            ],
        )
        .unwrap();
}

fn request() -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms: RUN_MS,
    }
}

/// A live run over `family`: the writer guard is returned so a test can keep
/// the fence held (an active run's fence) or drop it (a released one).
fn live_run(db: &Path, family: ProjectionFamily) -> (StartedRun, ProjectionWriterGuard) {
    let projection = projection(db, family);
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&projection)).unwrap();
    let mut conn = Connection::open(db).unwrap();
    let started = RunRegistry::new(db)
        .unwrap()
        .start(&mut conn, &guard, request())
        .unwrap();
    (started, guard)
}

fn stop(db: &Path, started: &StartedRun, reason: StopReason, last_error: Option<&str>) {
    let mut conn = Connection::open(db).unwrap();
    RunRegistry::new(db)
        .unwrap()
        .stop(
            &mut conn,
            started,
            RunOutcome {
                reason,
                last_error: last_error.map(str::to_string),
            },
            STOP_MS,
        )
        .unwrap();
}

fn stopped_run(db: &Path, family: ProjectionFamily, reason: StopReason) -> StartedRun {
    let (started, guard) = live_run(db, family);
    stop(db, &started, reason, None);
    drop(guard);
    started
}

fn stored_record(db: &Path, family: ProjectionFamily) -> RunRecord {
    let conn = Connection::open(db).unwrap();
    RunRegistry::new(db)
        .unwrap()
        .load(&conn, &projection(db, family))
        .unwrap()
        .expect("a stored run record")
}

#[test]
fn a_fresh_database_reads_an_empty_snapshot() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());

    let snapshot = read(&db, 5_000);

    assert!(snapshot.is_empty());
    assert_eq!(snapshot.len(), 0);
    assert_eq!(snapshot.taken_at_ms(), 5_000);
    assert_eq!(
        snapshot.disposition(),
        None,
        "no record carries a disposition"
    );
}

#[test]
fn every_registered_projection_reports_its_authoritative_cursor_state() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    register_exchange(&db, 3, 1, "uniswap-v3", false);
    write_market_cursor(
        &db,
        1,
        &MarketCursor {
            origin: CursorOrigin::Forward,
            block: Some(1_234),
            hash: Some("0xabc0000000000000000000000000000000000000000000000000000000000123"),
            eligibility: ContinuousEligibility::Eligible,
            observed_finalized: Some(1_230),
            observed_at_ms: Some(900),
        },
    );

    let snapshot = read(&db, 5_000);

    assert_eq!(snapshot.len(), 2);
    assert_eq!(
        snapshot
            .entries()
            .iter()
            .map(UpdaterStatus::key)
            .collect::<Vec<_>>(),
        vec!["aave-market:1".to_string(), "pool-exchange:1:3".to_string()],
        "families are reported in their declared order"
    );
    let market = snapshot
        .find(ProjectionFamily::AaveMarket(1))
        .expect("the market is registered");
    assert_eq!(market.record(), None);
    assert_eq!(market.health(), Health::NotApplicable);
    let registration = market.registration().expect("a registered row");
    assert_eq!(registration.chain_id(), 1);
    assert_eq!(registration.name(), "MockAave");
    assert!(registration.active());
    let cursor = market.cursor().expect("the market row owns its cursor");
    assert_eq!(cursor.origin(), Some(CursorOrigin::Forward));
    assert_eq!(cursor.block(), Some(1_234));
    assert_eq!(
        cursor.evidence(),
        ContinuousEvidence::Eligible {
            observed_finalized: 1_230,
            observed_at_ms: 900,
        }
    );

    let exchange = snapshot
        .find(ProjectionFamily::PoolExchange {
            chain_id: 1,
            exchange_id: 3,
        })
        .expect("the exchange is registered");
    assert!(!exchange.registration().expect("a registered row").active());
    let cursor = exchange.cursor().expect("the exchange row owns its cursor");
    assert_eq!(
        cursor.origin(),
        None,
        "an exchange that never classified its cursor carries none"
    );
    assert_eq!(cursor.evidence(), ContinuousEvidence::NotEvaluated);
}

#[test]
fn a_stopped_record_reports_its_lifecycle_disposition_and_stop_reason() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    stopped_run(
        &db,
        ProjectionFamily::AaveMarket(1),
        StopReason::FinalizedUnsupported,
    );

    let snapshot = read(&db, 5_000);
    let entry = snapshot
        .find(ProjectionFamily::AaveMarket(1))
        .expect("the market is registered");
    let record = entry.record().expect("the record is reported");
    assert_eq!(record.projection, "aave-market:1");
    assert_eq!(record.stop_reason, Some(StopReason::FinalizedUnsupported));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(entry.health(), Health::NotApplicable);
    assert_eq!(
        snapshot.disposition(),
        Some(TerminalDisposition::InterventionRequired)
    );
}

#[test]
fn every_disposition_class_reads_back() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    for (market_id, reason) in [
        (1, StopReason::TargetComplete),
        (2, StopReason::FinalizedObservationFailed),
        (3, StopReason::TargetAboveAllowedCeiling),
        (4, StopReason::ResetRequired),
    ] {
        register_market(&db, market_id, 1, "MockAave", true);
        stopped_run(&db, ProjectionFamily::AaveMarket(market_id), reason);
    }

    let snapshot = read(&db, 5_000);

    for (market_id, expected) in [
        (1, TerminalDisposition::Clean),
        (2, TerminalDisposition::Retryable),
        (3, TerminalDisposition::OperatorActionRequired),
        (4, TerminalDisposition::InterventionRequired),
    ] {
        assert_eq!(
            snapshot
                .find(ProjectionFamily::AaveMarket(market_id))
                .expect("registered")
                .record()
                .expect("recorded")
                .disposition,
            expected
        );
    }
    assert_eq!(
        snapshot.disposition(),
        Some(TerminalDisposition::InterventionRequired),
        "the snapshot folds the most severe outstanding disposition"
    );
}

#[test]
fn a_record_without_a_projection_row_is_still_reported() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    stopped_run(
        &db,
        ProjectionFamily::AaveMarket(7),
        StopReason::ResetRequired,
    );

    let snapshot = read(&db, 5_000);
    let entry = snapshot
        .find(ProjectionFamily::AaveMarket(7))
        .expect("an orphan record is still visible");
    assert_eq!(entry.key(), "aave-market:7");
    assert!(
        entry.registration().is_none(),
        "no projection row registered this scope"
    );
    assert!(
        entry.cursor().is_none(),
        "the record's own mirror is not the authoritative cursor state"
    );
    assert!(entry.record().is_some());
}

#[test]
fn continuous_evidence_never_claims_eligibility_without_its_observation() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    for market_id in 1..=4 {
        register_market(&db, market_id, 1, "MockAave", true);
    }
    write_market_cursor(
        &db,
        1,
        &MarketCursor {
            origin: CursorOrigin::Continuous,
            block: Some(1_200),
            hash: Some("0xabc0000000000000000000000000000000000000000000000000000000000123"),
            eligibility: ContinuousEligibility::Eligible,
            observed_finalized: Some(1_190),
            observed_at_ms: Some(900),
        },
    );
    write_market_cursor(
        &db,
        2,
        &MarketCursor {
            origin: CursorOrigin::Forward,
            block: Some(1_300),
            hash: Some("0xabc0000000000000000000000000000000000000000000000000000000000123"),
            eligibility: ContinuousEligibility::ContinuousResetRequired,
            observed_finalized: Some(1_280),
            observed_at_ms: Some(950),
        },
    );
    write_market_cursor(
        &db,
        3,
        &MarketCursor {
            origin: CursorOrigin::Forward,
            block: Some(1_400),
            hash: None,
            eligibility: ContinuousEligibility::Eligible,
            observed_finalized: None,
            observed_at_ms: None,
        },
    );

    let snapshot = read(&db, 5_000);

    let evidence = |market_id: i64| {
        snapshot
            .find(ProjectionFamily::AaveMarket(market_id))
            .expect("registered")
            .cursor()
            .expect("a projection row")
            .evidence()
    };
    assert_eq!(
        evidence(1),
        ContinuousEvidence::Eligible {
            observed_finalized: 1_190,
            observed_at_ms: 900,
        }
    );
    assert_eq!(
        evidence(2),
        ContinuousEvidence::ResetRequired {
            observed_finalized: 1_280,
            observed_at_ms: 950,
        }
    );
    assert_eq!(
        evidence(3),
        ContinuousEvidence::Unavailable {
            eligibility: ContinuousEligibility::Eligible,
        },
        "a stored claim with no observation is unavailable, never eligible"
    );
    assert_eq!(
        evidence(4),
        ContinuousEvidence::NotEvaluated,
        "a market that was never evaluated is not eligible"
    );
}

#[test]
fn a_diagnostic_record_reports_its_origin_and_predecessor() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    let started = stopped_run(
        &db,
        ProjectionFamily::AaveMarket(1),
        StopReason::TargetComplete,
    );
    let clean = stored_record(&db, ProjectionFamily::AaveMarket(1));

    let projection = projection(&db, ProjectionFamily::AaveMarket(1));
    let mut conn = Connection::open(&db).unwrap();
    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let diagnostic = RunRegistry::new(&db)
        .unwrap()
        .record_diagnostic(
            &mut conn,
            &preview,
            DiagnosticWrite {
                projection: projection.clone(),
                expected_version: Some(clean.record_version),
                reason: StopReason::FinalizedUnsupported,
                target_spec: "finalized".to_string(),
                family: "aave".to_string(),
                last_error: Some("the provider cannot answer finalized".to_string()),
                now_ms: STOP_MS + 1_000,
            },
        )
        .unwrap();
    drop(preview);

    let entry = self::entry(&db, ProjectionFamily::AaveMarket(1), 5_000);
    let record = entry.record().expect("the diagnostic is reported");
    assert_eq!(record.origin, RecordOrigin::Diagnostic);
    assert_eq!(record.run_id, None, "a diagnostic holds no run identity");
    assert_eq!(record.predecessor_run_id, Some(started.run_id()));
    assert_eq!(record.superseded_origin, Some(RecordOrigin::RunOwned));
    assert_eq!(record.disposition, diagnostic.disposition);
    assert_eq!(record.record_version, diagnostic.record_version);
    let refused = record.refused.clone().expect("the refused request");
    assert_eq!(refused.target_spec, "finalized");
    assert_eq!(refused.family, "aave");
}

#[test]
fn a_missing_fence_under_an_active_record_is_compromised() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    let (_started, guard) = live_run(&db, ProjectionFamily::AaveMarket(1));
    let fence_path = projection(&db, ProjectionFamily::AaveMarket(1)).lock_path();
    drop(guard);
    std::fs::remove_file(&fence_path).unwrap();

    let entry = self::entry(&db, ProjectionFamily::AaveMarket(1), 5_000);

    assert!(matches!(entry.record(), Some(record) if record.is_active()));
    assert_eq!(entry.fence(), FenceProbe::Missing);
    assert_eq!(entry.health(), Health::Compromised);
}

#[test]
fn a_replaced_fence_identity_under_an_active_record_is_compromised() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    let (_started, guard) = live_run(&db, ProjectionFamily::AaveMarket(1));
    let family = ProjectionFamily::AaveMarket(1);
    let fence_path = projection(&db, family).lock_path();
    let recorded = stored_record(&db, family)
        .fence
        .expect("the acquisition captured a fence");
    std::fs::remove_file(&fence_path).unwrap();
    let replacement = FenceIdentity::capture(&fence_path).unwrap();
    assert_ne!(replacement, recorded);
    drop(guard);

    let entry = self::entry(&db, family, 5_000);

    assert_eq!(entry.fence(), FenceProbe::Free(replacement));
    assert_eq!(entry.health(), Health::Compromised);
}

#[test]
fn a_held_fresh_fence_is_live_and_a_released_one_is_stale() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    let family = ProjectionFamily::AaveMarket(1);
    let (_started, guard) = live_run(&db, family);

    let held = self::entry(&db, family, RUN_MS + 250);
    assert!(matches!(held.fence(), FenceProbe::Held(_)));
    assert_eq!(
        held.health(),
        Health::Unknown,
        "the status read supplies no chain observation, so liveness is not certifiable"
    );
    assert_eq!(held.heartbeat_age_ms(), Some(250));

    let stale = self::entry(&db, family, RUN_MS + HEARTBEAT_STALE_MS + 1);
    assert_eq!(
        stale.health(),
        Health::Stale,
        "an old heartbeat is not live"
    );

    drop(guard);
    let released = self::entry(&db, family, RUN_MS + 250);
    assert!(
        matches!(released.fence(), FenceProbe::Free(_)),
        "the file stays; only its holder left"
    );
    assert_eq!(
        released.health(),
        Health::Stale,
        "a free fence under an active record is stale"
    );
}

#[test]
fn the_health_read_judges_no_lag_because_it_takes_no_chain_observation() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    let family = ProjectionFamily::AaveMarket(1);
    let (started, guard) = live_run(&db, family);
    let mut conn = Connection::open(&db).unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .record_status(
            &mut conn,
            &started,
            StatusUpdate {
                cursor: Some(100),
                observed_head: Some(10_000),
                ..StatusUpdate::default()
            },
            RUN_MS + 100,
        )
        .unwrap();

    let entry = self::entry(&db, family, RUN_MS + 200);

    assert_eq!(
        entry.health(),
        Health::Unknown,
        "the lag axis needs a chain observation this read never takes"
    );
    drop(guard);
}

#[test]
fn the_status_read_takes_shared_participation_and_no_exclusive_maintenance_hold() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());

    let participant = ParticipantGuard::acquire(&db).unwrap();
    let snapshot = read(&db, 5_000);
    assert!(snapshot.is_empty(), "a second shared participant may read");
    drop(participant);

    let maintenance = MaintenanceGuard::acquire(&db).expect("no hold survived the read");
    drop(maintenance);
}

#[test]
fn an_exclusive_maintenance_operation_refuses_the_status_read() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let maintenance = MaintenanceGuard::acquire(&db).unwrap();

    let outcome = read_updater_status(&db, 5_000);

    assert!(
        matches!(outcome, Err(ReadError::Db(DbError::MaintenanceHeld { .. }))),
        "a maintenance operation refuses the read instead of racing it: {outcome:?}"
    );
    drop(maintenance);
}

#[test]
fn a_cleared_intervention_stops_blocking_the_snapshot_disposition() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    let family = ProjectionFamily::AaveMarket(1);
    stopped_run(&db, family, StopReason::FinalizedUnsupported);
    assert_eq!(
        read(&db, 5_000).disposition(),
        Some(TerminalDisposition::InterventionRequired)
    );

    let projection = projection(&db, family);
    RunRegistry::new(&db)
        .unwrap()
        .acknowledge_updater(
            &projection,
            "operator cleared the updater record",
            STOP_MS + 500,
        )
        .unwrap();

    let snapshot = read(&db, 5_000);
    let entry = snapshot.find(family).expect("registered");
    let record = entry.record().expect("the record is still reported");
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired,
        "the record's own outcome does not change when it is cleared"
    );
    let ack = record.clear_ack.as_ref().expect("the acknowledgement");
    assert_eq!(ack.record_version, record.record_version);
    assert!(record.clear_satisfied());
    assert!(
        !entry.has_outstanding_disposition(),
        "a cleared record owes a supervisor nothing"
    );
    assert_eq!(
        snapshot.disposition(),
        Some(TerminalDisposition::Clean),
        "the snapshot's supervisor severity folds only what is still outstanding"
    );
}

#[test]
fn evidence_usage_and_last_error_read_back() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_market(&db, 1, 1, "MockAave", true);
    let family = ProjectionFamily::AaveMarket(1);
    let (started, guard) = live_run(&db, family);
    let mut conn = Connection::open(&db).unwrap();
    RunRegistry::new(&db)
        .unwrap()
        .record_status(
            &mut conn,
            &started,
            StatusUpdate {
                evidence: Some(degenbot_db::EvidenceUsage {
                    rows: Some(4),
                    bytes: Some(8_192),
                    checkpoint: Some("0xabc".to_string()),
                }),
                last_error: Some("the provider cannot answer finalized".to_string()),
                ..StatusUpdate::default()
            },
            RUN_MS + 100,
        )
        .unwrap();
    drop(guard);

    let entry = self::entry(&db, family, RUN_MS + 200);
    let record = entry.record().expect("the record is reported");

    assert_eq!(record.evidence.rows, Some(4));
    assert_eq!(record.evidence.bytes, Some(8_192));
    assert_eq!(record.evidence.checkpoint.as_deref(), Some("0xabc"));
    assert_eq!(
        record.last_error.as_deref(),
        Some("the provider cannot answer finalized")
    );
}

/// A registry row the legacy backfill mode wrote, of the shape a pre-cutover
/// restore carries: the cross-family snapshot must render it, never refuse whole on
/// one historical row.
fn seed_pre_cutover_record(db: &Path, projection_key: &str, cursor: i64) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO updater_run_registry (projection_key, database_identity, run_id, \
             writer_epoch, process_id, mode, lifecycle, stop_reason, cursor, cursor_origin, \
             disposition, record_origin, record_version) \
             VALUES (?1, ?2, 7, 1, 4242, 'backfill', 'stopped', 'target_complete', ?3, \
             'forward', 'clean', 'run_owned', 3)",
            params![projection_key, db.display().to_string(), cursor],
        )
        .unwrap();
}

#[test]
fn a_pre_cutover_record_renders_in_the_status_snapshot() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    register_exchange(&db, 3, 1, "uniswap-v3", true);
    let projection = projection(
        &db,
        ProjectionFamily::PoolExchange {
            chain_id: 1,
            exchange_id: 3,
        },
    );
    seed_pre_cutover_record(&db, &projection.key(), 26_544_623);

    let snapshot = read(&db, RUN_MS);
    let entry = snapshot
        .find(ProjectionFamily::PoolExchange {
            chain_id: 1,
            exchange_id: 3,
        })
        .expect("the historical row's projection is reported");
    let record = entry.record().expect("the snapshot renders the record");

    assert_eq!(
        record.mode.as_ref().map(RecordedMode::as_str),
        Some("backfill"),
        "the snapshot renders the mode the row stores"
    );
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_eq!(snapshot.recorded(), 1);
    assert_eq!(
        snapshot.disposition(),
        Some(TerminalDisposition::Clean),
        "a clean historical record blocks no operator intervention"
    );
}
