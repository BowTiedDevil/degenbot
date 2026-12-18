//! The forward backfill pipeline's shared surface: the per-chunk progress
//! report, its sink, the run's verification policy, the refusal taxonomy every
//! stage reports, and the stage modules the driver orchestrates (`fetch`,
//! `seed`, `resolver`, `process`, `apply`).
//!
//! One run is one market's synchronization (ADR-111 D1-D4): the supported entry
//! point is [`run_aave_sync`] over a [`ContinuousSyncSpec`], and the market's
//! own projection fence is the only exclusion a run takes. A chunk's read phase
//! ([`process::ChunkStage`] → [`process::PreparedChunk`]) acquires every RPC and
//! relational fact with no transaction open — its seed's reads and interning and
//! its verification rows come from the writer's own short preparation
//! transactions, each closed before the chain read beside it; its write phase
//! commits the relational apply, the pre-commit comparisons, and the capability's
//! cursor in ONE transaction.
//!
//! The unified engine's stopping policy — `update` and `sync` as data on one
//! runner — and THE RULE that bounds the journal-free advance live in
//! [`stopping`] (ADR-111 D1/D2/D4).

mod activate;
mod apply;
pub mod continuous;
mod engine;
mod evidence;
mod fetch;
mod forward;
mod process;
mod recovery;
mod reset;
pub(crate) mod resolution;
mod resolver;
pub mod seed;
mod stopping;
pub mod substrate;
#[cfg(test)]
mod test_support;

pub use activate::{
    activate_aave_market, deactivate_aave_market, fetch_activation_metadata_at, ActivatedMarket,
    ActivationMetadata, ActivationMetadataError, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK,
};
pub use apply::{apply_canonical_deltas, CanonicalDeltaWriteReport};
pub use continuous::{
    run_aave_catch_up, run_aave_catch_up_async, BranchDiscontinuity, BranchVerdict,
    CatchUpBaseline, CatchUpRefusal, CatchUpReport, CatchUpSpec, CheckpointCadence,
    CheckpointIdentity, ContinuousBlockEngine, ContinuousBlockOutcome, ContinuousBlockReport,
    ContinuousEngineSpec, ContinuousRecovery, ContinuousSyncError, ContinuousSyncReport,
    ContinuousSyncRunner, ContinuousSyncSpec, ObservationSource, PollPolicy,
};
pub use engine::{run_aave_sync, AaveSyncSpec};
pub use evidence::EvidenceAcquisitionError;
pub use recovery::{apply_continuous_recovery, RecoveryApplyError, RecoveryApplyReport};
pub use reset::{reset_aave_market, MarketReset, MarketResetClear, MarketResetFacts};
pub use seed::{IncompleteChunkSeed, SeedEntity};
pub use stopping::{
    catch_up_request, journal_free_chunk, FinalizedWatermark, FollowCandidate, JournalFreeChunk,
    JournalFreeTarget, ResolvedStop, StoppingPolicy, TargetSpec,
};

use std::time::Duration;

use alloy::primitives::Address;
use degenbot_core::errors::ProviderError;
use degenbot_db::sync::{
    BaselineError, ChunkRefusal, RecoveryError, RecoveryInputError, RecoveryPlanError,
    RoundRefusal, SegmentError, StopReason,
};
use degenbot_db::DbError;
use degenbot_rpc::chain_evidence::{ChainEvidenceError, ExactReadError, ProjectionRefusal};

use crate::config_dispatch::ConfigDispatchError;
use crate::transaction_processor::ProcessTxError;

/// The cadence for the chunk loop's operator-facing progress line. A short
/// time-throttle keeps a long backfill's console output readable while still
/// proving forward progress; the final chunk always logs regardless of the
/// throttle (see the loop's log site).
pub(crate) const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(2);

