//! Acceptance for the continuous block engine's evidence caps (ADR-111 D6):
//! the block bound is judged before any candidate work, the byte bound inside the
//! candidate's own transaction, and both are a `Paused` outcome rather than a run
//! failure.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::Observation;
use degenbot_db::sync::{
    BlockFrame, BranchCursor, CanonicalDeltaEncoding, CanonicalRound, CheckpointMetadata,
    CheckpointRecord, ContinuousChunkEvidence, EvidenceCap, EvidenceLimits, Lifecycle,
    ObservationRound, ProjectionId, ProjectionWriterGuard, StopReason,
    AAVE_MARKET_CHECKPOINT_VERSION,
};
use degenbot_db::AaveUpdaterDb;

use super::super::{ContinuousBlockEngine, VerifyPolicy};
use super::{
    baselined, engine_spec, hash_at, registered, rendered, Collector, Fixture, BASE, MARKET_ID,
};

/// One block's evidence at `number`: its frame, one delta, and a checkpoint, so a
/// committed block of the manual setup below records every evidence kind and
/// enough bytes that a prune reclaims pages rather than reusing one table root.
fn chunk_evidence(
    anchor: ChainAnchor,
    number: u64,
    observation: Observation,
) -> ContinuousChunkEvidence {
    let branch = BranchCursor::new(MARKET_ID, number - 1, hash_at(number - 1)).unwrap();
    ContinuousChunkEvidence::new(
        branch,
        BlockFrame::new(MARKET_ID, anchor).unwrap(),
        vec![CanonicalDeltaEncoding::new("v1", "d".repeat(8 * 1024)).unwrap()],
        Some(checkpoint(number)),
        observation,
    )
    .unwrap()
}

fn checkpoint(number: u64) -> CheckpointRecord {
    CheckpointRecord::new(
        CheckpointMetadata::new(
            MARKET_ID,
            number,
            hash_at(number),
            AAVE_MARKET_CHECKPOINT_VERSION,
        )
        .unwrap(),
        "c".repeat(8 * 1024),
    )
    .unwrap()
}

fn limits(blocks: u64) -> EvidenceLimits {
    EvidenceLimits::new(blocks, EvidenceLimits::DEFAULT.max_evidence_bytes()).unwrap()
}

/// The engine over a branch whose committed evidence already exceeds a byte bound
/// of its own retained storage: three checkpointed, delta-carrying blocks above the
/// baseline, each committed at the baseline's finalized watermark.
fn byte_bounded_engine<'a>(
    fixture: &Fixture,
    handle: &'a AaveUpdaterDb<'a>,
) -> (ContinuousBlockEngine<'a, 'a>, EvidenceLimits) {
    let (mut writer, _run) = baselined(handle, fixture);
    let observation = fixture.observation();
    let round = CanonicalRound::new(observation, i64::try_from(BASE).unwrap())
        .expect("the baseline observation is canonical");
    writer
        .advance(ObservationRound::Canonical(round), 1_100)
        .expect("the baselined run leaves its startup phase");
    let mut retained = None;
    for number in [BASE + 1, BASE + 2, BASE + 3] {
        let (committed, ()) = writer
            .chunk(chunk_evidence(fixture.anchor(number), number, observation))
            .expect("the block extends the branch")
            .commit(|_apply| Ok(()), 1_200)
            .expect("the block commits inside the default policy")
            .committed()
            .expect("the candidate commits inside the default policy");
        retained = Some(committed.retained());
    }
    let retained = retained.expect("three committed blocks");
    let bound = EvidenceLimits::new(256, retained.bytes() - 1).expect("a nonzero byte bound");
    let mut spec = engine_spec(
        fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    spec.limits = bound;
    let engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(handle, writer, spec))
        .expect("the engine opens over the committed branch");
    (engine, bound)
}

