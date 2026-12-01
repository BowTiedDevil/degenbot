//! The `RequireCurrent`-activated Aave position read (ADR-112 D7 activation):
//! a following, live market admits; every unhealthy updater state fails closed
//! with its own typed refusal; a `SIGKILL`ed writer's free fence refuses
//! immediately; and no refused read ever runs its closure.

#![expect(clippy::unwrap_used)]

use crate::connection::DegenbotDb;
use crate::read_session::{AavePositionReader, Health, ReadError, Refusal, StaleCause};
use crate::sync::fence::ProjectionWriterGuard;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::Lifecycle;

use super::{database, observation, reader, scope, Writer, CURSOR, MARKET, NOW_MS};

const CHAIN: i64 = 1;
const POOL: &str = "0x0000000000000000000000000000000000000B01";
const UNSERVED_POOL: &str = "0x0000000000000000000000000000000000000B03";

fn seed_market(path: &std::path::Path) {
    let (db, _state) = DegenbotDb::open_for_writes(path).unwrap();
    let conn = db.lock();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
             VALUES ({MARKET}, {CHAIN}, 'aave_v3_test', 1, {CURSOR}); \
         INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
             VALUES (1, {MARKET}, 'POOL', '{POOL}', 1);"
    ))
    .unwrap();
}

fn reader_with_market(
    dir: &tempfile::TempDir,
) -> (std::path::PathBuf, DegenbotDb, AavePositionReader) {
    let path = database(dir.path());
    seed_market(&path);
    let db = reader(&path);
    let position = AavePositionReader::new(std::sync::Arc::new(clone_handle(&path)));
    (path, db, position)
}

fn clone_handle(path: &std::path::Path) -> DegenbotDb {
    DegenbotDb::open(path).map(|(db, _state)| db).unwrap()
}

fn read_market_block(position: &AavePositionReader) -> Result<Option<i64>, ReadError> {
    position.read_current_at(CHAIN, POOL, observation(CURSOR), NOW_MS, |read| {
        Ok(read.market().and_then(|market| market.last_update_block))
    })
}

#[test]
fn a_current_position_read_admits_a_following_live_market() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let _writer = Writer::following(&path, CURSOR);

    let block = read_market_block(&position).unwrap();
    assert_eq!(
        block,
        Some(CURSOR),
        "the admitted read sees the market's pinned update block"
    );
}

#[test]
fn a_current_read_fails_closed_with_no_status() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_path, _db, position) = reader_with_market(&dir);

    let mut ran = false;
    let refused = position.read_current_at(CHAIN, POOL, observation(CURSOR), NOW_MS, |read| {
        ran = true;
        Ok(read.market().is_some())
    });
    assert!(
        matches!(
            &refused,
            Err(ReadError::Refused {
                refusal: Refusal::NoStatus,
                ..
            })
        ),
        "no run record refuses a current read, got {refused:?}"
    );
    assert!(!ran, "a refused current read never runs its closure");
}

#[test]
fn every_non_following_lifecycle_refuses_a_current_read_typed() {
    for lifecycle in [
        Lifecycle::CatchingUp,
        Lifecycle::Recovering,
        Lifecycle::Paused,
        Lifecycle::Stopping,
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let (path, _db, position) = reader_with_market(&dir);
        let mut writer = Writer::following(&path, CURSOR);
        writer.record(lifecycle, CURSOR, NOW_MS);

        let refused = read_market_block(&position);
        assert!(
            matches!(
                &refused,
                Err(ReadError::Refused {
                    refusal: Refusal::NotFollowing { lifecycle: got },
                    ..
                }) if *got == lifecycle
            ),
            "{lifecycle:?} must refuse typed, got {refused:?}"
        );
    }
}

#[test]
fn a_stopped_run_refuses_a_current_read_typed() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let mut writer = Writer::following(&path, CURSOR);
    writer.record(Lifecycle::Stopping, CURSOR, NOW_MS);
    writer.record(Lifecycle::Stopped, CURSOR, NOW_MS);

    let refused = read_market_block(&position);
    assert!(
        matches!(
            &refused,
            Err(ReadError::Refused {
                refusal: Refusal::NotFollowing {
                    lifecycle: Lifecycle::Stopped
                },
                ..
            })
        ),
        "a stopped run refuses typed, got {refused:?}"
    );
}

#[test]
fn a_sigkilled_writer_fails_a_current_read_immediately_on_the_free_fence() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let writer = Writer::following(&path, CURSOR);
    // The writer's process died: its fence file survives but its exclusive
    // hold is free, and the record still says a run is active.
    let super::Writer {
        _guard: guard,
        conn: _,
        registry: _,
        run: _,
    } = writer;
    drop(guard);

    let refused = read_market_block(&position);
    assert!(
        matches!(
            &refused,
            Err(ReadError::Refused {
                refusal: Refusal::Stale {
                    cause: StaleCause::FenceFree
                },
                ..
            })
        ),
        "a free fence under an active run is stale immediately, even inside the heartbeat          grace period, got {refused:?}"
    );
}

