//! Read sessions against real temporary `SQLite`: policy admission, coherent
//! status, maintenance participation, and closure lifetime.

#![expect(clippy::unwrap_used, clippy::panic)]

mod aave;
mod aggregates;
mod connector;
mod current_state;
mod finalized;
mod multiprocess;
mod pool_chain;

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use tempfile::TempDir;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::MaintenanceGuard;
use crate::read_session::{Observation, ReadError, Refusal, StaleCause, OBSERVATION_MAX_AGE_MS};
use crate::sync::fence::{FenceProbe, ProjectionWriterGuard};
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{Health, Lifecycle, Mode};
use crate::sync::registry::{
    RunRegistry, RunStart, StartedRun, StatusUpdate, HEARTBEAT_STALE_MS, LAG_THRESHOLD_BLOCKS,
};

/// The clock every test session judges against, so a heartbeat a test writer
/// records is fresh without waiting for one.
const NOW_MS: i64 = 1_000_000;
const MARKET: i64 = 7;
const CURSOR: i64 = 100;

fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    crate::ops::create_new_database(&path).unwrap();
    path
}

fn scope(db: &Path) -> ProjectionId {
    ProjectionId::aave_market(db, MARKET).unwrap()
}

fn observation(head: i64) -> Observation {
    Observation::at(NOW_MS, head)
}

fn reader(db: &Path) -> DegenbotDb {
    DegenbotDb::open(db).map(|(db, _state)| db).unwrap()
}

/// A writer holding the scope's fence over a live run, writing through its own
/// raw connection: the process a reader must observe, never share a connection
/// with.
struct Writer {
    _guard: ProjectionWriterGuard,
    conn: Connection,
    registry: RunRegistry,
    run: StartedRun,
}

impl Writer {
    fn following(db: &Path, cursor: i64) -> Self {
        let scope = scope(db);
        let guard = ProjectionWriterGuard::acquire(db, std::slice::from_ref(&scope)).unwrap();
        let mut conn = Connection::open(db).unwrap();
        let registry = RunRegistry::new(db).unwrap();
        let run = registry
            .start(
                &mut conn,
                &guard,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: None,
                    family: None,
                    pending_action_resolved: false,
                    now_ms: NOW_MS,
                },
            )
            .unwrap();
        let mut writer = Self {
            _guard: guard,
            conn,
            registry,
            run,
        };
        writer.record(Lifecycle::Following, cursor, NOW_MS);
        writer
    }

    fn record(&mut self, lifecycle: Lifecycle, cursor: i64, now_ms: i64) {
        self.registry
            .record_status(
                &mut self.conn,
                &self.run,
                StatusUpdate {
                    lifecycle: Some(lifecycle),
                    cursor: Some(cursor),
                    observed_head: Some(cursor),
                    ..StatusUpdate::default()
                },
                now_ms,
            )
            .unwrap();
    }
}

#[test]
fn repeated_status_reads_agree_inside_one_transaction_under_a_concurrent_writer() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let mut writer = Writer::following(&db, CURSOR);

    let (first, second) = reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            let first = session.sync()?;
            writer.record(Lifecycle::CatchingUp, CURSOR, NOW_MS);
            let second = session.sync()?;
            Ok((first, second))
        })
        .unwrap();

    assert_eq!(
        first, second,
        "the registry row is snapshot-stable inside one read transaction"
    );
    assert_eq!(first.lifecycle(), Some(Lifecycle::Following));
    assert_eq!(first.health(), Health::Live);
    assert_eq!(first.refusal(), None);

    let after = reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.sync()
        })
        .unwrap();
    assert_eq!(
        after.lifecycle(),
        Some(Lifecycle::CatchingUp),
        "a new session sees the writer's commit"
    );
    assert_ne!(
        after.record().unwrap().record_version,
        first.record().unwrap().record_version
    );
}

