//! Canonical recovery planning: the typed replacement segment a caller
//! acquired, the deepest retained position that segment proves canonical, and
//! the exact checkpoint plus frame/delta span a recovery replays (ADR-111
//! D5/D6, plan section 9.3).
//!
//! Nothing here writes. Planning reads the market's retained evidence and
//! decides one of three outcomes: a plan, a typed [`ResetRequired`] whose two
//! families are "the replacement reaches at or below the observed finalized
//! watermark" and "no retained checkpoint or common ancestor is suitable", or a
//! structural defect in the evidence itself. The caller acquires the canonical
//! headers outside every transaction; the plan restates those facts as
//! relational evidence, and the recovery writer re-proves it inside the one
//! fenced transaction that restores and replays.
//!
//! The segment's contract: it holds the linked canonical anchors the caller
//! acquired, ascending and contiguous, from the common ancestor through the
//! highest block the caller's own proof needs. `first_replaced` is the first
//! height the run re-processes on the replacement branch, so a segment whose
//! first anchor IS the ancestor — including a one-anchor segment, when the
//! proven height is the ancestor itself — states its first replaced height one
//! block above it. Every retained position strictly below `first_replaced` is
//! therefore canonical by the caller's own proof, and every retained position at
//! or above it must match the segment to be retained. An empty frame is a
//! position like any other, so an ancestor that carried no delta still proves its
//! height.
//!
//! The two heights are separate because they answer different questions:
//! `first_replaced` judges the finalized watermark (a replacement that reaches
//! it can never move relational state automatically) and `segment.first()`
//! states which blocks the caller's header reads actually proved. A common
//! ancestor exactly at the watermark is a valid recovery base — its first
//! replaced height is above the watermark — while a first replaced height at the
//! watermark is the finalized-boundary refusal.

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;

use super::coverage::{ensure_no_orphan_deltas, CoverageError};
use super::evidence::parse_hash;
use super::{BlockFrame, BranchCursor, CanonicalDeltaEncoding, CheckpointRecord, EvidenceError};
use crate::identity::{IdentityCreation, IdentityTable};
use crate::read_session::Observation;
use crate::sync::lifecycle::StopReason;

const FRAMES: &str = "SELECT block_number, block_hash, parent_block_number, parent_block_hash \
     FROM aave_v3_continuous_frames WHERE market_id = ?1 \
     ORDER BY block_number ASC, block_hash ASC";

const CHECKPOINTS: &str = "SELECT block_number, block_hash, encoding_version, checkpoint_payload \
     FROM aave_v3_continuous_checkpoints WHERE market_id = ?1 \
     ORDER BY block_number ASC, block_hash ASC";

const DELTAS: &str = "SELECT delta_sequence, encoding_version, delta_encoding \
     FROM aave_v3_continuous_deltas WHERE market_id = ?1 AND frame_hash = ?2 \
     ORDER BY delta_sequence ASC";

const CREATIONS: &str = "SELECT table_name, row_id, row_encoding \
     FROM aave_v3_identity_creations WHERE market_id = ?1 AND frame_hash = ?2 \
     ORDER BY creation_order ASC";

const CHECKPOINT_ROW: &str = "SELECT encoding_version, checkpoint_payload \
     FROM aave_v3_continuous_checkpoints \
     WHERE market_id = ?1 AND block_number = ?2 AND block_hash = ?3";

const FRAME_ROW: &str = "SELECT parent_block_number, parent_block_hash \
     FROM aave_v3_continuous_frames \
     WHERE market_id = ?1 AND block_number = ?2 AND block_hash = ?3";

const BRANCH_CURSOR: &str =
    "SELECT market_id, block_number, block_hash FROM aave_v3_continuous_cursor WHERE market_id = ?1";

/// Why the canonical anchors a caller offered are not one replacement segment.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SegmentError {
    /// The segment carries no anchor, so it proves no branch.
    #[error("the canonical segment carries no anchor")]
    Empty,
    /// One segment names two chains.
    #[error("the segment anchor at {height} is on chain {stated}, not {chain}")]
    Chain {
        /// The first anchor's chain.
        chain: u64,
        /// The anchor's chain.
        stated: u64,
        /// The anchor's height.
        height: u64,
    },
    /// Two anchors are not at consecutive heights.
    #[error("the segment jumps from block {previous} to block {next}")]
    NotContiguous {
        /// The lower height.
        previous: u64,
        /// The higher height.
        next: u64,
    },
    /// One anchor does not build on the previous anchor.
    #[error("the segment anchor at {height} builds on {parent}, not {previous}")]
    Unlinked {
        /// The higher anchor's height.
        height: u64,
        /// The higher anchor's parent hash.
        parent: B256,
        /// The previous anchor's hash.
        previous: B256,
    },
}

/// The linked canonical anchors of one replacement branch, ascending from the
/// first replaced height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalSegment {
    chain_id: u64,
    anchors: Vec<ChainAnchor>,
}

