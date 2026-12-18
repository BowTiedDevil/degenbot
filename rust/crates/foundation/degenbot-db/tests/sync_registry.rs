//! The updater run registry (ADR-112 D5-D8) against real temporary SQLite:
//! one current record per projection, run-identity and record-version
//! compare-and-swap, pinned clear acknowledgements, diagnostic provenance, and
//! derived health.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection};
use tempfile::TempDir;

use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::schema::{table, RUST_SCHEMA_VERSION, SCHEMA_VERSION_TABLE};
use degenbot_db::sync::fence::{FenceIdentity, FenceProbe, PreviewGuard, ProjectionWriterGuard};
use degenbot_db::sync::registry::{
    Acknowledge, DiagnosticWrite, EvidenceUsage, RunOutcome, RunRecord, RunRegistry, RunStart,
    StatusUpdate, HEARTBEAT_STALE_MS, LAG_THRESHOLD_BLOCKS,
};
use degenbot_db::sync::{
    require_current_admits, ContinuousEligibility, CursorOrigin, DeclaredClear, Health, Lifecycle,
    Machine, Mode, PendingAction, ProjectionFamily, ProjectionId, RecordOrigin, RecordedMode,
    RefusedRequest, RunId, StopReason, SyncError, SyncField, TerminalDisposition,
};
use degenbot_db::{upgrade_database, UpgradeOutcome};

fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    degenbot_db::create_new_database(&path).unwrap();
    path
}

fn open(path: &Path) -> Connection {
    Connection::open(path).unwrap()
}

fn market(db: &Path, market_id: i64) -> ProjectionId {
    ProjectionId::aave_market(db, market_id).unwrap()
}

fn request(now_ms: i64) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some("finalized".to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms,
    }
}

fn load(registry: &RunRegistry, conn: &Connection, db: &Path, market_id: i64) -> RunRecord {
    registry
        .load(conn, &market(db, market_id))
        .unwrap()
        .expect("a registry record")
}

#[test]
fn a_fresh_database_carries_the_run_registry_table() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let conn = open(&db);
    let columns: Vec<String> = conn
        .prepare(&format!(
            "PRAGMA table_info({})",
            table::UPDATER_RUN_REGISTRY
        ))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(|column| column.unwrap())
        .collect();
    for expected in [
        "projection_key",
        "database_identity",
        "run_id",
        "writer_epoch",
        "process_id",
        "mode",
        "fence_device",
        "fence_inode",
        "lifecycle",
        "stop_reason",
        "cursor",
        "cursor_hash",
        "cursor_origin",
        "observed_head",
        "observed_finalized",
        "heartbeat_at_ms",
        "started_at_ms",
        "stopped_at_ms",
        "evidence_rows",
        "evidence_bytes",
        "checkpoint_identity",
        "continuous_eligibility",
        "continuous_observed_finalized",
        "continuous_observed_at_ms",
        "last_error",
        "disposition",
        "record_origin",
        "predecessor_run_id",
        "superseded_origin",
        "record_version",
        "clear_ack_record_version",
        "clear_ack_record_origin",
        "refused_target_spec",
        "refused_family",
    ] {
        assert!(
            columns.iter().any(|column| column == expected),
            "{expected} is missing from the registry schema: {columns:?}"
        );
    }
}

#[test]
fn the_v8_upgrade_generates_the_head_registry_ddl() {
    let dir = TempDir::new().unwrap();
    // Start from the frozen released baseline shape rather than the mutable v24
    // head: this is a v8 file, before step 9 introduced the registry table and
    // before v23 introduced the scan frontier, and its exchanges still carries
    // the legacy columns step 10 reads.
    let migrated_path = dir.path().join("v8.db");
    {
        let conn = open(&migrated_path);
        conn.execute_batch(degenbot_db::migrations::V1_BASELINE_DDL)
            .unwrap();
        conn.execute_batch(&format!(
            "DROP TABLE {};
             DROP TABLE IF EXISTS exchange_scan_frontiers;
             CREATE TABLE {SCHEMA_VERSION_TABLE} (schema_version INTEGER NOT NULL);
             INSERT INTO {SCHEMA_VERSION_TABLE} (schema_version) VALUES (8);",
            table::UPDATER_RUN_REGISTRY
        ))
        .unwrap();
    }

    let maintenance = MaintenanceGuard::acquire(&migrated_path).unwrap();
    assert_eq!(
        upgrade_database(&maintenance).unwrap(),
        UpgradeOutcome::Migrated {
            from: 8,
            to: RUST_SCHEMA_VERSION
        }
    );
    drop(maintenance);

    let fresh_path = dir.path().join("fresh.db");
    degenbot_db::create_new_database(&fresh_path).unwrap();
    let ddl = |path: &Path| -> String {
        let conn = open(path);
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            rusqlite::params![table::UPDATER_RUN_REGISTRY],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        ddl(&migrated_path),
        ddl(&fresh_path),
        "the forward step and the schema head must declare the registry identically"
    );
}

#[test]
fn a_run_start_records_one_row_per_scope_sharing_run_identity() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 2), market(&db, 1)]).unwrap();

    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();

    assert_eq!(run.records().len(), 2);
    for scope in guard.scopes() {
        let record = load(
            &registry,
            &conn,
            &db,
            match scope.projection.family() {
                ProjectionFamily::AaveMarket(market_id) => market_id,
                ProjectionFamily::PoolExchange { .. } => panic!("aave scope expected"),
            },
        );
        assert_eq!(record.run_id, Some(run.run_id()));
        assert_eq!(record.writer_epoch, Some(run.writer_epoch()));
        assert_eq!(record.process_id, Some(std::process::id()));
        assert_eq!(record.mode, Some(RecordedMode::Runnable(Mode::Continuous)));
        assert_eq!(record.fence, Some(scope.fence));
        assert_eq!(record.lifecycle, Lifecycle::Starting);
        assert_eq!(record.disposition, TerminalDisposition::Clean);
        assert_eq!(record.origin, RecordOrigin::RunOwned);
        assert_eq!(record.record_version, 1);
        assert_eq!(record.started_at_ms, Some(1_000));
        assert_eq!(
            record.database_identity,
            db.canonicalize().unwrap().display().to_string()
        );
    }
}

