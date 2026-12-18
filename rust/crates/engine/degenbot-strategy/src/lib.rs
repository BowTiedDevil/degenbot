//! The `degenbot-strategy` plane — where concrete executable strategies are
//! composed, and the vocabulary they compose over.
//!
//! A **Strategy** is a top-level label for one kind of profit opportunity the
//! bot executes. It is a value composed over six capability **slots**:
//!
//! | Slot | Meaning |
//! |---|---|
//! | **source** | where opportunities are found |
//! | **infrastructure** | pool/account/token/path loaders |
//! | **calculation** | the solver |
//! | **encoder** | opportunity → onchain-executable payload |
//! | **simulator** | validity check of the payload |
//! | **submission** | delivery to an endpoint that can land it onchain |
//!
//! Distinct ecosystems get distinct strategies; shared reaction capabilities
//! are mixed in by composition, never by sub-traits.
//!
//! # Contract
//!
//! This crate owns the strategy plane and the concrete strategy compositions
//! built on it. Capability implementations stay in their own crates and are
//! re-exported here, never moved: the dependency direction is
//! `strategy → capability crates`, and no capability crate depends on this
//! one. Per-ecosystem strategies are distinct types that share reaction
//! components by composition.
//!
//! The re-export surface below names the seam types a strategy composes today
//! — the execution adapter seam (`degenbot-execution`) and the submission
//! surface (`degenbot-submission`). It invents no traits; it names what
//! exists.
//!
//! ## Capability seams
//!
//! From [`degenbot_execution`], the adapter seam: the [`ExecutionAdapter`]
//! trait, its Encode parts ([`PayloadComposer`] + [`ComposerInputs`] +
//! [`ComposeError`], bound to a target/value by [`PayloadAdapter`]) producing a
//! complete [`TransactionRequest`], the gate value types ([`ProbeSpecs`] +
//! [`AssessRule`] + [`AssessOptions`] + [`FeePolicy`]), the engine's typed
//! observation ([`ExecutionObservation`]), the gate verdict
//! ([`ExecutionResult`] / [`AssessError`]), and the solve-result view
//! ([`SolveResult`]).
//!
//! From [`degenbot_submission`], the submission surface: the candidate
//! ([`SubmitCandidate`]), the typed channel ([`SubmissionTarget`]), the result
//! ([`SubmitOutcome`]), and the decline reason ([`SkipReason`]).

pub use degenbot_execution::{
    AssessError, AssessOptions, AssessRule, ComposeError, ComposerInputs, ExecutionAdapter,
    ExecutionObservation, ExecutionResult, FeePolicy, PayloadAdapter, PayloadComposer, ProbeSpecs,
    SolveResult, TransactionRequest,
};
pub use degenbot_submission::{SkipReason, SubmissionTarget, SubmitCandidate, SubmitOutcome};

// The backrun arm: the concrete strategy composition whose frame pipeline,
// anchored discovery, gap quarantine, and hosted driver live here. Capability
// implementations are imported from their own crates, never moved in.
pub mod aave_state;
pub mod anchored_dfs;
pub mod backrun;
pub mod backrun_driver;
pub mod backrun_engine;
pub mod backrun_strategy;
mod candidate_projection;
pub mod cmd_executor_adapter;
pub mod execution_context;
pub mod frame_pipeline;
pub mod gap_probe;
pub mod gap_quarantine;
pub mod gap_quarantine_journal;
pub mod market_context;
pub mod pending_tx;
pub mod settlement;
pub mod strategy_kit;
pub mod strategy_plane;

#[cfg(test)]
pub(crate) mod test_support;

// The strategy plane's shared selection surface and the concrete compositions
// it selects. Root re-exports so a consumer names `degenbot_strategy::StrategyName`
// rather than threading the module path.
pub use aave_state::{
    AaveBootRefusal, AaveDeclarationError, AaveStartupRefusal, AaveStateDependency, AaveStateGate,
    AaveWorkRefusal, HealthLossReason, PinnedAaveState,
};
pub use backrun::{BackrunConfig, MevblockerBackrun, SubmissionSlot, TxpoolBackrun};
pub use candidate_projection::project_candidate;
pub use cmd_executor_adapter::{
    CmdExecutorAdapter, CmdExecutorDecline, CmdExecutorOutcome, CmdExecutorRejection,
};
pub use execution_context::{ExecutionContext, ETHEREUM_V4_POOL_MANAGER, ETHEREUM_WETH};
pub use settlement::{Settlement, SettlementConfig};
pub use strategy_kit::{DiscoveryHandles, ProvisionCell, StrategyCell, StrategyKit};
pub use strategy_plane::{SelectedStrategy, Strategy, StrategyName};
