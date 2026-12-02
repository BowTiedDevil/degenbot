//! Evidence-cap pressure: the typed reason a candidate block did not start
//! (ADR-111 D6).
//!
//! Cap pressure is not a failure. A continuous market is bounded by finality and
//! by the recovery evidence it retains, and a candidate that would cross either
//! bound is refused before it writes: the run records `Paused`, keeps its fence,
//! branch cursor, and evidence, and retries the same block under a fresh
//! observation once finality or a prune admits it. The writer records that pause
//! itself — the pre-candidate block bound through its own door, the byte bound
//! from inside the capped commit's rollback — so the caller owns no second write
//! to forget. Nothing here is a [`StopReason`] — a paused run is alive, and only
//! cancellation, a lost fence, or a violated invariant ends it — so cap pressure
//! is deliberately a value the caller reports, never a run error.
//!
//! [`StopReason`]: crate::sync::lifecycle::StopReason

use super::limits::EvidenceLimits;
use super::retained::RetainedEvidence;
use crate::read_session::Observation;

/// Which hard bound a candidate block would cross.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceCap {
    /// The candidate's terminal height would leave more than
    /// [`EvidenceLimits::max_unfinalized_blocks`] blocks above the observed
    /// finalized watermark.
    UnfinalizedBlocks {
        /// The candidate block's terminal height.
        candidate: u64,
        /// The finalized watermark the candidate was judged against.
        finalized: u64,
    },
    /// The candidate's projected post-reaper retained storage would exceed
    /// [`EvidenceLimits::max_evidence_bytes`].
    EvidenceBytes {
        /// The storage the candidate would have left retained.
        projected: u64,
    },
}

impl EvidenceCap {
    /// Whether the unfinalized-block bound fired.
    #[must_use]
    pub const fn is_unfinalized_blocks(self) -> bool {
        matches!(self, Self::UnfinalizedBlocks { .. })
    }

    /// Whether the evidence-byte bound fired.
    #[must_use]
    pub const fn is_evidence_bytes(self) -> bool {
        matches!(self, Self::EvidenceBytes { .. })
    }

    /// The unfinalized blocks the candidate would have carried, when that bound
    /// is the one that fired.
    #[must_use]
    pub const fn unfinalized(self) -> Option<u64> {
        match self {
            Self::UnfinalizedBlocks {
                candidate,
                finalized,
            } => Some(candidate.saturating_sub(finalized)),
            Self::EvidenceBytes { .. } => None,
        }
    }

    /// The retained storage the candidate projected, when the byte bound is the
    /// one that fired.
    #[must_use]
    pub const fn projected(self) -> Option<u64> {
        match self {
            Self::UnfinalizedBlocks { .. } => None,
            Self::EvidenceBytes { projected } => Some(projected),
        }
    }
}

/// The pressure one candidate reports before the run records it: which bound
/// fired, the policy it was judged against, and the observation that judged it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapPressure {
    cap: EvidenceCap,
    limits: EvidenceLimits,
    observation: Observation,
}

impl CapPressure {
    /// A candidate whose terminal block would leave too many unfinalized blocks.
    #[must_use]
    pub const fn unfinalized_blocks(
        candidate: u64,
        finalized: u64,
        limits: EvidenceLimits,
        observation: Observation,
    ) -> Self {
        Self {
            cap: EvidenceCap::UnfinalizedBlocks {
                candidate,
                finalized,
            },
            limits,
            observation,
        }
    }

    /// A candidate whose post-reaper retained storage would exceed the byte bound.
    #[must_use]
    pub const fn evidence_bytes(
        projected: u64,
        limits: EvidenceLimits,
        observation: Observation,
    ) -> Self {
        Self {
            cap: EvidenceCap::EvidenceBytes { projected },
            limits,
            observation,
        }
    }

    /// Which bound fired.
    #[must_use]
    pub const fn cap(self) -> EvidenceCap {
        self.cap
    }

    /// The policy the candidate was judged against: the observed limits.
    #[must_use]
    pub const fn limits(self) -> EvidenceLimits {
        self.limits
    }

    /// The observation the candidate was judged under.
    #[must_use]
    pub const fn observation(self) -> Observation {
        self.observation
    }

    /// This pressure beside the retained evidence the market actually holds once
    /// the candidate is gone: the value a paused run records and the value a
    /// capped commit answers with.
    pub(crate) const fn measured(self, retained: RetainedEvidence) -> EvidencePressure {
        EvidencePressure {
            pressure: self,
            retained,
        }
    }
}

/// The pressure a paused run recorded: the candidate's pressure beside the
/// retained evidence the market holds after the candidate rolled back.
///
/// The measurement is a fresh reading of the surviving rows, never the candidate's
/// projection: the candidate that crossed the byte bound is gone, so the retained
/// usage this pressure states is the one an operator can verify. It is the exact
/// value the writer's own pause produced, so an outcome carrying it can only exist
/// beside a persisted `Paused` status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidencePressure {
    pressure: CapPressure,
    retained: RetainedEvidence,
}

impl EvidencePressure {
    /// Which bound fired.
    #[must_use]
    pub const fn cap(self) -> EvidenceCap {
        self.pressure.cap()
    }

    /// The policy the candidate was judged against: the observed limits.
    #[must_use]
    pub const fn limits(self) -> EvidenceLimits {
        self.pressure.limits()
    }

    /// The observation the candidate was judged under.
    #[must_use]
    pub const fn observation(self) -> Observation {
        self.pressure.observation()
    }

    /// The retained recovery evidence the market holds while it stays paused.
    #[must_use]
    pub const fn retained(self) -> RetainedEvidence {
        self.retained
    }
}