#[test]
fn status_and_stop_compare_the_run_identity_and_advance_the_version() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();
    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();

    let updated = registry
        .record_status(
            &mut conn,
            &run,
            StatusUpdate {
                lifecycle: Some(Lifecycle::CatchingUp),
                cursor: Some(100),
                cursor_origin: Some(CursorOrigin::Forward),
                observed_head: Some(105),
                ..StatusUpdate::default()
            },
            2_000,
        )
        .unwrap();
    assert_eq!(updated[0].record_version, 2);
    assert_eq!(updated[0].lifecycle, Lifecycle::CatchingUp);
    assert_eq!(updated[0].heartbeat_at_ms, Some(2_000));
    assert_eq!(updated[0].cursor, Some(100));
    assert_eq!(updated[0].cursor_origin, Some(CursorOrigin::Forward));

    let heartbeat = registry.heartbeat(&mut conn, &run, 2_500).unwrap();
    assert_eq!(heartbeat[0].record_version, 3);
    assert_eq!(
        heartbeat[0].cursor,
        Some(100),
        "a heartbeat moves no cursor"
    );

    let stopped = registry
        .stop(
            &mut conn,
            &run,
            RunOutcome {
                reason: StopReason::TargetComplete,
                last_error: None,
            },
            3_000,
        )
        .unwrap();
    assert_eq!(stopped[0].lifecycle, Lifecycle::Stopped);
    assert_eq!(stopped[0].disposition, TerminalDisposition::Clean);
    assert_eq!(stopped[0].stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(stopped[0].stopped_at_ms, Some(3_000));
    assert_eq!(stopped[0].record_version, 4);
}

#[test]
fn a_superseded_writer_is_refused_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();

    let first_guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();
    let first = registry
        .start(&mut conn, &first_guard, request(1_000))
        .unwrap();
    drop(first_guard);

    let second_guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();
    let second = registry
        .start(&mut conn, &second_guard, request(2_000))
        .unwrap();
    assert_eq!(
        second.records()[0].predecessor_run_id,
        Some(first.run_id()),
        "the successor names the run it superseded"
    );

    match registry.record_status(
        &mut conn,
        &first,
        StatusUpdate {
            lifecycle: Some(Lifecycle::CatchingUp),
            last_error: Some("stale".to_string()),
            ..StatusUpdate::default()
        },
        3_000,
    ) {
        Err(SyncError::StaleWriter {
            projection,
            expected_run,
            ..
        }) => {
            assert_eq!(projection, "aave-market:1");
            assert_eq!(expected_run, first.run_id().get());
        }
        other => panic!("a superseded writer must be refused, got {other:?}"),
    }

    let after = load(&registry, &conn, &db, 1);
    assert_eq!(after.record_version, 2, "the stale writer wrote nothing");
    assert_eq!(after.run_id, Some(second.run_id()));
    assert_eq!(after.lifecycle, Lifecycle::Starting);
    assert_eq!(after.last_error, None);
}

#[test]
fn an_intervention_required_record_blocks_acquisition_until_its_pinned_clear() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let failed = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &failed,
            RunOutcome {
                reason: StopReason::ResetRequired,
                last_error: Some("noncanonical stored parent".to_string()),
            },
            2_000,
        )
        .unwrap();
    drop(guard);

    let record = load(&registry, &conn, &db, 1);
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert!(!record.clear_satisfied());

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    match registry.start(&mut conn, &guard, request(3_000)) {
        Err(SyncError::ClearRequired {
            projection: refused,
            declared,
        }) => {
            assert_eq!(refused, "aave-market:1");
            assert_eq!(declared, DeclaredClear::AaveReset);
        }
        other => panic!("an uncleared intervention must refuse, got {other:?}"),
    }
    assert_eq!(
        load(&registry, &conn, &db, 1).record_version,
        record.record_version,
        "a refused acquisition writes nothing"
    );
    drop(guard);

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    let cleared = registry
        .acknowledge(
            &mut conn,
            &maintenance,
            &projection,
            Acknowledge {
                expected_version: record.record_version,
                reason: "aave reset".to_string(),
                declared: DeclaredClear::AaveReset,
                now_ms: 4_000,
            },
        )
        .unwrap();
    drop(maintenance);
    let ack = cleared.clear_ack.as_ref().unwrap();
    assert_eq!(ack.record_version, cleared.record_version);
    assert_eq!(ack.record_origin, RecordOrigin::RunOwned);
    assert_eq!(ack.predecessor_run_id, Some(failed.run_id().get()));
    assert!(cleared.clear_satisfied());

    let guard = ProjectionWriterGuard::acquire(&db, &[projection]).unwrap();
    let restarted = registry.start(&mut conn, &guard, request(5_000)).unwrap();
    let fresh = &restarted.records()[0];
    assert_eq!(fresh.predecessor_run_id, Some(failed.run_id()));
    assert!(
        fresh.clear_ack.is_none(),
        "the restart write invalidates the acknowledgement it consumed"
    );
    assert_eq!(
        fresh.record_version,
        cleared.record_version + 1,
        "record_version stays monotonic across the clear"
    );
}

