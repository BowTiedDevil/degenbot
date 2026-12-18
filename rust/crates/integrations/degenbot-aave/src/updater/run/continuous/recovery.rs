//! Runtime reorg detection and recovery orchestration (ADR-111 D5/D6, plan
//! section 9.3).
//!
//! One engine method per half of the contract.
//! [`ContinuousBlockEngine::check_branch`] is the round's branch proof: the
//! run's own cursor against the chain's canonical block at that height, bounded
//! by the observed head. A match is a no-op; a mismatch — or a branch above the
//! observed head, which no anchor can prove — is [`BranchVerdict::Noncanonical`],
//! and the caller takes the recovery pass.
//!
//! [`ContinuousBlockEngine::recover`] is that pass. It persists `Recovering`
//! first, reads the market's retained positions with a read-only typed lookup,
//! walks them deepest-first against canonical headers acquired OUTSIDE every
//! transaction, builds the linked canonical segment from the common ancestor
//! through the lower of the observed head and the run's own next height, and
//! hands the run's one recovery transaction the separated heights it needs: the
//! segment starts at the ancestor and `first_replaced` is the block above it. On
//! commit it rebuilds the run's fetch plan from the rows the restore rewrote,
//! clears the endpoint-dirty state, and leaves the run in `CatchingUp` for the
//! ordinary one-block path.
//!
//! Both reads are bounded by the evidence that can move relational state, so a
//! recovery never asks the chain about a height whose answer could not. The walk
//! is bounded below by the observed finalized watermark in the lookup itself, and
//! the segment stops at the branch's next height because no retained frame or
//! checkpoint sits above the branch and the only block the next attempt reads is
//! that one: a branch that has fallen a long way behind the head pays the
//! unfinalized window, not the lag, and the ordinary one-block path re-processes
//! the rest afterwards. A canonical match at the watermark is a valid base;
//! nothing canonical at or above it is the typed [`ResetRequired`] stop that
//! writes nothing.

use degenbot_core::canonical_head::ChainAnchor;
use degenbot_db::read_session::Observation;
use degenbot_db::sync::{
    CanonicalSegment, EvidenceError, ObservationRound, RecoveryError, RecoveryInput,
    RecoveryOutcome, ResetRequired, RetainedAnchor,
};
use degenbot_db::DbError;
use degenbot_rpc::chain_evidence::resolve_anchor_at_for_chain;

use super::ContinuousBlockEngine;
use crate::updater::run::{
    apply_continuous_recovery, ContinuousTransition, RecoveryApplyReport, RunError,
};

/// The canonical verdict one observation round states for the run's own branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchVerdict {
    /// The chain's canonical block at the branch cursor's height is the branch's
    /// own block.
    Canonical,
    /// The branch's block was replaced, or the branch sits above the observed
    /// head, where no anchor can prove it.
    Noncanonical,
}

/// What one recovery pass reached.
///
/// Boxed: the committed arm carries the whole recovered registry record and the
/// abandonment report, and the value travels once per reorg.
#[derive(Debug)]
pub enum ContinuousRecovery {
    /// The recovery committed. The engine holds the restored branch, its rebuilt
    /// fetch plan, and the `CatchingUp` lifecycle the ordinary block path
    /// continues from.
    Recovered(Box<RecoveryOutcome<RecoveryApplyReport>>),
    /// Recovery is not available for this branch. Nothing was written: the
    /// caller records the typed outcome, releases the fence, and stops.
    ResetRequired(ResetRequired),
}