impl CanonicalSegment {
    /// The segment these anchors state.
    ///
    /// # Errors
    ///
    /// [`SegmentError::Empty`] for no anchor, [`SegmentError::Chain`] when one
    /// anchor names another chain, [`SegmentError::NotContiguous`] when two
    /// anchors are not at consecutive heights, and [`SegmentError::Unlinked`]
    /// when one anchor does not build on the previous one.
    pub fn new(anchors: Vec<ChainAnchor>) -> Result<Self, SegmentError> {
        let Some(first) = anchors.first() else {
            return Err(SegmentError::Empty);
        };
        let chain_id = first.chain_id();
        for anchor in &anchors {
            if anchor.chain_id() != chain_id {
                return Err(SegmentError::Chain {
                    chain: chain_id,
                    stated: anchor.chain_id(),
                    height: anchor.number(),
                });
            }
        }
        for pair in anchors.windows(2) {
            let (previous, next) = (&pair[0], &pair[1]);
            if next.number() != previous.number().saturating_add(1) {
                return Err(SegmentError::NotContiguous {
                    previous: previous.number(),
                    next: next.number(),
                });
            }
            if next.parent_hash() != previous.hash() {
                return Err(SegmentError::Unlinked {
                    height: next.number(),
                    parent: next.parent_hash(),
                    previous: previous.hash(),
                });
            }
        }
        Ok(Self { chain_id, anchors })
    }

    /// The chain every anchor belongs to.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// The first replaced block.
    #[must_use]
    pub fn first(&self) -> ChainAnchor {
        self.anchors[0]
    }

    /// The replacement branch's head.
    #[must_use]
    pub fn head(&self) -> ChainAnchor {
        self.anchors[self.anchors.len() - 1]
    }

    /// The anchor at `height`, when the segment covers it.
    #[must_use]
    pub fn anchor_at(&self, height: u64) -> Option<ChainAnchor> {
        let first = self.first().number();
        if height < first {
            return None;
        }
        let offset = usize::try_from(height - first).ok()?;
        self.anchors.get(offset).copied()
    }

    /// Whether the segment covers `height`.
    #[must_use]
    pub fn covers(&self, height: u64) -> bool {
        self.anchor_at(height).is_some()
    }

    /// The segment's anchors.
    #[must_use]
    pub fn anchors(&self) -> &[ChainAnchor] {
        &self.anchors
    }
}

/// The caller's canonical recovery input: the validated observation, the
/// replacement segment, the first height the run re-processes, and the run's
/// current noncanonical branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryInput {
    observation: Observation,
    segment: CanonicalSegment,
    first_replaced: u64,
    branch: BranchCursor,
}

impl RecoveryInput {
    /// The recovery input a segment starting at the first replaced height states.
    ///
    /// This is the shape a caller that acquired the replacement branch alone
    /// holds: the segment's first anchor is the first block the run re-processes,
    /// and every retained position below it is canonical by the caller's own
    /// proof.
    ///
    /// # Errors
    ///
    /// See [`Self::replacing`].
    pub fn new(
        observation: Observation,
        segment: CanonicalSegment,
        branch: BranchCursor,
    ) -> Result<Self, RecoveryInputError> {
        let first_replaced = segment.first().number();
        Self::replacing(observation, segment, first_replaced, branch)
    }

    /// The recovery input a canonical-header walk states: a linked segment from
    /// the common ancestor through the observed head, and the first height the
    /// run re-processes on the replacement branch.
    ///
    /// # Errors
    ///
    /// [`RecoveryInputError::NotFinalized`] when the observation carries no
    /// finalized watermark — recovery is judged against finality and cannot run
    /// without it — [`RecoveryInputError::SegmentStart`] when the segment starts
    /// above `first_replaced`, which would claim a proof for the block below it
    /// that the caller never took, and [`RecoveryInputError::SegmentEnd`] when
    /// `first_replaced` sits above the block after the segment's head, which no
    /// acquired anchor supports.
    pub fn replacing(
        observation: Observation,
        segment: CanonicalSegment,
        first_replaced: u64,
        branch: BranchCursor,
    ) -> Result<Self, RecoveryInputError> {
        if observation.finalized().is_none() {
            return Err(RecoveryInputError::NotFinalized);
        }
        if segment.first().number() > first_replaced {
            return Err(RecoveryInputError::SegmentStart {
                first_replaced,
                segment_first: segment.first().number(),
            });
        }
        if first_replaced > segment.head().number().saturating_add(1) {
            return Err(RecoveryInputError::SegmentEnd {
                first_replaced,
                segment_head: segment.head().number(),
            });
        }
        Ok(Self {
            observation,
            segment,
            first_replaced,
            branch,
        })
    }

    /// The validated observation the recovery records.
    #[must_use]
    pub const fn observation(&self) -> Observation {
        self.observation
    }

    /// The observed finalized watermark.
    #[must_use]
    pub fn finalized(&self) -> u64 {
        self.observation.finalized().unwrap_or(0)
    }