#[test]
fn an_acknowledgement_is_invalidated_by_the_next_record_write() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let failed = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &failed,
            RunOutcome {
                reason: StopReason::ResetRequired,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);

    let record = load(&registry, &conn, &db, 1);
    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    let cleared = registry
        .acknowledge(
            &mut conn,
            &maintenance,
            &projection,
            Acknowledge {
                expected_version: record.record_version,
                reason: "operator confirmed".to_string(),
                declared: DeclaredClear::AaveReset,
                now_ms: 3_000,
            },
        )
        .unwrap();
    drop(maintenance);

    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let rewritten = registry
        .record_diagnostic(
            &mut conn,
            &preview,
            DiagnosticWrite {
                projection: projection.clone(),
                expected_version: Some(cleared.record_version),
                reason: StopReason::FinalizedUnsupported,
                target_spec: "finalized".to_string(),
                family: "aave".to_string(),
                last_error: Some("finalized tag unsupported".to_string()),
                now_ms: 4_000,
            },
        )
        .unwrap();
    drop(preview);
    assert_eq!(rewritten.record_version, cleared.record_version + 1);
    assert!(rewritten.clear_ack.is_none());
    assert!(!rewritten.clear_satisfied());

    let guard = ProjectionWriterGuard::acquire(&db, &[projection]).unwrap();
    assert!(
        matches!(
            registry.start(&mut conn, &guard, request(5_000)),
            Err(SyncError::ClearRequired { .. })
        ),
        "an acknowledgement pinned to a superseded version no longer clears"
    );
}

#[test]
fn an_acknowledgement_pinned_to_a_stale_version_is_refused() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let failed = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &failed,
            RunOutcome {
                reason: StopReason::ResetRequired,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);
    let record = load(&registry, &conn, &db, 1);

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    match registry.acknowledge(
        &mut conn,
        &maintenance,
        &projection,
        Acknowledge {
            expected_version: record.record_version - 1,
            reason: "stale operator clear".to_string(),
            declared: DeclaredClear::AaveReset,
            now_ms: 3_000,
        },
    ) {
        Err(SyncError::RecordChanged {
            expected_version,
            current_version,
            ..
        }) => {
            assert_eq!(expected_version, Some(record.record_version - 1));
            assert_eq!(current_version, Some(record.record_version));
        }
        other => panic!("a stale acknowledgement must be refused, got {other:?}"),
    }
    drop(maintenance);

    let unchanged = load(&registry, &conn, &db, 1);
    assert_eq!(unchanged.record_version, record.record_version);
    assert!(unchanged.clear_ack.is_none());
}

#[test]
fn a_diagnostic_record_carries_the_predecessor_and_no_epoch() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .record_status(
            &mut conn,
            &run,
            StatusUpdate {
                evidence: Some(EvidenceUsage {
                    rows: Some(12),
                    bytes: Some(4_096),
                    checkpoint: Some("ckpt-7".to_string()),
                }),
                ..StatusUpdate::default()
            },
            1_500,
        )
        .unwrap();
    registry
        .stop(
            &mut conn,
            &run,
            RunOutcome {
                reason: StopReason::ObservationExhausted,
                last_error: Some("provider budget exhausted".to_string()),
            },
            2_000,
        )
        .unwrap();
    drop(guard);

    let predecessor = load(&registry, &conn, &db, 1);
    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let diagnostic = |expected: i64, now_ms: i64| DiagnosticWrite {
        projection: projection.clone(),
        expected_version: Some(expected),
        reason: StopReason::FinalizedUnsupported,
        target_spec: "finalized".to_string(),
        family: "aave".to_string(),
        last_error: Some("finalized tag unsupported".to_string()),
        now_ms,
    };
    let first = registry
        .record_diagnostic(
            &mut conn,
            &preview,
            diagnostic(predecessor.record_version, 3_000),
        )
        .unwrap();
    assert_eq!(first.origin, RecordOrigin::Diagnostic);
    assert_eq!(first.run_id, None);
    assert_eq!(first.writer_epoch, None);
    assert_eq!(first.process_id, None);
    assert_eq!(first.mode, None);
    assert_eq!(first.predecessor_run_id, Some(run.run_id()));
    assert_eq!(first.superseded_origin, Some(RecordOrigin::RunOwned));
    assert_eq!(first.disposition, TerminalDisposition::InterventionRequired);
    assert_eq!(first.lifecycle, Lifecycle::Stopped);
    assert_eq!(
        first.evidence,
        EvidenceUsage {
            rows: Some(12),
            bytes: Some(4_096),
            checkpoint: Some("ckpt-7".to_string()),
        },
        "a diagnostic preserves the predecessor's mirrored evidence usage"
    );
    assert_eq!(
        first.refused,
        Some(RefusedRequest {
            target_spec: "finalized".to_string(),
            family: "aave".to_string(),
        })
    );

    let second = registry
        .record_diagnostic(&mut conn, &preview, diagnostic(first.record_version, 4_000))
        .unwrap();
    assert_eq!(second.predecessor_run_id, Some(run.run_id()));
    assert_eq!(second.superseded_origin, Some(RecordOrigin::Diagnostic));
    assert_eq!(second.record_version, first.record_version + 1);
    drop(preview);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    assert!(
        matches!(
            registry.start(&mut conn, &guard, request(5_000)),
            Err(SyncError::ClearRequired { .. })
        ),
        "a diagnostic records a failure the operator must clear"
    );
}

