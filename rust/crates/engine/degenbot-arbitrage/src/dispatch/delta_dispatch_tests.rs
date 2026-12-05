use super::*;

use crate::deployment::SimulationDeployment;
use alloy::primitives::{Bytes, B256};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::probe_support::scripted_head::anchored;
use degenbot_simulation::sim::evm2::delta_snapshot::{BalHeadDriver, HeadOutcome, HeadReadiness};
use degenbot_simulation::sim::evm2::warm_code_cache::{
    select_dispatch_storage, DeltaDispatchConfig, DispatchStorageSelection, FanOutStorage,
    StorageSelectionOutcome, WarmCodeCacheInner,
};
use degenbot_simulation::sim::ReadAnchor;
use std::future::Future;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::probe::{provider, runtime, settle_head, BalMode, DeltaRecorder, BLOCK};

fn empty_cache() -> Arc<RwLock<WarmCodeCacheInner>> {
    WarmCodeCacheInner::shared_default()
}

fn delta_cache() -> Arc<RwLock<WarmCodeCacheInner>> {
    WarmCodeCacheInner::shared_with_delta_dispatch(DeltaDispatchConfig::development())
}

/// The session's ONE head driver — the handle the canonical-head pipeline
/// delivers through and the fan-out's selection queries. A fan-out never
/// mints it and never delivers through it.
fn session_driver(
    cache: &Arc<RwLock<WarmCodeCacheInner>>,
    provider: &AlloyProvider,
) -> Arc<BalHeadDriver> {
    cache
        .read()
        .delta_heads(provider)
        .expect("the opt-in is on, so the session owns one driver")
}

/// TEST_TIMEOUT bounds every wait these tests park on: a wait that never
/// resolves fails the test instead of hanging it. It is a failure guard
/// only — never a proof about how long a correct wait takes.
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Wait, bounded, until the gated BAL fetch is genuinely parked — from
/// then on the preparation's claim is observably live.
async fn wait_bal_in_flight(rec: &DeltaRecorder) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        while rec.bal_in_flight() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the preparation's fetch parks on the gate");
}

/// Drive `selection` while the gate holds its head's fetch, asserting on
/// every drive step that it has NOT resolved: the release-gated state
/// transition that proves a live claim's selection waits for its terminal
/// result.
async fn assert_waits<F>(selection: &mut std::pin::Pin<Box<F>>)
where
    F: Future<Output = DispatchStorageSelection>,
{
    for _ in 0..64 {
        tokio::task::yield_now().await;
        assert!(
            selection
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending(),
            "a selection at a live claim waits for its terminal result, never resolves early"
        );
    }
}

/// Drive `selection` to its answer while the gate still holds its head's
/// fetch: resolving at all inside these drive steps is the release-gated
/// proof that it did NOT wait on the in-flight preparation.
async fn drive_to_resolution<F>(selection: &mut std::pin::Pin<Box<F>>) -> DispatchStorageSelection
where
    F: Future<Output = DispatchStorageSelection>,
{
    for _ in 0..64 {
        if let Poll::Ready(selection) = selection
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            return selection;
        }
        tokio::task::yield_now().await;
    }
    panic!("the selection parked instead of answering on a real outcome");
}

/// Join the fan-out's thread under the TEST bound: a selection that parks
/// fails the test instead of hanging it. The bound is a failure guard
/// only — never a claim about how long a correct wait takes.
fn join_bounded<T: Send + 'static>(handle: std::thread::JoinHandle<T>) -> T {
    let deadline = std::time::Instant::now() + TEST_TIMEOUT;
    while !handle.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "the fan-out parked instead of resolving on a terminal outcome"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.join().expect("fan-out thread")
}

/// The read identity is the work item's solve anchor, never the consumer's
/// execution clock: two interleaved batches executed at one clock block but
/// solved at different blocks read at their OWN blocks, and a same-height
/// pair reads at two different identities (the reorg fence).
#[test]
fn the_sim_read_anchor_is_the_solve_anchor_never_the_execution_clock() {
    let recorder = DeltaRecorder::default();
    let provider = provider(&recorder);
    let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    let replacement = B256::new([0xb2; 32]);
    let anchor = |number, hash, parent_hash| {
        degenbot_core::canonical_head::ChainAnchor::new(1, number, hash, parent_hash)
            .expect("the fixture anchor names its whole identity")
    };

    let n = anchor(BLOCK - 1, root, parent);
    let n_plus_one = anchor(BLOCK, child, root);
    let reorged = anchor(BLOCK, replacement, root);

    let work_n = super::tests::ctx_anchored(&provider, &deployment, Some(n));
    let work_n_plus_one = super::tests::ctx_anchored(&provider, &deployment, Some(n_plus_one));
    let work_reorged = super::tests::ctx_anchored(&provider, &deployment, Some(reorged));

    assert_eq!(
        work_n.block.current_block, work_n_plus_one.block.current_block,
        "both batches are executed at the same consumer clock"
    );
    assert_eq!(
        super::fanout::solve_read_anchor(&work_n.block, BLOCK),
        ReadAnchor::from(n),
        "the N batch reads at N, not at the clock"
    );
    assert_eq!(
        super::fanout::solve_read_anchor(&work_n_plus_one.block, BLOCK),
        ReadAnchor::from(n_plus_one),
        "the N+1 batch reads at N+1, not at the clock"
    );
    assert_eq!(
        super::fanout::solve_read_anchor(&work_reorged.block, BLOCK),
        ReadAnchor::from(reorged),
        "the replacement block is a different identity at the same height"
    );
    assert_ne!(
        super::fanout::solve_read_anchor(&work_n_plus_one.block, BLOCK),
        super::fanout::solve_read_anchor(&work_reorged.block, BLOCK),
        "a same-height reorg can never share the abandoned branch's memo"
    );

    // An item with no exact anchor reads at its promoted block, unfenced.
    let unanchored = super::tests::ctx(&provider, &deployment);
    assert_eq!(
        super::fanout::solve_read_anchor(&unanchored.block, BLOCK),
        ReadAnchor::unresolved(BLOCK),
        "an anchor-less item degrades to a cold number-only anchor"
    );
}

/// The selection is a QUERY, never a producer: a head that never arrived on
/// the canonical-head edge takes the legacy lane, and the query spends NO
/// read at all — the anchor is the caller's solve identity, not something
/// to resolve.
#[test]
fn dispatch_never_prepares_a_bal_and_a_never_delivered_head_takes_the_legacy_lane() {
    let recorder = DeltaRecorder::default();
    recorder.serve_head(BLOCK, B256::new([0xa1; 32]), B256::new([0xa0; 32]));
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (selection, wire) = std::thread::spawn(move || {
        rt.block_on(async {
            let selection = select_dispatch_storage(
                &provider,
                &delta_cache(),
                ReadAnchor::identified(BLOCK, B256::new([0xa1; 32])),
            )
            .await;
            (selection, rec.wire())
        })
    })
    .join()
    .expect("selection thread");

    assert!(!selection.is_delta(), "an undelivered head serves nothing");
    assert_eq!(selection.outcome.reason(), Some("undelivered"));
    assert_eq!(recorder.bal_requests(), 0, "the selection prepares no BAL");
    assert!(
        wire.is_empty(),
        "the query resolves no identity, so it dispatches nothing: {wire:#?}"
    );
}

