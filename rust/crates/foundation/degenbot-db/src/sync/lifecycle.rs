use std::fmt;

use crate::sync::error::{SyncError, SyncField};
use crate::sync::identity::ProjectionFamily;

/// Which write mode a run record belongs to (ADR-112 D6, ADR-111 D1).
///
/// One mode remains: every run the unified engine admits is a continuous run,
/// whatever its stopping policy. The column stays because the registry's
/// run-owned records state it and the schema admits its historical value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// The unified engine's continuous run (ADR-111 D1).
    Continuous,
}

impl Mode {
    /// Every mode.
    pub const ALL: &'static [Self] = &[Self::Continuous];

    /// The stored discriminator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continuous => "continuous",
        }
    }

    /// Parse a stored discriminator.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the value is not a mode.
    pub fn parse(value: &str) -> Result<Self, SyncError> {
        Self::ALL
            .iter()
            .copied()
            .find(|mode| mode.as_str() == value)
            .ok_or_else(|| SyncError::Unknown {
                field: SyncField::Mode,
                value: value.to_string(),
            })
    }
}

/// The mode a run record stores, as the row spells it (ADR-112 D6).
///
/// What a record stores and whether a run can advance under it are two
/// questions. A row an older binary wrote keeps its stored value as a historical
/// rendering, so the registry's reads — status, the guarded clear, the disaster
/// doors — render it and return instead of refusing whole on one pre-cutover
/// row. Only a runnable mode admits a run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RecordedMode {
    /// A mode this binary's engine runs.
    Runnable(Mode),
    /// A value no run this binary admits can advance under.
    Historical(String),
}

impl RecordedMode {
    /// Read a stored discriminator without refusing an unknown one.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        Mode::parse(value).map_or_else(|_| Self::Historical(value.to_string()), Self::Runnable)
    }

    /// The stored discriminator, as the row spells it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Runnable(mode) => mode.as_str(),
            Self::Historical(value) => value,
        }
    }

    /// The runnable mode, when the stored value names one.
    #[must_use]
    pub fn runnable(&self) -> Option<Mode> {
        match self {
            Self::Runnable(mode) => Some(*mode),
            Self::Historical(_) => None,
        }
    }

    /// The stored value, when no run this binary admits can advance under it.
    #[must_use]
    pub fn historical(&self) -> Option<&str> {
        match self {
            Self::Runnable(_) => None,
            Self::Historical(value) => Some(value),
        }
    }
}

impl fmt::Display for RecordedMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The updater lifecycle (ADR-112 D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lifecycle {
    /// The run holds its fence and has produced no unit.
    Starting,
    /// More than two blocks behind the observed head, or replaying a baseline
    /// or recovery.
    CatchingUp,
    /// Within two blocks of the observed head, performing normal work.
    Following,
    /// Recovering a noncanonical continuous branch.
    Recovering,
    /// Healthy, holding its fence, and refusing new commits on purpose.
    Paused,
    /// Stopping: no new unit, heartbeat until the current unit reaches its
    /// atomic boundary.
    Stopping,
    /// Terminal: the fence was released.
    Stopped,
    /// Terminal: a violated invariant or an unreconcilable fence.
    Failed,
}

impl Lifecycle {
    /// Every lifecycle state, in the plan's order.
    pub const ALL: &'static [Self] = &[
        Self::Starting,
        Self::CatchingUp,
        Self::Following,
        Self::Recovering,
        Self::Paused,
        Self::Stopping,
        Self::Stopped,
        Self::Failed,
    ];

    /// The stored discriminator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::CatchingUp => "catching_up",
            Self::Following => "following",
            Self::Recovering => "recovering",
            Self::Paused => "paused",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    /// Parse a stored discriminator.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the value is not a lifecycle state.
    pub fn parse(value: &str) -> Result<Self, SyncError> {
        Self::ALL
            .iter()
            .copied()
            .find(|state| state.as_str() == value)
            .ok_or_else(|| SyncError::Unknown {
                field: SyncField::Lifecycle,
                value: value.to_string(),
            })
    }

    /// `Stopped` and `Failed` are terminal for one run identity.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }
}