#[test]
fn an_operator_action_refuses_only_the_repeated_request() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let run = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                target_spec: Some("latest:-64".to_string()),
                family: Some("aave".to_string()),
                pending_action_resolved: false,
                now_ms: 1_000,
            },
        )
        .unwrap();
    registry
        .stop(
            &mut conn,
            &run,
            RunOutcome {
                reason: StopReason::TargetAboveAllowedCeiling,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);
    assert_eq!(
        load(&registry, &conn, &db, 1).disposition,
        TerminalDisposition::OperatorActionRequired
    );

    let guard = ProjectionWriterGuard::acquire(&db, &[projection]).unwrap();
    match registry.start(
        &mut conn,
        &guard,
        RunStart {
            mode: Mode::Continuous,
            target_spec: Some("latest:-64".to_string()),
            family: Some("aave".to_string()),
            pending_action_resolved: false,
            now_ms: 3_000,
        },
    ) {
        Err(SyncError::OperatorActionPending {
            projection: refused,
            pending,
        }) => {
            assert_eq!(refused, "aave-market:1");
            assert_eq!(pending, PendingAction::TargetSelection);
        }
        other => panic!("the repeated request must be refused, got {other:?}"),
    }

    let corrected = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                target_spec: Some("finalized".to_string()),
                family: Some("aave".to_string()),
                pending_action_resolved: false,
                now_ms: 3_000,
            },
        )
        .unwrap();
    assert_eq!(
        corrected.records()[0].predecessor_run_id,
        Some(run.run_id())
    );
    assert_eq!(
        corrected.records()[0].refused,
        Some(RefusedRequest {
            target_spec: "finalized".to_string(),
            family: "aave".to_string(),
        }),
        "a corrected request supersedes the pending action without a clear"
    );
}

#[test]
#[expect(clippy::too_many_lines)]
fn health_is_derived_from_the_fence_heartbeat_and_lag() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();
    let fence = guard.scopes()[0].fence;
    let run = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                ..request(0)
            },
        )
        .unwrap();
    registry
        .record_status(
            &mut conn,
            &run,
            StatusUpdate {
                lifecycle: Some(Lifecycle::Following),
                cursor: Some(100),
                observed_head: Some(101),
                ..StatusUpdate::default()
            },
            1_000,
        )
        .unwrap();
    let record = load(&registry, &conn, &db, 1);
    let held = FenceProbe::Held(fence);

    assert_eq!(record.health(held, Some(102), 2_000), Health::Live);
    assert_eq!(
        record.health(held, None, 2_000),
        Health::Unknown,
        "an unobserved head cannot certify the run Live"
    );
    assert_eq!(
        record.health(held, Some(103 + LAG_THRESHOLD_BLOCKS), 2_000),
        Health::Lagging
    );
    assert_eq!(
        record.health(held, Some(101), 1_000 + HEARTBEAT_STALE_MS + 1),
        Health::Stale,
        "heartbeat age alone reports Stale, never a takeover"
    );
    assert_eq!(
        record.health(FenceProbe::Free(fence), Some(101), 1_000),
        Health::Stale,
        "a present free active-run fence is Stale"
    );
    assert_eq!(
        record.health(FenceProbe::Missing, Some(101), 1_000),
        Health::Compromised
    );
    assert_eq!(
        record.health(
            FenceProbe::Held(FenceIdentity {
                device: 1,
                inode: 2
            }),
            Some(101),
            1_000
        ),
        Health::Compromised,
        "an identity the record cannot reconcile is Compromised"
    );
    assert!(require_current_admits(Lifecycle::Following, Health::Live));
    assert!(!require_current_admits(Lifecycle::CatchingUp, Health::Live));
    assert!(!require_current_admits(
        Lifecycle::Following,
        Health::Lagging
    ));
    assert!(!require_current_admits(
        Lifecycle::Following,
        Health::Unknown
    ));

    registry
        .record_status(
            &mut conn,
            &run,
            StatusUpdate {
                clear_cursor: true,
                ..StatusUpdate::default()
            },
            1_500,
        )
        .unwrap();
    let cleared = load(&registry, &conn, &db, 1);
    assert_eq!(
        cleared.health(held, Some(101), 2_000),
        Health::Unknown,
        "a NULL mirrored cursor cannot certify the run Live"
    );

    registry
        .stop(
            &mut conn,
            &run,
            RunOutcome {
                reason: StopReason::TargetComplete,
                last_error: None,
            },
            5_000,
        )
        .unwrap();
    assert_eq!(
        load(&registry, &conn, &db, 1).health(held, Some(101), 5_000),
        Health::NotApplicable
    );
}

#[test]
fn the_lifecycle_machines_admit_only_their_transitions() {
    assert!(Machine::Manual.admits(Lifecycle::Starting, Lifecycle::CatchingUp));
    assert!(Machine::Manual.admits(Lifecycle::CatchingUp, Lifecycle::CatchingUp));
    assert!(Machine::Manual.admits(Lifecycle::CatchingUp, Lifecycle::Stopped));
    assert!(Machine::Manual.admits(Lifecycle::Stopping, Lifecycle::Stopped));
    assert!(!Machine::Manual.admits(Lifecycle::Following, Lifecycle::CatchingUp));
    assert!(!Machine::Manual.admits(Lifecycle::Starting, Lifecycle::Paused));
    assert!(!Machine::Manual.admits(Lifecycle::Stopped, Lifecycle::Starting));

    assert!(Machine::Continuous.admits(Lifecycle::Starting, Lifecycle::Following));
    assert!(Machine::Continuous.admits(Lifecycle::Following, Lifecycle::Recovering));
    assert!(Machine::Continuous.admits(Lifecycle::Paused, Lifecycle::Following));
    assert!(Machine::Continuous.admits(Lifecycle::Recovering, Lifecycle::Stopping));
    assert!(!Machine::Continuous.admits(Lifecycle::Recovering, Lifecycle::Following));
    assert!(!Machine::Continuous.admits(Lifecycle::Stopping, Lifecycle::Starting));
    assert!(!Machine::Continuous.admits(Lifecycle::Failed, Lifecycle::Following));

    assert!(Machine::Continuous
        .transition(Lifecycle::Starting, Lifecycle::CatchingUp)
        .is_ok());
    assert!(matches!(
        Machine::Continuous.transition(Lifecycle::Failed, Lifecycle::Following),
        Err(SyncError::Transition {
            from: Lifecycle::Failed,
            to: Lifecycle::Following
        })
    ));
}

