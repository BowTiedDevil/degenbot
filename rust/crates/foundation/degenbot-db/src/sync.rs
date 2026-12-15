//! Runtime coordination: the updater run registry and the runtime fence
//! hierarchy (ADR-112 D5-D10).
//!
//! Three layers, each usable without the ones above it:
//!
//! - [`identity`] names a scope ([`ProjectionId`]), a run ([`RunId`]), and its
//!   writer epoch ([`WriterEpoch`]) on one canonical database identity.
//! - [`fence`] implements the exclusion hierarchy: shared global participation,
//!   exclusive projection writer scopes acquired in sorted order with a bounded
//!   retry, and the non-mutating probe a reader uses. Lock files are created
//!   when absent and never unlinked, and a fence's device+inode is captured at
//!   acquisition so a recreated file is detectable instead of silently adopted.
//! - [`registry`] is the one current run record per projection: admission
//!   (clear and pending-action gates, all-or-nothing across scopes), chunk and
//!   heartbeat compare-and-swap on the run identity and epoch, terminal
//!   outcomes, guarded clear acknowledgements pinned to a record version, and
//!   run-less diagnostics that carry a predecessor instead of an epoch.
//! - [`pool_chunk`] is the typed atomic chunk capability across one chain's
//!   exchanges: one sorted multi-scope guard, one run admitting every scope, and
//!   one transaction per chunk combining the driver's relational apply with every
//!   exchange row's marker/origin compare-and-swap, every per-scope registry
//!   mirror, and every held fence reconciliation. A pool cursor states one claim
//!   per phase: `ColdBoot` claims no position, the journal-free catch-up advances
//!   a `forward` marker, and the baseline converts it to `continuous` with its
//!   hash-bearing anchor (ADR-111 D2/D3/D4, ADR-112 D5/D6).
//! - [`continuous`] is the continuous run and its atomic chunk: the lifecycle
//!   driver over one observation round at a time, the typed recovery-evidence
//!   identities, and one transaction per block combining the protocol's
//!   relational apply with the block frame, its ordered deltas, the checkpoint —
//!   static from the evidence, or captured by the apply over the rows it just
//!   wrote — the exact branch cursor, the numeric mirror, and the run status
//!   (ADR-111 D5/D6, ADR-112 D5/D7). The same run mints the typed preparation
//!   window its journal-free catch-up does, over its own exact branch claim.
//!
//! [`lifecycle`] holds the vocabulary those layers share: modes, the two
//! lifecycle machines, stop reasons and their dispositions, cursor origins,
//! continuous eligibility, record origins, and the reader-time health judgment.
//!
//! [`stopping`] is the one stopping contract both families' engines read: the
//! `update`/`sync` policies, the observed finalized watermark, and THE RULE's
//! types — the journal-free target, chunk, and selector, and the follow
//! candidate (ADR-111 D1/D2/D4).

pub mod continuous;
/// Deterministic v9→v10 cursor migration evidence (ADR-111 D3/D4/D7); the
/// M1.4b writer and M1.4c apply consume this one evaluator.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "consumed by the M1.4b writer and M1.4c apply")
)]
pub(crate) mod cursor_migration;
pub mod error;
pub mod fence;
pub mod identity;
pub mod lifecycle;
pub mod pool_chunk;
pub mod pool_continuous;
pub mod pool_coordinator_run;
pub mod pool_sync;
/// The family-write seam composed inside one [`pool_sync_tx::PoolSyncTransaction`]
/// (ADR-119 D2/D9); writer-feature only, like every write body it delegates to.
#[cfg(any(test, feature = "writer"))]
pub mod pool_sync_family;
/// The legacy-migration storage half (card B8-SC1): durable cursor writes, a
/// derived resume position, and a streaming reader for the 3.6M-row registry.
pub mod pool_sync_migration;
pub mod pool_sync_tx;
pub mod registry;
pub mod stopping;
pub(crate) mod tx;

