#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Acceptance for the continuous sync runner (ADR-111 D8): the bounded
//! observation rounds, the typed seam classes, the discontinuity's fresh
//! observation and recovery, and the one terminal disposition every ending
//! leaves behind.
//!
//! Every case drives the REAL runner over a real file-backed database and a real
//! provider over a scripted transport: only the node's answers — and the facts
//! the observation seam reports — are scripted, one acquisition per pass.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alloy::primitives::B256;
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::{
    CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts, ObservationProvider,
};
use degenbot_db::sync::{
    EvidenceLimits, Lifecycle, ProjectionId, ProjectionWriterGuard, RunRecord, RunRegistry,
    StartingWriter, StopReason, TerminalDisposition,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;

use super::{hash_at, registered, rendered, run_request, Fixture, BASE, MARKET_ID};
use crate::updater::test_chain::{replacement_hash, ScriptedChain, TagAnswer};
use crate::updater::{
    AaveChunkProgress, CheckpointCadence, ContinuousSyncError, ContinuousSyncReport,
    ContinuousSyncRunner, ContinuousSyncSpec, ContinuousTransition, ObservationSource, PollPolicy,
    ProgressSink, VerifyPolicy,
};

/// The parent one scripted discontinuity names instead of the branch's block.
const FOREIGN_PARENT: B256 = B256::new([0x77; 32]);

/// The acquisition one scripted step reports.
enum Acquire {
    /// Take the chain's current head tags through the production adapter.
    Live,
    /// Mint evidence from these raw facts through the production seam.
    Facts { head: i64, finalized: Option<u64> },
    /// The seam refuses with a provider-class failure.
    Fault,
    /// The seam refuses a fact structurally: one of the finalize-only variants
    /// no retry can repair.
    Refuse(FactRefusal),
}

/// The structural fact refusal one scripted pass reports.
#[derive(Clone, Copy)]
enum FactRefusal {
    CursorHeightMismatch,
    MissingFinalized,
    MissingCanonicalHash,
    InvalidFact,
}

impl FactRefusal {
    fn error(self) -> ObservationError {
        match self {
            Self::CursorHeightMismatch => ObservationError::CursorHeightMismatch {
                peeked: 1,
                reported: 2,
            },
            Self::MissingFinalized => ObservationError::MissingFinalized,
            Self::MissingCanonicalHash => ObservationError::MissingCanonicalHash,
            Self::InvalidFact => ObservationError::InvalidFact {
                field: "chain_head",
                value: String::from("-1"),
            },
        }
    }
}

/// The chain mutation one scripted pass applies before its acquisition.
type ChainRescript = Box<dyn Fn(&ScriptedChain) + Send + Sync>;

/// One scripted pass: the chain rescript it applies, and the acquisition it
/// reports.
struct Step {
    rescript: Option<ChainRescript>,
    acquire: Acquire,
}

impl Step {
    fn live() -> Self {
        Self {
            rescript: None,
            acquire: Acquire::Live,
        }
    }

    fn fault() -> Self {
        Self {
            rescript: None,
            acquire: Acquire::Fault,
        }
    }

    fn refuse(refusal: FactRefusal) -> Self {
        Self {
            rescript: None,
            acquire: Acquire::Refuse(refusal),
        }
    }

    fn rescript(rescript: ChainRescript, acquire: Acquire) -> Self {
        Self {
            rescript: Some(rescript),
            acquire,
        }
    }
}

/// The scripted observation seam: [`Observation::acquire`] per pass over the facts
/// and refusals the test schedules, recording the run's persisted lifecycle at
/// every acquisition.
struct ScriptedObservation {
    chain: ScriptedChain,
    provider: AlloyProvider,
    path: PathBuf,
    steps: Mutex<VecDeque<Step>>,
    taken: AtomicUsize,
    lifecycles: Mutex<Vec<Lifecycle>>,
}

impl ScriptedObservation {
    fn new(fixture: &Fixture, steps: Vec<Step>) -> Self {
        Self {
            chain: fixture.chain.clone(),
            provider: fixture.provider.clone(),
            path: fixture.path.clone(),
            steps: Mutex::new(steps.into()),
            taken: AtomicUsize::new(0),
            lifecycles: Mutex::new(Vec::new()),
        }
    }

    fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }

    fn lifecycles(&self) -> Vec<Lifecycle> {
        self.lifecycles.lock().unwrap().clone()
    }

    fn record_lifecycle(&self) {
        let connection = rusqlite::Connection::open(&self.path).unwrap();
        let record: Option<RunRecord> = RunRegistry::new(&self.path)
            .unwrap()
            .load(
                &connection,
                &ProjectionId::aave_market(&self.path, MARKET_ID).unwrap(),
            )
            .unwrap();
        if let Some(record) = record {
            self.lifecycles.lock().unwrap().push(record.lifecycle);
        }
    }

    async fn live(&self) -> Result<Observation, ObservationError> {
        Observation::acquire(&AlloyObservationProvider::new(self.provider.clone())).await
    }
}