impl fmt::Display for Lifecycle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Which lifecycle machine governs a run record: the manual subset a
/// mode-less historical record was written under, or the full continuous table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Machine {
    /// `Starting | CatchingUp | Stopping | Stopped | Failed` only.
    Manual,
    /// The full table, including `Following`, `Recovering`, and `Paused`.
    Continuous,
}

impl Machine {
    /// Whether `from -> to` is an edge of this machine.
    ///
    /// Every active state admits both terminal states: the outcome that ended a
    /// run lands on the lifecycle the run held at that moment, never through an
    /// intermediate `Stopping`.
    #[must_use]
    pub const fn admits(self, from: Lifecycle, to: Lifecycle) -> bool {
        match self {
            Self::Manual => match from {
                Lifecycle::Starting | Lifecycle::CatchingUp => matches!(
                    to,
                    Lifecycle::CatchingUp
                        | Lifecycle::Failed
                        | Lifecycle::Stopping
                        | Lifecycle::Stopped
                ),
                Lifecycle::Stopping => matches!(to, Lifecycle::Stopped | Lifecycle::Failed),
                _ => false,
            },
            Self::Continuous => match from {
                Lifecycle::Starting => matches!(
                    to,
                    Lifecycle::CatchingUp
                        | Lifecycle::Following
                        | Lifecycle::Recovering
                        | Lifecycle::Paused
                        | Lifecycle::Stopping
                        | Lifecycle::Stopped
                        | Lifecycle::Failed
                ),
                Lifecycle::CatchingUp | Lifecycle::Following => matches!(
                    to,
                    Lifecycle::CatchingUp
                        | Lifecycle::Following
                        | Lifecycle::Recovering
                        | Lifecycle::Paused
                        | Lifecycle::Stopping
                        | Lifecycle::Stopped
                        | Lifecycle::Failed
                ),
                Lifecycle::Recovering => matches!(
                    to,
                    Lifecycle::CatchingUp
                        | Lifecycle::Paused
                        | Lifecycle::Stopping
                        | Lifecycle::Stopped
                        | Lifecycle::Failed
                ),
                Lifecycle::Paused => matches!(
                    to,
                    Lifecycle::CatchingUp
                        | Lifecycle::Following
                        | Lifecycle::Recovering
                        | Lifecycle::Stopping
                        | Lifecycle::Stopped
                        | Lifecycle::Failed
                ),
                Lifecycle::Stopping => matches!(to, Lifecycle::Stopped | Lifecycle::Failed),
                Lifecycle::Stopped | Lifecycle::Failed => false,
            },
        }
    }

    /// The typed transition: the admitted target, or the refusal naming both
    /// endpoints.
    ///
    /// # Errors
    ///
    /// [`SyncError::Transition`] when this machine has no such edge.
    pub fn transition(self, from: Lifecycle, to: Lifecycle) -> Result<Lifecycle, SyncError> {
        if self.admits(from, to) {
            Ok(to)
        } else {
            Err(SyncError::Transition { from, to })
        }
    }
}

