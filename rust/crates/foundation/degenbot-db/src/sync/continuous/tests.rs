//! Acceptance for the continuous observation and lifecycle driver (ADR-112 D7):
//! one completed round classification in, one typed lifecycle and outcome out,
//! with no runtime, RPC, sleep, or database in between.

#![expect(clippy::unwrap_used, clippy::panic)]

use crate::read_session::Observation;
use crate::sync::continuous::{
    CanonicalRound, ContinuousDriver, DriverError, ObservationRound, RoundOutcome, RoundRefusal,
    StopOutcome, FINALIZED_UNSUPPORTED_STRIKES, OBSERVATION_UNAVAILABLE_STRIKES, RETRY_DELAY_MS,
};
use crate::sync::{Lifecycle, RunId, StopReason, TerminalDisposition};

const NOW_MS: i64 = 1_000;
const FINALIZED: u64 = 0;
const HEAD: i64 = 100;

fn driver() -> ContinuousDriver {
    ContinuousDriver::new(RunId::mint())
}

fn canonical_at(head: i64, cursor: i64) -> ObservationRound {
    ObservationRound::Canonical(
        CanonicalRound::new(Observation::finalized_at(NOW_MS, head, FINALIZED), cursor).unwrap(),
    )
}

fn at_starting() -> ContinuousDriver {
    driver()
}

fn at_catching_up() -> ContinuousDriver {
    let mut driver = driver();
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 3)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::CatchingUp)
    );
    driver
}

fn at_following() -> ContinuousDriver {
    let mut driver = driver();
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    driver
}

fn at_recovering() -> ContinuousDriver {
    let mut driver = at_following();
    assert_eq!(
        driver.advance(ObservationRound::Noncanonical).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Recovering)
    );
    driver
}

fn at_paused() -> ContinuousDriver {
    let mut driver = at_following();
    assert_eq!(
        driver
            .advance(ObservationRound::Unavailable)
            .unwrap()
            .retry_delay_ms(),
        Some(RETRY_DELAY_MS)
    );
    driver
}

fn at_stopping() -> ContinuousDriver {
    let mut driver = at_following();
    assert_eq!(
        driver.request_stop(StopReason::AdministrativeStop).unwrap(),
        RoundOutcome::Stopping(StopReason::AdministrativeStop)
    );
    driver
}

fn stopped(outcome: RoundOutcome) -> StopOutcome {
    let RoundOutcome::Stopped(stop) = outcome else {
        panic!("expected a stopped round, got {outcome:?}");
    };
    stop
}

fn failed(outcome: RoundOutcome) -> StopOutcome {
    let RoundOutcome::Failed(stop) = outcome else {
        panic!("expected a failed round, got {outcome:?}");
    };
    stop
}

#[test]
fn canonical_round_moves_starting_by_lag() {
    let mut catching_up = at_starting();
    assert_eq!(catching_up.lifecycle(), Lifecycle::Starting);
    assert!(!catching_up.admits_unit());
    assert_eq!(
        catching_up.advance(canonical_at(HEAD, HEAD - 3)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::CatchingUp)
    );
    assert_eq!(catching_up.lifecycle(), Lifecycle::CatchingUp);
    assert!(catching_up.admits_unit());

    let mut following = at_starting();
    assert_eq!(
        following.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(following.lifecycle(), Lifecycle::Following);
    assert!(following.admits_unit());
}

#[test]
fn lag_boundary_admits_two_blocks_and_promotes_three() {
    let mut driver = at_following();
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 3)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::CatchingUp)
    );
    assert_eq!(driver.lifecycle(), Lifecycle::CatchingUp);
}

#[test]
fn catching_up_follows_within_the_threshold_and_reverts_beyond_it() {
    let mut driver = at_catching_up();
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 3)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::CatchingUp)
    );
    assert_eq!(driver.lifecycle(), Lifecycle::CatchingUp);
}