    /// The replacement branch's canonical anchors.
    #[must_use]
    pub const fn segment(&self) -> &CanonicalSegment {
        &self.segment
    }

    /// The first height the run re-processes on the replacement branch.
    #[must_use]
    pub const fn first_replaced(&self) -> u64 {
        self.first_replaced
    }

    /// The run's current noncanonical branch.
    #[must_use]
    pub const fn branch(&self) -> BranchCursor {
        self.branch
    }
}

/// Why the facts a caller offered cannot be recovery input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RecoveryInputError {
    /// The observation carries no finalized watermark.
    #[error("the recovery observation carries no finalized watermark")]
    NotFinalized,
    /// The segment starts above the first replaced height, so it proves nothing
    /// about the block immediately below the run's first replacement.
    #[error(
        "the segment starts at block {segment_first}, above the first replaced block {first_replaced}"
    )]
    SegmentStart {
        /// The first height the run re-processes.
        first_replaced: u64,
        /// The segment's first anchor height.
        segment_first: u64,
    },
    /// The first replaced height sits above the block after the segment's head,
    /// so no anchor the caller acquired supports re-processing it.
    #[error("the first replaced block {first_replaced} is above the segment head {segment_head}")]
    SegmentEnd {
        /// The first height the run re-processes.
        first_replaced: u64,
        /// The segment's last anchor height.
        segment_head: u64,
    },
}

/// The two distinct typed reasons a canonical recovery is not available.
///
/// Neither writes state: a caller records `ResetRequired` and stops the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ResetRequired {
    /// The replacement branch replaces a block at or below the observed
    /// finalized watermark, so no automatic recovery may move relational state.
    #[error("the replacement branch starts at finalized block {replaced} (watermark {finalized})")]
    FinalizedBoundary {
        /// The observed finalized watermark.
        finalized: u64,
        /// The first replaced height.
        replaced: u64,
    },
    /// No retained frame or checkpoint is canonical in the replacement segment.
    #[error(
        "market {market} retains no canonical position in the segment starting at {segment_first}"
    )]
    NoCommonAncestor {
        /// The market whose evidence was read.
        market: i64,
        /// The segment's first replaced height.
        segment_first: u64,
    },
    /// The retained evidence holds no checkpoint at or below the deepest common
    /// ancestor, so no recovery base exists.
    #[error("market {market} retains no checkpoint at or below the common ancestor {ancestor}")]
    NoCheckpointBase {
        /// The market whose evidence was read.
        market: i64,
        /// The deepest canonical retained height.
        ancestor: u64,
    },
}