/// A fan-out at the exact in-flight head joins that head's EXISTING
/// preparation and waits for its terminal settle — no timer, no fallback
/// label — and the selection resolves DELTA once the gated fetch is
/// released. The selection's `wait` wall rides along as a diagnostic only;
/// the release-gated transition is the proof.
#[test]
fn a_same_block_in_flight_head_waits_for_the_settle_and_resolves_delta() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (selection, fetches) = join_bounded(std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;

            // The head edge delivers and starts the preparation against a
            // GATED endpoint: the fetch is genuinely in flight and only
            // the test's release ends it.
            rec.defer_bal();
            let ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));
            let head = Arc::clone(&driver);
            let prepared = tokio::spawn(async move { head.advance(ticket, &[]).await });
            wait_bal_in_flight(&rec).await;
            let fetches_before = rec.bal_requests();

            let mut selection = Box::pin(select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, child),
            ));
            assert_waits(&mut selection).await;

            rec.release_bal();
            let selection = tokio::time::timeout(TEST_TIMEOUT, selection)
                .await
                .expect("the wait ends on the settle, never on a timer");
            prepared.await.expect("the head's preparation settles");
            (selection, rec.bal_requests() - fetches_before)
        })
    }));

    assert_eq!(selection.outcome, StorageSelectionOutcome::Ready);
    assert!(
        selection.is_delta(),
        "the settled head answers through its generation (waited {:?})",
        selection.wait
    );
    assert_eq!(
        fetches, 1,
        "the waiter joined the one background fetch instead of duplicating it"
    );
}

/// The same wait at the fan-out seam: the dispatch's ONE selection future
/// joins the in-flight preparation before the storage view exists, so the
/// fan-out reads DELTA and pays NO prefetch batch. The wait transition
/// itself is pinned at the selection seam; here the fan-out's shape is
/// what must hold — one shared fetch and no fallback batch.
#[test]
fn an_in_flight_head_resolves_delta_and_the_fan_out_pays_no_prefetch_batch() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (batches, fetches, outcome) = join_bounded(std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;

            // The claim is live and its fetch parked on the gate; the
            // release runs beside the fan-out so the fetch stays the one
            // background work the fan-out joins.
            rec.defer_bal();
            let ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));
            let head = Arc::clone(&driver);
            let prepared = tokio::spawn(async move { head.advance(ticket, &[]).await });
            wait_bal_in_flight(&rec).await;
            // The baselines precede the release: exactly one BAL answer —
            // the subject fetch's — happens inside the measured window.
            let fetches_before = rec.bal_requests();
            let batches_before = rec.storage_batches();
            let releaser = {
                let rec = rec.clone();
                tokio::spawn(async move {
                    rec.release_bal();
                })
            };

            let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));
            let cands = vec![
                super::tests::candidate(70, 1_000_000_000_000_000_000u128, 1_000),
                super::tests::candidate(71, 1_000_000_000_000_000_000u128, 1_000),
            ];
            let suppression = Arc::new(Mutex::new(PathSuppression::new()));
            let divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
            let fot = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
            let bot_state = Arc::new(StateLock::new(BotState::new()));
            let based_on = degenbot_core::canonical_head::ChainAnchor::new(1, BLOCK, child, root)
                .expect("the scripted head names its whole identity");
            let outcome = dispatch_test_leaf(
                cands,
                &super::tests::ctx_anchored(&provider, &deployment, Some(based_on)),
                &suppression,
                BLOCK,
                0,
                &divergence,
                &fot,
                Some(bot_state),
                Some(cache),
            );
            releaser.await.expect("the release task ends");
            prepared.await.expect("the head's preparation settles");
            (
                rec.storage_batches() - batches_before,
                rec.bal_requests() - fetches_before,
                outcome,
            )
        })
    }));

    assert_eq!(
        batches, 0,
        "a ready generation answers: the fan-out pays no prefetch batch"
    );
    assert_eq!(
        fetches, 1,
        "one background fetch, joined by the fan-out and never repeated"
    );
    assert_eq!(outcome.candidate_count, 2, "the batch was simulated");
}

/// The previous anchor does NOT wait: while the current head's fetch is
/// parked on the closed gate, a selection at the anchor the installed head
/// replaced resolves from the generation that was installed there.
#[test]
fn the_previous_block_does_not_wait_while_the_current_head_is_in_flight() {
    let recorder = DeltaRecorder::default();
    let genesis = B256::new([0x90; 32]);
    let grandparent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 2, grandparent, genesis);
    recorder.serve_head(BLOCK - 1, root, grandparent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (selection,) = join_bounded(std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 2, grandparent), genesis),
            )
            .await;
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), grandparent),
            )
            .await;
            rec.defer_bal();
            let ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));
            let head = Arc::clone(&driver);
            let prepared = tokio::spawn(async move { head.advance(ticket, &[]).await });
            wait_bal_in_flight(&rec).await;

            // The gate stays closed: resolving at all inside these drive
            // steps is the proof that the previous anchor never waits.
            let mut selection = Box::pin(select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK - 1, root),
            ));
            let selection = drive_to_resolution(&mut selection).await;
            rec.release_bal();
            prepared.await.expect("the head's preparation settles");
            (selection,)
        })
    }));

    assert_eq!(selection.outcome, StorageSelectionOutcome::Ready);
    assert!(selection.is_delta());
    assert_eq!(selection.anchor, ReadAnchor::identified(BLOCK - 1, root));
}

/// An explicit terminal failure waits ONCE and then falls back for real:
/// the selection joins the in-flight preparation, resolves on its
/// settle-cold result with the real reason, and the legacy memo + prefetch
/// lane works — serving no parent value.
#[test]
fn an_explicit_failure_waits_once_then_the_legacy_prefetch_lane_works() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (selection, batches, fetches, candidate_count) =
        join_bounded(std::thread::spawn(move || {
            rt.block_on(async {
                let cache = delta_cache();
                let driver = session_driver(&cache, &provider);
                settle_head(
                    &driver,
                    anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
                )
                .await;

                // The list this head is preparing cannot be read, and the
                // fetch is gated: one wait, one real terminal, one
                // fallback.
                rec.defer_bal();
                rec.set_bal_payload(vec![0xff, 0x00]);
                let ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));
                let head = Arc::clone(&driver);
                let prepared = tokio::spawn(async move { head.advance(ticket, &[]).await });
                wait_bal_in_flight(&rec).await;

                let mut selection = Box::pin(select_dispatch_storage(
                    &provider,
                    &cache,
                    ReadAnchor::identified(BLOCK, child),
                ));
                assert_waits(&mut selection).await;

                rec.release_bal();
                let selection = tokio::time::timeout(TEST_TIMEOUT, selection)
                    .await
                    .expect("the settle-cold result is a real terminal outcome");
                prepared.await.expect("the head's preparation settles");

                // The fallback is the shipped lane: the legacy prefetch
                // batch and the on-demand reads work exactly as OFF.
                let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));
                let cands = vec![
                    super::tests::candidate(70, 1_000_000_000_000_000_000u128, 1_000),
                    super::tests::candidate(71, 1_000_000_000_000_000_000u128, 1_000),
                ];
                let suppression = Arc::new(Mutex::new(PathSuppression::new()));
                let divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
                let fot = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
                let bot_state = Arc::new(StateLock::new(BotState::new()));
                let fetches_before = rec.bal_requests();
                let batches_before = rec.storage_batches();
                let outcome = dispatch_test_leaf(
                    cands,
                    &super::tests::ctx(&provider, &deployment),
                    &suppression,
                    BLOCK,
                    0,
                    &divergence,
                    &fot,
                    Some(bot_state),
                    Some(cache),
                );
                (
                    selection,
                    rec.storage_batches() - batches_before,
                    rec.bal_requests() - fetches_before,
                    outcome.candidate_count,
                )
            })
        }));

    assert!(!selection.is_delta(), "a settle-cold head serves nothing");
    assert_eq!(selection.outcome.reason(), Some("bal-unreadable"));
    assert_eq!(batches, 1, "the legacy prefetch lane works on the fallback");
    assert_eq!(
        fetches, 0,
        "the settled-cold fallback requests no BAL of its own"
    );
    assert_eq!(candidate_count, 2);
}