/// Why a run stopped, which determines its terminal disposition and the state
/// it lands in (ADR-112 D7/D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopReason {
    /// The resolved target completed.
    TargetComplete,
    /// The target is at or below the numeric cursor.
    AlreadyAdvanced,
    /// The operator cancelled the run cooperatively.
    Cancelled,
    /// An administrative stop before the target completed: a chunk cap that
    /// landed short of the request, or a cursor the run could not continue from.
    AdministrativeStop,
    /// The provider's observation budget was exhausted.
    ObservationExhausted,
    /// A finalized observation came back null or unsupported-shaped.
    FinalizedObservationFailed,
    /// The resume anchor could not be observed.
    AnchorUnavailable,
    /// A writer acquisition or commit lost a race to another writer
    /// (`MarketHeld`/`StaleWriter`); the supervisor's next acquisition settles
    /// it, so this is ordinary contention rather than an anchor fault.
    ContentionLost,
    /// A `Forward` cursor is above the finalized watermark observed at startup.
    ContinuousResetRequired,
    /// The requested target sits above the allowed ceiling.
    TargetAboveAllowedCeiling,
    /// The journal-free advance reached the observed finalized watermark and the
    /// blocks above it are follow-phase work this run did not follow (ADR-111 D2).
    FollowPhaseOwed,
    /// The requested mode does not match the stored projection state.
    ModeMismatch,
    /// State cannot be trusted or used (unknown origin, noncanonical parent).
    ResetRequired,
    /// The bounded pool re-plans were exhausted against a moved cursor.
    CursorMoved,
    /// The chain does not support finalized observations.
    FinalizedUnsupported,
    /// The configuration cannot produce the observation the run needs.
    ObservationUnavailable,
    /// The held fence was replaced or lost.
    FenceCompromised,
    /// An unexpected error or a violated invariant.
    InternalFailure,
}

impl StopReason {
    /// Every stop reason, in the terminal-outcome table's order.
    pub const ALL: &'static [Self] = &[
        Self::TargetComplete,
        Self::AlreadyAdvanced,
        Self::Cancelled,
        Self::AdministrativeStop,
        Self::ObservationExhausted,
        Self::FinalizedObservationFailed,
        Self::AnchorUnavailable,
        Self::ContentionLost,
        Self::ContinuousResetRequired,
        Self::TargetAboveAllowedCeiling,
        Self::FollowPhaseOwed,
        Self::ModeMismatch,
        Self::ResetRequired,
        Self::CursorMoved,
        Self::FinalizedUnsupported,
        Self::ObservationUnavailable,
        Self::FenceCompromised,
        Self::InternalFailure,
    ];

    /// The stored discriminator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TargetComplete => "target_complete",
            Self::AlreadyAdvanced => "already_advanced",
            Self::Cancelled => "cancelled",
            Self::AdministrativeStop => "administrative_stop",
            Self::ObservationExhausted => "observation_exhausted",
            Self::FinalizedObservationFailed => "finalized_observation_failed",
            Self::AnchorUnavailable => "anchor_unavailable",
            Self::ContentionLost => "contention_lost",
            Self::ContinuousResetRequired => "continuous_reset_required",
            Self::TargetAboveAllowedCeiling => "target_above_allowed_ceiling",
            Self::FollowPhaseOwed => "follow_phase_owed",
            Self::ModeMismatch => "mode_mismatch",
            Self::ResetRequired => "reset_required",
            Self::CursorMoved => "cursor_moved",
            Self::FinalizedUnsupported => "finalized_unsupported",
            Self::ObservationUnavailable => "observation_unavailable",
            Self::FenceCompromised => "fence_compromised",
            Self::InternalFailure => "internal_failure",
        }
    }

    /// Parse a stored discriminator.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the value is not a stop reason.
    pub fn parse(value: &str) -> Result<Self, SyncError> {
        Self::ALL
            .iter()
            .copied()
            .find(|reason| reason.as_str() == value)
            .ok_or_else(|| SyncError::Unknown {
                field: SyncField::StopReason,
                value: value.to_string(),
            })
    }

    /// The disposition this outcome drives on the supervisor.
    #[must_use]
    pub const fn disposition(self) -> TerminalDisposition {
        match self {
            Self::TargetComplete
            | Self::AlreadyAdvanced
            | Self::Cancelled
            | Self::AdministrativeStop
            | Self::FollowPhaseOwed => TerminalDisposition::Clean,
            Self::ObservationExhausted
            | Self::FinalizedObservationFailed
            | Self::AnchorUnavailable
            | Self::ContentionLost
            | Self::ContinuousResetRequired => TerminalDisposition::Retryable,
            Self::TargetAboveAllowedCeiling | Self::ModeMismatch => {
                TerminalDisposition::OperatorActionRequired
            }
            Self::ResetRequired
            | Self::CursorMoved
            | Self::FinalizedUnsupported
            | Self::ObservationUnavailable
            | Self::FenceCompromised
            | Self::InternalFailure => TerminalDisposition::InterventionRequired,
        }
    }

    /// The terminal lifecycle this outcome lands in: a violated invariant or a
    /// lost fence is `Failed`, every other stop is `Stopped`.
    #[must_use]
    pub const fn terminal_lifecycle(self) -> Lifecycle {
        match self {
            Self::FenceCompromised | Self::InternalFailure => Lifecycle::Failed,
            _ => Lifecycle::Stopped,
        }
    }

    /// The administrative clear this outcome declares when it blocks automatic
    /// restart, for a projection of `family`.
    ///
    /// A reset is one door per family — `degenbot aave reset` for a market,
    /// `degenbot pool reset` for one exchange — because a reset's blast radius is
    /// the projection it names. Every other intervention declares
    /// `clear-updater` whichever family it belongs to.
    #[must_use]
    pub const fn declared_clear(self, family: ProjectionFamily) -> DeclaredClear {
        match (self, family) {
            (Self::ResetRequired, ProjectionFamily::AaveMarket(_)) => DeclaredClear::AaveReset,
            (Self::ResetRequired, ProjectionFamily::PoolExchange { .. }) => {
                DeclaredClear::PoolReset
            }
            _ => DeclaredClear::ClearUpdater,
        }
    }

    /// The operator action a pending `OperatorActionRequired` outcome names.
    #[must_use]
    pub const fn pending_action(self) -> PendingAction {
        match self {
            Self::ModeMismatch => PendingAction::ModeSelection,
            _ => PendingAction::TargetSelection,
        }
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The supervisor consequence of a run's terminal outcome (ADR-112 D7).
///
/// The declaration order is the severity ladder a mixed multi-scope outcome
/// folds with: `Clean` < `Retryable` < `OperatorActionRequired` <
/// `InterventionRequired`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TerminalDisposition {
    /// Restart or resume is harmless.
    Clean,
    /// Restart after fixing transport or provider availability.
    Retryable,
    /// The operator selects an eligible target or compatible mode; no clear.
    OperatorActionRequired,
    /// No automatic restart until the declared administrative clear.
    InterventionRequired,
}

