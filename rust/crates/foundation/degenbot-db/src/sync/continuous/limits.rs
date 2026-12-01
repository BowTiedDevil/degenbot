//! The continuous run's evidence policy (ADR-111 D6).
//!
//! A continuous market is bounded by two hard limits: how far above the observed
//! finalized watermark its branch may reach, and how much recovery evidence it
//! may retain. Both are policy rather than measurement — the prototype
//! hypotheses are 256 unfinalized blocks and 256 MiB of retained evidence per
//! market, and M2.6 derives production values from market-scale measurements —
//! and both are inclusive: a candidate exactly at a limit is admitted, and the
//! next block or byte pauses the run.
//!
//! A zero bound states no policy at all, so construction refuses it rather than
//! reading as "unbounded". Every judgment here is arithmetic over facts the
//! caller already measured: the block engine judges a candidate before it starts,
//! and the chunk commit judges the retained evidence the candidate would leave.

use thiserror::Error;

#[cfg(test)]
mod tests;

/// The most unfinalized blocks one market's branch may hold above its observed
/// finalized watermark before a candidate block pauses the run.
pub const DEFAULT_MAX_UNFINALIZED_BLOCKS: u64 = 256;

/// The most recovery-evidence storage, in bytes, one market may retain before a
/// candidate block pauses the run: 256 MiB.
pub const DEFAULT_MAX_EVIDENCE_BYTES: u64 = 256 * 1024 * 1024;

/// One run's evidence policy: the hard bounds a candidate block is judged
/// against before it starts and before it commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidenceLimits {
    max_unfinalized_blocks: u64,
    max_evidence_bytes: u64,
}

impl EvidenceLimits {
    /// The prototype policy M2.6 validates or rejects.
    pub const DEFAULT: Self = Self {
        max_unfinalized_blocks: DEFAULT_MAX_UNFINALIZED_BLOCKS,
        max_evidence_bytes: DEFAULT_MAX_EVIDENCE_BYTES,
    };

    /// The policy these two bounds state.
    ///
    /// # Errors
    ///
    /// [`EvidenceLimitRefusal`] for a zero bound: a limit of zero blocks or zero
    /// bytes admits no candidate at all, which is a disabled run rather than a
    /// policy.
    pub const fn new(
        max_unfinalized_blocks: u64,
        max_evidence_bytes: u64,
    ) -> Result<Self, EvidenceLimitRefusal> {
        if max_unfinalized_blocks == 0 {
            return Err(EvidenceLimitRefusal::UnfinalizedBlocks);
        }
        if max_evidence_bytes == 0 {
            return Err(EvidenceLimitRefusal::EvidenceBytes);
        }
        Ok(Self {
            max_unfinalized_blocks,
            max_evidence_bytes,
        })
    }

    /// The most unfinalized blocks this policy admits.
    #[must_use]
    pub const fn max_unfinalized_blocks(self) -> u64 {
        self.max_unfinalized_blocks
    }

    /// The most retained recovery-evidence storage this policy admits.
    #[must_use]
    pub const fn max_evidence_bytes(self) -> u64 {
        self.max_evidence_bytes
    }

    /// Whether a candidate whose terminal block is `candidate` may start against
    /// the observed finalized watermark `finalized`. The bound is inclusive, and a
    /// terminal at or below the watermark leaves no unfinalized block at all.
    #[must_use]
    pub const fn admits_block(self, candidate: u64, finalized: u64) -> bool {
        candidate.saturating_sub(finalized) <= self.max_unfinalized_blocks
    }

    /// Whether `retained_bytes` of post-reaper recovery evidence may commit. The
    /// bound is inclusive.
    #[must_use]
    pub const fn admits_evidence_bytes(self, retained_bytes: u64) -> bool {
        retained_bytes <= self.max_evidence_bytes
    }
}

impl Default for EvidenceLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why an evidence policy could not be constructed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EvidenceLimitRefusal {
    /// A zero block limit admits no candidate block.
    #[error("the unfinalized-block limit must be at least one block")]
    UnfinalizedBlocks,
    /// A zero byte limit admits no candidate block.
    #[error("the evidence-byte limit must be at least one byte")]
    EvidenceBytes,
}
