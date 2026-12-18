use super::*;

/// N2 (same-seq replay): a merged result and a later
/// carrier naming the SAME (`cycle_seq`, pid) must collide on the ONE
/// ledger — the fuse refuses the second arrival instead of merging
/// twice.
// pins the (solve_seq, pid) key half the merged
// ledger owns.
#[test]
fn merged_ledger_rejects_same_seq_pid_replay() {
    let (mut engine, pool_ids, path_ids) = detached_fixture(0);
    let affected_keys_v2: Vec<degenbot_pools::AffectedKey> = pool_ids
        .iter()
        .map(|&p| degenbot_pools::AffectedKey::new(HopType::V2, p))
        .collect();
    // In-cycle solve of the same block: all 3 paths land in `results`.
    run_test_cycle(
        &mut engine,
        100,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    let pid = path_ids[0];
    assert!(
        engine.cycle.results.contains_key(&pid),
        "baseline: the in-cycle arm must merge pid {pid} first"
    );
    let fresh_stamp = engine.cycle.resolved_update_snapshot[&pid].clone();
    let fresh_result = engine.cycle.results.get(&pid).unwrap().clone();
    let results_before = engine.cycle.results.len();
    let applied_before = engine
        .cycle
        .detached_cycle
        .applied
        .load(std::sync::atomic::Ordering::Relaxed);
    // The replay claims the cycle_seq the merged cycle consumed: under
    // the one ledger this is the SAME (solve_seq, pid) key and the fuse
    // must refuse it.
    let item = crate::arb_engine::executor::LaneOutcome::Solved(
        crate::arb_engine::executor::SolveOutcome {
            payload: None,
            clamp: crate::arb_engine::executor::SolveClamp::Finalized(fresh_result),
            cycle_seq: engine.cycle.detached_cycle.issued_seq(), // the merged cycle's seq
            anchor: crate::bot_core::solve_anchor::SolveAnchor::at(100),
            metadata: BlockMetadata::default(),
            pid,
            update_stamp: fresh_stamp,
            solve_span: tracing::Span::none(),
        },
    );
    merge_detached_for_test(&mut engine, item);
    assert_eq!(
        engine
            .cycle
            .detached_cycle
            .duplicate_outcomes
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "merged ledger: the same-seq replay must trip the fuse exactly once"
    );
    assert_eq!(
        engine.cycle.results.len(),
        results_before,
        "merged ledger: the refused duplicate must not add a results entry"
    );
    assert_eq!(
        engine
            .cycle
            .detached_cycle
            .applied
            .load(std::sync::atomic::Ordering::Relaxed),
        applied_before,
        "merged ledger: the refused duplicate must not count as applied"
    );
}
/// N3 (prune correctness): the merged ledger prunes keyed rows only
/// past `LEDGER_AGE`, driven by the DETACHED arm's cycle issuance —
/// and an in-cycle-only advance must NOT prune (the anchor is
/// detached-issued-seq). Red at HEAD: the in-cycle side has no
/// ledger/rows at all; the detach-keyed prune ages on any current
/// seq the claim sees.
// pins LEDGER_AGE=64 exactly and the anchor choice.
#[test]
fn merged_ledger_prunes_only_past_ledger_age() {
    let (mut engine, pool_ids, path_ids) = detached_fixture(0);
    let affected_keys_v2: Vec<degenbot_pools::AffectedKey> = pool_ids
        .iter()
        .map(|&p| degenbot_pools::AffectedKey::new(HopType::V2, p))
        .collect();
    run_test_cycle(
        &mut engine,
        100,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    // Seed directly into the sidecar ledger (pub(crate) state) with
    // pids not otherwise involved, at seq boundaries chosen to straddle
    // the LEDGER_AGE edge driven through the DETACHED key space.
    let mut seed = |seq: u64, pid: u64| {
        let fresh_stamp = engine.cycle.resolved_update_snapshot[&path_ids[0]].clone();
        let result = engine.cycle.results.get(&path_ids[0]).unwrap().clone();
        let item = crate::arb_engine::executor::LaneOutcome::Solved(
            crate::arb_engine::executor::SolveOutcome {
                payload: None,
                clamp: crate::arb_engine::executor::SolveClamp::Finalized(result),
                cycle_seq: seq,
                anchor: crate::bot_core::solve_anchor::SolveAnchor::at(100),
                metadata: BlockMetadata::default(),
                pid,
                update_stamp: fresh_stamp,
                solve_span: tracing::Span::none(),
            },
        );
        merge_detached_for_test(&mut engine, item);
    };
    // Drive the anchor forward by ONE detached merge at a high seq; the
    // seeds at (current - 65, 1111) = (35, 1111) and
    // (current - 63, 2222) = (37, 2222) straddle the LEDGER_AGE = 64 edge.
    let current = 100u64;
    seed(current - 65, 1111); // (35, 1111): beyond LEDGER_AGE, must be PRUNED
    seed(current - 63, 2222); // (37, 2222): within LEDGER_AGE, must be RETAINED
    seed(current, 3333); // the advancing merge itself
                         // A repeated claim of the retained (37, 2222) row is refused by
                         // the ledger and must leave the row intact, so the prune assertion
                         // proves (37, 2222) survives a later claim, not just the claim that
                         // built the (100, 3333) row.
    engine
        .cycle
        .detached_cycle
        .outcome_ledger
        .lock()
        .claim((current - 63, 2222))
        .ok();
    let ledger_rows = engine.cycle.detached_cycle.outcome_ledger.lock();
    assert!(
        !ledger_rows.contains((current - 65, 1111)),
        "LEDGER_AGE=64: row (seq-65) must be pruned after the seq-{current} claim"
    );
    assert!(
        ledger_rows.contains((current - 63, 2222)),
        "LEDGER_AGE=64: row (seq-63) must be retained after the seq-{current} claim"
    );
    drop(ledger_rows);
    // NEGATIVE half: in-cycle-only advances of
    // the shared counter must NOT prune detached-keyed rows. Run two
    // in-cycle solves (the shared counter ticks), then re-assert the
    // retained row survived them.
    run_test_cycle(
        &mut engine,
        101,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    run_test_cycle(
        &mut engine,
        102,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    let ledger_rows_still = engine.cycle.detached_cycle.outcome_ledger.lock();
    assert!(
        ledger_rows_still.contains((current - 63, 2222)),
        "in-cycle-only advances must not prune detached-keyed rows (anchor = detached_issued_seq)"
    );
}
/// N4 (detached undercount): a detached bin that panics mid-walk delivers a
/// typed disposition for EVERY owed pid — no silent undercount. The detached
/// arm adopts the lane witness so a panicked bin emits Failed records on the
/// detached pipe for its undelivered pids.
#[test]
#[expect(clippy::never_loop)]
fn detached_undercount_trips_the_fan_in_assert() {
    assert!(
        std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2),
        "detached panic test requires >=2 logical cores"
    );
    // Drive a detached cycle with a panicking pid; then REQUIRE that
    // every submitted pid got exactly one disposition (Solved,
    // Suppressed, or Failed) — observed through the applied+dropped
    // counters, which today stay short (the undelivered pids never
    // arrive at all: SILENT UNDERCOUNT).
    let (mut engine, pool_ids, path_ids) = detached_fixture(0);
    let kill = path_ids[1];
    engine.cycle.test_solve_panic = Some(std::sync::Arc::new(move |pid: u64| {
        if pid != kill {
            return;
        }
        panic!("path killed mid-bin (red harness)");
    }));
    let affected_keys_v2: Vec<degenbot_pools::AffectedKey> = pool_ids
        .iter()
        .map(|&p| degenbot_pools::AffectedKey::new(HopType::V2, p))
        .collect();
    // Drive through the production stage seam so the sidecar spawns.
    let engine = std::sync::Arc::new(parking_lot::Mutex::new(engine));
    let delta = std::sync::Arc::new(degenbot_substrate::EpochDelta::new(0u64));
    for &p in &pool_ids {
        delta.record_affected(HopType::V2, p, 0u64);
    }
    let stages = crate::arb_engine::EngineStages::new(std::sync::Arc::clone(&engine), delta);
    stages.run_solve_cycle(
        crate::arb_engine::test_harness::cycle_ticket(&affected_keys_v2),
        100,
        &BlockMetadata::default(),
    );
    // Await the sidecar's own fan-in completion fact (the disposition watch)
    // rather than polling on a wall-clock deadline.
    let mut dispositions = engine.lock().cycle.detached_cycle.disposition_receiver();
    degenbot_core::runtime::get_runtime().block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            dispositions.wait_for(|count| *count >= path_ids.len() as u64),
        )
        .await
        .expect("the sidecar published every terminal disposition")
        .expect("the disposition watch stays open");
    });
    loop {
        let guard = engine.lock();
        let applied = guard
            .cycle
            .detached_cycle
            .applied
            .load(std::sync::atomic::Ordering::Relaxed);
        let stale = guard
            .cycle
            .detached_cycle
            .dropped_stale
            .load(std::sync::atomic::Ordering::Relaxed);
        let dereg = guard
            .cycle
            .detached_cycle
            .dropped_deregistered
            .load(std::sync::atomic::Ordering::Relaxed);
        let dup = guard
            .cycle
            .detached_cycle
            .duplicate_outcomes
            .load(std::sync::atomic::Ordering::Relaxed);
        drop(guard);
        let disposed = applied + stale + dereg + dup;
        if disposed >= path_ids.len() as u64 {
            // THE assert — every submitted path must be
            // dispositioned EXACTLY once. At HEAD the panicked bin's
            // undelivered pids NEVER arrive, so disposed < submitted.
            assert_eq!(
                    disposed, path_ids.len() as u64,
                    "outcome accounting undercount — exactness fuse: \\\n                     a panicked bin must still disposition \\\n                     every owed pid as a typed Failed record"
                );
            break;
        }
        panic!("fan-in completion watch reported all dispositions but the counters lag");
    }
}
/// N5 (gauge pairing through a panic): the in-flight gauge must return
/// to its EXACT pre-cycle value after a panicking detached cycle AND
/// keep the cap gate engaging on true load. Red at HEAD: the panicked
/// bin's flushed Solved items bump at send but the panic kills the
/// remaining path solves, nothing decrements the orphaned bumps
// pins constraint (b) THROUGH the panic path AND
// the variant-gated bump/decrement pairing.
#[test]
#[expect(clippy::never_loop)]
fn detached_panic_does_not_leak_inflight_gauge() {
    assert!(
        std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2),
        "detached panic test requires >=2 logical cores"
    );
    let (mut engine, pool_ids, path_ids) = detached_fixture(0);
    let kill = path_ids[2];
    engine.cycle.test_solve_panic = Some(std::sync::Arc::new(move |pid: u64| {
        if pid != kill {
            return;
        }
        panic!("path killed mid-bin (red harness)");
    }));
    let g0 = engine
        .cycle
        .detached_cycle
        .outstanding
        .load(std::sync::atomic::Ordering::Relaxed);
    let affected_keys_v2: Vec<degenbot_pools::AffectedKey> = pool_ids
        .iter()
        .map(|&p| degenbot_pools::AffectedKey::new(HopType::V2, p))
        .collect();
    let engine = std::sync::Arc::new(parking_lot::Mutex::new(engine));
    let delta = std::sync::Arc::new(degenbot_substrate::EpochDelta::new(0u64));
    for &p in &pool_ids {
        delta.record_affected(HopType::V2, p, 0u64);
    }
    let stages = crate::arb_engine::EngineStages::new(std::sync::Arc::clone(&engine), delta);
    stages.run_solve_cycle(
        crate::arb_engine::test_harness::cycle_ticket(&affected_keys_v2),
        100,
        &BlockMetadata::default(),
    );
    // Await the fan-in completion fact, then the gauge must be back at g0
    // EXACTLY (a leaked count OR a sagged count both move it off g0).
    let mut dispositions = engine.lock().cycle.detached_cycle.disposition_receiver();
    degenbot_core::runtime::get_runtime().block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            dispositions.wait_for(|count| *count >= path_ids.len() as u64),
        )
        .await
        .expect("the sidecar published every terminal disposition")
        .expect("the disposition watch stays open");
    });
    loop {
        let guard = engine.lock();
        let applied = guard
            .cycle
            .detached_cycle
            .applied
            .load(std::sync::atomic::Ordering::Relaxed)
            + guard
                .cycle
                .detached_cycle
                .dropped_stale
                .load(std::sync::atomic::Ordering::Relaxed)
            + guard
                .cycle
                .detached_cycle
                .dropped_deregistered
                .load(std::sync::atomic::Ordering::Relaxed)
            + guard
                .cycle
                .detached_cycle
                .duplicate_outcomes
                .load(std::sync::atomic::Ordering::Relaxed);
        let gauge = guard
            .cycle
            .detached_cycle
            .outstanding
            .load(std::sync::atomic::Ordering::Relaxed);
        drop(guard);
        if applied >= path_ids.len() as u64 {
            assert_eq!(
                    gauge, g0,
                    "in-flight gauge must return to its EXACT pre-cycle \\\n                     value g0={g0} through a panicking cycle (variant-gated pairing) — got {gauge}"
                );
            break;
        }
        panic!("fan-in completion watch reported all dispositions but the counters lag");
    }
}
/// Cutover: the in-flight cap gate is RETIRED — a cycle whose
/// un-dispositioned count sits AT the old cap STILL detaches (the
/// admission draw, not the cap, owns backpressure now; there is no
/// in-cycle fallback left to degrade to).
#[test]
fn retired_inflight_cap_no_longer_degrades() {
    let (mut engine, pool_ids, _path_ids) = detached_fixture(0);
    // Seed the gauge AT the design cap: the retired cap gate must not divert
    // the cycle off the one detached arm.
    engine.cycle.detached_cycle.outstanding.store(
        crate::arb_engine::detached_cycle::DETACHED_INFLIGHT_CAP,
        std::sync::atomic::Ordering::Relaxed,
    );
    let affected_keys_v2: Vec<degenbot_pools::AffectedKey> = pool_ids
        .iter()
        .map(|&p| degenbot_pools::AffectedKey::new(HopType::V2, p))
        .collect();
    run_test_cycle(
        &mut engine,
        100,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    assert_eq!(
        engine.cycle.cycle_arm(),
        "detached",
        "the retired cap must no longer degrade a cycle to an in-cycle arm"
    );
}
/// Cold-start trace (degraded-state measurement): the dispatch LATCHES the
/// cycle's arm on the engine (the `solve_entry` precedent) — a span field
/// alone is unreadable to the caller, and the caller (`EngineStages`) is
/// the only place the cycle's duration and Mutex hold are measurable,
/// i.e. AFTER `solve_dirty` returns. `unset` is the never-dispatched
/// sentinel: deliberately visible rather than folded into
/// `skipped_empty`.
#[test]
fn cycle_arm_label_latches_for_every_dispatch_arm() {
    let (mut engine, pool_ids, _path_ids) = detached_fixture(0);
    assert_eq!(
        engine.cycle.cycle_arm(),
        "unset",
        "no cycle has been dispatched yet"
    );
    // Sub-cap under the detached stance: the detached arm.
    let affected_keys_v2: Vec<degenbot_pools::AffectedKey> = pool_ids
        .iter()
        .map(|&p| degenbot_pools::AffectedKey::new(HopType::V2, p))
        .collect();
    run_test_cycle(
        &mut engine,
        100,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    assert_eq!(
        engine.cycle.cycle_arm(),
        "detached",
        "a sub-cap cycle under the detached stance must latch the detached arm"
    );
    // At the (retired) in-flight cap: STILL detached — the
    // cap gate is gone; every dispatched cycle takes the one arm).
    engine.cycle.detached_cycle.outstanding.store(
        crate::arb_engine::detached_cycle::DETACHED_INFLIGHT_CAP,
        std::sync::atomic::Ordering::Relaxed,
    );
    run_test_cycle(
        &mut engine,
        101,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    assert_eq!(
        engine.cycle.cycle_arm(),
        "detached",
        "the retired cap gate must not divert a cycle off the one dispatch arm"
    );
    // A dirty key with NO registered paths: the bookkeeping-only pass.
    engine
        .cycle
        .detached_cycle
        .outstanding
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let orphan = engine.register_v2_pool(
        Address::from([0x77_u8; 20]),
        usdc(1_000_000),
        weth(500),
        GAMMA_03,
        FEE_DENOM_03,
    );
    run_test_cycle(
        &mut engine,
        102,
        &BlockMetadata::default(),
        &[degenbot_pools::AffectedKey::new(HopType::V2, orphan)],
    );
    assert_eq!(
        engine.cycle.cycle_arm(),
        "skipped_empty",
        "a dirty key with no registered paths must latch the bookkeeping-only arm"
    );
}
#[test]
fn detached_solve_returns_at_enqueue_end_when_sync_drain_is_off() {
    let (mut engine, pool_ids, path_ids) = detached_fixture(400);
    // direct-call engines merge inline (synchronous harness); turn
    // that OFF so this pins the PRODUCTION return semantics — enqueue end,
    // results ABSENT until the sidecar (or a later drain) lands them.
    engine.cycle.test_sync_merge = false;
    let affected_keys_v2: Vec<degenbot_pools::AffectedKey> = pool_ids
        .iter()
        .map(|&p| degenbot_pools::AffectedKey::new(HopType::V2, p))
        .collect();
    let outcome = run_test_cycle(
        &mut engine,
        100,
        &BlockMetadata::default(),
        &affected_keys_v2,
    );
    assert_eq!(outcome.arm_label(), "detached");
    // With a 400ms slow path the results land AFTER return —
    // at least the slow pid is absent.
    assert!(
        !latest_results(&engine).0.contains_key(&path_ids[0]),
        "the detached arm must return at enqueue end: the slow pid is absent AT return"
    );
}