impl TerminalDisposition {
    /// Every disposition, in the exit-code table's order.
    pub const ALL: &'static [Self] = &[
        Self::Clean,
        Self::Retryable,
        Self::OperatorActionRequired,
        Self::InterventionRequired,
    ];

    /// The stored discriminator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Retryable => "retryable",
            Self::OperatorActionRequired => "operator_action_required",
            Self::InterventionRequired => "intervention_required",
        }
    }

    /// Parse a stored discriminator.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the value is not a disposition.
    pub fn parse(value: &str) -> Result<Self, SyncError> {
        Self::ALL
            .iter()
            .copied()
            .find(|disposition| disposition.as_str() == value)
            .ok_or_else(|| SyncError::Unknown {
                field: SyncField::Disposition,
                value: value.to_string(),
            })
    }
}

impl fmt::Display for TerminalDisposition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How a run ended, as every console door renders it.
///
/// One projection, not a formula per door: the record states the terminal
/// [`StopReason`], the caller's cancel latch says whether an operator asked for
/// the stop, and `pool update`, `pool sync`, `aave update`, the run's
/// `RunTerminal` report, and the Python seam all render this value instead of
/// re-deriving the same verdict five times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunStop {
    /// The operator's cooperative cancel ended the run.
    Cancelled,
    /// The run finished the work its own target named.
    Completed,
    /// The run stopped for a named reason that is not completion.
    Stopped(StopReason),
}

impl RunStop {
    /// Project a finished run's recorded outcome.
    ///
    /// The record states the cause, so no console consults a process-local latch
    /// to find out whether an operator asked for the stop. A clean disposition is
    /// completion: the run committed its work and owes nothing further.
    /// Everything else is the named stop it recorded.
    #[must_use]
    pub const fn of(outcome: StopReason) -> Self {
        match outcome {
            StopReason::Cancelled => Self::Cancelled,
            reason => match reason.disposition() {
                TerminalDisposition::Clean => Self::Completed,
                _ => Self::Stopped(reason),
            },
        }
    }