impl<'a, 'db: 'a> ContinuousBlockEngine<'a, 'db> {
    /// Prove the run's own branch against the chain's canonical block at its
    /// height, bounded by the observed head.
    ///
    /// # Errors
    ///
    /// [`RunError::TerminalAnchor`] when the height's header cannot be resolved
    /// exactly or the answer names another chain, and [`RunError::Db`] when the
    /// observed head is not a chain height.
    #[expect(clippy::result_large_err)]
    pub async fn check_branch(&self, observation: Observation) -> Result<BranchVerdict, RunError> {
        let branch = self.branch();
        if branch.height() > observed_height(observation)? {
            return Ok(BranchVerdict::Noncanonical);
        }
        let anchor = resolve_anchor_at_for_chain(&self.provider, self.chain, branch.height())
            .await
            .map_err(RunError::TerminalAnchor)?;
        self.require_chain(anchor)?;
        Ok(if anchor.hash() == branch.hash() {
            BranchVerdict::Canonical
        } else {
            BranchVerdict::Noncanonical
        })
    }

    /// Recover this run's branch from the caller's validated observation.
    ///
    /// # Errors
    ///
    /// [`RunError::ContinuousEvidence`] for an observation with no finalized
    /// watermark, [`RunError::Dormant`] for a run whose lifecycle takes no unit,
    /// [`RunError::Retained`] when the market's retained positions cannot be
    /// read, [`RunError::TerminalAnchor`] when a canonical header cannot be
    /// resolved, [`RunError::Segment`] when the acquired headers are not one
    /// linked segment, [`RunError::RecoveryInput`] for a segment that starts
    /// above its first replaced height, and [`RunError::Recovery`] for the
    /// recovery transaction's own refusal. Every refusal writes nothing.
    #[expect(clippy::result_large_err)]
    pub async fn recover(
        &mut self,
        observation: Observation,
    ) -> Result<ContinuousRecovery, RunError> {
        let branch = self.branch();
        let head = observed_height(observation)?;
        let Some(finalized) = observation.finalized() else {
            return Err(RunError::ContinuousEvidence(EvidenceError::NotFinalized));
        };
        let now_ms = self.now();
        let round = self
            .writer
            .advance(ObservationRound::Noncanonical, now_ms)?;
        if round.is_terminal() || !self.writer.driver().admits_unit() {
            return Err(RunError::Dormant {
                lifecycle: self.writer.driver().lifecycle(),
            });
        }
        self.progress
            .report_transition(&ContinuousTransition::Recovering {
                branch_height: branch.height(),
            });
        let ceiling = branch.height().min(head);
        let positions = self
            .db
            .retained_recovery_anchors(self.market_id, ceiling, finalized)
            .map_err(RunError::Retained)?;
        let Some(ancestor) = self.canonical_ancestor(&positions).await? else {
            return Ok(ContinuousRecovery::ResetRequired(unavailable(
                self.market_id,
                &positions,
                finalized,
                ceiling,
            )));
        };
        // The segment proves the retained evidence and the one block the next
        // attempt reads, and nothing further: the recovery rewinds to the
        // ancestor, and the ordinary one-block path re-processes the rest of the
        // lag from there. A header per block of that lag would make one recovery
        // cost as much as the whole catch-up it precedes, so the segment stops at
        // the lower of the observed head and the branch's next height — the
        // candidate a discontinuity left unproven, whose own link is what decides
        // whether a no-progress recovery is the chain's defect or the endpoint's
        // stale answer.
        let proven = head.min(branch.height().saturating_add(1));
        let segment = self.canonical_segment(ancestor, proven).await?;
        let input = RecoveryInput::replacing(
            observation,
            segment,
            ancestor.number().saturating_add(1),
            branch,
        )
        .map_err(RunError::RecoveryInput)?;
        let now_ms = self.now();
        let recovered = match self
            .writer
            .recover(&input, apply_continuous_recovery, now_ms)
        {
            Ok(recovered) => recovered,
            Err(RecoveryError::ResetRequired(reset)) => {
                return Ok(ContinuousRecovery::ResetRequired(reset))
            }
            Err(error) => return Err(RunError::Recovery(Box::new(error))),
        };
        self.fetch =
            super::super::fetch::build_fetch_spec(self.db, self.market_id, self.chain_id)?.0;
        self.progress
            .report_transition(&ContinuousTransition::CatchingUp {
                branch_height: recovered.branch().height(),
            });
        Ok(ContinuousRecovery::Recovered(Box::new(recovered)))
    }

    /// The deepest retained position the chain still serves at its own height:
    /// one canonical header read per distinct height, deepest first, so the
    /// first match is the common ancestor.
    #[expect(clippy::result_large_err)]
    async fn canonical_ancestor(
        &self,
        positions: &[RetainedAnchor],
    ) -> Result<Option<ChainAnchor>, RunError> {
        let mut index = 0;
        while index < positions.len() {
            let height = positions[index].height();
            let anchor = resolve_anchor_at_for_chain(&self.provider, self.chain, height)
                .await
                .map_err(RunError::TerminalAnchor)?;
            self.require_chain(anchor)?;
            let mut proven = anchor.hash() == positions[index].hash();
            while index + 1 < positions.len() && positions[index + 1].height() == height {
                index += 1;
                proven = proven || anchor.hash() == positions[index].hash();
            }
            if proven {
                return Ok(Some(anchor));
            }
            index += 1;
        }
        Ok(None)
    }

    /// The linked canonical anchors from the common ancestor through `proven`:
    /// one anchor when the proven height is the ancestor itself.
    #[expect(clippy::result_large_err)]
    async fn canonical_segment(
        &self,
        ancestor: ChainAnchor,
        head: u64,
    ) -> Result<CanonicalSegment, RunError> {
        let mut anchors = vec![ancestor];
        for number in ancestor.number().saturating_add(1)..=head {
            let anchor = resolve_anchor_at_for_chain(&self.provider, self.chain, number)
                .await
                .map_err(RunError::TerminalAnchor)?;
            self.require_chain(anchor)?;
            anchors.push(anchor);
        }
        CanonicalSegment::new(anchors).map_err(RunError::Segment)
    }
}

/// Why no automatic recovery is available for the walk's window.
///
/// Two facts separate the arms. A window whose deepest retained position is the
/// watermark itself states that the finalized block was replaced, which no
/// automatic recovery may move. A window with nothing canonical above the
/// watermark states that the fork reaches below finality, so no retained
/// position can prove an ancestor.
fn unavailable(
    market_id: i64,
    positions: &[RetainedAnchor],
    finalized: u64,
    ceiling: u64,
) -> ResetRequired {
    match positions.first() {
        Some(deepest) if deepest.height() == finalized => ResetRequired::FinalizedBoundary {
            finalized,
            replaced: finalized,
        },
        Some(deepest) => ResetRequired::NoCommonAncestor {
            market: market_id,
            segment_first: deepest.height(),
        },
        None => ResetRequired::NoCommonAncestor {
            market: market_id,
            segment_first: ceiling,
        },
    }
}

/// The observed head as a chain height.
#[expect(clippy::result_large_err)]
fn observed_height(observation: Observation) -> Result<u64, RunError> {
    u64::try_from(observation.chain_head()).map_err(|_| {
        RunError::Db(DbError::Decode(format!(
            "the observed head {} is not a chain height",
            observation.chain_head()
        )))
    })
}
