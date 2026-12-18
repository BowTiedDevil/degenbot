//! The unified runner's stopping policy, and THE RULE that decides what a run
//! may advance without evidence (ADR-111 D1/D2/D4).
//!
//! One engine per family carries both policies as data. [`StoppingPolicy::Update`]
//! stops at a target resolved ONCE against the head the run observed at its start;
//! [`StoppingPolicy::Sync`] stops only at the caller's interrupt. The two differ
//! in where the run stops and in nothing else: the same fetch, resolution,
//! verification, reduction, apply, commit, and terminal path serve both.
//!
//! THE RULE is stated once, in [`journal_free_chunk`], and the types it mints are
//! the only names a journal-free advance has: a [`JournalFreeChunk`] cannot end
//! above the [`FinalizedWatermark`], a [`JournalFreeTarget`] cannot ask for one,
//! and a [`FollowCandidate`] is exactly the block above the run's branch, whose
//! commit always writes its frame. A block above the watermark is therefore
//! follow-phase work by construction rather than by convention, and every target
//! is safe.
//!
//! Both families read THIS contract: `degenbot-aave` re-exports it unchanged for
//! its runner, its catch-up loop, and its retiring forward-only arm, and the pool
//! family's engine selects every journal-free chunk through [`journal_free_chunk`],
//! so no second copy of the policy or of the rule can drift from this one
//! (ADR-111 D1, D11).

use degenbot_core::canonical_head::ChainAnchor;
use thiserror::Error;

use crate::sync::continuous::BranchCursor;

/// The observed finalized watermark: the highest block a journal-free advance may
/// name (ADR-111 D2).
///
/// The value is one observation's answer, so a run states the watermark it judged
/// its candidates against rather than whichever watermark arrived later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FinalizedWatermark(u64);

impl FinalizedWatermark {
    /// The watermark one validated observation reported.
    #[must_use]
    pub const fn observed(number: u64) -> Self {
        Self(number)
    }

    /// The block the watermark names.
    #[must_use]
    pub const fn number(self) -> u64 {
        self.0
    }

    /// The highest block a journal-free advance may reach: equivalent to
    /// [`Self::number`]; the separate name states the cap role at journal-free
    /// call sites.
    #[must_use]
    pub const fn ceiling(self) -> u64 {
        self.0
    }
}

/// The stop an `update` names, before the run's own observation resolves it
/// (ADR-111 D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSpec {
    /// The head observed at run start: the `update` default, and no lag and no
    /// finality-derived substitute for it.
    Now,
    /// The block the operator named. `--to-block` is this spec and nothing more
    /// at the engine level.
    At(u64),
}

impl TargetSpec {
    /// Resolve this spec against the head the run observed at its start.
    ///
    /// Resolution happens once, so a head that advances during the run cannot
    /// move the stop the run is measured against.
    #[must_use]
    pub const fn resolve(self, head: u64) -> ResolvedStop {
        match self {
            Self::Now => ResolvedStop::at(head),
            Self::At(number) => ResolvedStop::at(number),
        }
    }
}

/// A target the run resolved at its start: the block its last commit must name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResolvedStop(u64);

impl ResolvedStop {
    /// The stop at an exact block.
    #[must_use]
    pub const fn at(block: u64) -> Self {
        Self(block)
    }

    /// The block the stop names.
    #[must_use]
    pub const fn block(self) -> u64 {
        self.0
    }
}

/// How one run ends (ADR-111 D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoppingPolicy {
    /// Stop at the target this policy names, resolved at run start.
    Update(TargetSpec),
    /// Follow the chain until the caller interrupts: the observed head bounds each
    /// pass, never the run.
    Sync,
}

impl StoppingPolicy {
    /// The unbounded policy: follow until the caller's own interrupt.
    #[must_use]
    pub const fn sync() -> Self {
        Self::Sync
    }

    /// The bounded policy whose target defaults to the head observed at run start.
    #[must_use]
    pub const fn update_now() -> Self {
        Self::Update(TargetSpec::Now)
    }

    /// The bounded policy stopped at an exact block.
    #[must_use]
    pub const fn update_at(block: u64) -> Self {
        Self::Update(TargetSpec::At(block))
    }

    /// The stop this policy names against the head the run observed at its start.
    /// [`None`] for [`Self::Sync`], whose only stop is the caller's interrupt.
    #[must_use]
    pub const fn stop_at(self, head: u64) -> Option<ResolvedStop> {
        match self {
            Self::Update(spec) => Some(spec.resolve(head)),
            Self::Sync => None,
        }
    }

    /// Whether the policy bounds the run at all.
    #[must_use]
    pub const fn is_bounded(self) -> bool {
        matches!(self, Self::Update(_))
    }