impl ObservationSource for ScriptedObservation {
    fn acquire(&self) -> Pin<Box<dyn Future<Output = Result<Observation, ObservationError>> + '_>> {
        self.record_lifecycle();
        self.taken.fetch_add(1, Ordering::SeqCst);
        let step = self.steps.lock().unwrap().pop_front();
        Box::pin(async move {
            let Some(step) = step else {
                panic!("the observation script ran out");
            };
            if let Some(rescript) = &step.rescript {
                rescript(&self.chain);
            }
            match step.acquire {
                Acquire::Fault => Err(ObservationError::Provider {
                    fault: "scripted observation transport fault".to_string(),
                }),
                Acquire::Refuse(refusal) => Err(refusal.error()),
                Acquire::Facts { head, finalized } => {
                    Observation::acquire(&FactsSource(ObservationFacts {
                        observed_at_ms: 1_000,
                        chain_head: head,
                        finalized,
                    }))
                    .await
                }
                Acquire::Live => self.live().await,
            }
        })
    }
}

/// The raw-facts provider the scripted facts mint through: the same
/// [`Observation::acquire`] seam the production adapter feeds.
struct FactsSource(ObservationFacts);

impl ObservationProvider for FactsSource {
    type Observe<'a>
        = std::future::Ready<Result<ObservationFacts, ObservationError>>
    where
        Self: 'a;

    type Finalize<'a>
        = std::future::Ready<Result<FinalityFacts, ObservationError>>
    where
        Self: 'a;

    fn observe(&self) -> Self::Observe<'_> {
        std::future::ready(Ok(self.0))
    }

    fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
        std::future::ready(Err(ObservationError::MissingFinalized))
    }
}

/// The sink the runner reports chunk progress and committed transitions to.
#[derive(Default)]
struct Recorder {
    transitions: Mutex<Vec<ContinuousTransition>>,
}

impl Recorder {
    fn transitions(&self) -> Vec<ContinuousTransition> {
        self.transitions.lock().unwrap().clone()
    }
}

impl ProgressSink for Recorder {
    fn report_chunk(&self, _progress: &AaveChunkProgress) {}

    fn report_transition(&self, transition: &ContinuousTransition) {
        self.transitions.lock().unwrap().push(*transition);
    }
}

/// The runner spec over a compressed poll policy: paused rounds cost
/// milliseconds, never the production delay.
fn spec(
    fixture: &Fixture,
    observe: Arc<ScriptedObservation>,
    cancel: &Arc<AtomicBool>,
    recorder: &Arc<Recorder>,
    retry_delay: Duration,
) -> ContinuousSyncSpec {
    ContinuousSyncSpec {
        observe,
        provider: fixture.provider.clone(),
        cancel: Arc::clone(cancel),
        poll: PollPolicy {
            idle_poll: Duration::from_millis(2),
            idle_slice: Duration::from_millis(1),
            retry_delay,
        },
        chunk_size: 2,
        max_block_range: 10_000,
        max_chunks: None,
        cadence: CheckpointCadence::every(32).unwrap(),
        limits: EvidenceLimits::DEFAULT,
        verify: VerifyPolicy::default(),
        progress: recorder.clone(),
        now_ms: 1_000,
    }
}