#[test]
fn the_block_cap_admits_its_boundary_and_pauses_the_next_height() {
    let fixture = Fixture::with_head(BASE + 5, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let mut spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    spec.limits = limits(2);
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");

    for number in [BASE + 1, BASE + 2] {
        let outcome = get_runtime()
            .block_on(engine.process_block(fixture.anchor(number), fixture.observation()))
            .expect("a block at or inside the boundary commits");
        assert!(
            outcome.committed().is_some(),
            "block {number} is inside the block cap"
        );
    }
    assert_eq!(
        fixture.frame_heights(),
        vec![
            i64::try_from(BASE + 1).unwrap(),
            i64::try_from(BASE + 2).unwrap()
        ]
    );
    let anchor = fixture.anchor(BASE + 3);
    let observation = fixture.observation();
    let issued = fixture.chain.issued().len();

    let outcome = get_runtime()
        .block_on(engine.process_block(anchor, observation))
        .expect("cap pressure is an outcome, never a run error");
    let pressure = outcome
        .pressure()
        .expect("the candidate past the boundary pauses instead of starting");

    assert_eq!(
        pressure.cap(),
        EvidenceCap::UnfinalizedBlocks {
            candidate: BASE + 3,
            finalized: BASE
        }
    );
    assert_eq!(pressure.cap().unfinalized(), Some(3));
    assert_eq!(pressure.limits(), limits(2));
    assert_eq!(pressure.observation().finalized(), Some(BASE));
    assert_eq!(
        fixture.chain.issued().len(),
        issued,
        "a candidate the block cap refuses takes no chunk read at all"
    );
    assert_eq!(
        fixture.frame_heights(),
        vec![
            i64::try_from(BASE + 1).unwrap(),
            i64::try_from(BASE + 2).unwrap()
        ],
        "no candidate evidence is written"
    );
    assert_eq!(
        fixture.branch(),
        Some((
            i64::try_from(BASE + 2).unwrap(),
            rendered(hash_at(BASE + 2))
        ))
    );
    assert_eq!(engine.branch().height(), BASE + 2);

    let persisted = registered(&fixture);
    assert_eq!(persisted.lifecycle, Lifecycle::Paused);
    assert_eq!(
        persisted.stop_reason, None,
        "cap pressure records no stop reason"
    );
    assert!(persisted.is_active(), "the paused run keeps its fence");
    assert_eq!(persisted.cursor, Some(i64::try_from(BASE + 2).unwrap()));
    assert_eq!(
        persisted.observed_finalized,
        Some(i64::try_from(BASE).unwrap())
    );
    assert_eq!(
        persisted.evidence.rows,
        Some(i64::try_from(pressure.retained().rows()).unwrap()),
        "the mirror states the retained measurement the pause took"
    );
    assert_eq!(pressure.retained().frames(), 2);
    assert_eq!(pressure.retained().checkpoints(), 1);

    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    assert!(
        ProjectionWriterGuard::acquire(&fixture.path, std::slice::from_ref(&projection)).is_err(),
        "the paused run still holds its fence"
    );
    let stop = engine
        .finish(StopReason::AdministrativeStop, None, 2_000)
        .expect("a paused run ends cleanly on cancellation");
    assert_eq!(stop.reason(), StopReason::AdministrativeStop);
}

#[test]
fn a_capped_run_resumes_the_same_block_under_a_fresh_finality() {
    let fixture = Fixture::with_head(BASE + 5, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let mut spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    spec.limits = limits(2);
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");
    for number in [BASE + 1, BASE + 2] {
        get_runtime()
            .block_on(engine.process_block(fixture.anchor(number), fixture.observation()))
            .expect("each block at or inside the boundary commits");
    }
    let paused = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 3), fixture.observation()))
        .expect("the next height pauses");
    assert!(paused.is_paused());

    fixture.chain.clone().head(BASE + 4, BASE + 1);
    let report = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 3), fixture.observation()))
        .expect("the fresh finalized watermark admits the same block")
        .committed()
        .expect("the same block commits under the advanced finalized watermark");

    assert_eq!(report.cursor.height(), BASE + 3);
    assert_eq!(
        fixture.frame_heights(),
        vec![
            i64::try_from(BASE + 1).unwrap(),
            i64::try_from(BASE + 2).unwrap(),
            i64::try_from(BASE + 3).unwrap()
        ],
        "the retried candidate extends the same branch"
    );
    let persisted = registered(&fixture);
    assert_eq!(
        persisted.lifecycle,
        Lifecycle::Following,
        "the resumed run follows: finality brought its lag inside the threshold"
    );
    assert_eq!(
        persisted.observed_finalized,
        Some(i64::try_from(BASE + 1).unwrap())
    );
    assert_eq!(persisted.stop_reason, None);
    engine
        .finish(StopReason::AdministrativeStop, None, 2_000)
        .expect("the run ends cleanly");
}