pub use continuous::{
    retained_anchors_between, AbandonedError, AbandonedReport, BaselineError, BaselineRefusal,
    BlockFrame, BranchCursor, CanonicalDeltaEncoding, CanonicalRound, CanonicalSegment,
    CapPressure, CatchUpChunkTx, CatchUpWriter, CheckpointError, CheckpointMetadata,
    CheckpointRecord, CheckpointTable, ChunkCommitError, ChunkEvidence, ContinuousChunkApply,
    ContinuousChunkEvidence, ContinuousChunkOutcome, ContinuousChunkTx, ContinuousCommittedChunk,
    ContinuousDriver, ContinuousRecoveryApply, ContinuousWriter, CoverageError, DeltaSequence,
    DriverError, EvidenceCap, EvidenceError, EvidenceLimitRefusal, EvidenceLimits,
    EvidencePressure, IdleReapReport, ObservationRound, PlanFailure, PruneError, RecoveryError,
    RecoveryInput, RecoveryInputError, RecoveryOutcome, RecoveryPlan, RecoveryPlanError,
    RecoveryRefusal, ResetRequired, ResumeVerdict, RetainedAnchor, RetainedEvidence, RetainedFrame,
    RoundOutcome, RoundRefusal, SegmentError, StartingWriter, StartupError, StartupObservation,
    StartupOutcome, StartupRefusal, StopOutcome, StopRefusal, WriterError, WriterRefusal,
    AAVE_MARKET_CHECKPOINT_VERSION, DEFAULT_MAX_EVIDENCE_BYTES, DEFAULT_MAX_UNFINALIZED_BLOCKS,
    FINALIZED_UNSUPPORTED_STRIKES, OBSERVATION_UNAVAILABLE_STRIKES, RETRY_DELAY_MS,
};
pub use continuous::{terminate, ClosedOutcome, ClosesRun};
pub use continuous::{AaveChunkApply, AavePreparationTx, ChunkPreparationError};
#[cfg(any(test, feature = "writer"))]
pub use continuous::{
    AaveCollateralConfigRow, AaveContractRoleRow, AavePreparation, AaveSeedPositionRow,
    AaveSeedUserRow, ReserveIdentity,
};
pub use continuous::{CommittedChunk, MarketCursor};
pub use error::{ChunkRefusal, CursorMove, StagedClaim, StagedState, SyncError};
pub use fence::{
    hold_shared, probe, FenceIdentity, FenceProbe, PreviewGuard, ProjectionScope,
    ProjectionWriterGuard, SharedFenceHold, FENCE_ACQUIRE_RETRY,
};
pub use identity::{ProjectionFamily, ProjectionId, RunId, WriterEpoch};
pub use lifecycle::{
    require_current_admits, ContinuousEligibility, CursorOrigin, DeclaredClear, Health, Lifecycle,
    Machine, Mode, PendingAction, RecordOrigin, RecordedMode, RunStop, StopReason,
    TerminalDisposition,
};
pub use pool_chunk::{
    run_pool_chunk, PoolChunkApply, PoolChunkCompletion, PoolChunkError, PoolChunkEvidence,
    PoolChunkTx, PoolChunkWriter, PoolCommittedChunk, PoolCursor, PoolScope,
};
pub use pool_continuous::{
    apply_pool_recovery, decode_checkpoint, decode_snapshot, encode_checkpoint, encode_snapshot,
    plan_pool_recovery, reap_pool_evidence, record_follow_evidence, write_pool_baseline,
    PoolCheckpointEncoding, PoolDeltaEncoding, PoolEvidenceError, PoolFollowEvidence,
    PoolReapReport, PoolRecoveryPlan, PoolRecoveryRefusal, PoolRecoveryReport, PoolStamp,
    PoolStateSet, PoolStateSnapshot, PoolSubject, PoolTickRow, SurvivingAnchor, TouchedPool,
    POOL_CHECKPOINT_ENCODING_VERSION, POOL_DELTA_ENCODING_VERSION,
};
pub use pool_coordinator_run::PoolCoordinatorRun;
pub use pool_sync::{
    receipt_retention_floor, BlockCoordinate, EventPosition, PoolSyncCursor, PoolSyncError,
    PoolSyncReport, PoolSyncState, ReceiptVerdict, RECEIPT_RETENTION_BLOCKS,
};
pub use pool_sync_tx::PoolSyncTransaction;
pub use registry::{
    Acknowledge, ClearAck, ContinuousObservation, DiagnosticWrite, EvidenceUsage, RefusedRequest,
    RunOutcome, RunRecord, RunRegistry, RunStart, StartedRun, StatusUpdate, HEARTBEAT_STALE_MS,
    LAG_THRESHOLD_BLOCKS,
};
#[cfg(any(test, feature = "writer"))]
pub use registry::{UpdaterClear, UpdaterClearError};
pub use stopping::{
    journal_free_chunk, FinalizedWatermark, FollowCandidate, JournalFreeChunk, JournalFreeTarget,
    ResolvedStop, StoppingPolicy, TargetSpec, UnsequencedFollow,
};
