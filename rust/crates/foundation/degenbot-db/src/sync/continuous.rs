//! The continuous observation and lifecycle driver (ADR-112 D7).
//!
//! The driver owns one run's lifecycle and its finalized-unsupported strike
//! count, and consumes one *completed* observation round at a time. Everything
//! around a round stays outside it: acquisition, the provider's five-attempt
//! transport budget, the sleep between retries, the runtime, and the database.
//! The run identity is handed in rather than minted, and no call performs I/O —
//! this is one synchronous machine over [`Machine::Continuous`].
//!
//! A round arrives as one [`ObservationRound`] classification: a canonical
//! observation judged against the run's committed cursor, a noncanonical
//! branch, a latest observation whose finalized read came back null, or a spent
//! provider budget. The classification is a type, never a parsed error string,
//! so a transport failure cannot be mistaken for a chain that cannot serve
//! finality.
//!
//! [`evidence`] holds the typed recovery-evidence identities the continuous
//! chunk commit and the reaper write and read: one market's branch cursor, its
//! block frames, a frame's opaque versioned delta encodings, and its baseline
//! checkpoints. Those values validate structural facts only; relational
//! coverage and commit atomicity belong to the commit itself.
//!
//! `checkpoint` is the versioned payload those baseline checkpoints carry: one
//! market's relational children and their version stamp, selected by that
//! market's own relationships and restored through one writer transaction. The
//! same codec captures a chunk's post-apply checkpoint, over the parent anchor
//! the chunk's cursors still name.
//!
//! [`ContinuousWriter`] is the run's atomic chunk beside that driver: the value
//! a completed baseline or resume hands over, holding the exact branch cursor
//! every block extends. Its commit is one transaction over the frame, the
//! frame's ordered deltas, the optional checkpoint, both cursors, the numeric
//! mirror, and the run status, so no reader sees a block's evidence without the
//! position that evidence proves.
//!
//! Two bounded failure budgets pin the outcomes (ADR-111 D8). A canonical
//! round places the run by lag against [`LAG_THRESHOLD_BLOCKS`]. The finalized-null
//! budget counts immediately consecutive finalized-unsupported rounds and the
//! third exits through `Stopping` to `Stopped` with
//! [`StopReason::FinalizedUnsupported`]; the observation-unavailable budget does
//! the same for spent provider rounds and exits with
//! [`StopReason::ObservationExhausted`]. The reset matrix is exact: a canonical
//! round, a noncanonical round, and a pressure pause zero BOTH counters; an
//! unavailable round increments the unavailable counter and zeroes the
//! finalized-null counter; a finalized-unsupported round increments the
//! finalized-null counter and leaves the unavailable counter unchanged. Only
//! immediately consecutive strikes accumulate, and an alternating failure
//! schedule cannot reset both budgets indefinitely: whichever class reaches its
//! third strike first ends the run. A retryable failure pauses the run for
//! exactly [`RETRY_DELAY_MS`], one fixed delay rather than a backoff.

use thiserror::Error;

use crate::read_session::Observation;
use crate::sync::error::{ChunkRefusal, SyncError};
use crate::sync::identity::RunId;
use crate::sync::lifecycle::{Lifecycle, Machine, StopReason, TerminalDisposition};
use crate::sync::registry::LAG_THRESHOLD_BLOCKS;

pub mod aave_apply;
pub(crate) mod catch_up;
mod checkpoint;
mod coverage;
mod evidence;
mod limits;
pub(crate) mod prepare;
mod pressure;
mod prune;
mod recovery;
mod retained;
pub(crate) mod span;
#[cfg(test)]
mod tests;
mod writer;

