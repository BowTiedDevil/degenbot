//! The Aave current-state strategy admission seam (ADR-112 D7 activation):
//! startup fails closed typed without a healthy continuous updater, health
//! loss blocks NEW work at the seam while admitted work keeps its pin, a
//! `SIGKILL`ed writer's free fence refuses immediately, a restart admits again,
//! and a pool-only strategy carries no gate at all.

#![expect(clippy::unwrap_used)]

use std::future::Ready;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use degenbot_db::fixture::FixtureDb;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts, ObservationProvider,
};
use degenbot_db::{
    create_new_database, DegenbotDb, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard,
    RunRegistry, RunStart, StatusUpdate,
};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_strategy::aave_state::{
    compose_boot_gate, AaveBootRefusal, AaveDeclarationError, AaveStartupRefusal,
    AaveStateDependency, AaveStateGate, HealthLossReason, PinnedAaveState,
};
use degenbot_strategy::market_context::MarketContext;
use degenbot_strategy::strategy_kit::StrategyKit;
use degenbot_substrate::pool_ingress::VerifyLevel;

const CURSOR: i64 = 990;
const CHAIN_HEAD: i64 = 991;
const MARKET: i64 = 3;

/// A chain that always answers the same head facts: no RPC runs inside any
/// admission, so the seam is judged against exactly this evidence.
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
    let chain = FixedChain {
        facts: ObservationFacts {
            observed_at_ms: now_ms(),
            chain_head: head,
            finalized: None,
        },
    };
    degenbot_core::runtime::get_runtime()
        .block_on(Observation::acquire(&chain))
        .unwrap()
}

fn database(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    create_new_database(&path).unwrap();
    path
}

fn scope(path: &Path) -> ProjectionId {
    ProjectionId::aave_market(path, MARKET).unwrap()
}

fn reader(path: &Path) -> Arc<DegenbotDb> {
    Arc::new(DegenbotDb::open(path).map(|(db, _state)| db).unwrap())
}

/// The continuous updater the gate must observe: one fenced run per database,
/// recorded at the live clock so its heartbeat is fresh.
struct Writer {
    _guard: ProjectionWriterGuard,
    fixture: FixtureDb,
    registry: RunRegistry,
    run: degenbot_db::StartedRun,
}

impl Writer {
    /// The continuous run at `cursor`, still starting: no unit yet.
    fn run(path: &Path) -> Self {
        let scope = scope(path);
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
        Self {
            _guard: guard,
            fixture,
            registry,
            run,
        }
    }

    fn following(path: &Path, cursor: i64) -> Self {
        let mut writer = Self::run(path);
        writer.record(Lifecycle::Following, cursor);
        writer
    }

    fn record(&mut self, lifecycle: Lifecycle, cursor: i64) {
        let mut conn = self.fixture.lock();
        self.registry
            .record_status(
                &mut conn,
                &self.run,
                StatusUpdate {
                    lifecycle: Some(lifecycle),
                    cursor: Some(cursor),
                    observed_head: Some(cursor),
                    ..StatusUpdate::default()
                },
                now_ms(),
            )
            .unwrap();
    }
}

fn gate(path: &Path) -> AaveStateGate {
    let dependency = AaveStateDependency::new([scope(path)]).unwrap();
    AaveStateGate::new(reader(path), dependency)
}

/// The offline chain the boot judges against: one pinned head and no network.
fn offline(head: i64) -> AlloyProvider {
    use degenbot_rpc::offline::OfflineProvider;

    OfflineProvider::from_json_str(
        &serde_json::json!({
            "chain_id": 1u64,
            "block_number": head,
            "timestamp": 0u64,
            "calls": {},
            "code": {},
        })
        .to_string(),
    )
    .unwrap()
    .as_alloy_provider()
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    degenbot_core::runtime::get_runtime().block_on(future)
}