    /// Whether an operator's cancel ended the run.
    #[must_use]
    pub const fn is_cancelled(self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl fmt::Display for RunStop {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("cancelled"),
            Self::Completed => formatter.write_str("completed"),
            Self::Stopped(reason) => reason.fmt(formatter),
        }
    }
}

/// The completeness claim a cursor carries (ADR-112 D6, ADR-111).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorOrigin {
    /// A bootstrap start with no completeness claim and no hash.
    ColdBoot,
    /// An exact numeric forward position with a terminal hash.
    Forward,
    /// Exact continuous branch progress.
    Continuous,
    /// Ambiguous migrated numeric state; a reset is required.
    Unknown,
}

impl CursorOrigin {
    /// Every origin, in the plan's order.
    pub const ALL: &'static [Self] = &[
        Self::ColdBoot,
        Self::Forward,
        Self::Continuous,
        Self::Unknown,
    ];

    /// The stored discriminator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ColdBoot => "cold_boot",
            Self::Forward => "forward",
            Self::Continuous => "continuous",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a stored discriminator.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the value is not an origin.
    pub fn parse(value: &str) -> Result<Self, SyncError> {
        Self::ALL
            .iter()
            .copied()
            .find(|origin| origin.as_str() == value)
            .ok_or_else(|| SyncError::Unknown {
                field: SyncField::CursorOrigin,
                value: value.to_string(),
            })
    }
}

/// Continuous eligibility, projection-persistent beside the Aave cursor and
/// never run-owned (ADR-112 D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContinuousEligibility {
    /// No continuous attempt has evaluated this projection.
    NotEvaluated,
    /// Exact branch progress exists; continuous resume is possible.
    Eligible,
    /// A `Forward` cursor sits above the observed finalized watermark.
    ContinuousResetRequired,
}

impl ContinuousEligibility {
    /// Every eligibility value, in the plan's order.
    pub const ALL: &'static [Self] = &[
        Self::NotEvaluated,
        Self::Eligible,
        Self::ContinuousResetRequired,
    ];

    /// The stored discriminator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotEvaluated => "not_evaluated",
            Self::Eligible => "eligible",
            Self::ContinuousResetRequired => "continuous_reset_required",
        }
    }

    /// Parse a stored discriminator.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the value is not an eligibility value.
    pub fn parse(value: &str) -> Result<Self, SyncError> {
        Self::ALL
            .iter()
            .copied()
            .find(|eligibility| eligibility.as_str() == value)
            .ok_or_else(|| SyncError::Unknown {
                field: SyncField::ContinuousEligibility,
                value: value.to_string(),
            })
    }
}

/// Who wrote a record: a run that owned a fence, or a run-less diagnostic
/// authorized by a preview scope (ADR-112 D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordOrigin {
    /// A run that created a `RunId` and epoch.
    RunOwned,
    /// A run-less diagnostic; it carries a predecessor and never an epoch.
    Diagnostic,
}

impl RecordOrigin {
    /// Every origin.
    pub const ALL: &'static [Self] = &[Self::RunOwned, Self::Diagnostic];

    /// The stored discriminator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunOwned => "run_owned",
            Self::Diagnostic => "diagnostic",
        }
    }

    /// Parse a stored discriminator.
    ///
    /// # Errors
    ///
    /// [`SyncError::Unknown`] when the value is not a record origin.
    pub fn parse(value: &str) -> Result<Self, SyncError> {
        Self::ALL
            .iter()
            .copied()
            .find(|origin| origin.as_str() == value)
            .ok_or_else(|| SyncError::Unknown {
                field: SyncField::RecordOrigin,
                value: value.to_string(),
            })
    }
}