#[test]
fn every_stop_reason_round_trips_with_its_disposition() {
    for reason in StopReason::ALL {
        let dir = TempDir::new().unwrap();
        let db = database(dir.path());
        let mut conn = open(&db);
        let registry = RunRegistry::new(&db).unwrap();
        let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();
        let run = registry.start(&mut conn, &guard, request(0)).unwrap();
        registry
            .stop(
                &mut conn,
                &run,
                RunOutcome {
                    reason: *reason,
                    last_error: Some(format!("{reason:?}")),
                },
                1_000,
            )
            .unwrap();

        let record = load(&registry, &conn, &db, 1);
        assert_eq!(
            record.stop_reason,
            Some(*reason),
            "{reason:?} must satisfy the schema CHECK"
        );
        assert_eq!(record.disposition, reason.disposition());
        assert_eq!(record.lifecycle, reason.terminal_lifecycle());
        assert_eq!(
            record.clear_satisfied(),
            record.disposition != TerminalDisposition::InterventionRequired
        );
    }
}

#[test]
fn projection_identity_keys_one_canonical_database() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let spelled = dir.path().join(".").join("degenbot.db");

    let canonical = market(&db, 2);
    assert_eq!(canonical, market(&spelled, 2));
    assert_eq!(canonical.key(), "aave-market:2");
    assert!(canonical
        .lock_path()
        .to_string_lossy()
        .ends_with(".aave-market-2.lock"));

    let pool = ProjectionId::pool_exchange(&db, 1, 9).unwrap();
    assert_eq!(pool.key(), "pool-exchange:1:9");
    assert!(pool
        .lock_path()
        .to_string_lossy()
        .ends_with(".pool-exchange-1-9.lock"));
    assert_ne!(pool.lock_path(), canonical.lock_path());
    assert_eq!(ProjectionFamily::parse(&pool.key()).unwrap(), pool.family());
    assert_eq!(
        ProjectionFamily::parse(&canonical.key()).unwrap(),
        ProjectionFamily::AaveMarket(2)
    );

    assert!(market(&db, 10) > market(&db, 9));
    assert_ne!(RunId::mint(), RunId::mint());
    assert_eq!(
        ContinuousEligibility::parse("continuous_reset_required").unwrap(),
        ContinuousEligibility::ContinuousResetRequired
    );
    assert_eq!(
        RecordOrigin::parse("diagnostic").unwrap(),
        RecordOrigin::Diagnostic
    );
    assert_eq!(Mode::parse("continuous").unwrap(), Mode::Continuous);
    assert_eq!(
        Lifecycle::parse("catching_up").unwrap(),
        Lifecycle::CatchingUp
    );
    assert_eq!(
        StopReason::parse("reset_required").unwrap(),
        StopReason::ResetRequired
    );
    assert_eq!(
        TerminalDisposition::parse("operator_action_required").unwrap(),
        TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(
        CursorOrigin::parse("cold_boot").unwrap(),
        CursorOrigin::ColdBoot
    );
}

#[test]
fn a_multi_scope_status_write_rolls_back_every_scope() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let scopes = [market(&db, 1), market(&db, 2)];
    let guard = ProjectionWriterGuard::acquire(&db, &scopes).unwrap();
    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();

    conn.execute(
        &format!(
            "UPDATE {} SET run_id = run_id + 1 WHERE projection_key = 'aave-market:2'",
            table::UPDATER_RUN_REGISTRY
        ),
        [],
    )
    .unwrap();

    assert!(matches!(
        registry.record_status(
            &mut conn,
            &run,
            StatusUpdate {
                lifecycle: Some(Lifecycle::CatchingUp),
                cursor: Some(100),
                ..StatusUpdate::default()
            },
            2_000,
        ),
        Err(SyncError::StaleWriter { .. })
    ));
    for market_id in [1, 2] {
        let record = load(&registry, &conn, &db, market_id);
        assert_eq!(
            record.record_version, 1,
            "aave-market:{market_id} keeps the version it started with"
        );
        assert_eq!(record.lifecycle, Lifecycle::Starting);
        assert_eq!(record.cursor, None);
    }
}

#[test]
fn a_run_start_clears_the_predecessor_error_and_records_evidence_progress() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let failed = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &failed,
            RunOutcome {
                reason: StopReason::ObservationExhausted,
                last_error: Some("provider budget exhausted".to_string()),
            },
            2_000,
        )
        .unwrap();
    assert_eq!(
        load(&registry, &conn, &db, 1).last_error.as_deref(),
        Some("provider budget exhausted")
    );
    drop(guard);

    let guard = ProjectionWriterGuard::acquire(&db, &[projection]).unwrap();
    let restarted = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                ..request(3_000)
            },
        )
        .unwrap();
    assert_eq!(
        restarted.records()[0].last_error,
        None,
        "a fresh run does not inherit the predecessor's error"
    );
    assert_eq!(
        restarted.records()[0].predecessor_run_id,
        Some(failed.run_id())
    );
}

#[test]
fn a_preview_guard_from_another_database_is_refused() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let other = dir.path().join("other.db");
    degenbot_db::create_new_database(&other).unwrap();
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let foreign = PreviewGuard::acquire(&other, &[market(&other, 1)]).unwrap();
    let write = DiagnosticWrite {
        projection: projection.clone(),
        expected_version: None,
        reason: StopReason::FinalizedUnsupported,
        target_spec: "finalized".to_string(),
        family: "aave".to_string(),
        last_error: None,
        now_ms: 1_000,
    };
    assert!(matches!(
        registry.record_diagnostic(&mut conn, &foreign, write.clone()),
        Err(SyncError::GuardMismatch { .. })
    ));
    assert_eq!(registry.load(&conn, &projection).unwrap(), None);

    let same_database = PreviewGuard::acquire(&db, &[market(&db, 2)]).unwrap();
    assert!(matches!(
        registry.record_diagnostic(&mut conn, &same_database, write),
        Err(SyncError::ScopeNotHeld { ref projection }) if projection == "aave-market:1"
    ));
    assert_eq!(registry.load(&conn, &projection).unwrap(), None);
}