#[test]
fn paused_resumes_by_lag_and_by_branch() {
    let mut lagging = at_paused();
    assert_eq!(lagging.lifecycle(), Lifecycle::Paused);
    assert!(!lagging.admits_unit());
    assert_eq!(
        lagging.advance(canonical_at(HEAD, HEAD - 3)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::CatchingUp)
    );
    assert_eq!(lagging.lifecycle(), Lifecycle::CatchingUp);

    let mut current = at_paused();
    assert_eq!(
        current.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(current.lifecycle(), Lifecycle::Following);

    let mut branch = at_paused();
    assert_eq!(
        branch.advance(ObservationRound::Noncanonical).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Recovering)
    );
    assert_eq!(branch.lifecycle(), Lifecycle::Recovering);
}

#[test]
fn noncanonical_round_enters_recovering_from_active_and_paused_states() {
    let mut catching_up = at_catching_up();
    assert_eq!(
        catching_up.advance(ObservationRound::Noncanonical).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Recovering)
    );
    assert_eq!(catching_up.lifecycle(), Lifecycle::Recovering);
    assert!(catching_up.admits_unit());

    let mut following = at_following();
    assert_eq!(
        following.advance(ObservationRound::Noncanonical).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Recovering)
    );

    let mut paused = at_paused();
    assert_eq!(
        paused.advance(ObservationRound::Noncanonical).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Recovering)
    );
}

#[test]
fn noncanonical_round_enters_recovering_from_starting() {
    let mut driver = at_starting();
    let run_id = driver.run_id();
    assert_eq!(
        driver.advance(ObservationRound::Noncanonical).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Recovering),
        "a resumed branch the chain no longer serves reaches the runtime recovery path"
    );
    assert_eq!(driver.lifecycle(), Lifecycle::Recovering);
    assert_eq!(driver.finalized_unsupported_strikes(), 0);
    assert_eq!(driver.run_id(), run_id);
    assert!(driver.admits_unit());
}

#[test]
fn recovering_confirms_while_the_branch_stays_noncanonical() {
    let mut driver = at_recovering();
    assert_eq!(
        driver.advance(ObservationRound::Noncanonical).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Recovering)
    );
    assert_eq!(driver.lifecycle(), Lifecycle::Recovering);
}

#[test]
fn canonical_round_while_recovering_catches_up_before_it_follows() {
    let mut driver = at_recovering();
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::CatchingUp)
    );
    assert_eq!(driver.lifecycle(), Lifecycle::CatchingUp);
    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(driver.lifecycle(), Lifecycle::Following);
}

#[test]
fn retryable_failure_pauses_each_active_state_with_the_fixed_delay() {
    let mut states = [
        at_starting(),
        at_catching_up(),
        at_following(),
        at_recovering(),
    ];
    for driver in &mut states {
        let run_id = driver.run_id();
        let outcome = driver.advance(ObservationRound::Unavailable).unwrap();
        assert_eq!(
            outcome,
            RoundOutcome::Paused {
                retry_delay_ms: RETRY_DELAY_MS
            }
        );
        assert_eq!(outcome.retry_delay_ms(), Some(30_000));
        assert_eq!(driver.lifecycle(), Lifecycle::Paused);
        assert_eq!(driver.run_id(), run_id);
        assert!(!driver.admits_unit());
    }

    let mut paused = at_paused();
    let repeated = paused.advance(ObservationRound::Unavailable).unwrap();
    assert_eq!(repeated.retry_delay_ms(), Some(RETRY_DELAY_MS));
    assert_eq!(paused.lifecycle(), Lifecycle::Paused);
}

#[test]
fn cap_pressure_pauses_every_active_state_with_no_delay_and_no_stop_reason() {
    let mut states = [
        at_starting(),
        at_catching_up(),
        at_following(),
        at_recovering(),
        at_paused(),
    ];
    for driver in &mut states {
        let run_id = driver.run_id();
        assert_eq!(driver.pause_for_pressure().unwrap(), Lifecycle::Paused);
        assert_eq!(driver.lifecycle(), Lifecycle::Paused);
        assert_eq!(driver.run_id(), run_id);
        assert!(!driver.admits_unit());
        assert!(!driver.is_terminal(), "cap pressure never ends the run");
        assert_eq!(driver.stopping_reason(), None);
    }

    let mut striking = at_following();
    striking
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(striking.finalized_unsupported_strikes(), 1);
    striking.pause_for_pressure().unwrap();
    assert_eq!(
        striking.finalized_unsupported_strikes(),
        0,
        "a cap pause rests on a successful observation, so it clears the strike count"
    );

    let mut stopping = at_stopping();
    assert!(matches!(
        stopping.pause_for_pressure(),
        Err(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Stopping
        })
    ));
    assert_eq!(stopping.lifecycle(), Lifecycle::Stopping);

    let mut stopped = driver();
    stopped
        .request_stop(StopReason::AdministrativeStop)
        .unwrap();
    stopped.finish().unwrap();
    assert!(matches!(
        stopped.pause_for_pressure(),
        Err(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Stopped
        })
    ));
}