#[test]
fn a_session_holds_shared_maintenance_participation_for_its_whole_lifetime() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);

    reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |_session| {
            assert!(
                matches!(
                    MaintenanceGuard::acquire(&db),
                    Err(DbError::MaintenanceHeld { .. })
                ),
                "a participant excludes maintenance for the session's whole lifetime"
            );
            Ok(())
        })
        .unwrap();
    assert!(
        MaintenanceGuard::acquire(&db).is_ok(),
        "the participation hold is released with the session"
    );

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    let mut ran = false;
    let refused = reader.observe_at(&scope, observation(CURSOR), NOW_MS, |_session| {
        ran = true;
        Ok(())
    });
    assert!(
        matches!(
            &refused,
            Err(ReadError::Db(DbError::MaintenanceHeld { .. }))
        ),
        "an active maintenance operation refuses a new session, got {refused:?}"
    );
    assert!(!ran, "a refused session never runs its closure");
    drop(maintenance);
    assert!(MaintenanceGuard::acquire(&db).is_ok());
}

#[test]
fn require_current_fails_closed_with_no_status() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);

    let mut ran = false;
    let refused = reader.require_current_at(&scope, observation(CURSOR), NOW_MS, |session| {
        ran = true;
        Ok(session.current_status().lifecycle())
    });
    match &refused {
        Err(ReadError::Refused {
            refusal: Refusal::NoStatus,
            status,
            ..
        }) => {
            assert!(status.record().is_none());
            assert_eq!(status.health(), Health::NotApplicable);
        }
        other => panic!("RequireCurrent must fail closed with NoStatus, got {other:?}"),
    }
    assert!(!ran, "RequireCurrent never downgrades to Observe");

    let status = reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.sync()
        })
        .unwrap();
    assert!(
        status.record().is_none(),
        "Observe represents a missing status explicitly"
    );
    assert_eq!(status.health(), Health::NotApplicable);
    assert_eq!(status.refusal(), Some(Refusal::NoStatus));
}

#[test]
fn require_current_refuses_a_non_following_or_unhealthy_scope() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let mut writer = Writer::following(&db, CURSOR);

    writer.record(Lifecycle::CatchingUp, CURSOR, NOW_MS);
    let refused = reader.require_current_at(&scope, observation(CURSOR), NOW_MS, |_session| Ok(()));
    match &refused {
        Err(ReadError::Refused {
            refusal:
                Refusal::NotFollowing {
                    lifecycle: Lifecycle::CatchingUp,
                },
            status,
            ..
        }) => assert_eq!(status.health(), Health::Live),
        other => panic!("a catching-up run must refuse as NotFollowing, got {other:?}"),
    }

    writer.record(Lifecycle::Following, CURSOR, NOW_MS);
    let lagging_head = CURSOR + LAG_THRESHOLD_BLOCKS + 1;
    let refused =
        reader.require_current_at(&scope, observation(lagging_head), NOW_MS, |_session| Ok(()));
    match &refused {
        Err(ReadError::Refused {
            refusal: Refusal::NotLive {
                health: Health::Lagging,
            },
            status,
            ..
        }) => assert_eq!(status.lifecycle(), Some(Lifecycle::Following)),
        other => panic!("a lagging run must refuse as NotLive, got {other:?}"),
    }
}

#[test]
fn require_current_refuses_a_free_fence_under_an_active_run_as_stale() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let writer = Writer::following(&db, CURSOR);

    let healthy = reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.sync()
        })
        .unwrap();
    assert_eq!(healthy.health(), Health::Live);

    drop(writer);

    let refused = reader.require_current_at(&scope, observation(CURSOR), NOW_MS, |_session| Ok(()));
    match &refused {
        Err(ReadError::Refused {
            refusal: Refusal::Stale {
                cause: StaleCause::FenceFree,
            },
            status,
            ..
        }) => {
            assert!(
                matches!(status.fence(), FenceProbe::Free(_)),
                "the fence file survives its holder and is now free"
            );
            assert_eq!(
                status.record().unwrap().heartbeat_at_ms,
                Some(NOW_MS),
                "the heartbeat is inside the grace period and the free fence is still stale"
            );
        }
        other => panic!("a free fence under an active run must refuse as Stale, got {other:?}"),
    }
}