pub use aave_apply::AaveChunkApply;
pub use catch_up::{
    CatchUpChunkTx, CatchUpWriter, ChunkCommitError, ChunkEvidence, CommittedChunk, MarketCursor,
};
pub(crate) use checkpoint::capture_market_checkpoint_over;
pub use checkpoint::{CheckpointError, CheckpointTable, AAVE_MARKET_CHECKPOINT_VERSION};
pub use coverage::CoverageError;
pub use evidence::{
    BlockFrame, BranchCursor, CanonicalDeltaEncoding, CheckpointMetadata, CheckpointRecord,
    ContinuousChunkEvidence, DeltaSequence, EvidenceError,
};
pub use limits::{
    EvidenceLimitRefusal, EvidenceLimits, DEFAULT_MAX_EVIDENCE_BYTES,
    DEFAULT_MAX_UNFINALIZED_BLOCKS,
};
#[cfg(any(test, feature = "writer"))]
pub use prepare::{
    AaveCollateralConfigRow, AaveContractRoleRow, AavePreparation, AaveSeedPositionRow,
    AaveSeedUserRow, ReserveIdentity,
};
pub use prepare::{AavePreparationTx, ChunkPreparationError};
pub use pressure::{CapPressure, EvidenceCap, EvidencePressure};
pub use prune::PruneError;
pub use recovery::{
    retained_anchors_between, AbandonedError, AbandonedReport, CanonicalSegment, PlanFailure,
    RecoveryInput, RecoveryInputError, RecoveryPlan, RecoveryPlanError, ResetRequired,
    RetainedAnchor, RetainedFrame, SegmentError,
};
pub use retained::RetainedEvidence;
pub use writer::{
    BaselineError, BaselineRefusal, ContinuousChunkApply, ContinuousChunkOutcome,
    ContinuousChunkTx, ContinuousCommittedChunk, ContinuousRecoveryApply, ContinuousWriter,
    IdleReapReport, RecoveryError, RecoveryOutcome, RecoveryRefusal, ResumeVerdict, StartingWriter,
    StartupError, StartupObservation, StartupOutcome, StartupRefusal, WriterError, WriterRefusal,
};

/// How long a paused run waits before it retries its observation round: one
/// fixed delay, so a retryable failure is never answered with a backoff.
pub const RETRY_DELAY_MS: i64 = 30_000;

/// How many consecutive finalized-unsupported rounds prove that the chain cannot
/// serve the finalized observation continuous sync needs.
pub const FINALIZED_UNSUPPORTED_STRIKES: u32 = 3;

/// How many consecutive spent observation rounds prove that the provider cannot
/// serve the observation continuous sync needs. Rounds one and two pause for
/// [`RETRY_DELAY_MS`]; the third stops the run with
/// [`StopReason::ObservationExhausted`].
pub const OBSERVATION_UNAVAILABLE_STRIKES: u32 = 3;

/// One canonical observation round: the latest observation succeeded, the
/// observed branch is the run's own, and the provider reported a finalized
/// watermark. The run's committed cursor travels in the same round because the
/// lag judgment is relative to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalRound {
    observation: Observation,
    cursor: i64,
    finalized: u64,
}

impl CanonicalRound {
    /// The canonical round these facts describe.
    ///
    /// # Errors
    ///
    /// [`RoundRefusal::NotFinalized`] when the observation carries no finalized
    /// watermark, and [`RoundRefusal::CursorNotHeight`] when the cursor is not a
    /// chain height.
    pub fn new(observation: Observation, cursor: i64) -> Result<Self, RoundRefusal> {
        let Some(finalized) = observation.finalized() else {
            return Err(RoundRefusal::NotFinalized);
        };
        if cursor < 0 {
            return Err(RoundRefusal::CursorNotHeight { cursor });
        }
        Ok(Self {
            observation,
            cursor,
            finalized,
        })
    }

    /// The head the round observed.
    #[must_use]
    pub const fn chain_head(&self) -> i64 {
        self.observation.chain_head()
    }

    /// The run's committed cursor the round is judged against.
    #[must_use]
    pub const fn cursor(&self) -> i64 {
        self.cursor
    }

    /// The finalized watermark the observation reported.
    #[must_use]
    pub const fn observed_finalized(&self) -> u64 {
        self.finalized
    }

    /// The lifecycle this round's lag places the run in.
    #[must_use]
    pub const fn target(&self) -> Lifecycle {
        if self.chain_head() - self.cursor > LAG_THRESHOLD_BLOCKS {
            Lifecycle::CatchingUp
        } else {
            Lifecycle::Following
        }
    }
}