    /// The block this policy names WITHOUT reading the chain: a bounded update's
    /// explicit target. `Now` and `Sync` resolve against the chain, so they name
    /// none, and a scope set cannot be filtered against them before the run's own
    /// observation.
    #[must_use]
    pub const fn named_block(self) -> Option<u64> {
        match self {
            Self::Update(TargetSpec::At(block)) => Some(block),
            Self::Update(TargetSpec::Now) | Self::Sync => None,
        }
    }
}

/// The stop one journal-free phase may walk to: the run's request capped at the
/// observed finalized watermark (ADR-111 D2).
///
/// A request above the watermark leaves everything above the watermark to the
/// follow phase, which is what makes such a request safe instead of refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalFreeTarget {
    stop: u64,
    watermark: FinalizedWatermark,
}

impl JournalFreeTarget {
    /// The target a request of `requested` leaves the journal-free phase: the
    /// lower of the request and the watermark.
    #[must_use]
    pub const fn resolve(requested: u64, watermark: FinalizedWatermark) -> Self {
        let stop = if requested < watermark.ceiling() {
            requested
        } else {
            watermark.ceiling()
        };
        Self { stop, watermark }
    }

    /// The last block the journal-free phase may commit.
    #[must_use]
    pub const fn stop(self) -> u64 {
        self.stop
    }

    /// The watermark that capped it.
    #[must_use]
    pub const fn watermark(self) -> FinalizedWatermark {
        self.watermark
    }

    /// Whether a request of `requested` stops short of the watermark, so the
    /// follow phase owes the blocks above it.
    #[must_use]
    pub const fn defers(self, requested: u64) -> bool {
        requested > self.stop
    }
}

/// One journal-free chunk's exact span: a range whose end is at or below the
/// watermark (ADR-111 D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalFreeChunk {
    start: u64,
    end: u64,
}

impl JournalFreeChunk {
    /// The span `start..=end` judged against `watermark`, or [`None`] when the
    /// end sits above it.
    ///
    /// Every journal-free span a run may commit is built here, so a block above
    /// the watermark has no journal-free name at all.
    #[must_use]
    pub const fn new(start: u64, end: u64, watermark: FinalizedWatermark) -> Option<Self> {
        if end < start || end > watermark.ceiling() {
            return None;
        }
        Some(Self { start, end })
    }

    /// The chunk's first block.
    #[must_use]
    pub const fn start(self) -> u64 {
        self.start
    }

    /// The chunk's range end: the block its commit names.
    #[must_use]
    pub const fn end(self) -> u64 {
        self.end
    }

    /// The blocks the span covers.
    #[must_use]
    pub const fn blocks(self) -> u64 {
        self.end - self.start + 1
    }
}

/// THE RULE, in the one place a journal-free candidate is selected (ADR-111 D2):
/// the next chunk of at most `width` blocks, starting at `start`, ending at the
/// phase's stop, which the target already capped at the observed finalized
/// watermark.
///
/// [`None`] means the phase has nothing it may advance: `start` is above the
/// stop, either because the phase reached it or because the request named a block
/// above the watermark that the follow phase owns.
#[must_use]
pub const fn journal_free_chunk(
    start: u64,
    width: u64,
    target: JournalFreeTarget,
) -> Option<JournalFreeChunk> {
    if start > target.stop() {
        return None;
    }
    let last = start.saturating_add(width.saturating_sub(1));
    let end = if last < target.stop() {
        last
    } else {
        target.stop()
    };
    JournalFreeChunk::new(start, end, target.watermark())
}

/// Why a block cannot be the follow pass's candidate: it is not the block above
/// the run's branch (ADR-111 D2, D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("block {candidate} does not extend the run's branch at {branch}")]
pub struct UnsequencedFollow {
    /// The height the run's branch holds.
    pub branch: u64,
    /// The height the candidate named.
    pub candidate: u64,
}

/// The one block a follow pass may advance: exactly the block above the run's
/// branch cursor, whose commit always writes the frame, deltas, and checkpoint a
/// branch change there would need (ADR-111 D2, D5).
///
/// Nothing above the watermark is reachable journal-free, so every such block is
/// this type, and this type can only be the branch's next: a pass cannot skip a
/// block whose evidence the followed span owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowCandidate(ChainAnchor);

impl FollowCandidate {
    /// The candidate `anchor` states, when it extends `branch`.
    ///
    /// # Errors
    ///
    /// [`UnsequencedFollow`] when the anchor is not the branch's next block: a gap
    /// above the watermark would be an advance no phase may claim.
    pub fn next_after(
        branch: BranchCursor,
        anchor: ChainAnchor,
    ) -> Result<Self, UnsequencedFollow> {
        if anchor.number() == branch.height().saturating_add(1) {
            return Ok(Self(anchor));
        }
        Err(UnsequencedFollow {
            branch: branch.height(),
            candidate: anchor.number(),
        })
    }

    /// The exact anchor this candidate advances to.
    #[must_use]
    pub const fn anchor(self) -> ChainAnchor {
        self.0
    }
}