/// The administrative clear a blocked record declares (ADR-112 D10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeclaredClear {
    /// `degenbot database clear-updater` acknowledges the record.
    ClearUpdater,
    /// `degenbot aave reset` is the administrative clear for a market's outcome.
    AaveReset,
    /// `degenbot pool reset` is the administrative clear for one exchange's
    /// outcome.
    PoolReset,
}

impl DeclaredClear {
    /// The command this clear names.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClearUpdater => "clear-updater",
            Self::AaveReset => "aave reset",
            Self::PoolReset => "pool reset",
        }
    }
}

impl fmt::Display for DeclaredClear {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The operator action a pending `OperatorActionRequired` record waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PendingAction {
    /// Select a target that is inside the allowed ceiling.
    TargetSelection,
    /// Select the mode the projection's stored state matches.
    ModeSelection,
}

impl PendingAction {
    /// The action's human name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TargetSelection => "target",
            Self::ModeSelection => "mode",
        }
    }
}

impl fmt::Display for PendingAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A reader-time judgment of one active run, never a persisted lifecycle state
/// (ADR-112 D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Health {
    /// The record is not an active run, so it has no health.
    NotApplicable,
    /// The fence is missing or its identity cannot be reconciled.
    Compromised,
    /// The heartbeat is older than the threshold, or the fence is present and
    /// free.
    Stale,
    /// Fence held and heartbeat fresh, but the cursor trails the caller's head.
    Lagging,
    /// The record's mirrored cursor or the caller's observed head is absent, so
    /// the lag cannot be measured and liveness cannot be certified.
    Unknown,
    /// Fence held, heartbeat fresh, cursor within the lag threshold.
    Live,
}

/// `RequireCurrent` admits only `Following + Live` (ADR-112 D7): a partially
/// caught-up market is not a coherent current world state.
#[must_use]
pub const fn require_current_admits(lifecycle: Lifecycle, health: Health) -> bool {
    matches!((lifecycle, health), (Lifecycle::Following, Health::Live))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The terminal edge is the one edge no intermediate state gates: every active
    /// state lands on the state the recorded outcome names.
    #[test]
    fn every_active_state_admits_both_terminal_states() {
        for from in Lifecycle::ALL
            .iter()
            .copied()
            .filter(|state| !state.is_terminal())
        {
            for to in [Lifecycle::Stopped, Lifecycle::Failed] {
                assert!(
                    Machine::Continuous.admits(from, to),
                    "continuous: {from} -> {to}"
                );
            }
        }
        for from in [
            Lifecycle::Starting,
            Lifecycle::CatchingUp,
            Lifecycle::Stopping,
        ] {
            for to in [Lifecycle::Stopped, Lifecycle::Failed] {
                assert!(Machine::Manual.admits(from, to), "manual: {from} -> {to}");
            }
        }
        for terminal in [Lifecycle::Stopped, Lifecycle::Failed] {
            for to in Lifecycle::ALL {
                assert!(
                    !Machine::Continuous.admits(terminal, *to),
                    "{terminal} is terminal, so it admits no {to} edge"
                );
            }
        }
    }

    /// The recorded cause is the verdict: a cancel states itself, and a chunk cap
    /// that landed short is never mistaken for one.
    #[test]
    fn only_a_cancelled_reason_is_the_cancelled_verdict() {
        assert!(RunStop::of(StopReason::Cancelled).is_cancelled());
        for reason in [
            StopReason::AdministrativeStop,
            StopReason::TargetComplete,
            StopReason::AlreadyAdvanced,
            StopReason::FollowPhaseOwed,
        ] {
            assert_eq!(
                RunStop::of(reason),
                RunStop::Completed,
                "{reason} completed its own work"
            );
        }
    }

    /// A stop the disposition ladder refuses to call clean keeps its own name
    /// instead of being flattened into completion.
    #[test]
    fn an_unclean_stop_carries_its_reason() {
        for reason in StopReason::ALL
            .iter()
            .copied()
            .filter(|reason| reason.disposition() != TerminalDisposition::Clean)
        {
            assert_eq!(RunStop::of(reason), RunStop::Stopped(reason));
        }
    }
}