/// A preparation dropped without settling is terminal at the dispatch
/// seam: the selection resolves LEGACY with the `abandoned` reason — no
/// retry, no stranded wait — and a selection arriving after the
/// abandonment resolves immediately too.
#[test]
fn an_abandoned_preparation_resolves_the_selection_on_the_legacy_lane_with_the_abandoned_reason() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    join_bounded(std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;
            let fetches_before = rec.bal_requests();

            // The head edge delivers and claims the preparation; the
            // fetch is gated so the claim is observably live, and the
            // cancel side owns its end.
            rec.defer_bal();
            let ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));
            let head = Arc::clone(&driver);
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
            let prepared = tokio::spawn(async move {
                let mut prepare = Box::pin(head.advance(ticket, &[]));
                tokio::select! {
                    _ = &mut prepare => {}
                    _ = cancel_rx => {}
                }
                // Cancelling drops the preparation here: the claim is
                // released and its abandonment published before this task
                // ends.
            });
            wait_bal_in_flight(&rec).await;

            let mut selection = Box::pin(select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, child),
            ));
            assert_waits(&mut selection).await;

            // The claim is dropped without settling anything.
            cancel_tx.send(()).expect("the test holds the cancel side");
            prepared.await.expect("the cancelled preparation task ends");
            let selection = tokio::time::timeout(TEST_TIMEOUT, selection)
                .await
                .expect("the abandonment is terminal: no waiter strands");

            assert!(
                !selection.is_delta(),
                "the fan-out falls back to the legacy lane (waited {:?})",
                selection.wait
            );
            assert_eq!(selection.outcome.reason(), Some("abandoned"));

            // A selection arriving after the abandonment resolves
            // immediately: nothing is left to wait for.
            let mut late = Box::pin(select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, child),
            ));
            let late = drive_to_resolution(&mut late).await;
            assert_eq!(late.outcome.reason(), Some("abandoned"));
            assert_eq!(
                rec.bal_requests() - fetches_before,
                0,
                "the abandoned fetch never answered"
            );
        });
    }));
}

/// A delivered head nothing ever claimed is terminal too: the selection
/// resolves `abandoned` — it never parks on a preparation that does not
/// exist.
#[test]
fn a_delivered_head_nothing_prepared_resolves_the_selection_with_the_abandoned_reason() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (reason, is_delta, fetches) = join_bounded(std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;
            let fetches_before = rec.bal_requests();
            let _ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));

            let mut selection = Box::pin(select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, child),
            ));
            let selection = drive_to_resolution(&mut selection).await;
            (
                selection.outcome.reason().map(str::to_owned),
                selection.is_delta(),
                rec.bal_requests() - fetches_before,
            )
        })
    }));

    assert!(!is_delta, "a head nothing prepared serves nothing");
    assert_eq!(reason.as_deref(), Some("abandoned"));
    assert_eq!(fetches, 0, "no preparation ran, so no fetch happened");
}

/// The fan-out's own fallback on an abandoned preparation: the legacy
/// prefetch lane answers with the `abandoned` label, exactly as the other
/// terminal cold outcomes do.
#[test]
fn an_abandoned_preparation_takes_the_fan_out_to_the_legacy_lane_with_the_abandoned_reason() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (batches, fetches, candidate_count) = join_bounded(std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;

            rec.defer_bal();
            let ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));
            let head = Arc::clone(&driver);
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
            let prepared = tokio::spawn(async move {
                let mut prepare = Box::pin(head.advance(ticket, &[]));
                tokio::select! {
                    _ = &mut prepare => {}
                    _ = cancel_rx => {}
                }
            });
            wait_bal_in_flight(&rec).await;
            cancel_tx.send(()).expect("the test holds the cancel side");
            prepared.await.expect("the cancelled preparation task ends");

            // The fallback is the shipped lane: the legacy prefetch batch
            // and the on-demand reads work exactly as OFF.
            let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));
            let cands = vec![
                super::tests::candidate(70, 1_000_000_000_000_000_000u128, 1_000),
                super::tests::candidate(71, 1_000_000_000_000_000_000u128, 1_000),
            ];
            let suppression = Arc::new(Mutex::new(PathSuppression::new()));
            let divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
            let fot = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
            let bot_state = Arc::new(StateLock::new(BotState::new()));
            let fetches_before = rec.bal_requests();
            let batches_before = rec.storage_batches();
            let outcome = dispatch_test_leaf(
                cands,
                &super::tests::ctx(&provider, &deployment),
                &suppression,
                BLOCK,
                0,
                &divergence,
                &fot,
                Some(bot_state),
                Some(cache),
            );
            (
                rec.storage_batches() - batches_before,
                rec.bal_requests() - fetches_before,
                outcome.candidate_count,
            )
        })
    }));

    assert_eq!(batches, 1, "the legacy prefetch lane works on the fallback");
    assert_eq!(
        fetches, 0,
        "the abandoned fallback requests no BAL of its own"
    );
    assert_eq!(candidate_count, 2);
}

/// Duplicate fan-outs at one in-flight head join ONE terminal completion and
/// duplicate no RPC: two concurrent selections wait together and both
/// resolve delta from the same settled generation.
#[test]
fn duplicate_fan_outs_join_one_completion_without_duplicate_bal() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (first, second, fetches, batches) = join_bounded(std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;
            rec.defer_bal();
            let ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, child), root));
            let head = Arc::clone(&driver);
            let prepared = tokio::spawn(async move { head.advance(ticket, &[]).await });
            wait_bal_in_flight(&rec).await;

            let fetches_before = rec.bal_requests();
            let batches_before = rec.storage_batches();
            let mut first = Box::pin(select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, child),
            ));
            let mut second = Box::pin(select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, child),
            ));
            assert_waits(&mut first).await;
            assert_waits(&mut second).await;

            rec.release_bal();
            let (first, second) =
                tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(first, second) })
                    .await
                    .expect("both fan-outs wake on the one completion");
            prepared.await.expect("the head's preparation settles");
            (
                first,
                second,
                rec.bal_requests() - fetches_before,
                rec.storage_batches() - batches_before,
            )
        })
    }));

    assert_eq!(first.outcome, StorageSelectionOutcome::Ready);
    assert_eq!(second.outcome, StorageSelectionOutcome::Ready);
    let (FanOutStorage::Delta(one), FanOutStorage::Delta(two)) = (&first.storage, &second.storage)
    else {
        panic!("both fan-outs read through the delta generation");
    };
    assert!(
        Arc::ptr_eq(one, two),
        "both fan-outs share the ONE settled generation"
    );
    assert_eq!(
        fetches, 1,
        "two fan-outs, one fetch: the join duplicates no BAL"
    );
    assert_eq!(batches, 0, "and no prefetch batch on either");
}