/// The refusal a declared boot must reach: the gate itself is not a `Debug`
/// value, so the refusal is the only half this table reads.
#[expect(
    clippy::panic,
    reason = "a boot that admits its declaration must fail the test"
)]
fn boot_refusal(
    declared: &[String],
    db: Option<&Arc<DegenbotDb>>,
    provider: &AlloyProvider,
) -> AaveBootRefusal {
    match block_on(compose_boot_gate(declared, db, provider)) {
        Ok(_) => panic!("the declared boot must refuse"),
        Err(refusal) => refusal,
    }
}

/// The boot refusal names the fact that refused, one typed category per fact:
/// the absent database, the untracked handle, the malformed entry, the
/// incoherent declaration, the failed observation, and the startup admission.
#[test]
fn the_boot_refusal_names_the_fact_that_refused() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let declared = vec![String::from("3")];
    let provider = offline(CHAIN_HEAD);

    let refused = boot_refusal(&declared, None, &provider);
    assert_eq!(refused, AaveBootRefusal::MissingDatabase);
    assert!(
        refused.to_string().contains("carries no database"),
        "the refusal is actionable: {refused}"
    );

    let (memory, _state) = DegenbotDb::open_in_memory().unwrap();
    let refused = boot_refusal(&declared, Some(&Arc::new(memory)), &provider);
    assert_eq!(refused, AaveBootRefusal::UntrackedDatabase);

    let db = reader(&path);
    let refused = boot_refusal(&[String::from("not-a-market")], Some(&db), &provider);
    assert_eq!(
        refused,
        AaveBootRefusal::MalformedDeclaration {
            entry: String::from("not-a-market")
        }
    );

    let repeated = vec![String::from("3"), String::from("3")];
    let refused = boot_refusal(&repeated, Some(&db), &provider);
    assert!(
        matches!(
            refused,
            AaveBootRefusal::Declaration(AaveDeclarationError::Duplicate { .. })
        ),
        "a scope declared twice is the declaration's own refusal: {refused:?}"
    );

    let unreachable = block_on(AlloyProvider::new("http://offline.invalid:8545", 0)).unwrap();
    let refused = boot_refusal(&declared, Some(&db), &unreachable);
    assert!(
        matches!(
            refused,
            AaveBootRefusal::Observation(
                degenbot_db::read_session::ObservationError::Provider { .. }
            )
        ),
        "an unattachable endpoint is the observation category: {refused:?}"
    );

    let refused = boot_refusal(&declared, Some(&db), &provider);
    assert!(
        matches!(refused, AaveBootRefusal::Startup(AaveStartupRefusal { .. })),
        "no run record is the startup admission's refusal: {refused:?}"
    );
    assert!(
        refused.to_string().contains("cannot start"),
        "the startup refusal keeps its actionable text: {refused}"
    );
}

#[test]
fn startup_admits_a_following_live_market_and_pins_its_anchor() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let _writer = Writer::following(&path, CURSOR);

    let pin = gate(&path).startup(observation(CHAIN_HEAD)).unwrap();
    assert_eq!(
        pin.anchor().chain_head(),
        CHAIN_HEAD,
        "the pin carries the admission's chain anchor"
    );
    let pinned = pin.scope(&scope(&path)).unwrap();
    assert_eq!(pinned.status().lifecycle(), Some(Lifecycle::Following));
    assert_eq!(pinned.snapshot_block(), Some(CURSOR));
}

#[test]
fn startup_fails_closed_typed_when_no_continuous_updater_exists() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());

    let refused = gate(&path).startup(observation(CHAIN_HEAD));
    let refusal = refused.unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::NoStatus);
    assert_eq!(refusal.scope, scope(&path));
    assert!(!refusal.remedy().is_empty(), "the refusal is actionable");
    assert!(
        refusal.to_string().contains("cannot start"),
        "the rendered refusal names the startup failure: {refusal}"
    );
}