/// The acquired market run the runner takes over.
fn starting_writer<'a>(handle: &'a AaveUpdaterDb<'a>, fixture: &Fixture) -> StartingWriter<'a> {
    let registry = RunRegistry::new(&fixture.path).unwrap();
    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    let guard = ProjectionWriterGuard::acquire(&fixture.path, &[projection]).unwrap();
    StartingWriter::acquire(handle, &registry, guard, &run_request()).unwrap()
}

/// Drive the real runner to one terminal outcome.
fn run(
    fixture: &Fixture,
    spec: ContinuousSyncSpec,
) -> Result<ContinuousSyncReport, ContinuousSyncError> {
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let starting = starting_writer(&handle, fixture);
    get_runtime().block_on(ContinuousSyncRunner::new(&handle, starting, spec).run())
}

/// Assert the run left exactly one terminal record with this reason and released
/// its fence.
fn assert_terminal_and_released(fixture: &Fixture, reason: StopReason, lifecycle: Lifecycle) {
    let record = registered(fixture);
    assert_eq!(record.stop_reason, Some(reason), "{record:?}");
    assert_eq!(record.lifecycle, lifecycle, "{record:?}");
    assert_eq!(record.disposition, reason.disposition(), "{record:?}");
    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    let _released = ProjectionWriterGuard::acquire(&fixture.path, &[projection])
        .expect("the terminal epilogue released the fence");
}

#[test]
fn two_null_rounds_pause_a_canonical_round_resumes_and_the_third_stops() {
    for (head, catching_up_work) in [(BASE, false), (BASE + 3, true)] {
        let fixture = Fixture::with_head(head, BASE);
        let cancel = Arc::new(AtomicBool::new(false));
        let recorder = Arc::new(Recorder::default());
        let observations = Arc::new(ScriptedObservation::new(
            &fixture,
            vec![
                Step::live(),
                Step::rescript(
                    Box::new(|chain| {
                        chain.clone().finalized(TagAnswer::Null);
                    }),
                    Acquire::Live,
                ),
                Step::live(),
                Step::rescript(
                    Box::new(move |chain| {
                        chain.clone().head(head, BASE);
                    }),
                    Acquire::Live,
                ),
                Step::rescript(
                    Box::new(|chain| {
                        chain.clone().finalized(TagAnswer::Null);
                    }),
                    Acquire::Live,
                ),
                Step::live(),
                Step::live(),
            ],
        ));
        let error = run(
            &fixture,
            spec(
                &fixture,
                observations.clone(),
                &cancel,
                &recorder,
                Duration::from_millis(5),
            ),
        )
        .expect_err("the third consecutive finalized-null round stops the run");

        assert_eq!(error.reason(), StopReason::FinalizedUnsupported, "{error}");
        assert!(
            matches!(error, ContinuousSyncError::Refused { .. }),
            "{error}"
        );
        assert_eq!(observations.taken(), 7, "one acquisition per pass, no more");
        let lifecycles = observations.lifecycles();
        assert_eq!(lifecycles.len(), 7, "{lifecycles:?}");
        assert_eq!(lifecycles[0], Lifecycle::Starting);
        assert_eq!(lifecycles[2], Lifecycle::Paused, "strike one pauses");
        assert_eq!(lifecycles[3], Lifecycle::Paused, "strike two pauses");
        assert_eq!(
            lifecycles[4],
            Lifecycle::Following,
            "the canonical round resumed the run with both budgets reset"
        );
        assert_eq!(lifecycles[5], Lifecycle::Paused);
        assert_eq!(lifecycles[6], Lifecycle::Paused);
        if catching_up_work {
            assert_eq!(
                fixture.frame_heights(),
                vec![
                    i64::try_from(BASE + 1).unwrap(),
                    i64::try_from(BASE + 2).unwrap(),
                    i64::try_from(BASE + 3).unwrap()
                ],
                "the canonical round resumed a catching-up run that finished its blocks"
            );
        } else {
            assert!(fixture.frame_heights().is_empty(), "the idle run held");
        }
        assert_terminal_and_released(
            &fixture,
            StopReason::FinalizedUnsupported,
            Lifecycle::Stopped,
        );
    }
}