#[test]
fn a_stale_predecessor_version_writes_no_diagnostic() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &run,
            RunOutcome {
                reason: StopReason::ObservationExhausted,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);
    let before = load(&registry, &conn, &db, 1);

    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let write = |expected: Option<i64>| DiagnosticWrite {
        projection: projection.clone(),
        expected_version: expected,
        reason: StopReason::FinalizedUnsupported,
        target_spec: "finalized".to_string(),
        family: "aave".to_string(),
        last_error: None,
        now_ms: 3_000,
    };
    assert!(matches!(
        registry.record_diagnostic(&mut conn, &preview, write(Some(before.record_version - 1))),
        Err(SyncError::RecordChanged {
            expected_version: Some(_),
            current_version: Some(current),
            ..
        }) if current == before.record_version
    ));
    assert!(matches!(
        registry.record_diagnostic(&mut conn, &preview, write(None)),
        Err(SyncError::RecordChanged {
            expected_version: None,
            current_version: Some(_),
            ..
        })
    ));
    assert_eq!(load(&registry, &conn, &db, 1), before);

    let vanished = market(&db, 2);
    let preview_two = PreviewGuard::acquire(&db, std::slice::from_ref(&vanished)).unwrap();
    let write_vanished = DiagnosticWrite {
        projection: vanished.clone(),
        expected_version: Some(7),
        reason: StopReason::FinalizedUnsupported,
        target_spec: "finalized".to_string(),
        family: "aave".to_string(),
        last_error: None,
        now_ms: 3_000,
    };
    assert!(matches!(
        registry.record_diagnostic(&mut conn, &preview_two, write_vanished),
        Err(SyncError::RecordChanged {
            expected_version: Some(7),
            current_version: None,
            ..
        })
    ));
    assert_eq!(registry.load(&conn, &vanished).unwrap(), None);
}

#[test]
fn a_diagnostic_batch_writes_all_scopes_or_none() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let first = market(&db, 1);
    let second = market(&db, 2);

    let guard = ProjectionWriterGuard::acquire(&db, &[first.clone(), second.clone()]).unwrap();
    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &run,
            RunOutcome {
                reason: StopReason::ObservationExhausted,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);
    let one = load(&registry, &conn, &db, 1);
    let two = load(&registry, &conn, &db, 2);

    let preview = PreviewGuard::acquire(&db, &[first.clone(), second.clone()]).unwrap();
    let write = |projection: &ProjectionId, expected: i64| DiagnosticWrite {
        projection: projection.clone(),
        expected_version: Some(expected),
        reason: StopReason::FinalizedUnsupported,
        target_spec: "finalized".to_string(),
        family: "aave".to_string(),
        last_error: None,
        now_ms: 3_000,
    };
    assert!(matches!(
        registry.record_diagnostics(
            &mut conn,
            &preview,
            &[
                write(&first, one.record_version),
                write(&second, two.record_version - 1),
            ],
        ),
        Err(SyncError::RecordChanged { .. })
    ));
    assert_eq!(load(&registry, &conn, &db, 1), one, "no scope was written");
    assert_eq!(load(&registry, &conn, &db, 2), two);

    let written = registry
        .record_diagnostics(
            &mut conn,
            &preview,
            &[
                write(&first, one.record_version),
                write(&second, two.record_version),
            ],
        )
        .unwrap();
    assert_eq!(written.len(), 2);
    for record in &written {
        assert_eq!(record.origin, RecordOrigin::Diagnostic);
        assert_eq!(record.run_id, None);
        assert_eq!(record.writer_epoch, None);
    }
}

/// One `ResetRequired` run on `projection`, stopped through the registry's own
/// admission and stop doors, with the fence released.
fn reset_required_run(
    db: &Path,
    conn: &mut Connection,
    registry: &RunRegistry,
    projection: &ProjectionId,
) -> RunRecord {
    let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(projection)).unwrap();
    let started = registry.start(conn, &guard, request(1_000)).unwrap();
    let stopped = registry
        .stop(
            conn,
            &started,
            RunOutcome {
                reason: StopReason::ResetRequired,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);
    stopped[0].clone()
}

/// A registered pool-exchange row: the pool projection's authoritative cursor.
fn register_exchange(db: &Path, chain_id: i64, exchange_id: i64) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (?1, ?2, 'uniswap_v3', 1, '0x1F98431c8aD98523631AE4a59f267346ea31F984')",
            params![exchange_id, chain_id],
        )
        .unwrap();
}