/// OFF is the shipped posture: the legacy memo + prefetch lane unchanged,
/// and NOT ONE BAL request — the session installs no head driver.
#[test]
fn the_opt_in_off_makes_no_bal_request_and_keeps_the_prefetch_lane() {
    let recorder = DeltaRecorder::default();
    recorder.serve_head(BLOCK, B256::new([0xa1; 32]), B256::new([0xa0; 32]));
    let provider = provider(&recorder);
    let rt = runtime();
    let recorder_thread = recorder.clone();
    let (selection,) = std::thread::spawn(move || {
        rt.block_on(async {
            let cache = empty_cache();
            let selection = select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, B256::new([0xa1; 32])),
            )
            .await;
            (selection,)
        })
    })
    .join()
    .expect("selection thread");

    assert_eq!(selection.outcome, StorageSelectionOutcome::Disabled);
    assert!(!selection.is_delta(), "OFF reads through the legacy memo");
    assert_eq!(
        selection.anchor,
        ReadAnchor::identified(BLOCK, B256::new([0xa1; 32])),
        "the legacy anchor is the caller's exact solve identity"
    );
    assert_eq!(recorder_thread.bal_requests(), 0, "no BAL while disabled");
    assert_eq!(
        recorder_thread.head_reads(),
        0,
        "the query resolves no identity of its own"
    );
}

/// A head the pipeline delivered and settled READY answers the fan-out, and
/// the selection spends NO traffic at all: no BAL request, no prefetch batch,
/// and no identity read — the caller already named the exact anchor, so the
/// query has nothing to resolve.
#[test]
fn dispatch_selects_delta_when_the_head_settled_ready_and_pays_no_prefetch_batch() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (selection, hub_is_the_generation, bal_before, bal_after, wire) =
        std::thread::spawn(move || {
            rt.block_on(async {
                let cache = delta_cache();
                let driver = session_driver(&cache, &provider);
                // The canonical-head pipeline, two consecutive heads.
                settle_head(
                    &driver,
                    anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
                )
                .await;
                settle_head(
                    &driver,
                    anchored(ReadAnchor::identified(BLOCK, child), root),
                )
                .await;
                let bal_before = rec.bal_requests();
                rec.clear_wire();
                let selection = select_dispatch_storage(
                    &provider,
                    &cache,
                    ReadAnchor::identified(BLOCK, child),
                )
                .await;
                let wire = rec.wire();
                let settled = driver.snapshot(ReadAnchor::identified(BLOCK, child));
                let hub_is_the_generation = match &selection.storage {
                    FanOutStorage::Delta(hub) => Arc::ptr_eq(hub, &settled.hub),
                    FanOutStorage::Legacy => false,
                };
                (
                    selection,
                    hub_is_the_generation,
                    bal_before,
                    rec.bal_requests(),
                    wire,
                )
            })
        })
        .join()
        .expect("selection thread");

    assert_eq!(selection.outcome, StorageSelectionOutcome::Ready);
    assert!(
        selection.is_delta(),
        "a settled head answers through its hub"
    );
    assert_eq!(
        selection.anchor,
        ReadAnchor::identified(BLOCK, child),
        "the head's own exact anchor"
    );
    assert!(
        hub_is_the_generation,
        "the fan-out reads the settled generation, never a copy of it"
    );
    assert_eq!(
        bal_after, bal_before,
        "the selection requests no BAL: the pipeline fetched it"
    );
    assert!(
        wire.is_empty(),
        "no identity read, no prefetch batch and no BAL: {wire:#?}"
    );
}

/// A fan-out whose candidates were solved one block behind the head reads the
/// exact PREVIOUS generation — the whole reason the driver keeps one previous
/// anchor — while a two-block lag stays cold: the window is two consecutive
/// anchors, never a retention policy.
#[test]
fn a_lagging_fan_out_anchor_reads_the_previous_generation_and_a_two_block_lag_does_not() {
    let recorder = DeltaRecorder::default();
    let genesis = B256::new([0xa0; 32]);
    let grandparent = B256::new([0xa1; 32]);
    let parent = B256::new([0xb1; 32]);
    let child = B256::new([0xc1; 32]);
    recorder.serve_head(BLOCK - 2, grandparent, genesis);
    recorder.serve_head(BLOCK - 1, parent, grandparent);
    recorder.serve_head(BLOCK, child, parent);
    let provider = provider(&recorder);
    let rt = runtime();
    let (lagging, two_below) = std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            // Three consecutive heads: the first settles cold (no parent),
            // the second carries it, and the third carries the second.
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 2, grandparent), genesis),
            )
            .await;
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, parent), grandparent),
            )
            .await;
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK, child), parent),
            )
            .await;
            let lagging = select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK - 1, parent),
            )
            .await;
            let two_below = select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK - 2, grandparent),
            )
            .await;
            (lagging, two_below)
        })
    })
    .join()
    .expect("selection thread");

    assert_eq!(
        lagging.outcome,
        StorageSelectionOutcome::Ready,
        "the anchor the installed head replaced still answers"
    );
    assert!(lagging.is_delta());
    assert_eq!(lagging.anchor, ReadAnchor::identified(BLOCK - 1, parent));
    assert!(
        !two_below.is_delta(),
        "two blocks below the installed head is outside the window"
    );
    assert_eq!(two_below.outcome.reason(), Some("undelivered"));
}

/// A head that SETTLED cold because its lineage could not be carried answers
/// the fan-out with the collapsed label — the detail behind it lives on the
/// head's own telemetry row, never on the selection's closed label.
#[test]
fn a_lineage_refused_head_takes_the_legacy_path_with_its_reason() {
    let recorder = DeltaRecorder::default();
    recorder.serve_head(BLOCK, B256::new([0xa1; 32]), B256::new([0xa0; 32]));
    let provider = provider(&recorder);
    let rt = runtime();
    let selection = std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            // The session's first head: no installed parent to carry.
            let outcome = settle_head(
                &driver,
                anchored(
                    ReadAnchor::identified(BLOCK, B256::new([0xa1; 32])),
                    B256::new([0xa0; 32]),
                ),
            )
            .await;
            assert!(
                matches!(outcome, HeadOutcome::Settled(_)),
                "the head settled, cold"
            );
            select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, B256::new([0xa1; 32])),
            )
            .await
        })
    })
    .join()
    .expect("selection thread");

    assert!(
        !selection.is_delta(),
        "a lineage-refused head serves nothing"
    );
    assert_eq!(selection.outcome.reason(), Some("lineage-refused"));
}