#[test]
fn a_run_still_over_the_cap_stays_paused_and_writes_no_evidence() {
    let fixture = Fixture::with_head(BASE + 5, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let mut spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    spec.limits = limits(1);
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");
    get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 1), fixture.observation()))
        .expect("the first block is inside the cap");
    let frames = fixture.frame_heights();

    for attempt in [1, 2] {
        let anchor = fixture.anchor(BASE + 2);
        let observation = fixture.observation();
        let issued = fixture.chain.issued().len();
        let outcome = get_runtime()
            .block_on(engine.process_block(anchor, observation))
            .expect("a repeated over-cap attempt is still an outcome");
        assert!(outcome.is_paused(), "attempt {attempt} stays paused");
        assert_eq!(
            fixture.chain.issued().len(),
            issued,
            "attempt {attempt} takes no chunk read"
        );
        assert_eq!(
            fixture.frame_heights(),
            frames,
            "attempt {attempt} writes no frame"
        );
        assert_eq!(engine.branch().height(), BASE + 1);
        assert_eq!(registered(&fixture).lifecycle, Lifecycle::Paused);
    }
    assert_eq!(registered(&fixture).stop_reason, None);
    engine
        .finish(StopReason::AdministrativeStop, None, 2_000)
        .expect("the run ends cleanly");
}

#[test]
fn a_byte_capped_candidate_rolls_back_and_commits_once_finality_prunes_it() {
    let fixture = Fixture::with_head(BASE + 5, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (mut engine, bound) = byte_bounded_engine(&fixture, &handle);
    let observation = fixture.observation();

    let frames = fixture.frame_heights();
    let paused = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 4), observation))
        .expect("the byte bound is an outcome, never a run error");
    let pressure = paused
        .pressure()
        .expect("the candidate's projected evidence crosses the run's byte bound");
    assert!(
        pressure.cap().is_evidence_bytes(),
        "the byte bound fired: {:?}",
        pressure.cap()
    );
    assert!(
        pressure.cap().projected().expect("a projection") > bound.max_evidence_bytes(),
        "the pressure names the projection that crossed the bound"
    );
    assert_eq!(
        fixture.frame_heights(),
        frames,
        "the capped candidate rolls back whole"
    );
    assert_eq!(
        fixture.branch().map(|(height, _)| height),
        Some(i64::try_from(BASE + 3).unwrap())
    );
    assert_eq!(engine.branch().height(), BASE + 3);
    assert_eq!(
        fixture.stamp(),
        Some(i64::try_from(BASE + 3).unwrap()),
        "the numeric mirror is unchanged"
    );
    assert_eq!(registered(&fixture).lifecycle, Lifecycle::Paused);

    fixture.chain.clone().head(BASE + 5, BASE + 3);
    let report = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 4), fixture.observation()))
        .expect("finality admitting a prune lets the same block commit")
        .committed()
        .expect("the same block commits under the advanced watermark");

    assert_eq!(report.cursor.height(), BASE + 4);
    assert!(
        report.retained.bytes() <= bound.max_evidence_bytes(),
        "the committed candidate stays inside the byte bound"
    );
    assert_eq!(
        fixture.frame_heights(),
        vec![i64::try_from(BASE + 4).unwrap()],
        "the candidate's own prune dropped every frame at or below the new base"
    );
    engine
        .finish(StopReason::AdministrativeStop, None, 2_000)
        .expect("the run ends cleanly");
}