#[test]
fn finalized_unsupported_rounds_promote_on_the_third_consecutive_strike() {
    let mut driver = at_following();
    let run_id = driver.run_id();
    assert_eq!(
        driver
            .advance(ObservationRound::FinalizedUnsupported)
            .unwrap(),
        RoundOutcome::Paused {
            retry_delay_ms: RETRY_DELAY_MS
        }
    );
    assert_eq!(driver.finalized_unsupported_strikes(), 1);
    assert_eq!(driver.lifecycle(), Lifecycle::Paused);
    assert_eq!(driver.run_id(), run_id);

    assert_eq!(
        driver
            .advance(ObservationRound::FinalizedUnsupported)
            .unwrap(),
        RoundOutcome::Paused {
            retry_delay_ms: RETRY_DELAY_MS
        }
    );
    assert_eq!(driver.finalized_unsupported_strikes(), 2);
    assert_eq!(driver.lifecycle(), Lifecycle::Paused);
    assert!(!driver.is_terminal());

    let stop = stopped(
        driver
            .advance(ObservationRound::FinalizedUnsupported)
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::FinalizedUnsupported);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
    assert_eq!(driver.lifecycle(), Lifecycle::Stopped);
    assert!(driver.is_terminal());
    assert_eq!(driver.finalized_unsupported_strikes(), 3);
    assert_eq!(driver.run_id(), run_id);
}

#[test]
fn valid_finalized_round_resets_the_strike_count() {
    let mut driver = at_following();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 2);

    assert_eq!(
        driver.advance(canonical_at(HEAD, HEAD - 2)).unwrap(),
        RoundOutcome::Continuing(Lifecycle::Following)
    );
    assert_eq!(driver.finalized_unsupported_strikes(), 0);

    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 2);
    assert_eq!(driver.lifecycle(), Lifecycle::Paused);
    assert!(!driver.is_terminal());
}

#[test]
fn unavailable_round_resets_the_strike_count() {
    let mut driver = at_paused();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 2);

    let unavailable = driver.advance(ObservationRound::Unavailable).unwrap();
    assert_eq!(
        unavailable,
        RoundOutcome::Paused {
            retry_delay_ms: RETRY_DELAY_MS
        }
    );
    assert_eq!(driver.finalized_unsupported_strikes(), 0);
    assert_eq!(driver.lifecycle(), Lifecycle::Paused);

    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 2);
    assert!(!driver.is_terminal());
}

#[test]
fn noncanonical_round_resets_the_strike_count() {
    let mut driver = at_paused();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 2);

    let noncanonical = driver.advance(ObservationRound::Noncanonical).unwrap();
    assert_eq!(
        noncanonical,
        RoundOutcome::Continuing(Lifecycle::Recovering)
    );
    assert_eq!(driver.finalized_unsupported_strikes(), 0);
    assert_eq!(driver.lifecycle(), Lifecycle::Recovering);
}

#[test]
fn alternating_rounds_never_accumulate_a_third_strike() {
    let mut driver = at_paused();
    for _ in 0..4 {
        driver
            .advance(ObservationRound::FinalizedUnsupported)
            .unwrap();
        assert_eq!(driver.finalized_unsupported_strikes(), 1);
        driver.advance(ObservationRound::Unavailable).unwrap();
        assert_eq!(driver.finalized_unsupported_strikes(), 0);
        driver
            .advance(ObservationRound::FinalizedUnsupported)
            .unwrap();
        assert_eq!(driver.finalized_unsupported_strikes(), 1);
        driver.advance(ObservationRound::Noncanonical).unwrap();
        assert_eq!(driver.finalized_unsupported_strikes(), 0);
        assert!(!driver.is_terminal());
    }
    assert_eq!(driver.lifecycle(), Lifecycle::Recovering);

    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    let stop = stopped(
        driver
            .advance(ObservationRound::FinalizedUnsupported)
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::FinalizedUnsupported);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
}