/// A per-chunk progress snapshot reported to [`ProgressSink`] at each chunk
/// boundary (after a successful commit OR a rollback). Mirrors
/// `degenbot-pool-updater::ChunkProgress`.
#[derive(Debug, Clone)]
pub struct AaveChunkProgress {
    pub chain_id: i64,
    pub market_id: i64,
    pub chunk_start: u64,
    pub chunk_end: u64,
    /// The total canonical deltas the chunk wrote — the configuration and
    /// operation families alike.
    pub events_applied: usize,
    /// Every canonical delta the chunk reduced, in emission order (per
    /// transaction: the configuration family, then the operation family). Its
    /// encoded form is the cross-chunk equivalence gate: the same chain facts
    /// chunked differently must encode byte-identically (ADR-105 D7, D13).
    pub deltas: Vec<crate::projection::CanonicalDelta>,
    /// `true` iff the chunk's transaction committed; `false` if it rolled
    /// back (an error mid-chunk → the whole chunk reverted → restart will
    /// re-process).
    pub committed: bool,
    /// `true` iff this is the run's final chunk (`chunk_end >= last_block` or
    /// `max_chunks` hit). Reported POST-commit; the completion-time backup
    /// fires off it. The completion full-verify computes finality inline.
    pub is_final: bool,
    /// The user addresses touched by ANY log in this chunk (topics\[1\]/\[2\]
    /// extracted as addresses). A programmatic [`ProgressSink`] consumer can
    /// drive the per-chunk value-correctness gate from this list after the
    /// commit: load the rows through the committed database's own handle
    /// (`AaveUpdaterDb::open_read_only` + `AaveUpdaterDb::verification`), then
    /// [`crate::verify::acquire_position_truth_at`] and
    /// [`crate::verify::compare_position_truth`] (small-set per-position RPC
    /// verification — multicall3 batching is the market-wide extension).
    pub touched_user_addresses: Vec<Address>,
    /// Wall time of the chunk's RPC log fetches (the multi-pass fetch plus
    /// the same-chunk staleness re-fetches). Plain `Instant` spans (the
    /// replay-bench baseline measurement; the telemetry spans carry the same
    /// regions). Mirrors `degenbot-pool-updater::ChunkProgress`.
    pub fetch_time: Duration,
    /// Wall time of the chunk's resolution (the configuration dispatch, the
    /// operation parse, and the reduction): every per-transaction RPC and every
    /// substrate read, taken BEFORE the chunk's write transaction opens.
    pub decode_compute_time: Duration,
    /// Wall time of the pre-commit on-chain-truth verification RPC (the
    /// touched-positions gate + the market-wide gate). Zero when the gates
    /// are off.
    pub verify_time: Duration,
    /// Wall time of the chunk's write stage inside the transaction (the delta
    /// apply, the reserve-data flush, and the zero-balance cleanup), measured on
    /// the write path itself.
    pub apply_time: Duration,
    /// The write-lock hold: the span of the chunk commit's own window — the
    /// capability takes the handle's lock, opens the transaction, and releases
    /// both — to its commit or rollback. The headline number for keeping RPC
    /// reads out of the chunk transaction (the `await_holding_lock` shape).
    pub write_lock_hold_time: Duration,
    /// The exact number of provider round trips taken while the chunk's write
    /// transaction was open (sampled from the process-global counter at
    /// `transaction()` and again at commit/rollback). Resolution acquires every
    /// read the chunk needs - the per-transaction facts AND the verification
    /// gates' chain truth - so the contract is ZERO for every policy: a
    /// non-zero count means a read re-entered the lock, and the replay gates
    /// (`aave_update_chunk_holds_no_rpc_round_trip_inside_the_write_lock`,
    /// `aave_config_chunk_holds_no_rpc_round_trip_inside_the_write_lock`, and
    /// the verify-enabled rollback gate) fail on it.
    pub rpc_round_trips_in_lock: u64,
}