/// A finalize-only refusal — the three variants a retry cannot repair and the
/// unusable fact beside them — ends the run structurally after exactly one
/// acquisition: no strike round, no pause, one terminal Failed record, and the
/// fence released.
#[test]
fn a_finalize_only_refusal_ends_the_run_structurally_with_no_round() {
    for refusal in [
        FactRefusal::CursorHeightMismatch,
        FactRefusal::MissingFinalized,
        FactRefusal::MissingCanonicalHash,
        FactRefusal::InvalidFact,
    ] {
        let fixture = Fixture::with_head(BASE, BASE);
        let cancel = Arc::new(AtomicBool::new(false));
        let recorder = Arc::new(Recorder::default());
        let observations = Arc::new(ScriptedObservation::new(
            &fixture,
            vec![Step::live(), Step::refuse(refusal)],
        ));
        let error = run(
            &fixture,
            spec(
                &fixture,
                observations.clone(),
                &cancel,
                &recorder,
                Duration::from_millis(5),
            ),
        )
        .expect_err("an unusable fact is structural, never a retryable round");

        assert_eq!(error.reason(), StopReason::InternalFailure, "{error}");
        assert!(
            matches!(error, ContinuousSyncError::Observation { .. }),
            "{error}"
        );
        assert_eq!(
            observations.taken(),
            2,
            "the refusal is not retried as a strike round"
        );
        assert!(
            !observations.lifecycles().contains(&Lifecycle::Paused),
            "no paused round is recorded for a structural refusal: {:?}",
            observations.lifecycles()
        );
        assert!(
            recorder.transitions().is_empty(),
            "nothing committed, so no transition is reported"
        );
        assert_terminal_and_released(&fixture, StopReason::InternalFailure, Lifecycle::Failed);
    }
}

#[test]
fn two_unavailable_rounds_pause_and_the_next_canonical_observation_resumes_the_run() {
    let fixture = Fixture::with_head(BASE + 2, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().fail("eth_getBlockByNumber");
                }),
                Acquire::Live,
            ),
            Step::fault(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().restore("eth_getBlockByNumber");
                }),
                Acquire::Live,
            ),
            Step::rescript(
                Box::new({
                    let cancel = Arc::clone(&cancel);
                    move |_chain| {
                        cancel.store(true, Ordering::Release);
                    }
                }),
                Acquire::Live,
            ),
        ],
    ));
    let report = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect("the canonical observation resumes the run and the cancel stops it clean");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(
        report.chunks_committed, 2,
        "the resumed run finished its blocks"
    );
    let lifecycles = observations.lifecycles();
    assert_eq!(lifecycles.len(), 5, "{lifecycles:?}");
    assert_eq!(lifecycles[2], Lifecycle::Paused, "strike one pauses");
    assert_eq!(lifecycles[3], Lifecycle::Paused, "strike two pauses");
    assert_eq!(
        lifecycles[4],
        Lifecycle::Following,
        "the canonical round resumed the run with both budgets reset"
    );
    assert_terminal_and_released(&fixture, StopReason::AdministrativeStop, Lifecycle::Stopped);
}

#[test]
fn three_consecutive_unavailable_rounds_stop_retryable_and_release_the_fence() {
    let fixture = Fixture::with_head(BASE, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![Step::live(), Step::fault(), Step::fault(), Step::fault()],
    ));
    let error = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect_err("the third consecutive spent round stops the run");

    assert_eq!(error.reason(), StopReason::ObservationExhausted, "{error}");
    assert_eq!(
        StopReason::ObservationExhausted.disposition(),
        TerminalDisposition::Retryable
    );
    assert_eq!(observations.taken(), 4);
    assert_terminal_and_released(
        &fixture,
        StopReason::ObservationExhausted,
        Lifecycle::Stopped,
    );
}