#[test]
fn startup_refuses_each_unhealthy_updater_state_with_a_bounded_reason() {
    let cases: &[(Lifecycle, HealthLossReason)] = &[
        (Lifecycle::Starting, HealthLossReason::Starting),
        (Lifecycle::CatchingUp, HealthLossReason::CatchingUp),
        (Lifecycle::Recovering, HealthLossReason::Recovering),
        (Lifecycle::Paused, HealthLossReason::Paused),
        (Lifecycle::Stopping, HealthLossReason::Stopping),
    ];
    for (lifecycle, reason) in cases {
        let dir = tempfile::TempDir::new().unwrap();
        let path = database(dir.path());
        let _writer = if *lifecycle == Lifecycle::Starting {
            Writer::run(&path)
        } else {
            let mut writer = Writer::following(&path, CURSOR);
            writer.record(*lifecycle, CURSOR);
            writer
        };

        let refusal = gate(&path).startup(observation(CHAIN_HEAD)).unwrap_err();
        assert_eq!(refusal.reason, *reason, "{lifecycle:?} maps to its label");
        assert!(
            HealthLossReason::ALL.contains(&refusal.reason),
            "the reason label is in the closed set"
        );
    }
}

#[test]
fn a_stopped_run_refuses_startup_until_a_new_run_follows() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let mut writer = Writer::following(&path, CURSOR);
    writer.record(Lifecycle::Stopping, CURSOR);
    writer.record(Lifecycle::Stopped, CURSOR);

    let refusal = gate(&path).startup(observation(CHAIN_HEAD)).unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::Stopped);

    // Restart/recovery transition: a fresh run reaches following again and
    // startup admits it.
    drop(writer);
    let _restart = Writer::following(&path, CURSOR + 5);
    let pin = gate(&path).startup(observation(CHAIN_HEAD + 5)).unwrap();
    assert_eq!(
        pin.scope(&scope(&path)).unwrap().snapshot_block(),
        Some(CURSOR + 5),
        "the restarted run's snapshot is what admits"
    );
}

#[test]
fn a_sigkilled_writer_fails_startup_immediately_on_the_free_fence() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let writer = Writer::following(&path, CURSOR);
    // The writer process died: its fence file survives, its exclusive hold is
    // free, and its record still claims a run.
    let Writer {
        _guard: guard,
        fixture: _,
        registry: _,
        run: _,
    } = writer;
    drop(guard);

    let refusal = gate(&path).startup(observation(CHAIN_HEAD)).unwrap_err();
    assert_eq!(
        refusal.reason,
        HealthLossReason::Stale,
        "the free fence is stale immediately, inside any heartbeat grace"
    );
}

#[test]
fn a_lagging_market_refuses_startup_typed() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let mut writer = Writer::following(&path, CURSOR);
    writer.record(Lifecycle::Following, CURSOR - 50);

    let refusal = gate(&path).startup(observation(CHAIN_HEAD)).unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::Lagging);
}

#[test]
fn a_missing_fence_under_an_active_run_refuses_startup_as_compromised() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let writer = Writer::following(&path, CURSOR);
    let lock_path = scope(&path).lock_path();
    drop(writer);
    std::fs::remove_file(&lock_path).unwrap();

    let refusal = gate(&path).startup(observation(CHAIN_HEAD)).unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::Compromised);
}

#[test]
fn health_loss_between_admission_and_new_work_blocks_only_new_work() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let mut writer = Writer::following(&path, CURSOR);
    let admitted_gate = gate(&path);

    let pin: PinnedAaveState = admitted_gate.startup(observation(CHAIN_HEAD)).unwrap();
    let before = pin.clone();

    // Health is lost after startup: the updater pauses.
    writer.record(Lifecycle::Paused, CURSOR);

    let refusal = admitted_gate
        .admit_new_work(observation(CHAIN_HEAD))
        .unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::Paused);
    assert!(
        refusal
            .to_string()
            .contains("new Aave-dependent work is blocked"),
        "the rendered refusal names the work block: {refusal}"
    );

    // The work already admitted finishes against its own pin: the facts it
    // pinned are unchanged, and nothing on the pin re-reads current state.
    assert_eq!(
        pin, before,
        "the in-flight pin is the admission's snapshot, never a refreshed read"
    );
    assert_eq!(
        pin.anchor().chain_head(),
        CHAIN_HEAD,
        "the in-flight work keeps the anchor it was admitted at"
    );
}

