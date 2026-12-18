//! The console's exit contract (ADR-051 D1, ADR-112 D11): every terminal
//! disposition, every acquisition refusal, and every run stop reaches the
//! process exit code through the one `CliError -> ExitCode` mapping site.
#![expect(clippy::unwrap_used)]

use degenbot_aave::RunError;
use degenbot_cli_core::{
    AaveReport, AaveUpdateEntry, AaveUpdateOutcome, CliError, CommandReport, ExitCode,
};
use degenbot_core::errors::ProviderError;
use degenbot_db::sync::{
    ChunkRefusal, DeclaredClear, PendingAction, StopReason, SyncError, TerminalDisposition,
};

fn code(error: &CliError) -> i32 {
    ExitCode::from(error).code()
}

#[test]
fn every_terminal_disposition_maps_to_its_supervisor_code() {
    for (disposition, expected) in [
        (TerminalDisposition::Clean, 0),
        (TerminalDisposition::Retryable, 75),
        (TerminalDisposition::OperatorActionRequired, 64),
        (TerminalDisposition::InterventionRequired, 69),
    ] {
        assert_eq!(
            ExitCode::from(disposition).code(),
            expected,
            "{disposition:?} must exit {expected}"
        );
    }
}

#[test]
fn every_stop_reason_exits_its_own_disposition() {
    for reason in StopReason::ALL {
        let expected = match reason.disposition() {
            TerminalDisposition::Clean => 0,
            TerminalDisposition::Retryable => 75,
            TerminalDisposition::OperatorActionRequired => 64,
            TerminalDisposition::InterventionRequired => 69,
        };
        assert_eq!(
            ExitCode::from(reason.disposition()).code(),
            expected,
            "{reason} must exit its disposition"
        );
    }
}

#[test]
fn acquisition_refusals_map_to_their_supervisor_codes() {
    let held = CliError::Sync(SyncError::MarketHeld {
        projection: "aave-market:1".to_string(),
        lock_path: "/tmp/aave-market-1.lock".to_string(),
    });
    assert_eq!(code(&held), 75, "a held fence is retryable");

    let stale = CliError::Sync(SyncError::StaleWriter {
        projection: "aave-market:1".to_string(),
        expected_run: 7,
        expected_epoch: 2,
    });
    assert_eq!(code(&stale), 75, "a superseded writer re-reads and retries");

    let changed = CliError::Sync(SyncError::RecordChanged {
        projection: "aave-market:1".to_string(),
        expected_version: Some(3),
        current_version: Some(4),
    });
    assert_eq!(code(&changed), 75);

    let clear = CliError::Sync(SyncError::ClearRequired {
        projection: "aave-market:1".to_string(),
        declared: DeclaredClear::AaveReset,
    });
    assert_eq!(
        code(&clear),
        69,
        "the declared clear is the operator's remedy"
    );
    assert!(
        clear.message().contains("aave reset"),
        "{}",
        clear.message()
    );

    let compromised = CliError::Sync(SyncError::FenceCompromised {
        projection: "aave-market:1".to_string(),
        fault: "the fence file is missing".to_string(),
    });
    assert_eq!(
        code(&compromised),
        69,
        "a compromised fence stops everything"
    );

    let pending = CliError::Sync(SyncError::OperatorActionPending {
        projection: "aave-market:1".to_string(),
        pending: PendingAction::ModeSelection,
    });
    assert_eq!(
        code(&pending),
        64,
        "a pending action is the operator's call"
    );

    let diagnosed = CliError::Sync(SyncError::NothingToClear {
        projection: "aave-market:1".to_string(),
        disposition: TerminalDisposition::Clean,
    });
    assert_eq!(code(&diagnosed), 1, "an ordinary refusal needs diagnosis");
}

#[test]
fn a_pending_action_carries_the_current_request_it_refused() {
    let pending = CliError::OperatorActionPending {
        projection: "aave-market:1".to_string(),
        pending: PendingAction::TargetSelection,
        request: Some("latest:-64".to_string()),
    };
    assert_eq!(code(&pending), 64);
    let message = pending.message();
    assert!(message.contains("latest:-64"), "{message}");
    assert!(message.contains("aave-market:1"), "{message}");

    let defaulted = CliError::OperatorActionPending {
        projection: "aave-market:1".to_string(),
        pending: PendingAction::ModeSelection,
        request: None,
    };
    assert!(
        defaulted.message().contains("the default target"),
        "{defaulted:?}"
    );
}

#[test]
fn target_and_database_refusals_keep_their_typed_codes() {
    assert_eq!(
        code(&CliError::FinalizedUnsupported("no tag".to_string())),
        69,
        "an unsupported finalized tag is the node's permanent refusal"
    );
    assert_eq!(
        code(&CliError::FinalizedObservationFailed("timeout".to_string())),
        75,
        "a failed finalized observation is retryable"
    );
    assert_eq!(
        code(&CliError::MigrationRequired {
            current: 2,
            required: 3,
        }),
        69,
        "an unmigrated file needs the explicit upgrade"
    );
    assert_eq!(
        code(&CliError::BootRefused("fleet".to_string())),
        78,
        "the fleet boot refusal stays EX_CONFIG"
    );
}