#[test]
fn graceful_stop_forbids_units_until_the_atomic_boundary() {
    let mut driver = at_following();
    assert_eq!(
        driver.request_stop(StopReason::AdministrativeStop).unwrap(),
        RoundOutcome::Stopping(StopReason::AdministrativeStop)
    );
    assert_eq!(driver.lifecycle(), Lifecycle::Stopping);
    assert!(!driver.admits_unit());
    assert_eq!(
        driver.stopping_reason(),
        Some(StopReason::AdministrativeStop)
    );
    let run_id = driver.run_id();

    assert!(matches!(
        driver.advance(canonical_at(HEAD, HEAD - 2)),
        Err(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Stopping
        })
    ));
    assert_eq!(driver.lifecycle(), Lifecycle::Stopping);
    assert_eq!(driver.run_id(), run_id);

    let stop = driver.finish().unwrap();
    assert_eq!(stop.reason(), StopReason::AdministrativeStop);
    assert_eq!(stop.disposition(), TerminalDisposition::Clean);
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
    assert_eq!(driver.lifecycle(), Lifecycle::Stopped);
    assert!(driver.is_terminal());
    assert_eq!(driver.stopping_reason(), None);
    assert!(matches!(
        driver.finish(),
        Err(DriverError::NotStopping {
            lifecycle: Lifecycle::Stopped
        })
    ));
}

#[test]
fn a_repeated_stop_request_cannot_replace_the_pending_reason() {
    let mut driver = at_stopping();
    assert!(matches!(
        driver.request_stop(StopReason::ResetRequired),
        Err(DriverError::Transition(_))
    ));
    assert_eq!(driver.lifecycle(), Lifecycle::Stopping);
    assert_eq!(
        driver.stopping_reason(),
        Some(StopReason::AdministrativeStop)
    );
    assert_eq!(
        driver.finish().unwrap().reason(),
        StopReason::AdministrativeStop
    );
}

#[test]
fn finish_without_a_stop_request_is_refused() {
    let mut driver = at_following();
    assert!(matches!(
        driver.finish(),
        Err(DriverError::NotStopping {
            lifecycle: Lifecycle::Following
        })
    ));
    assert_eq!(driver.lifecycle(), Lifecycle::Following);
    assert!(driver.admits_unit());
}

#[test]
fn fence_compromise_and_internal_failure_terminate_failed() {
    let mut following = at_following();
    let stop = failed(
        following
            .request_stop(StopReason::FenceCompromised)
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::FenceCompromised);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(stop.lifecycle(), Lifecycle::Failed);
    assert_eq!(following.lifecycle(), Lifecycle::Failed);
    assert!(following.is_terminal());
    assert!(!following.admits_unit());
    assert!(matches!(
        following.advance(canonical_at(HEAD, HEAD - 2)),
        Err(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Failed
        })
    ));

    let mut catching_up = at_catching_up();
    let stop = failed(
        catching_up
            .request_stop(StopReason::InternalFailure)
            .unwrap(),
    );
    assert_eq!(stop.reason(), StopReason::InternalFailure);
    assert_eq!(stop.lifecycle(), Lifecycle::Failed);
    assert_eq!(catching_up.lifecycle(), Lifecycle::Failed);

    let mut stopping = at_stopping();
    let stop = failed(stopping.request_stop(StopReason::FenceCompromised).unwrap());
    assert_eq!(stop.lifecycle(), Lifecycle::Failed);
    assert_eq!(stopping.stopping_reason(), None);
}