/// Why the facts a caller offered cannot be a canonical observation round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RoundRefusal {
    /// The observation carries no finalized watermark, so it cannot prove that
    /// the run is on a finalized branch.
    #[error("the observation carries no finalized watermark")]
    NotFinalized,
    /// The committed cursor is not a chain height, so lag is not measurable.
    #[error("the committed cursor {cursor} is not a chain height")]
    CursorNotHeight {
        /// The cursor the caller offered.
        cursor: i64,
    },
}

/// The classification one completed observation round reached, decided by the
/// caller's acquisition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationRound {
    /// The latest and finalized observations succeeded on the run's own branch.
    Canonical(CanonicalRound),
    /// The latest observation succeeded, but the observed branch is not the run's
    /// own.
    Noncanonical,
    /// The latest observation succeeded, but the finalized read came back null or
    /// in a shape the provider does not support.
    FinalizedUnsupported,
    /// The caller's provider attempt budget is spent. One round is one strike
    /// against [`OBSERVATION_UNAVAILABLE_STRIKES`], and it zeroes the
    /// finalized-null counter: one class's retry never buys the other class a
    /// fresh budget.
    Unavailable,
}

/// One run's terminal outcome: its stop reason, which is also the single source
/// of its disposition and terminal lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopOutcome {
    reason: StopReason,
    refusal: Option<StopRefusal>,
}

/// The typed refusal behind a startup stop, when the writer has one to hand back:
/// the run's taxonomy names it instead of re-deriving it from the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopRefusal {
    /// The stored claim trades on another chain than the observed finalized target.
    ChainMismatch {
        /// The market's chain.
        market: u64,
        /// The finalized target's chain.
        observed: u64,
    },
}

impl StopOutcome {
    const fn new(reason: StopReason) -> Self {
        Self {
            reason,
            refusal: None,
        }
    }

    pub(crate) const fn refusing(reason: StopReason, refusal: StopRefusal) -> Self {
        Self {
            reason,
            refusal: Some(refusal),
        }
    }

    /// The typed refusal behind this stop, when the writer had one.
    #[must_use]
    pub const fn refusal(self) -> Option<StopRefusal> {
        self.refusal
    }

    /// Why the run stopped.
    #[must_use]
    pub const fn reason(self) -> StopReason {
        self.reason
    }

    /// The supervisor consequence of that reason.
    #[must_use]
    pub const fn disposition(self) -> TerminalDisposition {
        self.reason.disposition()
    }

    /// The terminal lifecycle that reason lands in: `Failed` for a violated
    /// invariant or a lost fence, `Stopped` for every other stop.
    #[must_use]
    pub const fn lifecycle(self) -> Lifecycle {
        self.reason.terminal_lifecycle()
    }

    fn into_round(self) -> RoundOutcome {
        if self.lifecycle() == Lifecycle::Failed {
            RoundOutcome::Failed(self)
        } else {
            RoundOutcome::Stopped(self)
        }
    }
}

/// What one observation round did to the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundOutcome {
    /// The round left the run in an active lifecycle.
    Continuing(Lifecycle),
    /// The run is paused and retries its next round after this fixed delay.
    Paused {
        /// The delay before the next round, always [`RETRY_DELAY_MS`].
        retry_delay_ms: i64,
    },
    /// No new unit may start; the run finishes at the current unit's atomic
    /// boundary.
    Stopping(StopReason),
    /// The run is terminal in `Stopped`.
    Stopped(StopOutcome),
    /// The run is terminal in `Failed`.
    Failed(StopOutcome),
}

impl RoundOutcome {
    /// The lifecycle the round left the run in.
    #[must_use]
    pub const fn lifecycle(self) -> Lifecycle {
        match self {
            Self::Continuing(lifecycle) => lifecycle,
            Self::Paused { .. } => Lifecycle::Paused,
            Self::Stopping(_) => Lifecycle::Stopping,
            Self::Stopped(_) => Lifecycle::Stopped,
            Self::Failed(_) => Lifecycle::Failed,
        }
    }

