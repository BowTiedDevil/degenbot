//! Standalone-Rust consumer shape (ADR-112 D7 activation): a `cargo add
//! degenbot` consumer reaches the Aave current-state admission seam through
//! the umbrella's strategy path, and the seam's typed refusals behave the same
//! there as in the strategy crate.

#![expect(clippy::unwrap_used)]

use std::future::Ready;
use std::sync::Arc;

use degenbot::strategy::aave_state::{
    AaveStateDependency, AaveStateGate, HealthLossReason, PinnedAaveState,
};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts, ObservationProvider,
};
use degenbot_db::{
    create_new_database, DegenbotDb, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard,
    RunRegistry, RunStart, StatusUpdate,
};

const CURSOR: i64 = 500;
const CHAIN_HEAD: i64 = 501;
const MARKET: i64 = 9;

struct FixedChain {
    facts: ObservationFacts,
}

impl ObservationProvider for FixedChain {
    type Observe<'a> = Ready<Result<ObservationFacts, ObservationError>>;
    type Finalize<'a> = Ready<Result<FinalityFacts, ObservationError>>;

    fn observe(&self) -> Self::Observe<'_> {
        std::future::ready(Ok(self.facts))
    }

    fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
        std::future::ready(Err(ObservationError::Provider {
            fault: "the fixed chain resolves no cursor hash".to_string(),
        }))
    }
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn observation(head: i64) -> Observation {
    degenbot::runtime::get_runtime()
        .block_on(Observation::acquire(&FixedChain {
            facts: ObservationFacts {
                observed_at_ms: now_ms(),
                chain_head: head,
                finalized: None,
            },
        }))
        .unwrap()
}

fn database(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("degenbot.db");
    create_new_database(&path).unwrap();
    path
}

fn gate(path: &std::path::Path) -> AaveStateGate {
    let scope = ProjectionId::aave_market(path, MARKET).unwrap();
    let dependency = AaveStateDependency::new([scope]).unwrap();
    AaveStateGate::new(
        Arc::new(DegenbotDb::open(path).map(|(db, _state)| db).unwrap()),
        dependency,
    )
}

/// The continuous updater: one fenced following run over the market scope.
fn writer(path: &std::path::Path) -> (FixtureDb, ProjectionWriterGuard, Started) {
    let scope = ProjectionId::aave_market(path, MARKET).unwrap();
    let guard = ProjectionWriterGuard::acquire(path, std::slice::from_ref(&scope)).unwrap();
    let (fixture, _state) = FixtureDb::open_for_writes(path).unwrap();
    let registry = RunRegistry::new(path).unwrap();
    let run = {
        let mut conn = fixture.lock();
        registry
            .start(
                &mut conn,
                &guard,
                RunStart {
                    mode: Mode::Continuous,
                    target_spec: None,
                    family: None,
                    pending_action_resolved: false,
                    now_ms: now_ms(),
                },
            )
            .unwrap()
    };
    {
        let mut conn = fixture.lock();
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
                now_ms(),
            )
            .unwrap();
    }
    (fixture, guard, Started { registry, run })
}

struct Started {
    registry: RunRegistry,
    run: degenbot_db::StartedRun,
}

#[test]
fn the_umbrella_path_admits_and_pins_like_the_strategy_crate() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let (_fixture, _guard, _run) = writer(&path);

    let pin: PinnedAaveState = gate(&path).startup(observation(CHAIN_HEAD)).unwrap();
    assert_eq!(pin.anchor().chain_head(), CHAIN_HEAD);
    assert_eq!(
        pin.scopes().len(),
        1,
        "one declared market, one admitted snapshot"
    );
}

#[test]
fn the_umbrella_path_blocks_new_work_on_health_loss() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let (fixture, _guard, started) = writer(&path);
    let admitted = gate(&path);
    let _pin = admitted.startup(observation(CHAIN_HEAD)).unwrap();

    let mut conn = fixture.lock();
    started
        .registry
        .record_status(
            &mut conn,
            &started.run,
            StatusUpdate {
                lifecycle: Some(Lifecycle::Paused),
                ..StatusUpdate::default()
            },
            now_ms(),
        )
        .unwrap();
    drop(conn);

    let refusal = admitted
        .admit_new_work(observation(CHAIN_HEAD))
        .unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::Paused);
}