#[test]
fn a_reset_required_record_declares_its_family_s_own_door() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    register_exchange(&db, 1, 9);
    let pool = ProjectionId::pool_exchange(&db, 1, 9).unwrap();

    let market_record = reset_required_run(&db, &mut conn, &registry, &market(&db, 1));
    let pool_record = reset_required_run(&db, &mut conn, &registry, &pool);

    assert_eq!(
        market_record.declared_clear().unwrap(),
        DeclaredClear::AaveReset,
        "a blocked market names the aave door"
    );
    assert_eq!(
        pool_record.declared_clear().unwrap(),
        DeclaredClear::PoolReset,
        "a blocked pool exchange names the pool door"
    );

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    assert!(
        matches!(
            registry.acknowledge(
                &mut conn,
                &maintenance,
                &pool,
                Acknowledge {
                    expected_version: pool_record.record_version,
                    reason: "the other family's clear".to_string(),
                    declared: DeclaredClear::AaveReset,
                    now_ms: 3_000,
                },
            ),
            Err(SyncError::ClearMismatch {
                declared: DeclaredClear::AaveReset,
                expected: DeclaredClear::PoolReset,
                ..
            })
        ),
        "the aave door never clears a pool record"
    );
    let cleared = registry
        .acknowledge(
            &mut conn,
            &maintenance,
            &pool,
            Acknowledge {
                expected_version: pool_record.record_version,
                reason: "pool reset".to_string(),
                declared: DeclaredClear::PoolReset,
                now_ms: 3_000,
            },
        )
        .unwrap();
    drop(maintenance);
    assert_eq!(cleared.clear_ack.as_ref().unwrap().reason, "pool reset");
    assert!(cleared.clear_satisfied(), "the pool door admits a restart");

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    let aave_cleared = registry
        .acknowledge(
            &mut conn,
            &maintenance,
            &market(&db, 1),
            Acknowledge {
                expected_version: market_record.record_version,
                reason: "aave reset".to_string(),
                declared: DeclaredClear::AaveReset,
                now_ms: 3_000,
            },
        )
        .unwrap();
    assert_eq!(
        aave_cleared.declared_clear().unwrap(),
        DeclaredClear::AaveReset,
        "the aave clear keeps working unchanged"
    );
    assert!(aave_cleared.clear_satisfied());
}

#[test]
fn an_acknowledgement_must_name_the_clear_the_record_declares() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let failed = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &failed,
            RunOutcome {
                reason: StopReason::ResetRequired,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);
    let record = load(&registry, &conn, &db, 1);

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    assert!(matches!(
        registry.acknowledge(
            &mut conn,
            &maintenance,
            &projection,
            Acknowledge {
                expected_version: record.record_version,
                reason: "wrong clear".to_string(),
                declared: DeclaredClear::ClearUpdater,
                now_ms: 3_000,
            },
        ),
        Err(SyncError::ClearMismatch {
            declared: DeclaredClear::ClearUpdater,
            expected: DeclaredClear::AaveReset,
            ..
        })
    ));
    assert_eq!(load(&registry, &conn, &db, 1), record, "no write happened");
    drop(maintenance);

    let foreign_db = dir.path().join("other.db");
    degenbot_db::create_new_database(&foreign_db).unwrap();
    let foreign_hold = MaintenanceGuard::acquire(&foreign_db).unwrap();
    assert!(matches!(
        registry.acknowledge(
            &mut conn,
            &foreign_hold,
            &projection,
            Acknowledge {
                expected_version: record.record_version,
                reason: "foreign hold".to_string(),
                declared: DeclaredClear::AaveReset,
                now_ms: 3_000,
            },
        ),
        Err(SyncError::DatabaseMismatch { .. })
    ));
    drop(foreign_hold);

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    assert!(matches!(
        registry.acknowledge(
            &mut conn,
            &maintenance,
            &market(&foreign_db, 1),
            Acknowledge {
                expected_version: record.record_version,
                reason: "foreign projection".to_string(),
                declared: DeclaredClear::AaveReset,
                now_ms: 3_000,
            },
        ),
        Err(SyncError::DatabaseMismatch { .. })
    ));
    assert_eq!(load(&registry, &conn, &db, 1), record, "no write happened");
}

#[test]
fn a_registry_refuses_a_projection_from_another_database() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let other = dir.path().join("other.db");
    degenbot_db::create_new_database(&other).unwrap();
    let conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();

    assert!(matches!(
        registry.load(&conn, &market(&other, 1)),
        Err(SyncError::DatabaseMismatch { ref subject, .. }) if subject == "aave-market:1"
    ));
}

#[test]
fn a_diagnostic_never_replaces_an_active_run() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let run = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    let active = load(&registry, &conn, &db, 1);
    assert!(active.is_active());

    let write = |expected: i64| DiagnosticWrite {
        projection: projection.clone(),
        expected_version: Some(expected),
        reason: StopReason::FinalizedUnsupported,
        target_spec: "finalized".to_string(),
        family: "aave".to_string(),
        last_error: Some("finalized tag unsupported".to_string()),
        now_ms: 2_000,
    };

    assert!(
        matches!(
            PreviewGuard::acquire_with_retry(
                &db,
                std::slice::from_ref(&projection),
                Duration::ZERO
            ),
            Err(SyncError::MarketHeld { .. })
        ),
        "an active run's held fence refuses the preview scope outright"
    );
    drop(guard);

    let released = load(&registry, &conn, &db, 1);
    assert_eq!(
        released, active,
        "an active run keeps its record while its fence is released"
    );
    assert!(
        released.is_active(),
        "the run stays active after its fence is released"
    );
    let preview = PreviewGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    assert!(
        matches!(
            registry.record_diagnostic(&mut conn, &preview, write(released.record_version)),
            Err(SyncError::RunActive { ref projection }) if projection == "aave-market:1"
        ),
        "a correctly versioned diagnostic still cannot replace an active run, even with a free fence"
    );
    assert_eq!(
        load(&registry, &conn, &db, 1),
        released,
        "the refused diagnostic wrote nothing"
    );
    drop(preview);

    let superseded = registry
        .start(
            &mut conn,
            &ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap(),
            request(3_000),
        )
        .unwrap();
    assert_eq!(
        superseded.records()[0].predecessor_run_id,
        Some(run.run_id()),
        "normal acquisition owns the stale active record"
    );
}