    /// The delay a paused round asks for, and `None` for every other outcome.
    #[must_use]
    pub const fn retry_delay_ms(self) -> Option<i64> {
        match self {
            Self::Paused { retry_delay_ms } => Some(retry_delay_ms),
            _ => None,
        }
    }

    /// The terminal outcome, when the round ended the run.
    #[must_use]
    pub const fn stop(self) -> Option<StopOutcome> {
        match self {
            Self::Stopped(stop) | Self::Failed(stop) => Some(stop),
            _ => None,
        }
    }

    /// Whether the round ended the run.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped(_) | Self::Failed(_))
    }
}

/// Why the driver refused an input: an edge its machine does not admit, a round
/// in a state that takes none, or a finish with nothing to finish.
#[derive(Debug, Error)]
pub enum DriverError {
    /// The lifecycle machine admits no such edge, and the driver did not move.
    #[error(transparent)]
    Transition(#[from] SyncError),
    /// The run takes no observation round in this state.
    #[error("the run is {lifecycle} and takes no observation round")]
    NotAcceptingRounds {
        /// The state that refused the round.
        lifecycle: Lifecycle,
    },
    /// There is no requested stop to finish.
    #[error("the run is {lifecycle} with no stop to finish")]
    NotStopping {
        /// The state the finish was refused in.
        lifecycle: Lifecycle,
    },
}

impl DriverError {
    /// The terminal stop reason this driver refusal records: the lifecycle
    /// machine's own transition refusal is the coordination substrate's class
    /// ([a lost fence](SyncError::FenceCompromised) included), while a run
    /// handed a round or a finish its state does not admit is a violated
    /// invariant.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            Self::Transition(error) => error.stop_reason(),
            Self::NotAcceptingRounds { .. } | Self::NotStopping { .. } => {
                StopReason::InternalFailure
            }
        }
    }

    /// The chunk capability's typed refusal, when this driver refusal is one.
    #[must_use]
    pub const fn chunk_refusal(&self) -> Option<&ChunkRefusal> {
        match self {
            Self::Transition(error) => error.chunk_refusal(),
            Self::NotAcceptingRounds { .. } | Self::NotStopping { .. } => None,
        }
    }
}

/// One run's continuous lifecycle machine.
#[derive(Debug, Clone)]
pub struct ContinuousDriver {
    run_id: RunId,
    lifecycle: Lifecycle,
    stopping: Option<StopReason>,
    finalized_unsupported: u32,
    observation_unavailable: u32,
}

impl ContinuousDriver {
    /// A run that holds its fence and has produced no unit.
    #[must_use]
    pub const fn new(run_id: RunId) -> Self {
        Self {
            run_id,
            lifecycle: Lifecycle::Starting,
            stopping: None,
            finalized_unsupported: 0,
            observation_unavailable: 0,
        }
    }

    /// The run identity this driver retains for its whole life.
    #[must_use]
    pub const fn run_id(&self) -> RunId {
        self.run_id
    }