#[test]
fn a_reap_resumes_a_paused_run_once_the_block_cap_admits() {
    let fixture = Fixture::with_head(BASE + 5, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (writer, _run) = baselined(&handle, &fixture);
    let mut spec = engine_spec(
        &fixture,
        32,
        VerifyPolicy::default(),
        Arc::new(Collector::default()),
    );
    spec.limits = limits(2);
    let mut engine = get_runtime()
        .block_on(ContinuousBlockEngine::new(&handle, writer, spec))
        .expect("the engine opens over the baseline");
    for number in [BASE + 1, BASE + 2] {
        get_runtime()
            .block_on(engine.process_block(fixture.anchor(number), fixture.observation()))
            .expect("each block at or inside the boundary commits");
    }
    let paused = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 3), fixture.observation()))
        .expect("the next height pauses");
    assert!(paused.is_paused());
    let frames = fixture.frame_heights();
    assert_eq!(registered(&fixture).lifecycle, Lifecycle::Paused);

    let observation = fixture.observation();
    let issued = fixture.chain.issued().len();
    engine
        .reap_idle(observation)
        .expect("a paused run reaps its own watermark");
    assert_eq!(
        registered(&fixture).lifecycle,
        Lifecycle::Paused,
        "the next height is still past the block cap, so the reap keeps the run paused"
    );
    assert_eq!(
        fixture.frame_heights(),
        frames,
        "no candidate block commits"
    );
    assert_eq!(
        fixture.chain.issued().len(),
        issued,
        "a reap takes no chain read"
    );

    fixture.chain.clone().head(BASE + 4, BASE + 1);
    let observation = fixture.observation();
    let issued = fixture.chain.issued().len();
    let reaped = engine
        .reap_idle(observation)
        .expect("finality admitting the next height resumes the run");
    assert_eq!(reaped.observed_finalized(), BASE + 1);
    assert_eq!(
        reaped.removed_rows(),
        0,
        "the resume is the reap's own decision, not a prune's side effect"
    );
    let persisted = registered(&fixture);
    assert_eq!(
        persisted.lifecycle,
        Lifecycle::Following,
        "the reap itself resumes the run by its lag, before any candidate is attempted"
    );
    assert_eq!(
        persisted.observed_finalized,
        Some(i64::try_from(BASE + 1).unwrap())
    );
    assert_eq!(persisted.stop_reason, None);
    assert_eq!(
        fixture.frame_heights(),
        frames,
        "resuming commits no candidate block"
    );
    assert_eq!(engine.branch().height(), BASE + 2);
    assert_eq!(
        fixture.chain.issued().len(),
        issued,
        "the resume takes no chain read"
    );
    engine
        .finish(StopReason::AdministrativeStop, None, 2_000)
        .expect("the run ends cleanly");
}

#[test]
fn a_reap_resumes_a_paused_run_once_the_byte_cap_admits() {
    let fixture = Fixture::with_head(BASE + 5, BASE);
    let handle = AaveUpdaterDb::borrow_fixture(&fixture.db);
    let (mut engine, bound) = byte_bounded_engine(&fixture, &handle);
    let observation = fixture.observation();
    let paused = get_runtime()
        .block_on(engine.process_block(fixture.anchor(BASE + 4), observation))
        .expect("the byte bound is an outcome, never a run error");
    assert!(
        paused
            .pressure()
            .is_some_and(|pressure| pressure.cap().is_evidence_bytes()),
        "the candidate's projected evidence crosses the byte bound"
    );
    let frames = fixture.frame_heights();
    assert_eq!(registered(&fixture).lifecycle, Lifecycle::Paused);

    let observation = fixture.observation();
    let issued = fixture.chain.issued().len();
    let still = engine
        .reap_idle(observation)
        .expect("a paused run reaps its own watermark");
    assert!(
        still.retained().bytes() > bound.max_evidence_bytes(),
        "a watermark below the branch leaves every frame above the recovery base"
    );
    assert_eq!(
        registered(&fixture).lifecycle,
        Lifecycle::Paused,
        "the retained bytes still refuse the next candidate, so the reap keeps the run paused"
    );
    assert_eq!(
        fixture.frame_heights(),
        frames,
        "no candidate block commits"
    );
    assert_eq!(
        fixture.chain.issued().len(),
        issued,
        "a reap takes no chain read"
    );

    fixture.chain.clone().head(BASE + 4, BASE + 3);
    let observation = fixture.observation();
    let issued = fixture.chain.issued().len();
    let reaped = engine
        .reap_idle(observation)
        .expect("finality admitting the prune resumes the run");
    assert!(
        reaped.retained().bytes() <= bound.max_evidence_bytes(),
        "the prune brought the retained evidence inside the byte bound"
    );
    let persisted = registered(&fixture);
    assert_eq!(
        persisted.lifecycle,
        Lifecycle::Following,
        "the reap itself resumes the run by its lag, before any candidate is attempted"
    );
    assert_eq!(persisted.stop_reason, None);
    assert!(
        fixture.frame_heights().is_empty(),
        "the resume commits no candidate block"
    );
    assert_eq!(
        fixture.branch().map(|(height, _)| height),
        Some(i64::try_from(BASE + 3).unwrap()),
        "the branch stays where the paused candidate left it"
    );
    assert_eq!(engine.branch().height(), BASE + 3);
    assert_eq!(
        fixture.chain.issued().len(),
        issued,
        "the resume takes no chain read"
    );
    engine
        .finish(StopReason::AdministrativeStop, None, 2_000)
        .expect("the run ends cleanly");
}