/// A structural defect that makes the retained evidence unfit for a plan.
#[derive(Debug, Error)]
pub enum RecoveryPlanError {
    /// The retained frames state more than one block at one height.
    #[error("block {height} retains more than one frame")]
    FrameFork {
        /// The forked height.
        height: u64,
    },
    /// The retained frames skip a height the plan needs.
    #[error("the retained frames skip block {height}")]
    MissingFrame {
        /// The missing height.
        height: u64,
    },
    /// One retained frame does not build on the previous replayed frame.
    #[error("the frame at block {height} names parent {parent}, not {expected}")]
    BrokenLink {
        /// The frame's height.
        height: u64,
        /// The previous replayed hash.
        expected: String,
        /// The frame's parent hash.
        parent: String,
    },
    /// A frame the plan replays states a block the segment does not.
    #[error("the frame at block {height} is off the replacement branch")]
    FrameOffBranch {
        /// The frame's height.
        height: u64,
    },
    /// A retained checkpoint at a frame's height states another block.
    #[error("the checkpoint at block {height} is off the recovered branch")]
    CheckpointOffBranch {
        /// The checkpoint's height.
        height: u64,
    },
    /// A frame's delta sequences are not numbered from zero without a gap.
    #[error("the frame at block {height} stores sequence {found}, not {expected}")]
    DeltaGap {
        /// The frame's height.
        height: u64,
        /// The sequence the frame owes next.
        expected: u64,
        /// The sequence it stores instead.
        found: u64,
    },
    /// The stored branch cursor is not the run's current branch.
    #[error("the stored branch moved after planning")]
    BranchMoved,
    /// The checkpoint row a plan names changed after planning.
    #[error("the checkpoint at block {height} changed after planning")]
    CheckpointChanged {
        /// The checkpoint's height.
        height: u64,
    },
    /// A frame row a plan names changed after planning.
    #[error("the frame at block {height} changed after planning")]
    FrameChanged {
        /// The frame's height.
        height: u64,
    },
    /// A delta row a plan names changed after planning.
    #[error("delta {sequence} of the frame at block {height} changed after planning")]
    DeltaChanged {
        /// The frame's height.
        height: u64,
        /// The delta's sequence.
        sequence: u64,
    },
    /// A retained identity-creation row is not one the journal codec holds.
    #[error(transparent)]
    Creation(#[from] crate::identity::IdentityCreationError),
    /// An identity-creation row a plan names changed after planning.
    #[error("the identity creations of the frame at block {height} changed after planning")]
    CreationChanged {
        /// The frame's height.
        height: u64,
    },
    /// The retained journal is malformed: a delta names no retained frame.
    #[error(transparent)]
    Coverage(#[from] CoverageError),
    /// A stored evidence row does not state a typed value.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
    /// The evidence rows could not be read.
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

/// Why planning produced no plan.
#[derive(Debug, Error)]
pub enum PlanFailure {
    /// Recovery is not available, and the caller must reset.
    #[error(transparent)]
    ResetRequired(#[from] ResetRequired),
    /// The retained evidence does not support a plan.
    #[error(transparent)]
    Defect(#[from] RecoveryPlanError),
}

impl From<EvidenceError> for PlanFailure {
    fn from(error: EvidenceError) -> Self {
        Self::Defect(RecoveryPlanError::Evidence(error))
    }
}

/// One retained frame and its ordered versioned deltas, exactly as a recovery
/// replays them, with the identity creations the frame's chunks made — decoded
/// at plan time so a malformed creation refuses before the first write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedFrame {
    frame: BlockFrame,
    creations: Vec<IdentityCreation>,
    deltas: Vec<CanonicalDeltaEncoding>,
}

impl RetainedFrame {
    /// The frame's exact terminal anchor.
    #[must_use]
    pub const fn frame(&self) -> BlockFrame {
        self.frame
    }

    /// The identity rows the frame's chunks created, in creation order: the
    /// rows the replay recreates before the frame's deltas apply.
    #[must_use]
    pub fn creations(&self) -> &[IdentityCreation] {
        &self.creations
    }

    /// The frame's ordered deltas.
    #[must_use]
    pub fn deltas(&self) -> &[CanonicalDeltaEncoding] {
        &self.deltas
    }
}

/// One market's read-only recovery plan: the deepest retained position the
/// replacement segment proves canonical, the newest checkpoint at or before it,
/// and every retained frame/delta from that checkpoint through the ancestor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPlan {
    market_id: i64,
    chain_id: u64,
    branch: BranchCursor,
    finalized: u64,
    segment: CanonicalSegment,
    ancestor: BranchCursor,
    base: CheckpointRecord,
    frames: Vec<RetainedFrame>,
}

impl RecoveryPlan {
    /// The market the plan recovers.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The chain the market trades on.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// The noncanonical branch the plan was computed against.
    #[must_use]
    pub const fn branch(&self) -> BranchCursor {
        self.branch
    }

    /// The observed finalized watermark.
    #[must_use]
    pub const fn finalized(&self) -> u64 {
        self.finalized
    }

    /// The replacement segment the plan proves against.
    #[must_use]
    pub const fn segment(&self) -> &CanonicalSegment {
        &self.segment
    }

    /// The recovered branch cursor: the deepest retained position canonical on
    /// the replacement branch.
    #[must_use]
    pub const fn ancestor(&self) -> BranchCursor {
        self.ancestor
    }

    /// The newest retained checkpoint at or before the ancestor.
    #[must_use]
    pub const fn base(&self) -> &CheckpointRecord {
        &self.base
    }

    /// Every retained frame the plan replays, ascending from the base.
    #[must_use]
    pub fn frames(&self) -> &[RetainedFrame] {
        &self.frames
    }

    /// The retained deltas the plan replays.
    #[must_use]
    pub fn delta_count(&self) -> usize {
        self.frames.iter().map(|frame| frame.deltas.len()).sum()
    }

    /// The identity creations the plan replays.
    #[must_use]
    pub fn creation_count(&self) -> usize {
        self.frames.iter().map(|frame| frame.creations.len()).sum()
    }
}

/// Plan one market's recovery from the caller's segment and the retained
/// evidence, reading only.
///
/// # Errors
///
/// [`PlanFailure::ResetRequired`] for the finalized boundary, a segment with no
/// canonical retained position, or a common ancestor with no checkpoint;
/// [`PlanFailure::Defect`] for a moved branch or evidence that does not form one
/// linked, contiguously numbered replay span.
pub(crate) fn plan_recovery(
    connection: &Connection,
    market_id: i64,
    chain_id: u64,
    input: &RecoveryInput,
) -> Result<RecoveryPlan, PlanFailure> {
    let Some(stored) = stored_branch(connection, market_id)? else {
        return Err(ResetRequired::NoCheckpointBase {
            market: market_id,
            ancestor: input.branch.height(),
        }
        .into());
    };
    if stored != input.branch {
        return Err(RecoveryPlanError::BranchMoved.into());
    }
    ensure_no_orphan_deltas(connection, market_id).map_err(RecoveryPlanError::from)?;
    let segment = input.segment();
    if segment.chain_id() != chain_id {
        return Err(RecoveryPlanError::FrameOffBranch {
            height: segment.first().number(),
        }
        .into());
    }
    let finalized = input.finalized();
    let replaced = input.first_replaced();
    if replaced <= finalized {
        return Err(ResetRequired::FinalizedBoundary {
            finalized,
            replaced,
        }
        .into());
    }
    let frames = retained_frames(connection, market_id, chain_id)?;
    reject_fork(&frames)?;
    let checkpoints = retained_checkpoints(connection, market_id)?;
    reject_checkpoint_forks(&frames, &checkpoints)?;
    let Some((ancestor_height, ancestor_hash)) =
        deepest_canonical(&frames, &checkpoints, segment, replaced)
    else {
        return Err(ResetRequired::NoCommonAncestor {
            market: market_id,
            segment_first: replaced,
        }
        .into());
    };
    let Some(base) = checkpoints
        .iter()
        .rev()
        .find(|checkpoint| checkpoint.metadata().height() <= ancestor_height)
    else {
        return Err(ResetRequired::NoCheckpointBase {
            market: market_id,
            ancestor: ancestor_height,
        }
        .into());
    };
    require_base_on_branch(base, segment, replaced)?;
    let span = replay_span(
        connection,
        market_id,
        base,
        (ancestor_height, ancestor_hash),
        segment,
        replaced,
        &frames,
    )?;
    Ok(RecoveryPlan {
        market_id,
        chain_id,
        branch: input.branch,
        finalized,
        segment: segment.clone(),
        ancestor: BranchCursor::new(market_id, ancestor_height, ancestor_hash)?,
        base: base.clone(),
        frames: span,
    })
}

/// The deepest retained frame or checkpoint the segment proves canonical.
///
/// Retained positions below the first replaced height are canonical by the
/// caller's own proof; positions at or above it are canonical only when the
/// segment states the same block. The retained frames are ascending, so the
/// first frame the segment does not state ends the search.
fn deepest_canonical(
    frames: &[BlockFrame],
    checkpoints: &[CheckpointRecord],
    segment: &CanonicalSegment,
    first_replaced: u64,
) -> Option<(u64, B256)> {
    let mut deepest: Option<(u64, B256)> = None;
    for frame in frames {
        let terminal = frame.terminal();
        let canonical = if terminal.number() < first_replaced {
            true
        } else {
            segment
                .anchor_at(terminal.number())
                .is_some_and(|anchor| anchor.hash() == terminal.hash())
        };
        if !canonical {
            break;
        }
        deepest = Some((terminal.number(), terminal.hash()));
    }
    for checkpoint in checkpoints {
        let metadata = checkpoint.metadata();
        if frames
            .iter()
            .any(|frame| frame.terminal().number() == metadata.height())
        {
            continue;
        }
        let canonical = if metadata.height() < first_replaced {
            true
        } else {
            segment
                .anchor_at(metadata.height())
                .is_some_and(|anchor| anchor.hash() == metadata.hash())
        };
        if canonical && deepest.is_none_or(|(held, _)| metadata.height() > held) {
            deepest = Some((metadata.height(), metadata.hash()));
        }
    }
    deepest
}

/// Refuse a checkpoint that states another block than the retained frame at its
/// own height.
fn reject_checkpoint_forks(
    frames: &[BlockFrame],
    checkpoints: &[CheckpointRecord],
) -> Result<(), RecoveryPlanError> {
    for checkpoint in checkpoints {
        let metadata = checkpoint.metadata();
        if let Some(frame) = frames
            .iter()
            .find(|frame| frame.terminal().number() == metadata.height())
        {
            if frame.terminal().hash() != metadata.hash() {
                return Err(RecoveryPlanError::CheckpointOffBranch {
                    height: metadata.height(),
                });
            }
        }
    }
    Ok(())
}

/// Refuse retained frames that fork at one height.
fn reject_fork(frames: &[BlockFrame]) -> Result<(), RecoveryPlanError> {
    for pair in frames.windows(2) {
        if pair[0].terminal().number() == pair[1].terminal().number() {
            return Err(RecoveryPlanError::FrameFork {
                height: pair[0].terminal().number(),
            });
        }
    }
    Ok(())
}

/// Refuse a recovery base that is not the recovered branch's block at its own
/// height.
fn require_base_on_branch(
    base: &CheckpointRecord,
    segment: &CanonicalSegment,
    replaced: u64,
) -> Result<(), PlanFailure> {
    let metadata = base.metadata();
    if metadata.height() < replaced {
        return Ok(());
    }
    if segment
        .anchor_at(metadata.height())
        .is_some_and(|anchor| anchor.hash() == metadata.hash())
    {
        return Ok(());
    }
    Err(ResetRequired::NoCommonAncestor {
        market: metadata.market_id(),
        segment_first: replaced,
    }
    .into())
}

/// Load the exact frames and ordered deltas from `base` through `ancestor`,
/// proving one linked, contiguously numbered chain.
fn replay_span(
    connection: &Connection,
    market_id: i64,
    base: &CheckpointRecord,
    ancestor: (u64, B256),
    segment: &CanonicalSegment,
    first_replaced: u64,
    frames: &[BlockFrame],
) -> Result<Vec<RetainedFrame>, PlanFailure> {
    let (ancestor_height, ancestor_hash) = ancestor;
    let mut span: Vec<RetainedFrame> = Vec::new();
    let mut expected_height = base.metadata().height().saturating_add(1);
    let mut expected_hash = base.metadata().hash();
    while expected_height <= ancestor_height {
        let Some(frame) = frames
            .iter()
            .find(|frame| frame.terminal().number() == expected_height)
        else {
            return Err(RecoveryPlanError::MissingFrame {
                height: expected_height,
            }
            .into());
        };
        if frame.parent_hash() != expected_hash {
            return Err(RecoveryPlanError::BrokenLink {
                height: expected_height,
                expected: alloy::hex::encode_prefixed(expected_hash),
                parent: alloy::hex::encode_prefixed(frame.parent_hash()),
            }
            .into());
        }
        if expected_height >= first_replaced
            && segment
                .anchor_at(expected_height)
                .is_none_or(|anchor| anchor.hash() != frame.terminal().hash())
        {
            return Err(RecoveryPlanError::FrameOffBranch {
                height: expected_height,
            }
            .into());
        }
        span.push(RetainedFrame {
            frame: *frame,
            creations: retained_creations(connection, market_id, frame)?,
            deltas: retained_deltas(connection, market_id, frame)?,
        });
        expected_hash = frame.terminal().hash();
        expected_height = expected_height.saturating_add(1);
    }
    if expected_hash != ancestor_hash {
        return Err(RecoveryPlanError::BrokenLink {
            height: ancestor_height,
            expected: alloy::hex::encode_prefixed(expected_hash),
            parent: alloy::hex::encode_prefixed(ancestor_hash),
        }
        .into());
    }
    Ok(span)
}

/// One frame's identity creations, in creation order.
fn retained_creations(
    connection: &Connection,
    market_id: i64,
    frame: &BlockFrame,
) -> Result<Vec<IdentityCreation>, RecoveryPlanError> {
    let hash = alloy::hex::encode_prefixed(frame.terminal().hash());
    let mut statement = connection.prepare(CREATIONS)?;
    let rows = statement.query_map(params![market_id, hash], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut creations = Vec::new();
    for row in rows {
        let (table_name, row_id, encoding) = row?;
        let table = IdentityTable::from_name(&table_name).ok_or_else(|| {
            RecoveryPlanError::Creation(crate::identity::IdentityCreationError::Malformed {
                table: table_name.clone(),
                id: row_id,
                detail: "the journal names no declared relation".to_string(),
            })
        })?;
        creations.push(
            IdentityCreation::decode(table, row_id, &encoding)
                .map_err(RecoveryPlanError::Creation)?,
        );
    }
    Ok(creations)
}

/// One frame's deltas, in sequence order, refusing a gap or repeat.
fn retained_deltas(
    connection: &Connection,
    market_id: i64,
    frame: &BlockFrame,
) -> Result<Vec<CanonicalDeltaEncoding>, RecoveryPlanError> {
    let hash = alloy::hex::encode_prefixed(frame.terminal().hash());
    let mut statement = connection.prepare(DELTAS)?;
    let rows = statement.query_map(params![market_id, hash], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut deltas = Vec::new();
    let mut expected = 0_u64;
    for row in rows {
        let (sequence, version, encoding) = row?;
        let found = u64::try_from(sequence).unwrap_or(u64::MAX);
        if found != expected {
            return Err(RecoveryPlanError::DeltaGap {
                height: frame.terminal().number(),
                expected,
                found,
            });
        }
        deltas.push(CanonicalDeltaEncoding::new(version, encoding)?);
        expected = expected.saturating_add(1);
    }
    Ok(deltas)
}

/// Load every retained frame, ascending.
fn retained_frames(
    connection: &Connection,
    market_id: i64,
    chain_id: u64,
) -> Result<Vec<BlockFrame>, RecoveryPlanError> {
    let mut statement = connection.prepare(FRAMES)?;
    let rows = statement.query_map(params![market_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut frames = Vec::new();
    for row in rows {
        let (number, hash, parent_number, parent_hash) = row?;
        frames.push(BlockFrame::from_columns(
            chain_id,
            market_id,
            number,
            &hash,
            parent_number,
            &parent_hash,
        )?);
    }
    Ok(frames)
}

/// Load every retained checkpoint, ascending.
fn retained_checkpoints(
    connection: &Connection,
    market_id: i64,
) -> Result<Vec<CheckpointRecord>, RecoveryPlanError> {
    let mut statement = connection.prepare(CHECKPOINTS)?;
    let rows = statement.query_map(params![market_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut checkpoints = Vec::new();
    for row in rows {
        let (height, hash, version, payload) = row?;
        checkpoints.push(CheckpointRecord::from_columns(
            market_id, height, &hash, &version, &payload,
        )?);
    }
    Ok(checkpoints)
}

/// Re-prove a plan against the rows the fenced transaction holds, so the plan
/// the caller acquired outside the transaction is exactly the evidence written
/// inside it.
pub(crate) fn confirm_plan(
    connection: &Connection,
    plan: &RecoveryPlan,
) -> Result<(), RecoveryPlanError> {
    ensure_no_orphan_deltas(connection, plan.market_id)?;
    let Some(branch) = stored_branch(connection, plan.market_id)? else {
        return Err(RecoveryPlanError::BranchMoved);
    };
    if branch != plan.branch {
        return Err(RecoveryPlanError::BranchMoved);
    }
    let metadata = plan.base.metadata();
    let stored: Option<(String, String)> = connection
        .query_row(
            CHECKPOINT_ROW,
            params![
                plan.market_id,
                column(metadata.height()),
                alloy::hex::encode_prefixed(metadata.hash())
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((version, payload)) = stored else {
        return Err(RecoveryPlanError::CheckpointChanged {
            height: metadata.height(),
        });
    };
    if version != metadata.encoding_version() || payload != plan.base.payload() {
        return Err(RecoveryPlanError::CheckpointChanged {
            height: metadata.height(),
        });
    }
    for held in &plan.frames {
        let frame = held.frame();
        let terminal = frame.terminal();
        let stored: Option<(i64, String)> = connection
            .query_row(
                FRAME_ROW,
                params![
                    plan.market_id,
                    column(terminal.number()),
                    alloy::hex::encode_prefixed(terminal.hash())
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((parent_number, parent_hash)) = stored else {
            return Err(RecoveryPlanError::FrameChanged {
                height: terminal.number(),
            });
        };
        if u64::try_from(parent_number).ok() != Some(frame.parent_height())
            || parse_hash("frame parent block hash", &parent_hash).ok() != Some(frame.parent_hash())
        {
            return Err(RecoveryPlanError::FrameChanged {
                height: terminal.number(),
            });
        }
        let stored = retained_deltas(connection, plan.market_id, &frame)?;
        if stored != held.deltas {
            return Err(RecoveryPlanError::DeltaChanged {
                height: terminal.number(),
                sequence: 0,
            });
        }
        let stored = retained_creations(connection, plan.market_id, &frame)?;
        if stored != held.creations {
            return Err(RecoveryPlanError::CreationChanged {
                height: terminal.number(),
            });
        }
    }
    Ok(())
}

/// Why an abandoned-evidence delete failed.
#[derive(Debug, Error)]
pub enum AbandonedError {
    /// The identity-creation rows of abandoned frames could not be removed.
    #[error("abandoned identity-creation rows could not be removed: {0}")]
    Creations(rusqlite::Error),
    /// The delta rows of abandoned frames could not be removed.
    #[error("abandoned delta rows could not be removed: {0}")]
    Deltas(rusqlite::Error),
    /// The abandoned frames could not be removed.
    #[error("abandoned frames could not be removed: {0}")]
    Frames(rusqlite::Error),
    /// The abandoned checkpoints could not be removed.
    #[error("abandoned checkpoints could not be removed: {0}")]
    Checkpoints(rusqlite::Error),
}

impl AbandonedError {
    /// The terminal stop reason a failed abandoned-row delete records: the
    /// caller's transaction rolled the whole recovery back, so the fenced run
    /// keeps its branch and the deletes a retry issues are the same ones.
    #[must_use]
    pub const fn stop_reason(&self) -> StopReason {
        StopReason::AnchorUnavailable
    }
}

/// What one abandoned-evidence delete removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AbandonedReport {
    creations: u64,
    deltas: u64,
    frames: u64,
    checkpoints: u64,
}

impl AbandonedReport {
    /// The identity-creation rows the recovery removed.
    #[must_use]
    pub const fn creations(self) -> u64 {
        self.creations
    }

    /// The delta rows the recovery removed.
    #[must_use]
    pub const fn deltas(self) -> u64 {
        self.deltas
    }

    /// The frame rows the recovery removed.
    #[must_use]
    pub const fn frames(self) -> u64 {
        self.frames
    }

    /// The checkpoint rows the recovery removed.
    #[must_use]
    pub const fn checkpoints(self) -> u64 {
        self.checkpoints
    }

    /// Every abandoned row the recovery removed.
    #[must_use]
    pub const fn rows(self) -> u64 {
        self.creations
            .saturating_add(self.deltas)
            .saturating_add(self.frames)
            .saturating_add(self.checkpoints)
    }
}

/// Delete every retained frame, delta, and checkpoint above the recovered
/// ancestor, plus any checkpoint at the ancestor that states another block.
pub(crate) fn delete_abandoned(
    connection: &Connection,
    plan: &RecoveryPlan,
) -> Result<AbandonedReport, AbandonedError> {
    let market = plan.market_id;
    let ancestor = plan.ancestor;
    let creations = connection
        .execute(
            "DELETE FROM aave_v3_identity_creations WHERE market_id = :market \
             AND (frame_hash IS NULL OR frame_hash NOT IN (\
             SELECT block_hash FROM aave_v3_continuous_frames \
             WHERE market_id = :market AND block_number <= :ancestor))",
            rusqlite::named_params! {
                ":market": market,
                ":ancestor": column(ancestor.height()),
            },
        )
        .map_err(AbandonedError::Creations)?;
    let deltas = connection
        .execute(
            "DELETE FROM aave_v3_continuous_deltas WHERE market_id = :market AND frame_hash NOT IN (\
             SELECT block_hash FROM aave_v3_continuous_frames \
             WHERE market_id = :market AND block_number <= :ancestor)",
            rusqlite::named_params! {
                ":market": market,
                ":ancestor": column(ancestor.height()),
            },
        )
        .map_err(AbandonedError::Deltas)?;
    let frames = connection
        .execute(
            "DELETE FROM aave_v3_continuous_frames \
             WHERE market_id = :market AND block_number > :ancestor",
            rusqlite::named_params! {
                ":market": market,
                ":ancestor": column(ancestor.height()),
            },
        )
        .map_err(AbandonedError::Frames)?;
    let checkpoints = connection
        .execute(
            "DELETE FROM aave_v3_continuous_checkpoints WHERE market_id = :market AND (\
             block_number > :ancestor \
             OR (block_number = :ancestor AND block_hash != :ancestor_hash))",
            rusqlite::named_params! {
                ":market": market,
                ":ancestor": column(ancestor.height()),
                ":ancestor_hash": alloy::hex::encode_prefixed(ancestor.hash()),
            },
        )
        .map_err(AbandonedError::Checkpoints)?;
    Ok(AbandonedReport {
        creations: count(creations),
        deltas: count(deltas),
        frames: count(frames),
        checkpoints: count(checkpoints),
    })
}

fn count(rows: usize) -> u64 {
    u64::try_from(rows).unwrap_or(u64::MAX)
}

/// One retained position the market's own evidence states: a frame's or a
/// checkpoint's exact block.
///
/// The lookup below walks this staircase; it never reads relational state and
/// never opens a transaction, so a caller acquires its canonical headers outside
/// every write window and compares them here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetainedAnchor {
    height: u64,
    hash: B256,
}

impl RetainedAnchor {
    /// The retained block's height.
    #[must_use]
    pub const fn height(self) -> u64 {
        self.height
    }

    /// The retained block's exact hash.
    #[must_use]
    pub const fn hash(self) -> B256 {
        self.hash
    }
}

const RETAINED_ANCHORS: &str = "SELECT block_number, block_hash \
     FROM aave_v3_continuous_frames \
     WHERE market_id = :market AND block_number BETWEEN :floor AND :ceiling \
     UNION \
     SELECT block_number, block_hash \
     FROM aave_v3_continuous_checkpoints \
     WHERE market_id = :market AND block_number BETWEEN :floor AND :ceiling \
     ORDER BY block_number DESC, block_hash ASC";

/// The retained positions one market's evidence states inside its window,
/// deepest first.
///
/// A frame and a checkpoint at the same height are two statements of one block,
/// so both are reported and a caller compares its one canonical header against
/// each. The floor is part of the lookup rather than the caller's loop bound:
/// the finality bound is what keeps a walk from ever asking the chain about a
/// height whose answer cannot move relational state.
///
/// # Errors
///
/// [`RecoveryPlanError::Db`] when the rows cannot be read, and
/// [`RecoveryPlanError::Evidence`] when a stored height or hash does not decode.
pub fn retained_anchors_between(
    connection: &Connection,
    market_id: i64,
    ceiling: u64,
    floor: u64,
) -> Result<Vec<RetainedAnchor>, RecoveryPlanError> {
    if floor > ceiling {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(RETAINED_ANCHORS)?;
    let rows = statement.query_map(
        rusqlite::named_params! {
            ":market": market_id,
            ":floor": column(floor),
            ":ceiling": column(ceiling),
        },
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut anchors = Vec::new();
    for row in rows {
        let (height, hash) = row?;
        anchors.push(RetainedAnchor {
            height: u64::try_from(height).map_err(|_| EvidenceError::NegativeColumn {
                field: "retained block height",
                value: height,
            })?,
            hash: parse_hash("retained block hash", &hash)?,
        });
    }
    Ok(anchors)
}

/// The market's stored branch cursor, when it stores one.
fn stored_branch(
    connection: &Connection,
    market_id: i64,
) -> Result<Option<BranchCursor>, RecoveryPlanError> {
    let stored: Option<(i64, i64, String)> = connection
        .query_row(BRANCH_CURSOR, params![market_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    stored
        .map(|(market_id, height, hash)| BranchCursor::from_columns(market_id, height, &hash))
        .transpose()
        .map_err(RecoveryPlanError::from)
}

impl From<rusqlite::Error> for PlanFailure {
    fn from(error: rusqlite::Error) -> Self {
        Self::Defect(RecoveryPlanError::Db(error))
    }
}

fn column(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