/// Repeated fan-outs at the same exact anchor share the ONE settled
/// generation and repeat no BAL work — and they deliver nothing: the driver's
/// repeat counter stays put, because the query has no delivery to repeat.
#[test]
fn a_ready_head_answers_the_fanout_and_repeats_without_new_bal_work() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (settled, repeated, bal_before, bal_after, deliveries, repeats) =
        std::thread::spawn(move || {
            rt.block_on(async {
                let cache = delta_cache();
                let driver = session_driver(&cache, &provider);
                settle_head(
                    &driver,
                    anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
                )
                .await;
                settle_head(
                    &driver,
                    anchored(ReadAnchor::identified(BLOCK, child), root),
                )
                .await;
                let stats_before = driver.stats();
                let bal_before = rec.bal_requests();
                let settled = select_dispatch_storage(
                    &provider,
                    &cache,
                    ReadAnchor::identified(BLOCK, child),
                )
                .await;
                let repeated = select_dispatch_storage(
                    &provider,
                    &cache,
                    ReadAnchor::identified(BLOCK, child),
                )
                .await;
                let stats_after = driver.stats();
                (
                    settled,
                    repeated,
                    bal_before,
                    rec.bal_requests(),
                    stats_after.delivered - stats_before.delivered,
                    stats_after.repeated - stats_before.repeated,
                )
            })
        })
        .join()
        .expect("selection thread");

    assert_eq!(settled.outcome, StorageSelectionOutcome::Ready);
    assert_eq!(
        settled.anchor,
        ReadAnchor::identified(BLOCK, child),
        "the head's own exact anchor"
    );
    assert_eq!(repeated.outcome, StorageSelectionOutcome::Ready);
    assert_eq!(
        bal_after, bal_before,
        "a repeated fan-out at the same exact anchor repeats no BAL work"
    );
    assert_eq!(
        (deliveries, repeats),
        (0, 0),
        "the query delivers nothing and repeats nothing: the head edge is the only producer"
    );
    match (&settled.storage, &repeated.storage) {
        (FanOutStorage::Delta(a), FanOutStorage::Delta(b)) => assert!(
            Arc::ptr_eq(a, b),
            "both fan-outs share the ONE settled generation"
        ),
        _ => panic!("both fan-outs must read through the delta generation"),
    }
}

/// A list the node cannot serve (the endpoint is unsupported) settles COLD
/// on an otherwise consecutive head: the legacy lane answers and the reason
/// is reported.
#[test]
fn an_unsupported_bal_endpoint_takes_the_legacy_path_with_its_reason() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (selection, bal, wire) = std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;
            rec.set_bal_mode(BalMode::Unsupported);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK, child), root),
            )
            .await;
            let selection =
                select_dispatch_storage(&provider, &cache, ReadAnchor::identified(BLOCK, child))
                    .await;
            (selection, rec.bal_requests(), rec.wire())
        })
    })
    .join()
    .expect("selection thread");

    assert!(
        !selection.is_delta(),
        "an unreadable list serves no parent value: the legacy lane answers"
    );
    assert_eq!(selection.outcome.reason(), Some("bal-unreadable"));
    let bal_wire: Vec<&str> = wire
        .iter()
        .filter_map(|request| request.split(' ').next())
        .filter(|method| {
            *method == "debug_getRawBlockAccessList" || *method == "eth_getBlockAccessList"
        })
        .collect();
    assert_eq!(
        bal_wire,
        vec![
            "debug_getRawBlockAccessList",
            "debug_getRawBlockAccessList",
            "eth_getBlockAccessList",
        ],
        "the serving head fetched the raw list once; the unsupported head paid the \
             refused raw request and then the refused official JSON fallback it selected, \
             and the query fetched nothing: {wire:#?}"
    );
    assert_eq!(
        bal, 3,
        "BOTH official methods count as BAL fetches: one serving fetch, then the \
             refused raw request plus its JSON fallback, and none from the query"
    );
}

/// A same-height reorg is a DIFFERENT head: the replacement's own BAL is
/// what a later fan-out reads against, never the abandoned branch's
/// generation, and a candidate already holding the older generation keeps
/// reading it.
#[test]
fn a_same_height_reorg_selects_the_replacement_branch() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    let replacement = B256::new([0xb2; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let (held, after, bal) = std::thread::spawn(move || {
        rt.block_on(async {
            let cache = delta_cache();
            let driver = session_driver(&cache, &provider);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
            )
            .await;
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK, child), root),
            )
            .await;
            let settled =
                select_dispatch_storage(&provider, &cache, ReadAnchor::identified(BLOCK, child))
                    .await;
            let held = match &settled.storage {
                FanOutStorage::Delta(hub) => Arc::clone(hub),
                FanOutStorage::Legacy => panic!("the consecutive head settled ready"),
            };
            // Same height, different canonical block: the replacement head
            // arrives on the head edge and supersedes the settled one.
            rec.serve_head(BLOCK, replacement, root);
            settle_head(
                &driver,
                anchored(ReadAnchor::identified(BLOCK, replacement), root),
            )
            .await;
            let after = select_dispatch_storage(
                &provider,
                &cache,
                ReadAnchor::identified(BLOCK, replacement),
            )
            .await;
            (held, after, rec.bal_requests())
        })
    })
    .join()
    .expect("selection thread");

    assert_eq!(
        held.anchor(),
        ReadAnchor::identified(BLOCK, child),
        "the generation a candidate already holds stays pinned at its own head"
    );
    assert_eq!(
        after.anchor,
        ReadAnchor::identified(BLOCK, replacement),
        "the replacement block's own anchor, never the abandoned one"
    );
    assert!(
        !after.is_delta(),
        "the abandoned branch's parent chain is never carried into the replacement"
    );
    assert_eq!(after.outcome.reason(), Some("lineage-refused"));
    assert_eq!(bal, 3, "the replacement pays its own attempt");
}

