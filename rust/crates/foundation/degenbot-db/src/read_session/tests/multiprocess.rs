//! Cross-process fences: a live writer in another process is what a
//! `RequireCurrent` read must observe, and its death must turn the same scope
//! stale rather than authorize a takeover.

#![expect(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tempfile::TempDir;

use crate::connection::DegenbotDb;
use crate::read_session::{ReadError, Refusal};
use crate::sync::fence::{FenceProbe, ProjectionWriterGuard};
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::{Health, Lifecycle, Mode};
use crate::sync::registry::{RunRegistry, RunStart, StatusUpdate};

use super::{database, observation, scope, CURSOR, MARKET, NOW_MS};

const READY_TIMEOUT: Duration = Duration::from_secs(30);

fn spawn_writer(db: &Path, dir: &Path) -> Child {
    let ready = dir.join("writer.ready");
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "read_session::tests::multiprocess::live_writer_child",
            "--ignored",
            "--nocapture",
        ])
        .env("READ_SESSION_DB", db)
        .env("READ_SESSION_READY", &ready)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + READY_TIMEOUT;
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "the writer process never armed its following run"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

#[test]
fn a_live_writer_in_another_process_admits_require_current() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = scope(&db);
    let reader = DegenbotDb::open(&db).map(|(db, _state)| db).unwrap();
    let mut child = spawn_writer(&db, dir.path());

    let status = reader
        .require_current_at(&scope, observation(CURSOR), NOW_MS, |session| {
            Ok(session.current_status().clone())
        })
        .unwrap();
    assert_eq!(status.lifecycle(), Some(Lifecycle::Following));
    assert_eq!(status.health(), Health::Live);
    assert!(
        matches!(status.fence(), FenceProbe::Held(_)),
        "another process holds the writer fence"
    );

    let repeated = reader
        .observe_at(&scope, observation(CURSOR), NOW_MS, |session| {
            session.sync()
        })
        .unwrap();
    assert_eq!(
        repeated, status,
        "the observe door sees the same coherent status"
    );

    child.kill().unwrap();
    child.wait().unwrap();

    let refused = reader.require_current_at(&scope, observation(CURSOR), NOW_MS, |_session| Ok(()));
    assert!(
        matches!(
            &refused,
            Err(ReadError::Refused {
                refusal: Refusal::Stale { .. },
                ..
            })
        ),
        "a dead writer's released fence is stale, not a takeover; got {refused:?}"
    );
}

#[test]
#[ignore = "child-process helper: holds a following run's writer fence until the parent kills it"]
fn live_writer_child() {
    let db = PathBuf::from(std::env::var("READ_SESSION_DB").unwrap());
    let ready = PathBuf::from(std::env::var("READ_SESSION_READY").unwrap());
    let scope = ProjectionId::aave_market(&db, MARKET).unwrap();
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&scope)).unwrap();
    let mut conn = Connection::open(&db).unwrap();
    let registry = RunRegistry::new(&db).unwrap();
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
    registry
        .record_status(
            &mut conn,
            &run,
            StatusUpdate {
                lifecycle: Some(Lifecycle::Following),
                cursor: Some(CURSOR),
                observed_head: Some(CURSOR),
                ..StatusUpdate::default()
            },
            NOW_MS,
        )
        .unwrap();
    std::fs::write(&ready, b"armed").unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}