impl AaveChunkProgress {
    /// The per-chunk report skeleton: the chunk's identity, span and fetch
    /// time, with every outcome-dependent field at its FAILURE default
    /// (zeroed counters, empty touched set, `committed: false`,
    /// `is_final: false`, zeroed stage splits and lock hold).
    ///
    /// The rollback path reports this verbatim (plus the verify split it
    /// accrued and the measured hold); the commit path overwrites the applied
    /// counters, the touched set and the stage splits. Writing the defaults
    /// once here is what lets the chunk's transaction guard own the
    /// end-of-chunk report shape without repeating the field list per exit.
    #[must_use]
    pub fn from_chunk(
        chain_id: i64,
        market_id: i64,
        chunk_start: u64,
        chunk_end: u64,
        fetch_time: Duration,
    ) -> Self {
        Self {
            chain_id,
            market_id,
            chunk_start,
            chunk_end,
            events_applied: 0,
            deltas: Vec::new(),
            committed: false,
            is_final: false,
            touched_user_addresses: Vec::new(),
            fetch_time,
            decode_compute_time: Duration::ZERO,
            verify_time: Duration::ZERO,
            apply_time: Duration::ZERO,
            write_lock_hold_time: Duration::ZERO,
            rpc_round_trips_in_lock: 0,
        }
    }
}

/// One committed continuous-sync lifecycle transition (ADR-111 D8), reported
/// only after the writer's own transaction committed it: a sink never sees a
/// transition the run record does not hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuousTransition {
    /// The noncanonical round committed the run's `Recovering` lifecycle, before
    /// any retained-anchor or canonical header read of the recovery pass.
    Recovering {
        /// The branch height the run held when recovery began.
        branch_height: u64,
    },
    /// The recovery transaction committed and the run is catching up on the
    /// replacement branch.
    CatchingUp {
        /// The replacement branch height the recovery installed.
        branch_height: u64,
    },
}

/// The sink the chunk loop reports per-chunk progress and committed lifecycle
/// transitions to. Implementations: [`NoProgress`] (silent) or a programmatic
/// consumer's sink (a test harness collecting per-chunk state). `report_chunk`
/// is synchronous (called between chunks, off the async path). Mirrors
/// `degenbot-pool-updater::ProgressSink`.
pub trait ProgressSink: Send + Sync {
    fn report_chunk(&self, progress: &AaveChunkProgress);

    /// Report one lifecycle transition the writer committed. The default is
    /// silent, so a chunk-only sink stays chunk-only.
    fn report_transition(&self, _transition: &ContinuousTransition) {}
}

/// A no-op [`ProgressSink`] — silent runs (the default when no sink is
/// supplied). Mirrors `degenbot-pool-updater::NoProgress`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoProgress;

impl ProgressSink for NoProgress {
    fn report_chunk(&self, _progress: &AaveChunkProgress) {}
}

/// The percentage (0–100) of the run's block span covered through `chunk_end`.
/// The denominator is the run's actual range (`from_block..=last_block`), so
/// the estimate is meaningful even when the run starts well below the chain
/// tip. Saturating integer math keeps a single-block (or already-complete) run
/// at 100.
fn progress_percent(from_block: u64, chunk_end: u64, last_block: u64) -> u64 {
    let total = last_block.saturating_sub(from_block).saturating_add(1);
    if total == 0 {
        return 100;
    }
    let processed = chunk_end
        .saturating_sub(from_block)
        .saturating_add(1)
        .min(total);
    processed.saturating_mul(100) / total
}