#[test]
fn invocation_failures_stay_diagnosed_failures() {
    for error in [
        CliError::InvalidBlockTag("latest:-1:-2".to_string()),
        CliError::InvalidArgument("unknown".to_string()),
        CliError::OperatorRefused("refused".to_string()),
        CliError::NoActiveAaveMarkets,
        CliError::Aborted,
    ] {
        assert_eq!(code(&error), 1, "{error:?} is a diagnosed failure");
    }
}

#[test]
fn a_run_stop_exits_its_recorded_disposition() {
    assert_eq!(
        code(&CliError::AaveUpdate(RunError::ResetRequired)),
        69,
        "a reset-required run needs the operator's reset"
    );
    assert_eq!(
        code(&CliError::AaveUpdate(RunError::Provider(
            ProviderError::Timeout {
                message: "timed out".to_string(),
            }
        ))),
        75,
        "an exhausted observation is retryable"
    );
    assert_eq!(
        code(&CliError::AaveUpdate(RunError::Sync(SyncError::Refused {
            projection: "aave-market:1".to_string(),
            refusal: ChunkRefusal::ResetRequired,
        }))),
        69,
        "a chunk that demands a reset is the run's InterventionRequired stop"
    );
}

fn entry(market_id: i64, outcome: AaveUpdateOutcome) -> AaveUpdateEntry {
    AaveUpdateEntry {
        chain_id: 1,
        market_id,
        market_name: format!("Market {market_id}"),
        outcome,
    }
}

fn advanced() -> AaveUpdateOutcome {
    AaveUpdateOutcome::Advanced {
        from_block: Some(1),
        to_block: Some(10),
        chunks_committed: 1,
        total_events_applied: 2,
        checkpoints: Vec::new(),
    }
}

fn stopped(reason: StopReason) -> AaveUpdateOutcome {
    AaveUpdateOutcome::Stopped {
        reason,
        from_block: Some(1),
        to_block: Some(10),
        chunks_committed: 1,
        total_events_applied: 2,
    }
}

#[test]
fn a_stopped_entry_renders_its_disposition_and_never_advances() {
    let report = CommandReport::Aave(AaveReport::Updated {
        entries: vec![entry(1, stopped(StopReason::ResetRequired))],
    });
    assert_eq!(
        report.disposition(),
        Some(TerminalDisposition::InterventionRequired)
    );
    let lines = report.render_lines();
    let line = lines.first().unwrap();
    assert!(line.contains("stopped"), "{line}");
    assert!(line.contains(StopReason::ResetRequired.as_str()), "{line}");
    assert!(
        line.contains(TerminalDisposition::InterventionRequired.as_str()),
        "{line}"
    );
    assert!(!line.contains("advanced"), "{line}");
    assert!(line.contains("1->10"), "the progress is preserved: {line}");
}

#[test]
fn a_clean_report_is_success_and_a_mixed_report_is_its_most_severe_entry() {
    let clean = CommandReport::Aave(AaveReport::Updated {
        entries: vec![
            entry(1, advanced()),
            entry(
                2,
                AaveUpdateOutcome::Cancelled {
                    from_block: Some(1),
                    to_block: Some(5),
                    chunks_committed: 1,
                    total_events_applied: 0,
                    checkpoints: Vec::new(),
                },
            ),
            entry(
                3,
                AaveUpdateOutcome::DryRun {
                    last_update_block: 1,
                    to_block: Some(5),
                },
            ),
        ],
    });
    assert_eq!(clean.disposition(), Some(TerminalDisposition::Clean));

    let mixed = CommandReport::Aave(AaveReport::Updated {
        entries: vec![
            entry(1, advanced()),
            entry(2, stopped(StopReason::ObservationExhausted)),
            entry(3, stopped(StopReason::ResetRequired)),
        ],
    });
    assert_eq!(
        mixed.disposition(),
        Some(TerminalDisposition::InterventionRequired),
        "one blocked market makes the invocation an intervention"
    );
    assert_eq!(mixed.render_lines().len(), 3, "every market still renders");
}

#[test]
fn an_unbootstrapped_market_owes_an_operator_action() {
    let report = CommandReport::Aave(AaveReport::Updated {
        entries: vec![
            entry(1, advanced()),
            entry(2, AaveUpdateOutcome::NeedsBootstrap),
        ],
    });
    assert_eq!(
        report.disposition(),
        Some(TerminalDisposition::OperatorActionRequired),
        "a market skipped for a missing bootstrap stamp requires the operator's bootstrap"
    );
}
