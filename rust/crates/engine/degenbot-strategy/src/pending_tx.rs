//! The pending-transaction strategy seam.
//!
//! A [`PendingTxReaction`] reacts to one observed mempool transaction: it
//! admits the recovered pool post-states its identity cares about into the
//! trigger's fresh solver workspace, discovers candidate plays, prices them,
//! composes the artifact the driver simulates, and gates the final bid. The
//! driver owns the substrate around these stages (replay, extraction, the
//! bundle simulation, submission).
//!
//! [`ComposedIntent`] and [`FrameProduct`] are the strategy-neutral artifacts
//! the driver threads between the stages; the trait itself names no strategy
//! identity.

use crate::backrun::{BackrunConfig, ObserveReason};
use crate::backrun_engine::BackrunSolver;
use alloy::primitives::{Bytes, U256};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::sim::evm2::frame_replay::Evm2ScratchEvm;
use degenbot_simulation::sim::evm2::handle::Evm2ScratchDb;
use degenbot_simulation::sim::journal_pools::PoolPostState;

use crate::frame_pipeline::{BidEconomics, PipelineConfig, StageTrace};
use crate::market_context::MarketContext;

/// The candidate the driver simulates: the solved best composed at the
/// strategy's competitiveness ceiling, plus the profit evidence the trace
/// records.
pub struct ComposedIntent {
    /// The calldata the driver runs against the bundle-simulation gate.
    pub sim_calldata: Bytes,
    /// The solved gross profit (wei).
    pub profit_wei: u128,
    /// The solved optimal input (wei).
    pub optimal_input_wei: u128,
}

/// What one processed frame produced: one arm, owning every field it carries.
///
/// The payload enum makes a bid that carries nothing to submit unrepresentable,
/// so no consumer re-checks an arm's fields before using them. Two payload-free
/// arms exist because the driver routes them differently: `Observed` rides the
/// reason's own outcome class, `Dropped` is terminal without a park or a probe.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameProduct {
    /// The frame produced no bid; the truthful reason its stage answered.
    Observed {
        /// Why the frame observed.
        reason: ObserveReason,
    },
    /// The frame was not a candidate at all (the kill switch): terminal, never
    /// parked and never probed.
    Dropped {
        /// Why the frame was dropped.
        reason: ObserveReason,
    },
    /// The frame died at the replay seam with an unfillable nonce gap: the park
    /// owns its claim and its expected nonce, which is also the one fact the
    /// gap probe reads.
    Parked {
        /// Why the frame is parked (always the gap class).
        reason: ObserveReason,
        /// The nonce the frame claimed.
        claim: u64,
        /// The nonce the chain's state says the frame must wait for.
        expected: u64,
    },
    /// The frame composed a bid-able artifact: the bytes to submit, their
    /// wallet economics, the bid the frame requested, and the bid the budget
    /// bound it to.
    Bidding {
        /// The composed execute calldata.
        calldata: Bytes,
        /// The bid's wallet economics.
        economics: BidEconomics,
        /// The net bid the recompose requested (wei).
        requested_bid: U256,
        /// The bid the budget bound the request to (wei).
        bid_wei: U256,
    },
}

impl FrameProduct {
    /// The park's own nonce pair, when the frame is parked: the one fact the
    /// park decision and the gap probe both read.
    #[must_use]
    pub fn park_payload(&self) -> Option<(u64, u64)> {
        match self {
            Self::Parked {
                claim, expected, ..
            } => Some((*claim, *expected)),
            Self::Observed { .. } | Self::Dropped { .. } | Self::Bidding { .. } => None,
        }
    }
}

/// The frame's production context: the per-driver configuration and the
/// per-frame identity every stage reads, plus the frame's stage-evidence
/// buffer the frame module renders to the driver-owned offline-review
/// capture. The heavy frame surfaces (the frame-surviving runtime, the fresh
/// workspace, the scratch EVM, the read provider) stay stage arguments —
/// only the stages that read them name them.
pub struct FrameContext<'a> {
    /// The pipeline configuration (deployment, owner, economics).
    pub pl: &'a PipelineConfig,
    /// The strategy knobs.
    pub knobs: &'a BackrunConfig,
    /// The head the frame replays against (the admission seed block).
    pub head: u64,
    /// The Aave current-state pin this frame was admitted under (ADR-112 D7):
    /// the chain anchor and market snapshot facts of its own work admission,
    /// carried so the frame works against that pin instead of re-reading
    /// current state. `None` for a pool-only strategy, which declares no Aave
    /// dependency and admits nothing.
    pub aave_state: Option<&'a crate::aave_state::PinnedAaveState>,
    /// The frame's trace identity.
    pub trace_tx: &'a str,
    /// The stage-evidence buffer; the frame module renders it after each
    /// stage.
    pub trace: &'a mut StageTrace,
}

/// The decide stage's gate input: the evaluated frame, the composed artifact
/// the driver simulated, the bundle-simulation verdict over it, and the
/// frame's spent budget.
pub struct GateInput<'a, E> {
    pub evaluated: &'a E,
    pub composed: Option<&'a ComposedIntent>,
    pub sim_ok: bool,
    pub spent: U256,
}

/// One strategy that reacts to observed pending transactions.
///
/// Every stage reads [`FrameContext`] — the frame's config, identity, and
/// evidence buffer — plus its stage-specific input, so no stage threads a
/// parallel parameter list of the driver's seams. Stages report
/// instrumentation by appending typed events to [`FrameContext::trace`]; the
/// frame module renders them, and no strategy code touches the capture.
#[expect(
    async_fn_in_trait,
    reason = "consumed only through generic dispatch, never as a dyn object"
)]
pub trait PendingTxReaction {
    /// The pools admitted into this trigger's workspace.
    type Affected;
    /// The candidate plays discovery produced.
    type Intents;
    /// The priced outcome of evaluating those plays.
    type Evaluated;

    fn name(&self) -> &'static str;

    /// Admit what this strategy cares about from the recovered post-states
    /// into the trigger's fresh workspace. The admission seed block is
    /// [`FrameContext::head`].
    async fn admit(
        &mut self,
        cx: &mut FrameContext<'_>,
        ctx: &MarketContext,
        workspace: &mut BackrunSolver,
        states: &[PoolPostState],
    ) -> Self::Affected;

    /// `true` when nothing relevant was admitted (the driver observes the
    /// frame instead of running the remaining stages).
    fn affected_is_empty(affected: &Self::Affected) -> bool;

    /// Discover candidate plays over the admitted set.
    async fn discover(
        &mut self,
        cx: &mut FrameContext<'_>,
        ctx: &MarketContext,
        workspace: &mut BackrunSolver,
        scratch: &mut Evm2ScratchEvm<Evm2ScratchDb<'_>>,
        provider: &AlloyProvider,
        affected: &Self::Affected,
    ) -> Self::Intents;

    /// Evaluate the discovered intents inside the workspace.
    fn evaluate(
        &mut self,
        cx: &mut FrameContext<'_>,
        workspace: &mut BackrunSolver,
        intents: Self::Intents,
    ) -> Self::Evaluated;

    /// Compose the best evaluated candidate into the artifact the driver
    /// simulates, or `None` when nothing composes.
    fn compose(
        &mut self,
        cx: &mut FrameContext<'_>,
        evaluated: &Self::Evaluated,
    ) -> Option<ComposedIntent>;

    /// The final gate over the composed artifact and the driver's simulation
    /// verdict; returns the decision plus the submit artifact.
    fn decide(
        &self,
        cx: &mut FrameContext<'_>,
        gate: &GateInput<'_, Self::Evaluated>,
    ) -> FrameProduct;
}
