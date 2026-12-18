//! The unified runner's stopping policy and THE RULE (ADR-111 D1/D2/D4).
//!
//! The contract's home is `degenbot_db::sync::stopping`, shared with the pool
//! family's engine, and this module is this crate's face on it.
//!
//! [`FollowCandidate`] is the one crate-typed face: the shared rule answers the
//! sequencing refusal, and the run taxonomy the runner and the console already
//! classify states it as [`RunError::UnsequencedFollow`]. The rule keeps one
//! statement; each family keeps its own error vocabulary.

pub use degenbot_db::sync::stopping::{
    journal_free_chunk, FinalizedWatermark, JournalFreeChunk, JournalFreeTarget, ResolvedStop,
    StoppingPolicy, TargetSpec,
};

use degenbot_core::canonical_head::ChainAnchor;
use degenbot_db::sync::{BranchCursor, FollowCandidate as SharedFollowCandidate};

use super::RunError;

/// The block a catch-up may aim at: the stop the run's policy named, or the
/// observed finalized watermark when it named none. The watermark caps the reach,
/// it never names the target (ADR-111 D1/D2).
#[must_use]
pub const fn catch_up_request(observed_finalized: u64, stop: Option<ResolvedStop>) -> u64 {
    match stop {
        Some(stop) => stop.block(),
        None => observed_finalized,
    }
}

/// The one block a follow pass may advance: exactly the block above the run's
/// branch cursor, whose commit always writes the frame, deltas, and checkpoint a
/// branch change there would need (ADR-111 D2, D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowCandidate(SharedFollowCandidate);

impl FollowCandidate {
    /// The candidate `anchor` states, when it extends `branch`.
    ///
    /// # Errors
    ///
    /// [`RunError::UnsequencedFollow`] when the anchor is not the branch's next
    /// block: a gap above the watermark would be an advance no phase may claim.
    #[expect(clippy::result_large_err)]
    pub fn next_after(branch: BranchCursor, anchor: ChainAnchor) -> Result<Self, RunError> {
        SharedFollowCandidate::next_after(branch, anchor)
            .map(Self)
            .map_err(|refusal| RunError::UnsequencedFollow {
                branch: refusal.branch,
                candidate: refusal.candidate,
            })
    }

    /// The exact anchor this candidate advances to.
    #[must_use]
    pub const fn anchor(self) -> ChainAnchor {
        self.0.anchor()
    }
}

#[cfg(test)]
mod tests;
