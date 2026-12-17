//! The runtime fence hierarchy (ADR-112 D9/D10) against real processes: shared
//! global participation, exclusive projection scopes, sorted all-or-nothing
//! multi-scope acquisition, the bounded retry, and lock-identity reconciliation.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use degenbot_db::maintenance::{MaintenanceGuard, ParticipantGuard};
use degenbot_db::sync::fence::{
    hold_shared, probe, FenceIdentity, FenceProbe, PreviewGuard, ProjectionWriterGuard,
};
use degenbot_db::sync::{ProjectionId, SyncError};
use degenbot_db::DbError;

const READY_TIMEOUT: Duration = Duration::from_secs(30);

fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    degenbot_db::create_new_database(&path).unwrap();
    path
}

fn market(db: &Path, market_id: i64) -> ProjectionId {
    ProjectionId::aave_market(db, market_id).unwrap()
}

fn spawn_holder(db: &Path, dir: &Path, markets: &str) -> Child {
    let ready = dir.join(format!("holder-{}.ready", markets.replace(',', "_")));
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sync_fences::fence_holder_child",
            "--ignored",
            "--nocapture",
        ])
        .env("SYNC_FENCE_DB", db)
        .env("SYNC_FENCE_READY", &ready)
        .env("SYNC_FENCE_MARKETS", markets)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + READY_TIMEOUT;
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "the holder process never armed its projection fence"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

fn kill(child: &mut Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn a_scope_another_process_holds_is_refused_by_projection_and_path() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut holder = spawn_holder(&db, dir.path(), "7");

    match ProjectionWriterGuard::acquire_with_retry(&db, &[market(&db, 7)], Duration::ZERO) {
        Err(SyncError::MarketHeld {
            projection,
            lock_path,
        }) => {
            assert_eq!(projection, "aave-market:7");
            assert!(
                lock_path.ends_with(".aave-market-7.lock"),
                "{lock_path} names the projection's own fence"
            );
        }
        other => panic!("a live holder must refuse the second writer, got {other:?}"),
    }

    kill(&mut holder);
}

#[test]
fn a_sigkilled_holder_releases_its_flock_and_keeps_the_file() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut holder = spawn_holder(&db, dir.path(), "7");
    let lock_path = market(&db, 7).lock_path();
    assert!(
        lock_path.exists(),
        "acquisition creates the absent fence file"
    );

    kill(&mut holder);

    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 7)]).unwrap();
    assert_eq!(guard.scopes().len(), 1);
    assert!(
        lock_path.exists(),
        "the kernel drops the flock with the process; the file survives it"
    );
}

#[test]
fn disjoint_scopes_are_held_concurrently_across_processes() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut holder = spawn_holder(&db, dir.path(), "7");

    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 8)]).unwrap();
    assert_eq!(guard.scopes().len(), 1);
    assert_eq!(guard.scopes()[0].projection.key(), "aave-market:8");
    assert!(
        holder.try_wait().unwrap().is_none(),
        "the other process keeps its own scope while this one holds a disjoint scope"
    );

    kill(&mut holder);
    drop(guard);
}

#[test]
fn a_blocked_multi_scope_acquisition_holds_nothing() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let mut holder = spawn_holder(&db, dir.path(), "3");

    let requested = [market(&db, 1), market(&db, 2), market(&db, 3)];
    let refused = ProjectionWriterGuard::acquire_with_retry(&db, &requested, Duration::ZERO);
    assert!(
        matches!(refused, Err(SyncError::MarketHeld { .. })),
        "a blocked scope refuses the whole run, got {refused:?}"
    );

    let partial = ProjectionWriterGuard::acquire_with_retry(
        &db,
        &[market(&db, 1), market(&db, 2)],
        Duration::ZERO,
    )
    .expect("the scopes acquired before the refusal are released again");
    assert_eq!(partial.scopes().len(), 2);
    for scope in partial.scopes() {
        assert!(
            scope.projection.lock_path().exists(),
            "a released scope keeps its fence file"
        );
    }

    kill(&mut holder);
}

#[test]
fn scopes_are_acquired_in_sorted_order_once_each() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let requested = [
        market(&db, 9),
        market(&db, 2),
        market(&db, 2),
        market(&db, 4),
    ];

    let guard = ProjectionWriterGuard::acquire(&db, &requested).unwrap();
    let keys: Vec<String> = guard
        .scopes()
        .iter()
        .map(|scope| scope.projection.key())
        .collect();
    assert_eq!(keys, ["aave-market:2", "aave-market:4", "aave-market:9"]);

    for scope in guard.scopes() {
        assert_eq!(
            FenceIdentity::stat(&scope.projection.lock_path()).unwrap(),
            Some(scope.fence),
            "each scope records the device+inode of the file it holds"
        );
    }
}

#[test]
fn a_short_hold_is_waited_out_within_the_bounded_retry() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = market(&db, 5);
    let path = scope.lock_path();
    let (armed, ready) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let held = hold_shared(&path).unwrap().unwrap();
        armed.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        drop(held);
    });
    ready.recv().unwrap();

    let started = Instant::now();
    let guard = ProjectionWriterGuard::acquire(&db, &[scope]).unwrap();
    let waited = started.elapsed();
    holder.join().unwrap();

    assert!(
        waited >= Duration::from_millis(40),
        "the writer retried a held fence instead of refusing at once: {waited:?}"
    );
    assert_eq!(guard.scopes().len(), 1);
}