#[test]
fn ordinary_refusals_terminate_stopped() {
    let mut reset = at_paused();
    assert_eq!(
        reset.request_stop(StopReason::ResetRequired).unwrap(),
        RoundOutcome::Stopping(StopReason::ResetRequired)
    );
    let stop = reset.finish().unwrap();
    assert_eq!(stop.reason(), StopReason::ResetRequired);
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);

    let mut mode = at_following();
    mode.request_stop(StopReason::ModeMismatch).unwrap();
    let stop = mode.finish().unwrap();
    assert_eq!(
        stop.disposition(),
        TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);

    let mut eligibility = at_catching_up();
    eligibility
        .request_stop(StopReason::ContinuousResetRequired)
        .unwrap();
    assert_eq!(eligibility.lifecycle(), Lifecycle::Stopping);
    let stop = eligibility.finish().unwrap();
    assert_eq!(stop.disposition(), TerminalDisposition::Retryable);
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
}

#[test]
fn terminal_states_reject_further_work() {
    let mut driver = at_stopping();
    driver.finish().unwrap();
    assert!(matches!(
        driver.advance(ObservationRound::Noncanonical),
        Err(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Stopped
        })
    ));
    assert!(matches!(
        driver.advance(ObservationRound::Unavailable),
        Err(DriverError::NotAcceptingRounds {
            lifecycle: Lifecycle::Stopped
        })
    ));
    assert!(matches!(
        driver.request_stop(StopReason::AdministrativeStop),
        Err(DriverError::Transition(_))
    ));
    assert!(matches!(
        driver.finish(),
        Err(DriverError::NotStopping {
            lifecycle: Lifecycle::Stopped
        })
    ));
    assert!(!driver.admits_unit());
}

#[test]
fn canonical_round_requires_finality_and_a_chain_height() {
    assert_eq!(
        CanonicalRound::new(Observation::at(NOW_MS, HEAD), HEAD - 1),
        Err(RoundRefusal::NotFinalized)
    );
    assert_eq!(
        CanonicalRound::new(Observation::finalized_at(NOW_MS, HEAD, FINALIZED), -1),
        Err(RoundRefusal::CursorNotHeight { cursor: -1 })
    );
}

#[test]
fn finalized_null_strikes_pause_resume_and_stop_in_both_states() {
    for mut driver in [at_catching_up(), at_following()] {
        for strike in 1..=2 {
            assert_eq!(
                driver
                    .advance(ObservationRound::FinalizedUnsupported)
                    .unwrap(),
                RoundOutcome::Paused {
                    retry_delay_ms: RETRY_DELAY_MS
                },
                "finalized-null strike {strike} pauses for the fixed delay"
            );
            assert_eq!(driver.finalized_unsupported_strikes(), strike);
        }
        assert_eq!(
            driver.advance(canonical_at(HEAD, HEAD - 3)).unwrap(),
            RoundOutcome::Continuing(Lifecycle::CatchingUp),
            "a canonical round resumes the run by its lag"
        );
        assert_eq!(driver.finalized_unsupported_strikes(), 0);
        assert_eq!(driver.observation_unavailable_strikes(), 0);

        for _ in 0..FINALIZED_UNSUPPORTED_STRIKES - 1 {
            driver
                .advance(ObservationRound::FinalizedUnsupported)
                .unwrap();
        }
        let stop = stopped(
            driver
                .advance(ObservationRound::FinalizedUnsupported)
                .unwrap(),
        );
        assert_eq!(stop.reason(), StopReason::FinalizedUnsupported);
        assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
        assert_eq!(driver.lifecycle(), Lifecycle::Stopped);
    }
}

#[test]
fn unavailable_rounds_pause_twice_and_stop_on_the_third_consecutive_strike() {
    let mut driver = at_catching_up();
    let run_id = driver.run_id();
    for strike in 1..=2 {
        assert_eq!(
            driver.advance(ObservationRound::Unavailable).unwrap(),
            RoundOutcome::Paused {
                retry_delay_ms: RETRY_DELAY_MS
            }
        );
        assert_eq!(driver.observation_unavailable_strikes(), strike);
        assert_eq!(driver.lifecycle(), Lifecycle::Paused);
        assert!(!driver.is_terminal());
    }

    let stop = stopped(driver.advance(ObservationRound::Unavailable).unwrap());
    assert_eq!(stop.reason(), StopReason::ObservationExhausted);
    assert_eq!(stop.disposition(), TerminalDisposition::Retryable);
    assert_eq!(stop.lifecycle(), Lifecycle::Stopped);
    assert_eq!(driver.lifecycle(), Lifecycle::Stopped);
    assert!(driver.is_terminal());
    assert_eq!(
        driver.observation_unavailable_strikes(),
        OBSERVATION_UNAVAILABLE_STRIKES
    );
    assert_eq!(driver.run_id(), run_id, "one run, one terminal record");
}