    /// The run's current lifecycle.
    #[must_use]
    pub const fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }

    /// The stop the run is finishing, once it has requested one.
    #[must_use]
    pub const fn stopping_reason(&self) -> Option<StopReason> {
        self.stopping
    }

    /// The consecutive finalized-unsupported rounds the run has seen.
    #[must_use]
    pub const fn finalized_unsupported_strikes(&self) -> u32 {
        self.finalized_unsupported
    }

    /// The consecutive spent observation rounds the run has seen.
    #[must_use]
    pub const fn observation_unavailable_strikes(&self) -> u32 {
        self.observation_unavailable
    }

    /// Whether the run may start a new unit: only the three working states do.
    #[must_use]
    pub const fn admits_unit(&self) -> bool {
        matches!(
            self.lifecycle,
            Lifecycle::CatchingUp | Lifecycle::Following | Lifecycle::Recovering
        )
    }

    /// Whether the run has reached a terminal lifecycle.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        self.lifecycle.is_terminal()
    }

    /// Apply one completed observation round.
    ///
    /// # Errors
    ///
    /// [`DriverError::NotAcceptingRounds`] for a run that is stopping or terminal,
    /// and [`DriverError::Transition`] for a round whose lifecycle edge the
    /// machine does not admit. Neither leaves the driver changed.
    pub fn advance(&mut self, round: ObservationRound) -> Result<RoundOutcome, DriverError> {
        if !accepts_rounds(self.lifecycle) {
            return Err(DriverError::NotAcceptingRounds {
                lifecycle: self.lifecycle,
            });
        }
        match round {
            ObservationRound::Canonical(round) => self.canonical_round(&round),
            ObservationRound::Noncanonical => {
                self.move_to(Lifecycle::Recovering)?;
                self.clear_strikes();
                Ok(RoundOutcome::Continuing(self.lifecycle))
            }
            ObservationRound::FinalizedUnsupported => self.finalized_unsupported_round(),
            ObservationRound::Unavailable => self.observation_unavailable_round(),
        }
    }

    /// Request a stop. A stop that terminates in `Failed` lands there at once;
    /// every other reason enters `Stopping`, where no new unit may start until
    /// [`Self::finish`] reaches the terminal state.
    ///
    /// # Errors
    ///
    /// [`DriverError::Transition`] when the machine admits no stop edge from the
    /// current lifecycle, which is terminal or already stopping.
    pub fn request_stop(&mut self, reason: StopReason) -> Result<RoundOutcome, DriverError> {
        if reason.terminal_lifecycle() == Lifecycle::Failed {
            self.lifecycle = Machine::Continuous.transition(self.lifecycle, Lifecycle::Failed)?;
            self.stopping = None;
            return Ok(RoundOutcome::Failed(StopOutcome::new(reason)));
        }
        self.lifecycle = Machine::Continuous.transition(self.lifecycle, Lifecycle::Stopping)?;
        self.stopping = Some(reason);
        Ok(RoundOutcome::Stopping(reason))
    }

    /// Enter `Paused` for evidence-cap pressure: the run stays fenced, refuses
    /// new units on purpose, and keeps its evidence until a fresh observation
    /// admits one.
    ///
    /// Unlike a retryable round this is not a failure of observation, so it
    /// carries no retry delay, accumulates no strike, and names no
    /// [`StopReason`]: the caller owns the wait and the watermark that ends it. A
    /// successful canonical observation is what the pressure rests on, so both
    /// strike counts are cleared here for the same reason a canonical round
    /// clears them.
    ///
    /// # Errors
    ///
    /// [`DriverError::NotAcceptingRounds`] for a run that is stopping or terminal,
    /// and [`DriverError::Transition`] when the machine admits no edge to
    /// [`Lifecycle::Paused`] from the lifecycle the run is in.
    pub fn pause_for_pressure(&mut self) -> Result<Lifecycle, DriverError> {
        if !accepts_rounds(self.lifecycle) {
            return Err(DriverError::NotAcceptingRounds {
                lifecycle: self.lifecycle,
            });
        }
        Ok(self.pause_unit()?)
    }

    /// Finish a requested stop at the current unit's atomic boundary.
    ///
    /// # Errors
    ///
    /// [`DriverError::NotStopping`] when no stop was requested, and
    /// [`DriverError::Transition`] when the machine admits no edge from the
    /// lifecycle the run is in.
    pub fn finish(&mut self) -> Result<StopOutcome, DriverError> {
        let Some(reason) = self.stopping else {
            return Err(DriverError::NotStopping {
                lifecycle: self.lifecycle,
            });
        };
        self.lifecycle =
            Machine::Continuous.transition(self.lifecycle, reason.terminal_lifecycle())?;
        self.stopping = None;
        Ok(StopOutcome::new(reason))
    }

    /// Finish a committed canonical recovery: `Recovering` moves to
    /// `CatchingUp`, the lifecycle that processes the replacement branch
    /// through the ordinary block path.
    ///
    /// # Errors
    ///
    /// [`DriverError::Transition`] when the machine admits no edge from the
    /// lifecycle the run is in.
    pub fn finish_recovery(&mut self) -> Result<Lifecycle, DriverError> {
        self.move_to(Lifecycle::CatchingUp)
    }

    /// Enter `Paused` from a lifecycle that admits a unit: the edge a capped
    /// chunk's own rollback takes, reported in the coordination taxonomy the
    /// chunk commit already carries rather than as a driver refusal.
    ///
    /// # Errors
    ///
    /// [`SyncError::Transition`] when the machine admits no edge to
    /// [`Lifecycle::Paused`] from the lifecycle the run is in.
    pub(crate) fn pause_unit(&mut self) -> Result<Lifecycle, SyncError> {
        let lifecycle = self.transition(Lifecycle::Paused)?;
        self.clear_strikes();
        Ok(lifecycle)
    }

    fn canonical_round(&mut self, round: &CanonicalRound) -> Result<RoundOutcome, DriverError> {
        self.move_to(self.canonical_target(round))?;
        self.clear_strikes();
        Ok(RoundOutcome::Continuing(self.lifecycle))
    }

    fn canonical_target(&self, round: &CanonicalRound) -> Lifecycle {
        match self.lifecycle {
            // The machine admits no recovering-to-following edge: a canonical
            // round resumes the run through catch-up before it follows again.
            Lifecycle::Recovering => Lifecycle::CatchingUp,
            _ => round.target(),
        }
    }

    /// One finalized-unsupported round against the finalized-null budget: the
    /// observation-unavailable counter is left exactly as it was, so a chain
    /// that cannot serve finality cannot launder away spent observation rounds.
    fn finalized_unsupported_round(&mut self) -> Result<RoundOutcome, DriverError> {
        let strikes = self.finalized_unsupported.saturating_add(1);
        if strikes < FINALIZED_UNSUPPORTED_STRIKES {
            self.move_to(Lifecycle::Paused)?;
            self.finalized_unsupported = strikes;
            return Ok(RoundOutcome::Paused {
                retry_delay_ms: RETRY_DELAY_MS,
            });
        }
        self.move_to(Lifecycle::Stopping)?;
        self.finalized_unsupported = strikes;
        self.stopping = Some(StopReason::FinalizedUnsupported);
        Ok(self.finish()?.into_round())
    }

    /// One spent observation round against the observation-unavailable budget:
    /// the finalized-null counter is zeroed, so an alternating failure schedule
    /// terminates at the third spent round rather than resetting both budgets
    /// forever.
    fn observation_unavailable_round(&mut self) -> Result<RoundOutcome, DriverError> {
        let strikes = self.observation_unavailable.saturating_add(1);
        if strikes < OBSERVATION_UNAVAILABLE_STRIKES {
            self.move_to(Lifecycle::Paused)?;
            self.observation_unavailable = strikes;
            self.finalized_unsupported = 0;
            return Ok(RoundOutcome::Paused {
                retry_delay_ms: RETRY_DELAY_MS,
            });
        }
        self.move_to(Lifecycle::Stopping)?;
        self.observation_unavailable = strikes;
        self.finalized_unsupported = 0;
        self.stopping = Some(StopReason::ObservationExhausted);
        Ok(self.finish()?.into_round())
    }

    /// Both budgets rest: the proof that the run is on its own chain and can
    /// observe it is one fact, so it clears both strike counts together.
    fn clear_strikes(&mut self) {
        self.finalized_unsupported = 0;
        self.observation_unavailable = 0;
    }

    /// Move to `target`, or stay put when the round names the state the run
    /// already holds: that round confirmed the state rather than changing it.
    fn move_to(&mut self, target: Lifecycle) -> Result<Lifecycle, DriverError> {
        Ok(self.transition(target)?)
    }

    /// The machine's one edge move: the target the run already holds is no edge
    /// at all, and every other target is the machine's verdict.
    fn transition(&mut self, target: Lifecycle) -> Result<Lifecycle, SyncError> {
        if target != self.lifecycle {
            self.lifecycle = Machine::Continuous.transition(self.lifecycle, target)?;
        }
        Ok(self.lifecycle)
    }
}

/// A run that is stopping or terminal takes no observation round.
const fn accepts_rounds(lifecycle: Lifecycle) -> bool {
    !matches!(
        lifecycle,
        Lifecycle::Stopping | Lifecycle::Stopped | Lifecycle::Failed
    )
}
