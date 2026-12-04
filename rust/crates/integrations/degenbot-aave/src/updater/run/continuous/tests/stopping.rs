//! The unified runner's stopping policy and THE RULE, driven end to end
//! (ADR-111 D1/D2/D4).
//!
//! One runner carries both policies as data; a run that reaches its target ends
//! through the same terminal path an interrupted run takes; and the journal-free
//! advance stops at the observed finalized watermark, leaving everything above it
//! to the evidence-bearing follow phase.

#![expect(clippy::unwrap_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use degenbot_core::runtime::get_runtime;
use degenbot_db::sync::{
    ContinuousEligibility, CursorOrigin, EvidenceLimits, EvidenceUsage, Lifecycle, Mode,
    ProjectionId, ProjectionWriterGuard, RecordOrigin, RunRecord, RunRegistry, RunStart,
    StartingWriter, StopReason, TerminalDisposition,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::provider::LogFetcher;

use super::super::{
    CheckpointCadence, ContinuousSyncError, ContinuousSyncReport, ContinuousSyncRunner,
    ContinuousSyncSpec, PollPolicy, VerifyPolicy,
};
use super::{erased, hash_at, registered, rendered, Collector, Fixture, BASE, CHAIN, MARKET_ID};
use crate::updater::run::forward::{ForwardLoop, ForwardTarget};
use crate::updater::run::{FinalizedWatermark, JournalFreeTarget, ProgressSink, StoppingPolicy};
use crate::updater::test_chain::replacement_hash;

/// The admission request one run records: the family and the target spec the run
/// serves, stated exactly as the console would.
fn request(target_spec: &str) -> RunStart {
    RunStart {
        mode: Mode::Continuous,
        target_spec: Some(target_spec.to_string()),
        family: Some("aave".to_string()),
        pending_action_resolved: false,
        now_ms: 1_000,
    }
}

/// The fenced starting writer one runner takes over the fixture's own registry.
fn admitted<'a>(handle: &'a AaveUpdaterDb<'a>, fixture: &Fixture) -> StartingWriter<'a> {
    let registry = RunRegistry::new(&fixture.path).unwrap();
    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    let guard = ProjectionWriterGuard::acquire(&fixture.path, &[projection]).unwrap();
    StartingWriter::acquire(handle, &registry, guard, &request("now")).unwrap()
}

/// The runner spec over the scripted chain: the production observation seam, waits
/// compressed to one millisecond, and the caller's own sink and cancel flag.
fn runner_spec(
    fixture: &Fixture,
    progress: Arc<dyn ProgressSink>,
    cancel: Arc<AtomicBool>,
) -> ContinuousSyncSpec {
    ContinuousSyncSpec {
        observe: Arc::new(degenbot_rpc::observation::AlloyObservationProvider::new(
            fixture.provider.clone(),
        )),
        provider: fixture.provider.clone(),
        cancel,
        poll: PollPolicy {
            idle_poll: Duration::from_millis(1),
            idle_slice: Duration::from_millis(1),
            retry_delay: Duration::from_millis(1),
        },
        chunk_size: 2,
        max_block_range: 10_000,
        max_chunks: None,
        cadence: CheckpointCadence::every(32).unwrap(),
        limits: EvidenceLimits::DEFAULT,
        verify: VerifyPolicy::default(),
        progress,
        now_ms: 1_000,
    }
}

/// One run of the unified runner under `policy`.
fn run(
    fixture: &Fixture,
    handle: &AaveUpdaterDb<'_>,
    policy: StoppingPolicy,
    spec: ContinuousSyncSpec,
) -> Result<ContinuousSyncReport, ContinuousSyncError> {
    let starting = admitted(handle, fixture);
    get_runtime().block_on(
        ContinuousSyncRunner::new(handle, starting, spec)
            .bounded(policy)
            .run(),
    )
}

/// A sink that requests the run's cooperative cancel once it has seen `after`
/// committed blocks: the deterministic interrupt at a block boundary, which is the
/// only place a sync run may stop.
struct CancelAfter {
    seen: AtomicUsize,
    after: usize,
    cancel: Arc<AtomicBool>,
}

impl CancelAfter {
    fn new(after: usize, cancel: Arc<AtomicBool>) -> Self {
        Self {
            seen: AtomicUsize::new(0),
            after,
            cancel,
        }
    }
}

impl ProgressSink for CancelAfter {
    fn report_chunk(&self, progress: &crate::updater::run::AaveChunkProgress) {
        if !progress.committed {
            return;
        }
        if self.seen.fetch_add(1, Ordering::SeqCst) + 1 >= self.after {
            self.cancel.store(true, Ordering::Release);
        }
    }
}

/// The half of a run record that states the projection's outcome: everything
/// except the identities, fence, and timestamps a separate fixture mints for
/// itself.
#[derive(Debug, PartialEq, Eq)]
struct RecordShape {
    mode: Option<Mode>,
    lifecycle: Lifecycle,
    cursor: Option<i64>,
    cursor_hash: Option<String>,
    cursor_origin: Option<CursorOrigin>,
    observed_head: Option<i64>,
    observed_finalized: Option<i64>,
    evidence: EvidenceUsage,
    eligibility: ContinuousEligibility,
    continuous_finalized: Option<i64>,
    disposition: TerminalDisposition,
    origin: RecordOrigin,
    active: bool,
}

impl RecordShape {
    fn of(record: &RunRecord) -> Self {
        Self {
            mode: record.mode,
            lifecycle: record.lifecycle,
            cursor: record.cursor,
            cursor_hash: record.cursor_hash.clone(),
            cursor_origin: record.cursor_origin,
            observed_head: record.observed_head,
            observed_finalized: record.observed_finalized,
            evidence: record.evidence.clone(),
            eligibility: record.continuous.eligibility,
            continuous_finalized: record.continuous.observed_finalized,
            disposition: record.disposition,
            origin: record.origin,
            active: record.is_active(),
        }
    }
}

fn height(number: u64) -> i64 {
    i64::try_from(number).unwrap()
}

#[test]
fn an_update_stopped_at_its_target_leaves_the_interrupt_s_record_shape() {
    let target = BASE + 3;

    let update_fixture = Fixture::with_head(target, BASE);
    let update_handle = AaveUpdaterDb::borrow_fixture(&update_fixture.db);
    let updated = run(
        &update_fixture,
        &update_handle,
        StoppingPolicy::update_at(target),
        runner_spec(
            &update_fixture,
            Arc::new(Collector::default()),
            Arc::new(AtomicBool::new(false)),
        ),
    )
    .unwrap_or_else(|error| panic!("the update reaches its target: {error}"));
    assert_eq!(updated.outcome, StopReason::TargetComplete);
    assert_eq!(updated.to_block, Some(target));
    assert_eq!(updated.chunks_committed, 3);

    let sync_fixture = Fixture::with_head(target, BASE);
    let sync_handle = AaveUpdaterDb::borrow_fixture(&sync_fixture.db);
    let cancel = Arc::new(AtomicBool::new(false));
    let interrupted = run(
        &sync_fixture,
        &sync_handle,
        StoppingPolicy::sync(),
        runner_spec(
            &sync_fixture,
            Arc::new(CancelAfter::new(3, Arc::clone(&cancel))),
            cancel,
        ),
    )
    .unwrap_or_else(|error| panic!("the interrupted sync stops cleanly: {error}"));
    assert_eq!(interrupted.outcome, StopReason::AdministrativeStop);
    assert_eq!(interrupted.to_block, Some(target));
    assert_eq!(interrupted.chunks_committed, 3);

    assert_eq!(
        update_fixture.frame_heights(),
        sync_fixture.frame_heights(),
        "both stops leave the same frames"
    );
    assert_eq!(
        update_fixture.checkpoint_heights(),
        sync_fixture.checkpoint_heights()
    );
    assert_eq!(update_fixture.branch(), sync_fixture.branch());
    assert_eq!(update_fixture.stamp(), sync_fixture.stamp());
    assert_eq!(update_fixture.origin(), sync_fixture.origin());

    let stopped = registered(&update_fixture);
    let interrupted_record = registered(&sync_fixture);
    assert_eq!(
        RecordShape::of(&stopped),
        RecordShape::of(&interrupted_record),
        "a target stop and an interrupt leave the same record shape"
    );
    assert_eq!(stopped.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(
        interrupted_record.stop_reason,
        Some(StopReason::AdministrativeStop)
    );
    assert!(!stopped.is_active() && !interrupted_record.is_active());

    assert_eq!(
        update_fixture.checkpoint_heights(),
        vec![height(BASE)],
        "the exit re-cuts no starting point: the baseline stays the only one"
    );
    assert_eq!(
        update_fixture.frame_heights(),
        (BASE + 1..=target).map(height).collect::<Vec<_>>()
    );
    assert_eq!(
        update_fixture.branch(),
        Some((height(target), rendered(hash_at(target))))
    );
}

#[test]
fn the_journal_free_phase_stops_at_the_watermark_and_the_follow_phase_owns_the_rest() {
    let watermark = BASE + 2;
    let target = BASE + 6;
    let fixture = Fixture::with_head(BASE + 8, watermark);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let sink = Arc::new(Collector::default());
    let report = run(
        &fixture,
        &handle,
        StoppingPolicy::update_at(target),
        runner_spec(&fixture, sink.clone(), Arc::new(AtomicBool::new(false))),
    )
    .unwrap_or_else(|error| panic!("the update reaches a target above finality: {error}"));

    let chunks = sink.take();
    let (journal_free, follow): (Vec<_>, Vec<_>) = chunks
        .iter()
        .partition(|chunk| chunk.chunk_end <= watermark);
    assert_eq!(
        journal_free
            .iter()
            .map(|chunk| chunk.chunk_end)
            .collect::<Vec<_>>(),
        vec![watermark],
        "the journal-free advance reaches the watermark and no further"
    );
    assert_eq!(
        follow
            .iter()
            .map(|chunk| chunk.chunk_end)
            .collect::<Vec<_>>(),
        (watermark + 1..=target).collect::<Vec<_>>(),
        "every block above the watermark is a follow-phase commit"
    );
    assert!(
        follow.iter().all(|chunk| chunk.chunk_start > watermark),
        "no follow chunk starts at or below the watermark"
    );
    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(report.to_block, Some(target));

    assert_eq!(
        fixture.checkpoint_heights(),
        vec![height(watermark)],
        "the baseline is minted at the watermark"
    );
    assert_eq!(
        fixture.frame_heights(),
        (watermark + 1..=target).map(height).collect::<Vec<_>>(),
        "the frames begin above the watermark"
    );
    assert_eq!(fixture.stamp(), Some(height(target)));
    assert_eq!(
        registered(&fixture).stop_reason,
        Some(StopReason::TargetComplete)
    );
}

#[test]
fn the_journal_free_loop_refuses_to_advance_above_the_watermark() {
    let watermark = BASE + 2;
    let fixture = Fixture::with_head(BASE + 8, watermark);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (mut writer, _run) = super::catching_up(&handle, &fixture);
    let sink: Arc<dyn ProgressSink> = Arc::new(Collector::default());
    let target_provider = erased(&fixture.chain);
    let provider = Arc::new(fixture.provider.clone());
    let fetcher = LogFetcher::new(Arc::clone(&provider), 10_000);
    let cancel = AtomicBool::new(false);
    let forward = ForwardLoop {
        db: &handle,
        target_provider: &target_provider,
        provider: &provider,
        fetcher: &fetcher,
        chain: u64::try_from(CHAIN).unwrap(),
        chain_id: CHAIN,
        market_id: MARKET_ID,
        chunk_size: 2,
        max_chunks: None,
        verify: VerifyPolicy::default(),
        cancel: &cancel,
        progress: &sink,
        now_ms: 1_000,
        started: Instant::now(),
    };
    let above = ForwardTarget::journal_free(JournalFreeTarget::resolve(
        BASE + 6,
        FinalizedWatermark::observed(watermark),
    ));
    assert_eq!(
        above.stop(),
        watermark,
        "a request above the watermark is capped before the loop starts"
    );

    let progress = get_runtime()
        .block_on(forward.drive_chunks(&mut writer, BASE + 1, BASE + 1, above))
        .unwrap_or_else(|error| panic!("the journal-free loop commits to the watermark: {error}"));

    assert_eq!(progress.to_block, watermark);
    assert_eq!(progress.outcome, StopReason::TargetComplete);
    assert_eq!(
        fixture.stamp(),
        Some(height(watermark)),
        "the committed cursor stops at the watermark"
    );
    assert_eq!(
        fixture.origin(),
        "forward",
        "a journal-free advance installs no baseline of its own"
    );
    assert!(
        fixture.branch().is_none() && fixture.frame_heights().is_empty(),
        "no frame and no branch row is reachable from the journal-free phase"
    );
}

#[test]
fn an_update_stopped_above_the_watermark_recovers_a_reorg_without_a_reset() {
    let fixture = Fixture::with_head(BASE + 8, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let first = run(
        &fixture,
        &handle,
        StoppingPolicy::update_at(BASE + 6),
        runner_spec(
            &fixture,
            Arc::new(Collector::default()),
            Arc::new(AtomicBool::new(false)),
        ),
    )
    .unwrap_or_else(|error| panic!("the first update stops above finality: {error}"));
    assert_eq!(first.outcome, StopReason::TargetComplete);
    assert_eq!(
        fixture.branch(),
        Some((height(BASE + 6), rendered(hash_at(BASE + 6)))),
        "the stop above the watermark is a branch position like any other"
    );

    fixture.chain.clone().reorg(BASE + 3).head(BASE + 8, BASE);

    let second = run(
        &fixture,
        &handle,
        StoppingPolicy::update_at(BASE + 7),
        runner_spec(
            &fixture,
            Arc::new(Collector::default()),
            Arc::new(AtomicBool::new(false)),
        ),
    )
    .unwrap_or_else(|error| panic!("the recovery reaches the next target: {error}"));
    assert_eq!(second.outcome, StopReason::TargetComplete);

    let record = registered(&fixture);
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_ne!(record.stop_reason, Some(StopReason::ResetRequired));
    assert_eq!(
        fixture.origin(),
        "continuous",
        "a recovery restores a branch; it never resets one"
    );
    assert_eq!(
        fixture.branch(),
        Some((height(BASE + 7), rendered(replacement_hash(BASE + 7)))),
        "the run follows the replacement branch to its target"
    );
    assert_eq!(
        fixture.frame_heights(),
        (BASE + 1..=BASE + 7).map(height).collect::<Vec<_>>(),
        "the abandoned frames are replaced block for block"
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        vec![height(BASE)],
        "the recovery base below the fork survives"
    );
}

#[test]
fn a_target_between_the_starting_cursor_and_the_watermark_is_work_the_run_did() {
    let watermark = BASE + 4;
    let target = BASE + 2;
    let fixture = Fixture::with_head(BASE + 8, watermark);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let sink = Arc::new(Collector::default());
    let report = run(
        &fixture,
        &handle,
        StoppingPolicy::update_at(target),
        runner_spec(&fixture, sink.clone(), Arc::new(AtomicBool::new(false))),
    )
    .unwrap_or_else(|error| panic!("the run reaches a target below the watermark: {error}"));

    assert_eq!(
        report.outcome,
        StopReason::TargetComplete,
        "a target the run advanced to is complete, never the no-op outcome"
    );
    assert_eq!(
        sink.take().len(),
        2,
        "the journal-free phase commits its chunks to the watermark"
    );
    assert_eq!(
        report.to_block,
        Some(watermark),
        "the run stops on the branch its journal-free advance installed"
    );
    assert_eq!(
        fixture.checkpoint_heights(),
        vec![height(watermark)],
        "the baseline lands on the watermark, above the target"
    );
    assert_eq!(
        fixture.stamp(),
        Some(height(watermark)),
        "the run advanced through the baseline to the watermark"
    );
    assert!(
        fixture.frame_heights().is_empty(),
        "nothing above the watermark was reached"
    );
    let record = registered(&fixture);
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

#[test]
fn an_update_whose_cursor_already_covers_its_target_is_a_clean_no_op() {
    let fixture = Fixture::with_head(BASE + 8, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let first = run(
        &fixture,
        &handle,
        StoppingPolicy::update_at(BASE + 4),
        runner_spec(
            &fixture,
            Arc::new(Collector::default()),
            Arc::new(AtomicBool::new(false)),
        ),
    )
    .unwrap();
    assert_eq!(first.outcome, StopReason::TargetComplete);
    let frames = fixture.frame_heights();

    let second = run(
        &fixture,
        &handle,
        StoppingPolicy::update_at(BASE + 4),
        runner_spec(
            &fixture,
            Arc::new(Collector::default()),
            Arc::new(AtomicBool::new(false)),
        ),
    )
    .unwrap();
    assert_eq!(
        second.outcome,
        StopReason::AlreadyAdvanced,
        "a covered target is a no-op outcome, not a refusal and not a reset"
    );
    assert_eq!(second.chunks_committed, 0);
    assert_eq!(fixture.frame_heights(), frames);
    let record = registered(&fixture);
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_eq!(record.stop_reason, Some(StopReason::AlreadyAdvanced));
}