#[test]
fn an_unusable_fact_is_an_immediate_structural_failure_with_no_retry_sleep() {
    let fixture = Fixture::with_head(BASE, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new({
                    let cancel = Arc::clone(&cancel);
                    move |chain| {
                        chain.clone().head(BASE, BASE + 50);
                        cancel.store(true, Ordering::Release);
                    }
                }),
                Acquire::Live,
            ),
        ],
    ));
    let started = Instant::now();
    let error = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_secs(30),
        ),
    )
    .expect_err("an unusable minted fact is a structural failure");
    let elapsed = started.elapsed();

    assert!(
        matches!(
            error,
            ContinuousSyncError::Observation {
                reason: StopReason::InternalFailure,
                ..
            }
        ),
        "{error}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the structural failure takes no retry sleep: {elapsed:?}"
    );
    assert_eq!(observations.taken(), 2, "no strike rounds followed");
    assert_terminal_and_released(&fixture, StopReason::InternalFailure, Lifecycle::Failed);
}

#[test]
fn a_terminal_anchor_provider_failure_is_immediate_and_moves_no_cursor() {
    let fixture = Fixture::with_head(BASE + 1, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().fail("eth_getBlockByNumber");
                }),
                Acquire::Facts {
                    head: i64::try_from(BASE).unwrap() + 1,
                    finalized: Some(BASE),
                },
            ),
        ],
    ));
    let error = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_secs(30),
        ),
    )
    .expect_err("a terminal-anchor provider failure ends the run");

    assert_eq!(error.reason(), StopReason::ObservationExhausted, "{error}");
    assert!(
        matches!(error, ContinuousSyncError::Run { .. }),
        "the anchor failure keeps its own typed run taxonomy: {error}"
    );
    assert_eq!(
        observations.taken(),
        2,
        "the failure is immediate: no observation round retried"
    );
    assert!(fixture.frame_heights().is_empty());
    assert_eq!(
        fixture.branch(),
        Some((i64::try_from(BASE).unwrap(), rendered(hash_at(BASE)))),
        "no cursor moved"
    );
    assert_terminal_and_released(
        &fixture,
        StopReason::ObservationExhausted,
        Lifecycle::Stopped,
    );
}

#[test]
fn a_block_fetch_provider_failure_is_immediate_observation_exhausted() {
    let fixture = Fixture::with_head(BASE + 1, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().fail("eth_getLogs");
                }),
                Acquire::Facts {
                    head: i64::try_from(BASE).unwrap() + 1,
                    finalized: Some(BASE),
                },
            ),
        ],
    ));
    let error = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_secs(30),
        ),
    )
    .expect_err("a block-fetch provider failure ends the run");

    assert_eq!(error.reason(), StopReason::ObservationExhausted, "{error}");
    assert_eq!(
        observations.taken(),
        2,
        "the failure is immediate: no observation round retried"
    );
    assert!(fixture.frame_heights().is_empty());
    assert_terminal_and_released(
        &fixture,
        StopReason::ObservationExhausted,
        Lifecycle::Stopped,
    );
}

#[test]
fn a_discontinuity_recovers_under_a_fresh_observation_and_replaces_the_branch() {
    let fixture = Fixture::with_head(BASE, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().head(BASE + 1, BASE);
                }),
                Acquire::Live,
            ),
            Step::rescript(
                Box::new(|chain| {
                    chain
                        .clone()
                        .head(BASE + 2, BASE)
                        .discontinuity(BASE + 2, FOREIGN_PARENT);
                }),
                Acquire::Live,
            ),
            Step::rescript(
                Box::new(|chain| {
                    chain
                        .clone()
                        .linked_headers()
                        .reorg(BASE + 2)
                        .head(BASE + 2, BASE);
                }),
                Acquire::Live,
            ),
            Step::rescript(
                Box::new({
                    let cancel = Arc::clone(&cancel);
                    move |chain| {
                        chain.clone().head(BASE + 2, BASE);
                        cancel.store(true, Ordering::Release);
                    }
                }),
                Acquire::Live,
            ),
        ],
    ));
    let report = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect("the recovery commits the replacement branch and the run stops clean");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(
        observations.taken(),
        5,
        "the recovery rests on a fresh observation"
    );
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 2).unwrap(),
            rendered(replacement_hash(BASE + 2))
        )),
        "the replacement branch commits with no caller-owned recovery flag"
    );
    assert_eq!(
        recorder.transitions(),
        vec![
            ContinuousTransition::Recovering {
                branch_height: BASE + 1
            },
            ContinuousTransition::CatchingUp {
                branch_height: BASE + 1
            }
        ],
        "the engine reports each transition only after the writer committed it"
    );
    assert_terminal_and_released(&fixture, StopReason::AdministrativeStop, Lifecycle::Stopped);
}