/// An error one run stage reports. Mirrors `degenbot-pool-updater::RunError` +
/// the Aave dispatch/parse errors.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("database error: {0}")]
    Db(#[from] DbError),
    #[error("rpc error: {0}")]
    Provider(#[from] ProviderError),
    #[error("config dispatch error: {0}")]
    ConfigDispatch(#[from] ConfigDispatchError),
    #[error("transaction parse error: {0}")]
    ProcessTx(#[from] ProcessTxError),
    /// A candidate transaction could not be evidence-bound: its block header, its
    /// complete receipt, or its required call trace is missing, foreign, or
    /// contradictory. Raised in the FETCH stage — before the chunk's transaction
    /// opens — so the cursor cannot advance on evidence no parse would accept
    /// (ADR-105 D2, D11).
    #[error("transaction evidence: {0}")]
    Evidence(Box<EvidenceAcquisitionError>),
    #[error("runtime error: {0}")]
    Runtime(#[from] std::io::Error),
    /// A chunk log carried no exact coordinate, or the chunk's log set contradicted
    /// itself. Raised in the FETCH stage — before the chunk's transaction opens — so
    /// the cursor cannot advance on log evidence the parse could not place.
    #[error("chunk log identity: {0}")]
    LogIdentity(#[from] crate::updater::aave_fetch::LogIdentityRefusal),
    #[error("cancelled by cancel flag at chunk boundary")]
    Cancelled,
    /// The chunk cap the run was given stopped it short of its target: the
    /// operator's own bound, so an administrative stop — neither a failure nor
    /// the operator's cancel.
    #[error("chunk cap reached at block {0}, short of the run's target")]
    CapReached(u64),
    #[error("market {0} not found")]
    MarketNotFound(i64),
    #[error("market {0} has no last_update_block — bootstrap the stamp before the loop")]
    NotBootstrapped(i64),
    #[error(
        "market {0} cold-boot bootstrap failed — POOL/POOL_CONFIGURATOR remain \
         missing after the ProxyCreated fetch over the bootstrap window"
    )]
    BootstrapFailed(i64),
    /// Pre-commit verification found divergences. The chunk's `Transaction`
    /// was DROPPED (rolled back) — `last_update_block` did NOT advance, so
    /// the next run re-processes the same chunk. The divergence details ride
    /// along and the `Display` names each one, so every failure surface (the
    /// CLI error, the run record's `last_error`) shows WHICH rows moved wrong.
    #[error(
        "verification failed at chunk {chunk_start}-{chunk_end}: {} divergence(s)\n  {}",
        divergences.len(),
        render_divergences(divergences)
    )]
    Verification {
        chunk_start: u64,
        chunk_end: u64,
        divergences: Vec<crate::verify::PositionDivergence>,
    },
    /// Full (market-wide) pre-commit verification failed at the interval or
    /// completion boundary. Same rollback contract as `Verification`: drop
    /// `tx` so `last_update_block` does NOT advance; the next run re-processes
    /// the same chunk. Carries the broader `VerificationDivergence` enum
    /// (all 4 checks: scaled-token, stkAAVE, GHO discount), named one per line
    /// by the `Display`.
    #[error(
        "full verification failed at chunk {chunk_start}-{chunk_end}: {} divergence(s)\n  {}",
        divergences.len(),
        render_divergences(divergences)
    )]
    FullVerification {
        chunk_start: u64,
        chunk_end: u64,
        divergences: Vec<crate::verify::VerificationDivergence>,
    },
    /// The run's terminal block never became an exact anchor: a missing header,
    /// a cross-chain endpoint, or a failed header read. Refused before any chunk
    /// is fetched, so no cursor can move on a block the run cannot name.
    #[error("terminal anchor unresolved: {0}")]
    TerminalAnchor(#[from] ChainEvidenceError),
    /// The final chunk's terminal-height evidence disagreed with the anchor the
    /// run resolved: the height was re-resolved to another branch between
    /// resolution and fetch (a same-height substitution). The chunk is refused
    /// before its transaction opens.
    #[error("terminal block evidence disagreed with the resolved anchor: {0}")]
    TerminalEvidence(#[from] ProjectionRefusal),
    /// A verification or resolution read could not be served at the exact anchor
    /// it claims: the node has no hash-pinned capability, or the anchored block
    /// is no longer canonical. Raised before the chunk's transaction opens.
    #[error("exact read error: {0}")]
    ExactRead(#[from] degenbot_rpc::chain_evidence::ExactReadError),
    /// An activation read did not establish a required identity fact — the
    /// market name, or the GHO token's `decimals()`. Raised in resolution,
    /// BEFORE the seed transaction opens, so a partial metadata failure can
    /// never persist a NULL identity fact.
    #[error("activation metadata: {0}")]
    ActivationMetadata(Box<ActivationMetadataError>),
    /// Resolution named a relational fact the chunk's seed does not hold: the
    /// seed is the complete read position, so the run refuses rather than
    /// deferring a query into the async path (ADR-105 D4). Raised in
    /// resolution, before the chunk's transaction opens, so nothing rolls back
    /// and no cursor moves.
    #[error("{0}")]
    IncompleteChunkSeed(Box<IncompleteChunkSeed>),
    /// A verification read carried no value for a tracked row: the token
    /// reverted, answered a payload that is not the declared word, or holds no
    /// code at the verification anchor. The acquisition refuses instead of
    /// reading the row as zero; no chunk transaction has opened, so nothing
    /// rolls back and no cursor moves.
    #[error("verification evidence: {0}")]
    VerificationEvidence(Box<crate::verify::VerificationEvidenceError>),
    /// A coordination refusal from the run registry or the chunk capability: the
    /// held fence, the authoritative cursor, or the run identity moved under this
    /// run (ADR-112 D5). The chunk's own transaction rolled back, so nothing
    /// advanced.
    #[error("coordination: {0}")]
    Sync(#[from] degenbot_db::sync::SyncError),
    /// The stored cursor's completeness claim is ambiguous (`Unknown`), or a
    /// `Forward` cursor's anchor is no longer canonical: forward-only backfill
    /// never adopts state it cannot prove, so an explicit reset is required
    /// before any forward work (ADR-111 D4/D7).
    #[error("the stored cursor requires a reset before a forward-only run")]
    ResetRequired,
    /// The continuous run's own writer refused: a fence, cursor, registry,
    /// lifecycle, or database condition (ADR-112 D5). The block's transaction
    /// rolled back whole, so no evidence row moved.
    #[error("continuous writer: {0}")]
    ContinuousWriter(#[from] degenbot_db::sync::WriterError),
    /// A completed observation round could not be classified: a read carrying no
    /// finalized watermark, or a committed cursor that is not a chain height.
    /// The run's records moved nothing.
    #[error("continuous round: {0}")]
    Round(#[from] degenbot_db::sync::RoundRefusal),
    /// A block's recovery evidence stated facts its own rows disagree with: a
    /// frame that does not extend the branch, a checkpoint at another anchor, or
    /// an encoding with no version.
    #[error("continuous evidence: {0}")]
    ContinuousEvidence(#[from] degenbot_db::sync::EvidenceError),
    /// A block's checkpoint capture refused the market's relational rows.
    #[error("continuous checkpoint: {0}")]
    ContinuousCheckpoint(#[from] degenbot_db::sync::CheckpointError),
    /// A catch-up's baseline commit refused, so no branch, checkpoint, or
    /// continuous origin was installed.
    #[error("continuous baseline: {0}")]
    Baseline(#[from] degenbot_db::sync::BaselineError),
    /// The continuous run's lifecycle takes no block: it is stopping, terminal, or
    /// paused, and only a completed observation round can move it.
    #[error("the continuous run is in lifecycle {lifecycle:?}, which starts no block")]
    Dormant {
        lifecycle: degenbot_db::sync::Lifecycle,
    },
    /// The canonical headers a recovery acquired are not one linked segment, so
    /// the chain's own answers contradict each other.
    #[error("canonical segment: {0}")]
    Segment(#[from] SegmentError),
    /// The recovery input the caller stated is not one recovery's facts.
    #[error("recovery input: {0}")]
    RecoveryInput(#[from] RecoveryInputError),
    /// The market's retained recovery evidence could not be read.
    #[error("retained recovery evidence: {0}")]
    Retained(#[from] RecoveryPlanError),
    /// The run's one recovery transaction refused. Its transaction rolled back
    /// whole, so the fenced run keeps its branch and its Recovering lifecycle
    /// for a corrected retry.
    #[error("continuous recovery: {0}")]
    Recovery(Box<RecoveryError<RecoveryApplyError>>),
    /// A follow pass offered a block that is not the branch's next: a gap above
    /// the finalized watermark would be an advance the journal-free phase cannot
    /// claim and the follow phase never proved (ADR-111 D2).
    #[error("follow candidate {candidate} does not extend the branch at {branch}")]
    UnsequencedFollow { branch: u64, candidate: u64 },
}

/// The boxed activation refusal keeps `RunError` pointer-sized for the `Err` half
/// of every run-stage signature; the payload, its chain, and its `Display` are
/// unchanged, and `?` on the payload's own error still converts.
impl From<ActivationMetadataError> for RunError {
    fn from(error: ActivationMetadataError) -> Self {
        Self::ActivationMetadata(Box::new(error))
    }
}

/// The named divergence list one verification refusal renders under its
/// summary line — the details that make a rolled-back chunk diagnosable
/// without a debugger.
fn render_divergences(divergences: &[impl std::fmt::Display]) -> String {
    divergences
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n  ")
}

/// The boxed verification refusal, under the same rule as
/// [`ActivationMetadataError`]'s conversion.
impl From<crate::verify::VerificationEvidenceError> for RunError {
    fn from(error: crate::verify::VerificationEvidenceError) -> Self {
        Self::VerificationEvidence(Box::new(error))
    }
}

/// The boxed seed refusal, under the same rule.
impl From<IncompleteChunkSeed> for RunError {
    fn from(error: IncompleteChunkSeed) -> Self {
        Self::IncompleteChunkSeed(Box::new(error))
    }
}

/// The run's pre-commit verification policy — the core twin of the CLI's
/// `--verify*` flags.
#[derive(Debug, Clone, Copy, Default)]
pub struct VerifyPolicy {
    /// Run the per-chunk touched-position verification on the uncommitted
    /// transaction before every commit. A divergence rolls the chunk back.
    pub verify_chunk: bool,
    /// When `Some(n)`, run the FULL (market-wide, all 4-check) verification on
    /// any chunk whose `[working_start, chunk_end]` crosses or lands on a
    /// multiple of `n` blocks. `None` = no interval gate; a zero interval —
    /// which would disable the gate for a whole run — is unrepresentable.
    pub verify_all_interval: Option<std::num::NonZeroU64>,
    /// Run the FULL verification on the run's final chunk (`chunk_end >=
    /// last_block` or the chunk cap hit).
    pub verify_all_at_completion: bool,
}

impl RunError {
    /// The terminal stop reason a refused run records (ADR-111 D8): the
    /// classification the registry's disposition derives from, published so a
    /// console reports the run's own disposition instead of re-deriving it.
    ///
    /// Total over every variant, and transparent over the refusals that own a
    /// class: a coordination, database, writer, recovery, or baseline refusal
    /// states its own stop reason at whatever depth this run wrapped it, so a
    /// class never degrades to a structural failure at this seam.
    #[must_use]
    pub fn stop_reason(&self) -> StopReason {
        match self {
            Self::TerminalAnchor(error) => match error {
                ChainEvidenceError::Provider(_) => StopReason::ObservationExhausted,
                ChainEvidenceError::Header(_)
                | ChainEvidenceError::Projection(_)
                | ChainEvidenceError::UnboundedFilter
                | ChainEvidenceError::CrossChainTerminal { .. } => StopReason::AnchorUnavailable,
            },
            Self::ExactRead(error) => match error {
                ExactReadError::Failed { .. } => StopReason::ObservationExhausted,
                ExactReadError::Unsupported { .. } => StopReason::ObservationUnavailable,
            },
            Self::Round(error) => match error {
                RoundRefusal::NotFinalized => StopReason::FinalizedUnsupported,
                RoundRefusal::CursorNotHeight { .. } => StopReason::InternalFailure,
            },
            Self::Baseline(error) => match error {
                BaselineError::Sync(error) => error.stop_reason(),
                BaselineError::NotAtTarget { .. }
                | BaselineError::ChainMismatch { .. }
                | BaselineError::BranchPresent
                | BaselineError::Checkpoint(_)
                | BaselineError::Evidence(_) => StopReason::InternalFailure,
            },
            Self::Provider(_) => StopReason::ObservationExhausted,
            Self::Db(error) => error.stop_reason(),
            Self::Sync(error) => error.stop_reason(),
            Self::ContinuousWriter(error) => error.stop_reason(),
            Self::Recovery(error) => error.stop_reason(),
            Self::Segment(_) => StopReason::AnchorUnavailable,
            Self::ResetRequired => StopReason::ResetRequired,
            Self::Cancelled => StopReason::Cancelled,
            Self::CapReached(_) => StopReason::AdministrativeStop,
            Self::ConfigDispatch(_)
            | Self::ProcessTx(_)
            | Self::Evidence(_)
            | Self::Runtime(_)
            | Self::LogIdentity(_)
            | Self::MarketNotFound(_)
            | Self::NotBootstrapped(_)
            | Self::BootstrapFailed(_)
            | Self::Verification { .. }
            | Self::FullVerification { .. }
            | Self::TerminalEvidence(_)
            | Self::ActivationMetadata(_)
            | Self::IncompleteChunkSeed(_)
            | Self::VerificationEvidence(_)
            | Self::ContinuousEvidence(_)
            | Self::ContinuousCheckpoint(_)
            | Self::Dormant { .. }
            | Self::RecoveryInput(_)
            | Self::Retained(_)
            | Self::UnsequencedFollow { .. } => StopReason::InternalFailure,
        }
    }

    /// Whether this refusal is the run's own lifecycle admitting no unit yet:
    /// the routine non-fatal answer a bidirectional caller keeps, not a failure.
    ///
    /// The decision is the chunk capability's typed [`ChunkRefusal::Dormant`],
    /// read through the writer and coordination wrappers rather than
    /// destructured here.
    #[must_use]
    pub fn admits_no_reap(&self) -> bool {
        matches!(
            self,
            Self::ContinuousWriter(error)
                if matches!(error.chunk_refusal(), Some(ChunkRefusal::Dormant { .. }))
        )
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use degenbot_db::fixture::FixtureDb;
    /// A cap that lands short is the operator's own bound: it stops the run
    /// administratively, and only the operator's cancel flag states a cancel.
    #[test]
    fn a_cap_that_lands_short_is_an_administrative_stop_not_a_cancel() {
        assert_eq!(
            RunError::CapReached(1_002).stop_reason(),
            StopReason::AdministrativeStop
        );
        assert_eq!(RunError::Cancelled.stop_reason(), StopReason::Cancelled);
    }

    /// The rollback defaults are written in one place: `from_chunk` keeps the
    /// chunk's identity + fetch time and zeroes everything the committed path
    /// fills in.
    #[test]
    fn from_chunk_carries_the_failure_defaults() {
        let progress = AaveChunkProgress::from_chunk(1, 2, 100, 199, Duration::from_millis(7));
        assert_eq!(progress.chain_id, 1);
        assert_eq!(progress.market_id, 2);
        assert_eq!(progress.chunk_start, 100);
        assert_eq!(progress.chunk_end, 199);
        assert_eq!(progress.fetch_time, Duration::from_millis(7));
        assert_eq!(progress.events_applied, 0);
        assert!(!progress.committed);
        assert!(!progress.is_final);
        assert_eq!(progress.touched_user_addresses.len(), 0);
        assert_eq!(progress.decode_compute_time, Duration::ZERO);
        assert_eq!(progress.verify_time, Duration::ZERO);
        assert_eq!(progress.apply_time, Duration::ZERO);
        assert_eq!(progress.write_lock_hold_time, Duration::ZERO);
    }

    /// The helper under the driver-level `address_set_pool_rotation_fetches_
    /// new_pool_logs_next_chunk` replay: a committed `AddressSet` POOL
    /// rotation must be re-readable into the fetch spec — the row-level half
    /// of the next-chunk repoint.
    #[test]
    fn refresh_chunk_fetch_spec_rereads_rotated_endpoint_rows() {
        use crate::aave_fetch::AaveFetchSpec;

        let (db, _state) = FixtureDb::open_for_writes(std::path::Path::new(":memory:")).unwrap();
        let old_pool = Address::repeat_byte(0x11);
        let new_pool = Address::repeat_byte(0x22);
        let checksummed = |a: Address| degenbot_core::address_utils::address_to_checksum_string(&a);
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'm', 1, NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_v3_contracts (market_id, name, address) \
                 VALUES (1, 'POOL', ?1)",
                [checksummed(old_pool)],
            )
            .unwrap();
        }
        let mut spec = AaveFetchSpec {
            pool_address: old_pool,
            configurator_address: old_pool,
            address_provider_address: old_pool,
            oracle_address: None,
            scaled_token_addresses: Vec::new(),
            stk_aave_address: None,
        };
        let handle = degenbot_db::AaveUpdaterDb::borrow_fixture(&db);
        fetch::refresh_chunk_fetch_spec(&handle, 1, &mut spec).unwrap();
        assert_eq!(spec.pool_address, old_pool);
        {
            let conn = db.lock();
            FixtureDb::apply_contract_address_changed_on_conn(
                &conn,
                1,
                "POOL",
                &checksummed(old_pool),
                &checksummed(new_pool),
            )
            .unwrap();
        }
        fetch::refresh_chunk_fetch_spec(&handle, 1, &mut spec).unwrap();
        assert_eq!(
            spec.pool_address, new_pool,
            "chunk N+1's fetch plan must target the rotated POOL"
        );
    }

    /// The progress estimate spans the run's actual range (not the chain
    /// tip) and saturates at 100 on the final chunk.
    #[test]
    fn progress_percent_spans_the_run_range() {
        assert_eq!(progress_percent(1, 1, 100), 1);
        assert_eq!(progress_percent(1, 50, 100), 50);
        assert_eq!(progress_percent(1, 100, 100), 100);
        // A non-1 start block: the denominator is the run span (50 blocks),
        // so halfway through the run reads 50%, not 75%.
        assert_eq!(progress_percent(51, 75, 100), 50);
        // A single-block run reports 100 on its only chunk.
        assert_eq!(progress_percent(100, 100, 100), 100);
    }

    /// A verification refusal's message names every divergence it carries —
    /// kind, field, position, user, token, expected, actual. This `Display` is
    /// the operator's only view of WHY the chunk rolled back: the CLI prints it
    /// and the run record stores it.
    #[test]
    fn verification_error_display_names_each_divergence() {
        use crate::verify::{
            DivergenceField, PositionDivergence, PositionKind, VerificationDivergence,
        };
        use alloy::primitives::{Address, U256};

        let user = Address::repeat_byte(0x11);
        let token = Address::repeat_byte(0x22);
        let balance = PositionDivergence {
            kind: PositionKind::Collateral,
            position_id: 7,
            user_address: user,
            token_address: token,
            block_number: 26_549_546,
            field: DivergenceField::Balance,
            expected: U256::from(1u64),
            actual: U256::from(2u64),
        };
        let last_index = PositionDivergence {
            kind: PositionKind::Debt,
            field: DivergenceField::LastIndex,
            expected: U256::from(3u64),
            actual: U256::from(4u64),
            ..balance.clone()
        };
        let rendered = RunError::Verification {
            chunk_start: 26_549_546,
            chunk_end: 26_549_546,
            divergences: vec![balance.clone(), last_index],
        }
        .to_string();
        for needle in [
            "verification failed at chunk 26549546-26549546",
            "2 divergence(s)",
            "collateral balance",
            "debt last_index",
            "expected=1",
            "actual=2",
            "expected=3",
            "actual=4",
        ] {
            assert!(
                rendered.contains(needle),
                "missing {needle:?} in:\n{rendered}"
            );
        }
        let full = RunError::FullVerification {
            chunk_start: 5,
            chunk_end: 6,
            divergences: vec![
                VerificationDivergence::ScaledToken(balance),
                VerificationDivergence::StkAaveBalance {
                    user_id: 9,
                    user_address: user,
                    token_address: token,
                    block_number: 6,
                    expected: U256::from(5u64),
                    actual: U256::from(6u64),
                },
                VerificationDivergence::GhoDiscount {
                    user_id: 9,
                    user_address: user,
                    token_address: token,
                    block_number: 6,
                    expected: 7,
                    actual: 8,
                },
            ],
        }
        .to_string();
        for needle in [
            "full verification failed at chunk 5-6",
            "3 divergence(s)",
            "stkAAVE balance",
            "gho discount",
            "expected=5",
            "actual=6",
            "expected=7",
            "actual=8",
        ] {
            assert!(full.contains(needle), "missing {needle:?} in:\n{full}");
        }
    }
}