#[test]
fn a_hold_past_the_bound_is_refused_as_market_held() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = market(&db, 5);
    let path = scope.lock_path();
    let (armed, ready) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let held = hold_shared(&path).unwrap().unwrap();
        armed.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        drop(held);
    });
    ready.recv().unwrap();

    let started = Instant::now();
    let refused = ProjectionWriterGuard::acquire(&db, &[scope]);
    let waited = started.elapsed();
    holder.join().unwrap();

    assert!(
        matches!(refused, Err(SyncError::MarketHeld { .. })),
        "got {refused:?}"
    );
    assert!(
        waited >= Duration::from_millis(200) && waited < Duration::from_millis(600),
        "the refusal waits out the bounded retry only: {waited:?}"
    );
}

#[test]
fn the_probe_neither_creates_nor_writes_the_fence_file() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let absent = dir.path().join("absent.lock");
    assert_eq!(probe(&absent).unwrap(), FenceProbe::Missing);
    assert!(!absent.exists(), "a probe never creates the fence file");

    let scope = market(&db, 1);
    drop(ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&scope)).unwrap());
    let path = scope.lock_path();
    let bytes = fs::read(&path).unwrap();
    let identity = FenceIdentity::stat(&path).unwrap();

    assert!(
        matches!(probe(&path).unwrap(), FenceProbe::Free(present) if Some(present) == identity),
        "a present free fence probes as free"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes, "the probe writes nothing");
    assert_eq!(FenceIdentity::stat(&path).unwrap(), identity);
}

#[test]
fn a_missing_active_fence_is_detected_not_silently_recreated() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let guard = ProjectionWriterGuard::acquire(&db, &[market(&db, 1)]).unwrap();
    let recorded = guard.scopes()[0].fence;
    let path = guard.scopes()[0].projection.lock_path();

    fs::remove_file(&path).unwrap();
    assert_eq!(probe(&path).unwrap(), FenceProbe::Missing);

    let recreated = FenceIdentity::capture(&path).unwrap();
    assert_ne!(
        recreated, recorded,
        "a re-created fence is a different inode than the recorded one"
    );
    assert_eq!(probe(&path).unwrap(), FenceProbe::Free(recreated));
    assert!(
        matches!(probe(&path).unwrap(), FenceProbe::Free(_)),
        "the surviving holder owns the deleted inode, so the recreated path is a second owner"
    );
}

#[test]
fn maintenance_and_participants_exclude_each_other() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());

    let one = ParticipantGuard::acquire(&db).unwrap();
    let two = ParticipantGuard::acquire(&db).unwrap();
    assert!(
        matches!(
            MaintenanceGuard::acquire(&db),
            Err(DbError::MaintenanceHeld { .. })
        ),
        "maintenance refuses while any participant is active"
    );
    drop((one, two));

    let maintenance = MaintenanceGuard::acquire(&db).unwrap();
    assert!(
        matches!(
            ParticipantGuard::acquire(&db),
            Err(DbError::MaintenanceHeld { .. })
        ),
        "a participant refuses while maintenance is exclusive"
    );
    assert!(
        matches!(
            ProjectionWriterGuard::acquire_with_retry(&db, &[market(&db, 1)], Duration::ZERO),
            Err(SyncError::Db(DbError::MaintenanceHeld { .. }))
        ),
        "a projection writer holds shared global participation first"
    );
    drop(maintenance);

    drop(ParticipantGuard::acquire(&db).unwrap());
}

#[test]
fn metadata_participation_takes_no_projection_fence() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let scope = market(&db, 1);
    let guard = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&scope)).unwrap();

    let participant = ParticipantGuard::acquire(&db).unwrap();
    assert!(
        matches!(probe(&scope.lock_path()).unwrap(), FenceProbe::Held(_)),
        "metadata participation holds no projection fence and observes the writer's"
    );
    drop(participant);
    drop(guard);
}

#[test]
#[ignore = "child-process helper: holds projection fences until the parent kills it"]
fn fence_holder_child() {
    let db = PathBuf::from(std::env::var("SYNC_FENCE_DB").unwrap());
    let ready = PathBuf::from(std::env::var("SYNC_FENCE_READY").unwrap());
    let markets = std::env::var("SYNC_FENCE_MARKETS").unwrap();
    let scopes: Vec<ProjectionId> = markets
        .split(',')
        .map(|id| ProjectionId::aave_market(&db, id.parse().unwrap()).unwrap())
        .collect();
    let _guard = ProjectionWriterGuard::acquire(&db, &scopes).unwrap();
    fs::write(&ready, b"armed").unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_preview_guard_excludes_a_writer_and_takes_the_sorted_scopes() {
    let dir = TempDir::new().unwrap();
    let db = database(dir.path());
    let requested = [market(&db, 3), market(&db, 1)];

    let preview = PreviewGuard::acquire(&db, &requested).unwrap();
    let keys: Vec<String> = preview
        .scopes()
        .iter()
        .map(|scope| scope.projection.key())
        .collect();
    assert_eq!(keys, ["aave-market:1", "aave-market:3"]);
    assert!(
        matches!(
            ProjectionWriterGuard::acquire_with_retry(&db, &[market(&db, 3)], Duration::ZERO),
            Err(SyncError::MarketHeld { .. })
        ),
        "a preview diagnostic scope excludes the writer of the same scope"
    );
    assert!(
        matches!(
            MaintenanceGuard::acquire(&db),
            Err(DbError::MaintenanceHeld { .. })
        ),
        "a preview hold participates in the global fence"
    );

    let disjoint =
        ProjectionWriterGuard::acquire_with_retry(&db, &[market(&db, 2)], Duration::ZERO)
            .expect("a disjoint scope stays available");
    drop(disjoint);
    drop(preview);

    drop(ProjectionWriterGuard::acquire(&db, &[market(&db, 3)]).unwrap());
}