#[test]
fn the_strike_matrix_resets_the_two_budgets_exactly() {
    let mut driver = at_following();
    driver.advance(ObservationRound::Unavailable).unwrap();
    driver.advance(ObservationRound::Unavailable).unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 1);
    assert_eq!(
        driver.observation_unavailable_strikes(),
        2,
        "a finalized-null round leaves the unavailable budget exactly where it was"
    );

    driver.pause_for_pressure().unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 0);
    assert_eq!(driver.observation_unavailable_strikes(), 0);

    driver.advance(ObservationRound::Unavailable).unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 2);
    assert_eq!(driver.observation_unavailable_strikes(), 1);
    driver.advance(canonical_at(HEAD, HEAD - 2)).unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 0);
    assert_eq!(driver.observation_unavailable_strikes(), 0);

    driver.advance(ObservationRound::Unavailable).unwrap();
    driver.advance(ObservationRound::Noncanonical).unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 0);
    assert_eq!(driver.observation_unavailable_strikes(), 0);

    driver
        .advance(ObservationRound::FinalizedUnsupported)
        .unwrap();
    driver.advance(ObservationRound::Unavailable).unwrap();
    assert_eq!(driver.finalized_unsupported_strikes(), 0);
    assert_eq!(
        driver.observation_unavailable_strikes(),
        1,
        "a spent observation round zeroes the finalized-null budget"
    );
}

#[test]
fn unavailable_first_alternation_terminates_by_the_fifth_round() {
    let mut driver = at_catching_up();
    let schedule = [
        ObservationRound::Unavailable,
        ObservationRound::FinalizedUnsupported,
        ObservationRound::Unavailable,
        ObservationRound::FinalizedUnsupported,
        ObservationRound::Unavailable,
    ];
    for (index, round) in schedule.iter().enumerate() {
        let outcome = driver.advance(*round).unwrap();
        if index + 1 < schedule.len() {
            assert!(
                !outcome.is_terminal(),
                "round {} is not the third spent round",
                index + 1
            );
        } else {
            assert_eq!(stopped(outcome).reason(), StopReason::ObservationExhausted);
        }
    }
    assert!(driver.is_terminal());
}

#[test]
fn finalized_first_alternation_terminates_by_the_sixth_round() {
    let mut driver = at_catching_up();
    let mut schedule = vec![
        ObservationRound::FinalizedUnsupported,
        ObservationRound::Unavailable,
        ObservationRound::FinalizedUnsupported,
        ObservationRound::Unavailable,
        ObservationRound::FinalizedUnsupported,
        ObservationRound::Unavailable,
    ];
    let terminal = schedule.pop().unwrap();
    for round in schedule {
        assert!(!driver.advance(round).unwrap().is_terminal());
    }
    assert_eq!(
        stopped(driver.advance(terminal).unwrap()).reason(),
        StopReason::ObservationExhausted
    );
}

#[test]
fn the_worst_pure_failure_schedule_terminates_on_the_ninth_round() {
    let mut driver = at_catching_up();
    let mut schedule = Vec::new();
    for _ in 0..3 {
        schedule.push(ObservationRound::FinalizedUnsupported);
        schedule.push(ObservationRound::FinalizedUnsupported);
        schedule.push(ObservationRound::Unavailable);
    }
    let terminal = schedule.pop().unwrap();
    for (index, round) in schedule.iter().enumerate() {
        assert!(
            !driver.advance(*round).unwrap().is_terminal(),
            "round {} must not be terminal",
            index + 1
        );
    }
    assert_eq!(
        stopped(driver.advance(terminal).unwrap()).reason(),
        StopReason::ObservationExhausted
    );
    assert!(
        driver.is_terminal(),
        "no pure-failure schedule pauses forever"
    );
}