/// The fan-out's wire signature, OFF versus ON: OFF pays the legacy prefetch
/// batch and no BAL; a head the canonical-head edge never delivered leaves the
/// fan-out on the same batch and still pays no BAL (the pipeline owns the
/// fetch); a READY head reads through its generation and pays NO prefetch
/// batch. Every run's verdicts are identical — the selection changes the
/// reads, never the outcome.
#[test]
fn the_storage_selection_changes_the_reads_and_never_the_verdict() {
    let recorder = DeltaRecorder::default();
    let parent = B256::new([0xa0; 32]);
    let root = B256::new([0xa1; 32]);
    let child = B256::new([0xb1; 32]);
    recorder.serve_head(BLOCK - 1, root, parent);
    recorder.serve_head(BLOCK, child, root);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();

    let (off, cold, off_batches, cold_batches, ready_batches, ready, bal_before, bal_after) =
        std::thread::spawn(move || {
            rt.block_on(async {
                let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));
                let cands = vec![
                    super::tests::candidate(70, 1_000_000_000_000_000_000u128, 1_000),
                    super::tests::candidate(71, 1_000_000_000_000_000_000u128, 1_000),
                ];
                let suppression = Arc::new(Mutex::new(PathSuppression::new()));
                let divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
                let fot = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
                let bot_state = Arc::new(StateLock::new(BotState::new()));
                let ctx = super::tests::ctx_anchored(&provider, &deployment, Some(child_anchor()));
                let run =
                    |cands: Vec<crate::DispatchCandidate>,
                     cache: Option<Arc<RwLock<WarmCodeCacheInner>>>| {
                        dispatch_test_leaf(
                            cands,
                            &ctx,
                            &suppression,
                            BLOCK,
                            0,
                            &divergence,
                            &fot,
                            Some(Arc::clone(&bot_state)),
                            cache,
                        )
                    };

                // OFF: the shipped posture.
                let off = run(cands.clone(), Some(WarmCodeCacheInner::shared_default()));
                let off_batches = rec.storage_batches();

                // ON with no head delivered: `undelivered`, the legacy batch,
                // and no BAL — the fan-out generates nothing.
                let warm = WarmCodeCacheInner::shared_with_delta_dispatch(
                    DeltaDispatchConfig::development(),
                );
                let cold = run(cands.clone(), Some(Arc::clone(&warm)));
                let cold_batches = rec.storage_batches() - off_batches;

                // The canonical-head pipeline settles the two consecutive
                // heads off the fan-out's path; the child carries, so the
                // ready generation answers and no prefetch batch is dispatched.
                let driver = session_driver(&warm, &provider);
                settle_head(
                    &driver,
                    anchored(ReadAnchor::identified(BLOCK - 1, root), parent),
                )
                .await;
                settle_head(
                    &driver,
                    anchored(ReadAnchor::identified(BLOCK, child), root),
                )
                .await;
                let bal_before = rec.bal_requests();
                let ready = run(cands, Some(warm));
                let bal_after = rec.bal_requests();
                let ready_batches = rec.storage_batches() - off_batches - cold_batches;
                (
                    off,
                    cold,
                    off_batches,
                    cold_batches,
                    ready_batches,
                    ready,
                    bal_before,
                    bal_after,
                )
            })
        })
        .join()
        .expect("fan-out thread");

    assert_eq!(off_batches, 1, "OFF pays the legacy prefetch batch");
    assert_eq!(
        cold_batches, 1,
        "an undelivered head falls back to the SAME batch"
    );
    assert_eq!(
        ready_batches, 0,
        "a ready head reads through its generation and pays no prefetch"
    );
    assert_eq!(
        bal_after, bal_before,
        "the ready fan-out requested no BAL: the pipeline had already settled it"
    );
    assert_eq!(cold.candidate_count, off.candidate_count);

    // Verdict identity at the dispatch seam.
    assert_eq!(off.candidate_count, ready.candidate_count);
    assert_eq!(off.fail_count, ready.fail_count);
    assert_eq!(off.exception_count, ready.exception_count);
    assert_eq!(
        off.gas_profitable.len() + off.gas_unprofitable.len(),
        ready.gas_profitable.len() + ready.gas_unprofitable.len()
    );
    assert_eq!(
        off.fail_buckets.get("empty"),
        ready.fail_buckets.get("empty")
    );
    assert_eq!(off.fail_buckets.get("empty"), 2);
}

/// The scripted chain both parity pins run on: `BLOCK - 1` built on
/// [`PARENT`], and `BLOCK` built on it.
const PARENT: B256 = B256::new([0xa0; 32]);
const ROOT: B256 = B256::new([0xa1; 32]);
const CHILD: B256 = B256::new([0xb1; 32]);

/// One fan-out's verdict surface, per candidate: the gas bucket it landed in
/// or the failure bucket that claimed it, plus the priced figures that decide
/// it. Two lanes agree only when every row matches.
fn verdicts(outcome: &DispatchOutcome) -> Vec<(CandidateId, String)> {
    let mut rows: Vec<(CandidateId, String)> = outcome
        .gas_profitable
        .iter()
        .map(|result| {
            (
                result.candidate_id,
                format!(
                    "profitable gross={} net={} gas={} passed={}",
                    result.gross_profit, result.net_profit, result.gas_used, result.passed
                ),
            )
        })
        .chain(outcome.gas_unprofitable.iter().map(|result| {
            (
                result.candidate_id,
                format!(
                    "unprofitable gross={} net={} gas={} passed={}",
                    result.gross_profit, result.net_profit, result.gas_used, result.passed
                ),
            )
        }))
        .chain(
            outcome
                .failures
                .iter()
                .map(|failure| (failure.candidate_id, failure.bucket.clone())),
        )
        .collect();
    rows.sort();
    rows
}

/// The candidates both lanes simulate: two different sizes, so a lane's cap
/// or pre-filter cannot pass for parity by accident.
/// The scripted chain's head anchor: `BLOCK` built on `ROOT`.
fn child_anchor() -> degenbot_core::canonical_head::ChainAnchor {
    degenbot_core::canonical_head::ChainAnchor::new(1, BLOCK, CHILD, ROOT)
        .expect("the scripted head names its whole identity")
}

fn parity_candidates() -> Vec<DispatchCandidate> {
    vec![
        super::tests::candidate(70, 1_000_000_000_000_000_000u128, 1_000),
        super::tests::candidate(71, 500_000_000_000_000_000u128, 25),
    ]
}

/// The session-scoped handles one fan-out mutates.
struct FanOutFilters {
    suppression: Arc<Mutex<PathSuppression>>,
    divergence: Arc<Mutex<crate::PoolDivergence>>,
    fot: Arc<Mutex<crate::FeeOnTransferRegistry>>,
    bot_state: Arc<StateLock<BotState>>,
}

/// Fresh handles per lane, so one lane's suppression/divergence feedback
/// cannot reach the other's run.
fn fresh_filters() -> FanOutFilters {
    FanOutFilters {
        suppression: Arc::new(Mutex::new(PathSuppression::new())),
        divergence: Arc::new(Mutex::new(crate::PoolDivergence::new())),
        fot: Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new())),
        bot_state: Arc::new(StateLock::new(BotState::new())),
    }
}

/// One fan-out over [`parity_candidates`] at [`BLOCK`], through `cache` —
/// `None` being the shipped per-call degrade.
fn parity_fan_out(
    provider: &AlloyProvider,
    deployment: &SimulationDeployment,
    cache: Option<Arc<RwLock<WarmCodeCacheInner>>>,
) -> DispatchOutcome {
    let filters = fresh_filters();
    dispatch_test_leaf(
        parity_candidates(),
        &super::tests::ctx_anchored(provider, deployment, Some(child_anchor())),
        &filters.suppression,
        BLOCK,
        0,
        &filters.divergence,
        &filters.fot,
        Some(filters.bot_state),
        cache,
    )
}

/// The session's armed pipeline, with the chain settled on the ONE driver the
/// fan-out's selection reads.
async fn settle_the_chain(
    provider: &AlloyProvider,
    warm: &Arc<RwLock<WarmCodeCacheInner>>,
) -> Arc<BalHeadDriver> {
    let pipeline = warm.read().bal_head_pipeline().expect("the opt-in is on");
    warm.read().arm_bal_heads(provider);
    assert!(pipeline.is_armed(), "the pipeline sees every accepted head");
    let driver = pipeline.driver().expect("arming installs the driver");
    assert!(
        Arc::ptr_eq(
            &driver,
            &warm
                .read()
                .delta_heads(provider)
                .expect("the session has one driver")
        ),
        "the pipeline and the fan-out share the ONE session driver"
    );
    let root_ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK - 1, ROOT), PARENT));
    assert!(
        matches!(
            driver.advance(root_ticket, &[]).await,
            HeadOutcome::Settled(_)
        ),
        "the parent head settled"
    );
    let child_ticket = driver.deliver(anchored(ReadAnchor::identified(BLOCK, CHILD), ROOT));
    assert!(
        matches!(
            driver.advance(child_ticket, &[]).await,
            HeadOutcome::Settled(_)
        ),
        "the head the fan-out anchors at settled"
    );
    assert_eq!(
        driver
            .snapshot(ReadAnchor::identified(BLOCK, CHILD))
            .readiness,
        HeadReadiness::Ready,
        "and it answers ready before any candidate runs"
    );
    driver
}

