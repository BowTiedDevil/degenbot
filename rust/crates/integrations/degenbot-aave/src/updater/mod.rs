//! The Aave V3 updater chunk loop, in two phases with one durability point.
//!
//! - **Resolution** (`run::resolver`, `config_dispatch`,
//!   `transaction_processor`): exact provider reads and pure reduction against
//!   the chunk's `ChunkSeed` and `ProjectionView`. It holds no DB transaction —
//!   its relational starting point is the synchronously loaded seed — and it
//!   owns the reduction's per-transaction provider reads; acquisition and
//!   verification own their own documented reads.
//! - **The chunk write** (`run::process`, `run::apply`, `projection`): the
//!   chunk's ONE `rusqlite::Transaction` over the reduction's deltas and the
//!   capability's cursor. Synchronous and RPC-free.
//!
//! The chunk-atomicity invariant and the two-writer hazard this structure fixes
//! are the crate-root docs'. Nothing here owns `pyo3`, `database_path`, or
//! `open_for_writes`.

pub mod aave_fetch;
pub mod config_dispatch;
pub mod evidence;
pub mod gho_processor;
pub mod operations;
pub mod operations_parser;
pub mod processors;
pub mod projection;
pub mod protocol_events;
pub mod revision;
pub mod run;
pub mod transaction_processor;
pub mod verify;

#[cfg(any(test, feature = "test-harness"))]
pub mod test_chain;

pub use evidence::{
    bind_transaction_evidence, EvidenceRefusal, EvidenceRequirement, TransactionEvidence,
};
pub use gho_processor::{
    GhoProcessorError, GhoScaledTokenBurnResult, GhoScaledTokenMintResult, GhoUserOperation,
    UnifiedGhoProcessor,
};
pub use processors::{
    ProcessorError, RayDivMode, RoundingStrategy, ScaledTokenBurnResult, ScaledTokenEventData,
    ScaledTokenMintResult, ScaledTokenProcessor,
};
pub use projection::{
    classify_discount_prepass, journal_entries, journal_entry, CanonicalDelta, ConfigurationEffect,
    ContinuousDeltaRow, ContractRole, DeltaEffect, DeltaJournalEntry, DiscountPath,
    DiscountPrepassInputs, GenerationActivation, GenerationEntity, GenerationRecord, GenerationRef,
    LogCoordinate, PositionSubject, ProjectionError, ProjectionView, DELTA_ENCODING_VERSION,
};
pub use protocol_events::{
    catalog_entry, EmitterRole, ProtocolContext, ProtocolReport, ReportAnswer, ReportCatalogEntry,
    ReportEmitter, ReportedRevisions, REPORT_CATALOG,
};
pub use revision::{gho_discount_retired, scaled_amount_flooring, RevisionChange, RevisionRange};
pub use run::{
    activate_aave_market, apply_canonical_deltas, apply_continuous_recovery,
    deactivate_aave_market, fetch_activation_metadata_at, reset_aave_market, run_aave_backfill,
    run_aave_catch_up, run_aave_catch_up_async, AaveBackfillReport, AaveChunkProgress,
    ActivatedMarket, ActivationMetadata, ActivationMetadataError, BackfillSpec,
    BranchDiscontinuity, BranchVerdict, CanonicalDeltaWriteReport, CatchUpBaseline, CatchUpRefusal,
    CatchUpReport, CatchUpSpec, CheckpointCadence, CheckpointIdentity, ContinuousBlockEngine,
    ContinuousBlockOutcome, ContinuousBlockReport, ContinuousEngineSpec, ContinuousRecovery,
    ContinuousSyncError, ContinuousSyncReport, ContinuousSyncRunner, ContinuousSyncSpec,
    ContinuousTransition, EvidenceAcquisitionError, MarketReset, MarketResetClear,
    MarketResetFacts, NoProgress, ObservationSource, PollPolicy, ProgressSink, RecoveryApplyError,
    RecoveryApplyReport, RunError, VerifyPolicy, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK,
};
pub use transaction_processor::ProcessTxError;
pub use verify::VerificationEvidenceError;
