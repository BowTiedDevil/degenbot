//! Acceptance fixtures for the coordinator-driven `pool update` report
//! (ADR-119 D8, ADR-120): the derived counts a surface must present, and the
//! two-sided completeness predicate that decides whether a run may say
//! "complete".
//!
//! The vocabulary is hard-cut: `pending` is the initial cursor state,
//! `incomplete` is every non-ready registered subject, and `missing_cursor`
//! exposes cursor-less subjects.
#![expect(clippy::panic)]

use degenbot_cli_core::{
    CoordinatedBatch, CoordinatedExchange, CoordinatedOutcome, CoordinatedPolicy, CoordinatedSync,
    PoolReport,
};
use degenbot_pool_updater::RunStop;

/// A report with the given derived state and committed batch pins.
fn report(
    target: Option<u64>,
    pending_parts: (u64, u64, u64, u64),
    ready: u64,
    coverage: Option<u64>,
    pins: &[u64],
    outcome: CoordinatedOutcome,
) -> PoolReport {
    let (pending, snapshotting, catching_up, resnapshot_required) = pending_parts;
    let batches: Vec<CoordinatedBatch> = pins
        .iter()
        .map(|pin| CoordinatedBatch {
            exchange: String::from("uniswap_v3"),
            pin: *pin,
            subjects: 16,
            elapsed_ms: 220,
        })
        .collect();
    let fresh_pin = pins.iter().copied().max();
    PoolReport::UpdatedCoordinated {
        chain_id: 8453,
        verified: None,
        sync: CoordinatedSync {
            policy: CoordinatedPolicy::OneShot { ceiling: target },
            target,
            total: pending + snapshotting + catching_up + resnapshot_required + ready,
            pending,
            missing_cursor: 0,
            snapshotting,
            catching_up,
            ready,
            resnapshot_required,
            incomplete: pending + snapshotting + catching_up + resnapshot_required,
            min_synced_through: coverage,
            fresh_pin,
            batches,
            aborted_batches: 1,
            resnapshot_marks: 2,
            exchanges: vec![CoordinatedExchange {
                name: String::from("uniswap_v3"),
                stop: RunStop::Complete,
                pending,
                missing_cursor: 0,
                incomplete: pending + snapshotting + catching_up + resnapshot_required,
                coverage,
                scan_frontier: None,
                last_head: None,
            }],
            outcome,
        },
    }
}

/// The rendered lines, joined for containment assertions.
fn rendered(report: &PoolReport) -> String {
    report.render_lines().join("\n")
}

#[test]
fn target_reachability_is_reported_separately_from_per_pool_coverage() {
    // A target the run drove at is a CEILING (ADR-119 D8), not a pin every pool
    // was read at: the report states the ceiling and the coverage floor as
    // separate facts, and a floor short of the ceiling is an incomplete run.
    let short = report(
        Some(100),
        (0, 0, 0, 0),
        3,
        Some(94),
        &[96, 99],
        CoordinatedOutcome::Complete,
    );
    let text = rendered(&short);
    assert!(text.contains("target 100"), "{text}");
    assert!(
        text.contains("minimum synced-through coverage 94"),
        "{text}"
    );
    assert!(text.contains("INCOMPLETE"), "{text}");
    assert!(!text.contains("complete —"), "{text}");
    let PoolReport::UpdatedCoordinated { sync, .. } = &short else {
        panic!("expected the coordinated report, got {short:?}");
    };
    assert!(
        !sync.is_complete(),
        "a claimed completion whose coverage floor is short is not complete"
    );

    // The same state with the floor at the ceiling is the only completion.
    let reached = report(
        Some(100),
        (0, 0, 0, 0),
        3,
        Some(100),
        &[96, 99],
        CoordinatedOutcome::Complete,
    );
    let text = rendered(&reached);
    assert!(text.contains("complete — target 100 reached"), "{text}");
    let PoolReport::UpdatedCoordinated { sync, .. } = &reached else {
        panic!("expected the coordinated report, got {reached:?}");
    };
    assert!(sync.is_complete());
}

#[test]
fn mixed_per_pool_snapshot_heights_are_legitimate_not_corrupt() {
    // Each batch commits at its own pin, so one run legitimately states several
    // snapshot heights. The report shows each batch's pin and cost and says
    // outright that differing heights are by design; nothing calls the registry
    // corrupt.
    let mixed = report(
        Some(100),
        (0, 0, 0, 0),
        48,
        Some(100),
        &[91, 96, 99],
        CoordinatedOutcome::Complete,
    );
    let text = rendered(&mixed);
    assert!(text.contains("at pin 91"), "{text}");
    assert!(text.contains("at pin 96"), "{text}");
    assert!(text.contains("at pin 99"), "{text}");
    assert!(text.contains("fresh pin 99"), "{text}");
    assert!(
        text.contains("legitimately sit at different snapshot heights"),
        "{text}"
    );
    assert!(!text.to_lowercase().contains("corrupt"), "{text}");
    assert!(text.contains("complete — target 100 reached"), "{text}");
}