/// What one ON-versus-OFF comparison observed: both outcomes, plus the lane
/// evidence that says the ON fan-out read the settled generation.
struct LaneEvidence {
    off: DispatchOutcome,
    on: DispatchOutcome,
    bal_before_fanout: u64,
    bal_after_fanout: u64,
    ready_views_before: u64,
    ready_views_after: u64,
    delivered: u64,
    repeated: u64,
}

/// Run the same candidate list OFF (the session cache without the opt-in),
/// then ON (the same cache with the pipeline armed and its chain settled).
async fn on_and_off_lanes(provider: &AlloyProvider, recorder: &DeltaRecorder) -> LaneEvidence {
    let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));
    let off = parity_fan_out(
        provider,
        &deployment,
        Some(WarmCodeCacheInner::shared_default()),
    );
    assert_eq!(recorder.bal_requests(), 0, "OFF requests no BAL, ever");

    let warm = WarmCodeCacheInner::shared_with_delta_dispatch(DeltaDispatchConfig::development());
    let driver = settle_the_chain(provider, &warm).await;
    let bal_before_fanout = recorder.bal_requests();
    let stats_before = driver.stats();
    let on = parity_fan_out(provider, &deployment, Some(Arc::clone(&warm)));
    let stats_after = driver.stats();
    LaneEvidence {
        off,
        on,
        bal_before_fanout,
        bal_after_fanout: recorder.bal_requests(),
        ready_views_before: stats_before.ready_views,
        ready_views_after: stats_after.ready_views,
        delivered: stats_after.delivered - stats_before.delivered,
        repeated: stats_after.repeated - stats_before.repeated,
    }
}

/// Candidate verdicts and failure buckets are identical with the pipeline ON
/// and OFF: the session's canonical-head pipeline is armed and has settled the
/// exact head before the fan-out, so the ON lane reads a delta generation
/// instead of the legacy memo — and not one verdict, failure bucket, or
/// exception moves.
///
/// The selection is the only difference between the lanes; the pipeline owns
/// the preparation the fan-out never pays.
#[test]
fn candidate_verdicts_and_failure_buckets_are_identical_with_the_pipeline_on_and_off() {
    let recorder = DeltaRecorder::default();
    recorder.serve_head(BLOCK - 1, ROOT, PARENT);
    recorder.serve_head(BLOCK, CHILD, ROOT);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let evidence = std::thread::spawn(move || rt.block_on(on_and_off_lanes(&provider, &rec)))
        .join()
        .expect("fan-out thread");
    let (off, on) = (&evidence.off, &evidence.on);

    assert_eq!(
        evidence.bal_before_fanout, 2,
        "the pipeline prepared and applied one list per head"
    );
    assert_eq!(
        evidence.bal_after_fanout, evidence.bal_before_fanout,
        "the ON fan-out resumed an already-settled head and requested no BAL"
    );
    assert_eq!(
        evidence.repeated, 0,
        "the fan-out delivers nothing: the head edge is the only producer"
    );
    assert_eq!(
        evidence.delivered, 0,
        "and it mints no delivery, so a fan-out can never manufacture a head"
    );
    assert!(
        evidence.ready_views_after > evidence.ready_views_before,
        "the fan-out read the settled generation ({} -> {} ready views)",
        evidence.ready_views_before,
        evidence.ready_views_after
    );

    assert_eq!(
        on.candidate_count, off.candidate_count,
        "the same candidates were simulated"
    );
    assert_eq!(on.fail_count, off.fail_count, "the same candidates failed");
    assert_eq!(
        on.exception_count, off.exception_count,
        "the same candidates raised"
    );
    assert_eq!(
        on.sim_ok_count(),
        off.sim_ok_count(),
        "the same candidates returned a result"
    );
    assert_eq!(on.suppressed_count, off.suppressed_count);
    assert_eq!(on.thin_dropped, off.thin_dropped);
    assert_eq!(on.divergent_dropped, off.divergent_dropped);
    assert_eq!(on.fot_dropped, off.fot_dropped);
    assert_eq!(on.stale_dropped, off.stale_dropped);
    assert_eq!(
        on.fail_buckets.buckets(),
        off.fail_buckets.buckets(),
        "the failure-bucket histogram is identical across the lanes"
    );
    assert_eq!(
        verdicts(on),
        verdicts(off),
        "every candidate's verdict — its bucket and its priced figures — is identical"
    );
    assert_eq!(
        verdicts(on).len(),
        off.candidate_count,
        "every simulated candidate produced exactly one verdict row"
    );
}

/// What one legacy-versus-OFF comparison observed: both outcomes and both
/// wire streams, so the OFF lane's traffic can be compared byte for byte.
struct OffLaneEvidence {
    legacy: DispatchOutcome,
    session: DispatchOutcome,
    legacy_wire: Vec<String>,
    session_wire: Vec<String>,
}

/// Run the same candidate list through the shipped legacy path (no session
/// cache at all) and through an OFF session (a session cache with no opt-in).
fn legacy_and_off_lanes(provider: &AlloyProvider, recorder: &DeltaRecorder) -> OffLaneEvidence {
    let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));

    recorder.clear_wire();
    let legacy = parity_fan_out(provider, &deployment, None);
    let legacy_wire = recorder.wire();

    let cache = WarmCodeCacheInner::shared_default();
    assert!(
        cache.read().bal_head_pipeline().is_none(),
        "an OFF session has no pipeline, so the stage surface installs no sink"
    );
    cache.read().arm_bal_heads(provider);
    assert!(
        cache.read().delta_heads(provider).is_none(),
        "and arming mints no driver: no BAL request could exist"
    );
    recorder.clear_wire();
    let session = parity_fan_out(provider, &deployment, Some(Arc::clone(&cache)));
    let session_wire = recorder.wire();
    assert!(
        cache.read().delta_heads(provider).is_none(),
        "the OFF lane minted no driver even after a fan-out"
    );
    assert!(
        cache.read().bal_head_pipeline().is_none(),
        "and still owns no pipeline"
    );
    OffLaneEvidence {
        legacy,
        session,
        legacy_wire,
        session_wire,
    }
}