#[test]
fn a_diagnostic_batch_refuses_a_batch_holding_one_active_scope() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let terminal = market(&db, 1);
    let running = market(&db, 2);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&terminal)).unwrap();
    let finished = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    registry
        .stop(
            &mut conn,
            &finished,
            RunOutcome {
                reason: StopReason::ObservationExhausted,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&running)).unwrap();
    let active_run = registry.start(&mut conn, &guard, request(1_000)).unwrap();
    drop(guard);
    let terminal_record = load(&registry, &conn, &db, 1);
    let active_record = load(&registry, &conn, &db, 2);

    let preview = PreviewGuard::acquire(&db, &[terminal.clone(), running.clone()]).unwrap();
    let write = |projection: &ProjectionId, expected: i64| DiagnosticWrite {
        projection: projection.clone(),
        expected_version: Some(expected),
        reason: StopReason::FinalizedUnsupported,
        target_spec: "finalized".to_string(),
        family: "aave".to_string(),
        last_error: None,
        now_ms: 3_000,
    };
    assert!(matches!(
        registry.record_diagnostics(
            &mut conn,
            &preview,
            &[
                write(&terminal, terminal_record.record_version),
                write(&running, active_record.record_version),
            ],
        ),
        Err(SyncError::RunActive { ref projection }) if projection == "aave-market:2"
    ));
    assert_eq!(
        load(&registry, &conn, &db, 1),
        terminal_record,
        "the terminal scope of a refused batch keeps its original record"
    );
    assert_eq!(load(&registry, &conn, &db, 2), active_record);
    assert_eq!(active_record.run_id, Some(active_run.run_id()));
}

#[test]
fn a_proven_eligible_repeat_clears_only_an_above_ceiling_action() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let run = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                target_spec: Some("300".to_string()),
                family: Some("aave".to_string()),
                pending_action_resolved: false,
                now_ms: 1_000,
            },
        )
        .unwrap();
    registry
        .stop(
            &mut conn,
            &run,
            RunOutcome {
                reason: StopReason::TargetAboveAllowedCeiling,
                last_error: None,
            },
            2_000,
        )
        .unwrap();
    drop(guard);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let resolved = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Continuous,
                target_spec: Some("300".to_string()),
                family: Some("aave".to_string()),
                pending_action_resolved: true,
                now_ms: 3_000,
            },
        )
        .unwrap();
    assert_eq!(
        resolved.records()[0].refused,
        Some(RefusedRequest {
            target_spec: "300".to_string(),
            family: "aave".to_string(),
        }),
        "the eligible repeat is admitted under its own request identity"
    );
    registry
        .stop(
            &mut conn,
            &resolved,
            RunOutcome {
                reason: StopReason::ModeMismatch,
                last_error: None,
            },
            4_000,
        )
        .unwrap();
    drop(guard);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    match registry.start(
        &mut conn,
        &guard,
        RunStart {
            mode: Mode::Continuous,
            target_spec: Some("300".to_string()),
            family: Some("aave".to_string()),
            pending_action_resolved: true,
            now_ms: 5_000,
        },
    ) {
        Err(SyncError::OperatorActionPending {
            projection: refused,
            pending,
        }) => {
            assert_eq!(refused, "aave-market:1");
            assert_eq!(pending, PendingAction::ModeSelection);
        }
        other => panic!("a mode selection needs the operator, got {other:?}"),
    }
}

/// The registry state a pre-cutover restore carries: a row the legacy
/// backfill mode wrote. The schema's CHECK still admits the value, so the row is
/// storable; what it stores and whether a run can advance under it are two
/// questions.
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
fn a_pre_cutover_record_renders_the_mode_it_stores() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);
    seed_pre_cutover_record(&db, &projection.key(), 900);

    let record = registry
        .load(&conn, &projection)
        .unwrap()
        .expect("the historical row reads");

    assert_eq!(
        record.mode.as_ref().map(RecordedMode::as_str),
        Some("backfill"),
        "the record renders the mode it stores, as-is"
    );
    assert_eq!(
        record.mode.as_ref().and_then(RecordedMode::runnable),
        None,
        "no run this binary admits advances under the stored value"
    );
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record.record_version, 3);
}

#[test]
fn a_pre_cutover_record_refuses_a_run_until_the_record_is_cleared() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut conn = open(&db);
    let registry = RunRegistry::new(&db).unwrap();
    let projection = market(&db, 1);
    seed_pre_cutover_record(&db, &projection.key(), 900);

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let refused = registry
        .start(&mut conn, &guard, request(1_000))
        .expect_err("a run does not advance under a mode this binary cannot run");
    drop(guard);
    assert!(
        matches!(
            &refused,
            SyncError::Unknown { field, value } if *field == SyncField::Mode && value == "backfill"
        ),
        "the strict boundary keeps its exact refusal, got {refused}"
    );
    assert_eq!(
        refused.to_string(),
        "mode has an unknown value \"backfill\""
    );

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    let cleared = registry
        .acknowledge(
            &mut conn,
            &maintenance,
            &projection,
            Acknowledge {
                expected_version: 3,
                reason: "operator cleared the pre-cutover record".to_string(),
                declared: DeclaredClear::ClearUpdater,
                now_ms: 3_000,
            },
        )
        .unwrap();
    drop(maintenance);
    assert_eq!(
        cleared.clear_ack.as_ref().map(|ack| ack.record_version),
        Some(4),
        "the acknowledgement pins the version the clear produced"
    );
    let reloaded = registry.load(&conn, &projection).unwrap().unwrap();
    assert_eq!(
        reloaded.mode.as_ref().map(RecordedMode::as_str),
        Some("backfill"),
        "a clear acknowledges the dead record; it never re-governs its mode"
    );

    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    let admitted = registry
        .start(&mut conn, &guard, request(4_000))
        .expect("the acknowledged record admits the next run");
    assert_eq!(
        admitted.records()[0].mode,
        Some(RecordedMode::Runnable(Mode::Continuous)),
        "the admitted run states its own mode"
    );
}