#[test]
fn complete_requires_zero_pending_and_coverage_at_the_target() {
    // Pending work alone blocks completion, whatever the coverage floor says.
    let pending = report(
        Some(100),
        (1, 0, 1, 0),
        46,
        Some(100),
        &[99],
        CoordinatedOutcome::Complete,
    );
    let PoolReport::UpdatedCoordinated { sync, .. } = &pending else {
        panic!("expected the coordinated report, got {pending:?}");
    };
    assert_eq!(sync.incomplete_count(), 2);
    assert!(!sync.is_complete());
    assert!(
        rendered(&pending).contains("incomplete 2"),
        "{}",
        rendered(&pending)
    );

    // A short coverage floor alone blocks completion too.
    let short = report(
        Some(100),
        (0, 0, 0, 0),
        48,
        Some(99),
        &[99],
        CoordinatedOutcome::Complete,
    );
    let PoolReport::UpdatedCoordinated { sync, .. } = &short else {
        panic!("expected the coordinated report, got {short:?}");
    };
    assert_eq!(sync.incomplete_count(), 0);
    assert!(!sync.is_complete());

    // Both satisfied is the only shape that completes.
    let complete = report(
        Some(100),
        (0, 0, 0, 0),
        48,
        Some(100),
        &[99],
        CoordinatedOutcome::Complete,
    );
    let PoolReport::UpdatedCoordinated { sync, .. } = &complete else {
        panic!("expected the coordinated report, got {complete:?}");
    };
    assert_eq!(sync.incomplete_count(), 0);
    assert!(sync.is_complete());
}

#[test]
fn an_interrupted_run_never_renders_as_complete() {
    // A cancelled run whose counts happen to look finished is still cancelled:
    // the terminal state, not the counters, decides what the report may claim.
    let cancelled = report(
        Some(100),
        (0, 0, 0, 0),
        48,
        Some(100),
        &[99],
        CoordinatedOutcome::Cancelled,
    );
    let text = rendered(&cancelled);
    assert!(
        text.contains("cancelled — target 100 NOT reached"),
        "{text}"
    );
    assert!(!text.contains("complete —"), "{text}");
    let PoolReport::UpdatedCoordinated { sync, .. } = &cancelled else {
        panic!("expected the coordinated report, got {cancelled:?}");
    };
    assert!(!sync.is_complete());

    // The step-budget and discovery arms say INCOMPLETE in their own words.
    for outcome in [
        CoordinatedOutcome::StepBudget { steps: 256 },
        CoordinatedOutcome::DiscoveryIncomplete {
            candidates: 3,
            covered_history: false,
            range_unavailable: true,
        },
    ] {
        let report = report(Some(100), (0, 0, 0, 0), 48, Some(100), &[99], outcome);
        let text = rendered(&report);
        assert!(text.contains("INCOMPLETE"), "{text}");
        assert!(!text.contains("complete —"), "{text}");
    }
}

#[test]
fn follow_cancelled_report_renders_policy_frontier_and_last_head_truthfully() {
    use std::time::Duration;

    use alloy::primitives::B256;
    use degenbot_db::sync::pool_sync::{ScanFrontier, ScanFrontierOrigin};
    use degenbot_db::sync::BlockCoordinate;

    let mut report = report(
        Some(100),
        (0, 0, 1, 0),
        47,
        Some(94),
        &[96],
        CoordinatedOutcome::Cancelled,
    );
    let complete = {
        let PoolReport::UpdatedCoordinated { sync, .. } = &mut report else {
            panic!("expected the coordinated report, got {report:?}");
        };
        sync.policy = CoordinatedPolicy::Follow {
            poll_interval: Duration::from_millis(250),
        };
        sync.target = None;
        sync.exchanges[0].scan_frontier = Some(ScanFrontier::new(
            BlockCoordinate::new(96, B256::repeat_byte(0xab)),
            ScanFrontierOrigin::Windowed,
        ));
        sync.exchanges[0].last_head = Some(BlockCoordinate::new(97, B256::repeat_byte(0xcd)));
        sync.is_complete()
    };

    let text = rendered(&report);
    assert!(text.contains("policy follow (poll 250 ms)"), "{text}");
    assert!(text.contains("scan frontier 96 (windowed)"), "{text}");
    assert!(text.contains("last head 97"), "{text}");
    assert!(text.contains("follow cancelled"), "{text}");
    assert!(
        text.contains("minimum synced-through coverage 94"),
        "{text}"
    );
    assert!(text.contains("incomplete 1"), "{text}");
    assert!(text.contains("0 pending"), "{text}");
    assert!(text.contains("0 missing cursor"), "{text}");
    assert!(!text.contains("complete —"), "{text}");
    assert!(!complete);
}

#[test]
fn cursorless_subjects_render_missing_cursor_and_unknown_floor() {
    let sync = CoordinatedSync {
        policy: CoordinatedPolicy::OneShot { ceiling: Some(100) },
        target: Some(100),
        total: 3,
        pending: 1,
        missing_cursor: 1,
        snapshotting: 0,
        catching_up: 2,
        ready: 0,
        resnapshot_required: 0,
        incomplete: 3,
        min_synced_through: None,
        fresh_pin: None,
        batches: Vec::new(),
        aborted_batches: 0,
        resnapshot_marks: 0,
        exchanges: vec![CoordinatedExchange {
            name: String::from("uniswap_v3"),
            stop: RunStop::Cancelled,
            pending: 1,
            missing_cursor: 1,
            incomplete: 3,
            coverage: None,
            scan_frontier: None,
            last_head: None,
        }],
        outcome: CoordinatedOutcome::Cancelled,
    };
    assert_eq!(sync.incomplete_count(), 3);
    let report = PoolReport::UpdatedCoordinated {
        chain_id: 8453,
        sync,
        verified: None,
    };
    let text = rendered(&report);
    assert!(
        text.contains("incomplete 3 (1 pending, 1 missing cursor, 0 snapshotting, 2 catching up, 0 resnapshot required), ready 0"),
        "{text}"
    );
    assert!(
        text.contains("3 pool(s) incomplete and"),
        "the terminal line names incomplete, not aggregate pending: {text}"
    );
    assert!(
        text.contains("  uniswap_v3: cancelled (3 pool(s) incomplete, 1 pending, 1 missing cursor, coverage no block)"),
        "{text}"
    );
    assert!(
        text.contains("minimum synced-through coverage no block"),
        "{text}"
    );
}