#[test]
fn a_missing_fence_under_an_active_run_is_compromised() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let writer = Writer::following(&path, CURSOR);
    let lock_path = scope(&path).lock_path();
    drop(writer);
    std::fs::remove_file(&lock_path).unwrap();

    let refused = read_market_block(&position);
    assert!(
        matches!(
            &refused,
            Err(ReadError::Refused {
                refusal: Refusal::Compromised { .. },
                ..
            })
        ),
        "a missing fence file under an active run is compromised, got {refused:?}"
    );
}

#[test]
fn a_lagging_cursor_refuses_a_current_read_typed() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let mut writer = Writer::following(&path, CURSOR);
    writer.record(Lifecycle::Following, CURSOR - 10, NOW_MS);

    let refused = read_market_block(&position);
    assert!(
        matches!(
            &refused,
            Err(ReadError::Refused {
                refusal: Refusal::NotLive {
                    health: Health::Lagging
                },
                ..
            })
        ),
        "a cursor more than the lag threshold behind the observed head is lagging, got          {refused:?}"
    );
}

#[test]
fn an_old_heartbeat_refuses_a_current_read_as_stale() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let mut writer = Writer::following(&path, CURSOR);
    writer.record(Lifecycle::Following, CURSOR, NOW_MS - 40_000);

    let refused = read_market_block(&position);
    assert!(
        matches!(
            &refused,
            Err(ReadError::Refused {
                refusal: Refusal::Stale {
                    cause: StaleCause::HeartbeatOld { .. }
                },
                ..
            })
        ),
        "a heartbeat past its grace period is stale, got {refused:?}"
    );
}

#[test]
fn stale_evidence_refuses_a_current_read() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let _writer = Writer::following(&path, CURSOR);

    let refused = position.read_current_at(
        CHAIN,
        POOL,
        super::Observation::at(NOW_MS - 40_000, CURSOR),
        NOW_MS,
        |read| Ok(read.market().is_some()),
    );
    assert!(
        matches!(&refused, Err(ReadError::ObservationStale { .. })),
        "evidence past the policy bound is refused with its status, got {refused:?}"
    );
}

#[test]
fn the_aave_aggregate_doors_read_under_a_current_session() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, db, _position) = reader_with_market(&dir);
    let _writer = Writer::following(&path, CURSOR);

    let snapshot = db
        .require_current_at(&scope(&path), observation(CURSOR), NOW_MS, |session| {
            session.aave_market_snapshot(None)
        })
        .unwrap();
    assert_eq!(
        snapshot.market_id(),
        MARKET,
        "the market aggregate reads under the admitted current session"
    );
}

#[test]
fn the_admitted_status_is_the_require_current_status() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, db, position) = reader_with_market(&dir);
    let _writer = Writer::following(&path, CURSOR);

    let admitted = position
        .read_current_at(CHAIN, POOL, observation(CURSOR), NOW_MS, |read| {
            Ok(read.current_status().cloned())
        })
        .unwrap();
    let session_status = db
        .require_current_at(&scope(&path), observation(CURSOR), NOW_MS, |session| {
            Ok(session.current_status().clone())
        })
        .unwrap();
    assert_eq!(
        admitted,
        Some(session_status),
        "the position read carries the status its own door admitted, which is the status a \
         require_current session reports for the same scope"
    );
}

#[test]
fn a_current_read_of_an_unserved_pool_answers_no_market_and_no_status() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, position) = reader_with_market(&dir);
    let _writer = Writer::following(&path, CURSOR);

    let (served, status) = position
        .read_current_at(CHAIN, UNSERVED_POOL, observation(CURSOR), NOW_MS, |read| {
            Ok((read.market().is_some(), read.current_status().cloned()))
        })
        .unwrap();
    assert!(!served, "no active market serves that pool");
    assert_eq!(
        status, None,
        "no market resolved, so no scope exists whose status could admit"
    );
}

#[test]
fn a_current_read_never_reaches_an_untracked_handle() {
    let (in_memory, _state) = DegenbotDb::open_in_memory().unwrap();
    let position = AavePositionReader::new(std::sync::Arc::new(in_memory));
    let refused = read_market_block(&position);
    assert!(
        matches!(&refused, Err(ReadError::UntrackedHandle)),
        "an in-memory handle has no run record or fence to admit against, got {refused:?}"
    );
}

#[test]
fn the_market_scope_identity_is_the_reader_database() {
    let dir = tempfile::TempDir::new().unwrap();
    let (path, _db, _position) = reader_with_market(&dir);
    let scope = ProjectionId::aave_market(&path, MARKET).unwrap();
    assert_eq!(scope.database(), path.as_path());
    let _ = ProjectionWriterGuard::acquire(&path, std::slice::from_ref(&scope)).unwrap();
}