#[test]
fn a_sigkilled_writer_blocks_new_work_immediately_after_admission() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let writer = Writer::following(&path, CURSOR);
    let admitted_gate = gate(&path);
    let _pin = admitted_gate.startup(observation(CHAIN_HEAD)).unwrap();

    let Writer {
        _guard: guard,
        fixture: _,
        registry: _,
        run: _,
    } = writer;
    drop(guard);

    let refusal = admitted_gate
        .admit_new_work(observation(CHAIN_HEAD))
        .unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::Stale);
}

#[test]
fn stale_evidence_blocks_new_work_typed() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    let _writer = Writer::following(&path, CURSOR);
    let stale = degenbot_core::runtime::get_runtime()
        .block_on(Observation::acquire(&FixedChain {
            facts: ObservationFacts {
                observed_at_ms: now_ms() - 40_000,
                chain_head: CHAIN_HEAD,
                finalized: None,
            },
        }))
        .unwrap();

    let refusal = gate(&path).admit_new_work(stale).unwrap_err();
    assert_eq!(refusal.reason, HealthLossReason::ObservationStale);
}

#[test]
fn a_pool_only_strategy_carries_no_gate() {
    let kit = StrategyKit::resolve(None, None, None, None, VerifyLevel::default(), None);
    let context = MarketContext::new(1, None, kit, 8, 4);
    assert!(
        context.aave_gate().is_none(),
        "a pool-only strategy imposes no updater requirement at all"
    );

    let declared = MarketContext::new(
        1,
        None,
        StrategyKit::resolve(None, None, None, None, VerifyLevel::default(), None),
        8,
        4,
    )
    .with_aave_gate(None);
    assert!(declared.aave_gate().is_none());
}

#[test]
fn a_declaration_names_at_least_one_market_once() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = database(dir.path());
    assert!(matches!(
        AaveStateDependency::new([]),
        Err(AaveDeclarationError::Empty)
    ));
    assert!(matches!(
        AaveStateDependency::new([scope(&path), scope(&path)]),
        Err(AaveDeclarationError::Duplicate { .. })
    ));
}

/// The closed metric value set is every label the telemetry can emit: a reason
/// missing from `ALL` would be invisible to a dashboard built from it.
#[test]
fn the_closed_label_set_lists_every_reason() {
    let every = [
        HealthLossReason::NoStatus,
        HealthLossReason::Starting,
        HealthLossReason::CatchingUp,
        HealthLossReason::Recovering,
        HealthLossReason::Paused,
        HealthLossReason::Stopping,
        HealthLossReason::Stopped,
        HealthLossReason::Failed,
        HealthLossReason::Stale,
        HealthLossReason::Lagging,
        HealthLossReason::Compromised,
        HealthLossReason::ObservationStale,
        HealthLossReason::ReadFailure,
    ];
    assert_eq!(
        HealthLossReason::ALL,
        every.as_slice(),
        "ALL is every reason, in declaration order"
    );
}

#[test]
fn the_health_loss_labels_are_a_closed_bounded_set() {
    let mut labels: Vec<&str> = HealthLossReason::ALL.iter().map(|r| r.as_str()).collect();
    labels.sort_unstable();
    let unique = labels.len();
    labels.dedup();
    assert_eq!(unique, labels.len(), "no two reasons share a label");
    for reason in HealthLossReason::ALL {
        assert!(!reason.remedy().is_empty(), "{reason:?} is actionable");
    }
}