#[test]
fn a_cancel_during_idle_records_one_disposition_and_releases_the_fence() {
    let fixture = Fixture::with_head(BASE, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new({
                    let cancel = Arc::clone(&cancel);
                    move |_chain| {
                        cancel.store(true, Ordering::Release);
                    }
                }),
                Acquire::Live,
            ),
        ],
    ));
    let report = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect("a cancelled idle run stops clean");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.chunks_committed, 0);
    assert_terminal_and_released(&fixture, StopReason::AdministrativeStop, Lifecycle::Stopped);
}

#[test]
fn a_cancel_during_catch_up_records_one_disposition() {
    let fixture = Fixture::with_head(BASE + 6, BASE + 6);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![Step::rescript(
            Box::new({
                let cancel = Arc::clone(&cancel);
                move |_chain| {
                    cancel.store(true, Ordering::Release);
                }
            }),
            Acquire::Live,
        )],
    ));
    let report = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect("a cancelled catch-up stops clean");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_terminal_and_released(&fixture, StopReason::AdministrativeStop, Lifecycle::Stopped);
}

#[test]
fn a_cancel_observed_during_recovery_still_records_one_disposition() {
    let fixture = Fixture::with_head(BASE, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().head(BASE + 1, BASE);
                }),
                Acquire::Live,
            ),
            Step::rescript(
                Box::new({
                    let cancel = Arc::clone(&cancel);
                    move |chain| {
                        chain.clone().head(BASE, BASE);
                        cancel.store(true, Ordering::Release);
                    }
                }),
                Acquire::Live,
            ),
        ],
    ));
    let report = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect("the cancelled run stops clean at its next boundary");

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(
        recorder.transitions(),
        vec![
            ContinuousTransition::Recovering {
                branch_height: BASE + 1
            },
            ContinuousTransition::CatchingUp {
                branch_height: BASE
            }
        ],
        "the recovery runs to completion and the cancel lands at the next boundary"
    );
    assert_terminal_and_released(&fixture, StopReason::AdministrativeStop, Lifecycle::Stopped);
}

#[test]
fn the_seam_classes_are_unavailable_finalized_unsupported_and_structural() {
    let fixture = Fixture::with_head(BASE, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().finalized(TagAnswer::Null);
                }),
                Acquire::Live,
            ),
            Step::live(),
            Step::live(),
        ],
    ));
    let error = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect_err("the third null watermark stops the run");
    assert_eq!(error.reason(), StopReason::FinalizedUnsupported, "{error}");

    let fixture = Fixture::with_head(BASE, BASE);
    let cancel = Arc::new(AtomicBool::new(false));
    let recorder = Arc::new(Recorder::default());
    let observations = Arc::new(ScriptedObservation::new(
        &fixture,
        vec![
            Step::live(),
            Step::rescript(
                Box::new(|chain| {
                    chain.clone().fail("eth_getBlockByNumber");
                }),
                Acquire::Live,
            ),
            Step::fault(),
            Step::fault(),
        ],
    ));
    let error = run(
        &fixture,
        spec(
            &fixture,
            observations.clone(),
            &cancel,
            &recorder,
            Duration::from_millis(5),
        ),
    )
    .expect_err("the third spent observation stops the run");
    assert_eq!(error.reason(), StopReason::ObservationExhausted, "{error}");
    let lifecycles = observations.lifecycles();
    assert_eq!(
        lifecycles[2],
        Lifecycle::Paused,
        "a provider failure at the seam is the unavailable round class: {lifecycles:?}"
    );
}