/// The OFF lane is byte identical to the shipped legacy path: the same
/// fan-out run with NO session cache at all (the pre-opt-in degrade to a
/// fresh per-call cache) dispatches the same requests, in the same order,
/// with the same params, and produces the same verdicts.
///
/// The opt-in's machinery is therefore invisible when it is off: an OFF
/// session installs no pipeline, mints no head driver, cannot be armed, and
/// issues no BAL request — structurally, not behind a flag check.
#[test]
fn the_off_lane_is_byte_identical_to_the_shipped_legacy_path() {
    let recorder = DeltaRecorder::default();
    recorder.serve_head(BLOCK - 1, ROOT, PARENT);
    recorder.serve_head(BLOCK, CHILD, ROOT);
    let provider = provider(&recorder);
    let rt = runtime();
    let rec = recorder.clone();
    let evidence =
        std::thread::spawn(move || rt.block_on(async { legacy_and_off_lanes(&provider, &rec) }))
            .join()
            .expect("fan-out thread");
    let (legacy, session) = (&evidence.legacy, &evidence.session);

    assert!(
        !evidence
            .session_wire
            .iter()
            .any(|request| request.starts_with("eth_getBlockByNumber")),
        "the OFF lane resolves no identity: the work item's solve anchor names it: {:#?}",
        evidence.session_wire
    );
    assert!(
        evidence
            .session_wire
            .iter()
            .any(|request| request.starts_with("eth_getStorageAt")),
        "and its prefetch batch, so the comparison has real traffic: {:#?}",
        evidence.session_wire
    );
    assert_eq!(
        evidence.session_wire, evidence.legacy_wire,
        "the OFF lane's wire stream is byte identical to the shipped legacy path's: \
             same requests, same order, same params"
    );
    assert!(
        !evidence
            .session_wire
            .iter()
            .any(|request| request.starts_with("debug_getRawBlockAccessList")),
        "the OFF lane issues no BAL request: {:#?}",
        evidence.session_wire
    );
    assert_eq!(
        session.candidate_count, legacy.candidate_count,
        "the same candidates were simulated"
    );
    assert_eq!(session.fail_count, legacy.fail_count);
    assert_eq!(session.exception_count, legacy.exception_count);
    assert_eq!(session.sim_ok_count(), legacy.sim_ok_count());
    assert_eq!(
        session.fail_buckets.buckets(),
        legacy.fail_buckets.buckets(),
        "the OFF lane's failure buckets are the legacy path's"
    );
    assert_eq!(
        verdicts(session),
        verdicts(legacy),
        "the OFF lane's verdicts are the legacy path's"
    );
}

/// Keeps a second [`tracing::Dispatch`] registered for the life of the test
/// binary, without ever installing it as any thread's default.
///
/// `tracing` caches every callsite's `Interest` in **process-global** state,
/// and re-derives it from the *rebuilding thread's* default whenever exactly
/// one dispatch is registered (`tracing_core`'s single-dispatch fast path
/// reads `dispatcher::get_default`). A scoped `set_default` capture is
/// thread-local: the cargo test harness's other threads own no subscriber, so
/// the first hit of a fan-out callsite from one of them caches
/// `Interest::never()` for the whole process — and the subscribed thread's own
/// row is then dropped before dispatch. That is why the fan-out rows vanish
/// only under the parallel test harness, and different row families vanish on
/// different runs.
///
/// A second live dispatch takes the interest cache off that single-dispatch
/// path: the rebuild combines both opinions (`never` vs `always` →
/// `sometimes`), so no callsite can be cached `never` and every event is
/// decided by the emitting thread's own subscriber. This dispatch is inert —
/// registered, never installed — so it swallows nothing and receives nothing.
fn keep_a_second_dispatch_registered() {
    static SECOND_DISPATCH: std::sync::OnceLock<tracing::dispatcher::Dispatch> =
        std::sync::OnceLock::new();
    SECOND_DISPATCH.get_or_init(|| {
        tracing::dispatcher::Dispatch::new(tracing::subscriber::NoSubscriber::default())
    });
}

/// A log buffer the test subscriber writes into.
#[derive(Clone, Default)]
struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl LogBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("log buffer")).into_owned()
    }
}

/// The `fanout=<id>` a row of `marker`'s family carries, if it carries one.
fn fanout_of(text: &str, marker: &str) -> Option<String> {
    let line = text.lines().find(|line| line.contains(marker))?;
    let rest = &line[line.find("fanout=")? + "fanout=".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

/// ONE fan-out mints ONE identifier and every row it emits carries it: the
/// storage selection, the prefetch batch, the `[sim]` delta summary, and each
/// candidate's `fanout-trace` row all name the same fan-out. That join is what
/// lets a capture attribute a candidate (and its lane) without guessing from a
/// block number.
#[test]
fn the_fanout_id_joins_selection_prefetch_sim_and_trace_rows_for_one_fan_out() {
    let recorder = DeltaRecorder::default();
    recorder.serve_head(BLOCK, B256::new([0xa1; 32]), B256::new([0xa0; 32]));
    let provider = provider(&recorder);
    let rt = runtime();
    // The capture is thread-local, so this binary's other test threads must
    // not be able to cache these rows' callsites as uninteresting.
    keep_a_second_dispatch_registered();
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(buffer.clone())
        .finish();
    let evidence = std::thread::spawn(move || {
        let _guard = tracing::subscriber::set_default(subscriber);
        rt.block_on(async {
            let deployment = super::tests::deployment(Bytes::from_static(&[0xfe]));
            let cands = vec![
                super::tests::candidate(70, 1_000_000_000_000_000_000u128, 1_000),
                super::tests::candidate(71, 1_000_000_000_000_000_000u128, 1_000),
            ];
            let suppression = Arc::new(Mutex::new(PathSuppression::new()));
            let divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
            let fot = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
            let bot_state = Arc::new(StateLock::new(BotState::new()));
            // The legacy lane: this fan-out pays the prefetch batch, so all
            // four row families exist in ONE fan-out's log.
            dispatch_test_leaf(
                cands,
                &super::tests::ctx(&provider, &deployment),
                &suppression,
                BLOCK,
                0,
                &divergence,
                &fot,
                Some(bot_state),
                Some(WarmCodeCacheInner::shared_default()),
            )
        })
    })
    .join()
    .expect("fan-out thread");
    assert_eq!(evidence.candidate_count, 2);

    let text = buffer.text();
    let selection = fanout_of(&text, "fan-out storage selection").expect("a selection row");
    let prefetch = fanout_of(&text, "storage prefetch").expect("a prefetch row");
    let lab = fanout_of(&text, "cands=").expect("a `cands=` row");
    assert_eq!(
        (prefetch.as_str(), lab.as_str()),
        (selection.as_str(), selection.as_str()),
        "every dispatch-level row of one fan-out names the same fan-out:\n{text}"
    );
    let traces: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("fanout-trace "))
        .collect();
    assert_eq!(traces.len(), 2, "one trace row per candidate:\n{text}");
    for row in traces {
        assert!(
            row.contains(&format!("\"fanout\":{selection}")),
            "a candidate's trace row names its fan-out: {row}"
        );
    }
}

/// The reason vocabulary the diagnostic line and the metric labels share is
/// this closed set: the real terminal cold outcomes a fallback can name. A
/// head still preparing is never one of them — a fan-out at one waits for
/// the head's own terminal result instead of falling back on a label — and
/// a rename has to come with the tests above.
#[test]
fn the_cold_reason_vocabulary_is_the_closed_set() {
    assert_eq!(
        [
            StorageSelectionOutcome::Cold("abandoned").reason(),
            StorageSelectionOutcome::Cold("superseded").reason(),
            StorageSelectionOutcome::Cold("undelivered").reason(),
            StorageSelectionOutcome::Cold("lineage-refused").reason(),
            StorageSelectionOutcome::Cold("bal-unreadable").reason(),
            StorageSelectionOutcome::Cold("settled").reason(),
            StorageSelectionOutcome::LineageUnreadable.reason(),
            StorageSelectionOutcome::Ready.reason(),
            StorageSelectionOutcome::Disabled.reason(),
        ],
        [
            Some("abandoned"),
            Some("superseded"),
            Some("undelivered"),
            Some("lineage-refused"),
            Some("bal-unreadable"),
            Some("settled"),
            Some("lineage-unreadable"),
            None,
            None
        ]
    );
    assert_eq!(StorageSelectionOutcome::Ready.mode(), "delta");
    assert_eq!(
        StorageSelectionOutcome::Cold("bal-unreadable").mode(),
        "legacy"
    );
}