#[test]
fn require_current_refuses_a_missing_fence_as_compromised() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let writer = Writer::following(&db, CURSOR);

    std::fs::remove_file(scope.lock_path()).unwrap();

    let refused = reader.require_current_at(&scope, observation(CURSOR), NOW_MS, |_session| Ok(()));
    match &refused {
        Err(ReadError::Refused {
            refusal: Refusal::Compromised { fault },
            status,
            ..
        }) => {
            assert_eq!(status.fence(), FenceProbe::Missing);
            assert_eq!(status.health(), Health::Compromised);
            assert!(fault.contains("no fence file"), "{fault}");
        }
        other => {
            panic!("a missing fence under an active run must refuse as Compromised, got {other:?}")
        }
    }
    drop(writer);
}

#[test]
fn require_current_refuses_a_recreated_fence_as_compromised() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let writer = Writer::following(&db, CURSOR);

    std::fs::remove_file(scope.lock_path()).unwrap();
    std::fs::write(scope.lock_path(), b"").unwrap();

    let refused = reader.require_current_at(&scope, observation(CURSOR), NOW_MS, |_session| Ok(()));
    match &refused {
        Err(ReadError::Refused {
            refusal: Refusal::Compromised { fault },
            status,
            ..
        }) => {
            assert!(
                matches!(status.fence(), FenceProbe::Free(_)),
                "the recreated file is a new inode nobody holds"
            );
            assert_eq!(status.health(), Health::Compromised);
            assert!(fault.contains("identity"), "{fault}");
        }
        other => {
            panic!("a replaced fence under an active run must refuse as Compromised, got {other:?}")
        }
    }
    drop(writer);
}

#[test]
fn require_current_refuses_a_heartbeat_past_its_grace_as_stale() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let mut writer = Writer::following(&db, CURSOR);
    let stale_heartbeat = NOW_MS - HEARTBEAT_STALE_MS - 1;
    writer.record(Lifecycle::Following, CURSOR, stale_heartbeat);

    let refused = reader.require_current_at(&scope, observation(CURSOR), NOW_MS, |_session| Ok(()));
    match &refused {
        Err(ReadError::Refused {
            refusal:
                Refusal::Stale {
                    cause: StaleCause::HeartbeatOld { heartbeat_age_ms },
                },
            status,
            ..
        }) => {
            assert_eq!(*heartbeat_age_ms, HEARTBEAT_STALE_MS + 1);
            assert!(
                matches!(status.fence(), FenceProbe::Held(_)),
                "a held fence with an old heartbeat is stale, never a takeover"
            );
            assert_eq!(status.health(), Health::Stale);
            assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
        }
        other => panic!("an old heartbeat under a held fence must refuse as Stale, got {other:?}"),
    }
}

#[test]
fn the_status_record_is_snapshot_stable_while_the_fence_probe_is_live() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let writer = Writer::following(&db, CURSOR);

    let (first, second) = reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            let first = session.sync()?;
            drop(writer);
            let second = session.sync()?;
            Ok((first, second))
        })
        .unwrap();

    assert_eq!(
        first.record(),
        second.record(),
        "the registry row is one snapshot for the session"
    );
    assert_eq!(first.health(), Health::Live);
    assert_eq!(
        second.health(),
        Health::Stale,
        "the fence probe is a live lock, not part of the snapshot"
    );
    assert_eq!(
        second.refusal(),
        Some(Refusal::Stale {
            cause: StaleCause::FenceFree
        })
    );
}

#[test]
fn require_current_refuses_evidence_older_than_the_thirty_second_bound() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let _writer = Writer::following(&db, CURSOR);

    let at_bound = Observation::at(NOW_MS - OBSERVATION_MAX_AGE_MS, CURSOR);
    let age = reader
        .require_current_at(&scope, at_bound, NOW_MS, |session| {
            Ok(session.current_status().observation_age_ms())
        })
        .unwrap();
    assert_eq!(age, OBSERVATION_MAX_AGE_MS, "the bound itself is admitted");

    let past_bound = Observation::at(NOW_MS - OBSERVATION_MAX_AGE_MS - 1, CURSOR);
    let mut ran = false;
    let refused = reader.require_current_at(&scope, past_bound, NOW_MS, |_session| {
        ran = true;
        Ok(())
    });
    match &refused {
        Err(ReadError::ObservationStale {
            age_ms,
            bound_ms,
            status,
            ..
        }) => {
            assert_eq!(*age_ms, OBSERVATION_MAX_AGE_MS + 1);
            assert_eq!(*bound_ms, OBSERVATION_MAX_AGE_MS);
            assert_eq!(
                status.lifecycle(),
                Some(Lifecycle::Following),
                "the refusal carries the status this transaction read before judging the evidence"
            );
            assert_eq!(status.health(), Health::Live);
            assert!(status.record().is_some());
        }
        other => panic!("evidence past the bound must refuse as ObservationStale, got {other:?}"),
    }
    assert!(!ran, "stale evidence is refused before the closure runs");
}

#[test]
fn observe_reports_a_stale_observation_age_instead_of_refusing() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let _writer = Writer::following(&db, CURSOR);

    let stale = Observation::at(NOW_MS - 45_000, CURSOR);
    let (age, status) = reader
        .observe_at(&scope, stale, NOW_MS, |session| {
            assert_eq!(session.observation(), stale);
            assert_eq!(session.observation_age_ms(), 45_000);
            Ok((session.observation_age_ms(), session.sync()?))
        })
        .unwrap();

    assert_eq!(
        age, 45_000,
        "Observe displays the age rather than hiding it"
    );
    assert_eq!(status.observation_age_ms(), 45_000);
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
    assert_eq!(status.health(), Health::Live);
}

#[test]
fn a_session_returns_its_closure_result_after_transaction_cleanup() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = reader(&db);
    let _writer = Writer::following(&db, CURSOR);

    let returned = reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            assert!(
                reader.try_lock().is_none(),
                "the session owns the connection for its whole lifetime"
            );
            assert_eq!(session.scope(), &scope);
            Ok(session.sync()?.lifecycle())
        })
        .unwrap();
    assert_eq!(returned, Some(Lifecycle::Following));
    assert!(
        reader.try_lock().is_some(),
        "the connection guard is released before the result returns"
    );
    assert!(
        reader.lock().is_autocommit(),
        "the read transaction is cleaned up before the result returns"
    );

    let failed: Result<(), ReadError> =
        reader.observe_at(&scope, observation(CURSOR), NOW_MS, |_session| {
            Err(ReadError::Db(DbError::MissingRow("probe".to_string())))
        });
    match failed {
        Err(ReadError::Db(DbError::MissingRow(what))) => assert_eq!(what, "probe"),
        other => panic!("the closure's error must propagate unchanged, got {other:?}"),
    }
    assert!(reader.lock().is_autocommit());
}

#[test]
fn evidence_carries_the_finalized_watermark_reserved_for_the_finalized_policy() {
    let observation = Observation::finalized_at(NOW_MS, CURSOR, 36);
    assert_eq!(observation.finalized(), Some(36));
    assert_eq!(observation.chain_head(), CURSOR);
    assert_eq!(observation.observed_at_ms(), NOW_MS);
    assert_eq!(Observation::at(NOW_MS, CURSOR).finalized(), None);
    assert_eq!(
        Observation::at(NOW_MS, CURSOR).age_ms(NOW_MS + 45_000),
        45_000
    );
}
