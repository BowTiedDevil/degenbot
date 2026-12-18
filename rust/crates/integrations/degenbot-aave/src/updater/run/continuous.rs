//! The Aave continuous block engine and its journal-free catch-up (ADR-111
//! D5/D6, ADR-112 D5/D7).
//!
//! [`ContinuousBlockEngine`] turns one observed block at a time into continuous
//! progress: the lifecycle driver's round over the current branch, the shared
//! chunk read phase over exactly `start = end = terminal.number()`, one
//! [`BlockFrame`] carrying that block's canonical deltas, the relational apply
//! with its pre-commit comparisons and zero-balance cleanup, and — when the
//! checkpoint cadence selects the block — a checkpoint captured over the rows the
//! apply just wrote. All of it lands in ONE [`ContinuousChunkTx`] transaction, so
//! no reader sees a block's frame without the branch cursor that proves it.
//!
//! The engine owns its writer, its fetch plan, the endpoint-dirty state a
//! committed replacement leaves behind, the run's verification policy, the
//! checkpoint cadence, and the progress sink. It does NOT own the chain: the
//! caller acquires the exact terminal anchor and the validated observation, so no
//! block enters the engine that the caller has not evidence-bound.
//!
//! [`run_aave_catch_up`] is the journal-free phase that precedes it: the same
//! forward chunk loop the backfill drives, over a [`CatchUpWriter`], to that
//! writer's own finalized baseline, and then the baseline commit that mints the
//! [`ContinuousWriter`] the engine takes. Catch-up writes no frame, delta,
//! checkpoint, or branch row, and the run identity is the same on both sides of
//! the baseline.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::network::Ethereum;
use alloy::primitives::B256;
use alloy::providers::Provider;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::Observation;
use degenbot_db::sync::{
    BlockFrame, BranchCursor, CanonicalDeltaEncoding, CanonicalRound, CapPressure, CatchUpWriter,
    CheckpointMetadata, CheckpointRecord, ContinuousChunkEvidence, ContinuousChunkOutcome,
    ContinuousWriter, EvidenceLimits, EvidencePressure, IdleReapReport, Lifecycle,
    ObservationRound, RetainedEvidence, StartedRun, StopReason, AAVE_MARKET_CHECKPOINT_VERSION,
};
use degenbot_db::{AaveUpdaterDb, DbError};
use degenbot_rpc::chain_evidence::ChainEvidenceError;
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use super::fetch::build_fetch_spec;
use super::forward::{commit_error, deployment_start, ForwardLoop, ForwardProgress, ForwardTarget};
use super::process::{self, ChunkScope, ChunkStage, PreparedChunk};
use super::stopping::{FinalizedWatermark, JournalFreeTarget, ResolvedStop};
use super::{AaveChunkProgress, ProgressSink, RunError, VerifyPolicy};
use crate::projection::{CanonicalDelta, DELTA_ENCODING_VERSION};
use degenbot_db::sync::RoundOutcome;

mod recovery;
mod runner;
#[cfg(test)]
mod tests;

pub use recovery::{BranchVerdict, ContinuousRecovery};
pub use runner::{
    ContinuousSyncError, ContinuousSyncReport, ContinuousSyncRunner, ContinuousSyncSpec,
    ObservationSource, PollPolicy,
};

/// The block cadence a continuous run captures a checkpoint at: every `blocks`
/// blocks, counted on the chain's own heights.
///
/// The cadence is a nonzero width, so a run either captures at a regular interval
/// or states a width of one and captures every block. It selects a block by
/// height alone — an empty block is a position like any other and carries a
/// checkpoint when the cadence lands on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointCadence(u64);

impl CheckpointCadence {
    /// The cadence that captures a checkpoint every `blocks` blocks.
    ///
    /// # Errors
    ///
    /// [`RunError::Provider`] with [`ProviderError::InvalidBlockRange`] for a
    /// zero width, which selects no block at all.
    #[expect(clippy::result_large_err)]
    pub const fn every(blocks: u64) -> Result<Self, RunError> {
        if blocks == 0 {
            return Err(RunError::Provider(ProviderError::InvalidBlockRange {
                from: 1,
                to: 0,
            }));
        }
        Ok(Self(blocks))
    }

    /// The width this cadence counts in blocks.
    #[must_use]
    pub const fn blocks(self) -> u64 {
        self.0
    }

    /// Whether the cadence selects the block at `number`.
    #[must_use]
    pub const fn selects(self, number: u64) -> bool {
        number.is_multiple_of(self.0)
    }
}

/// One checkpoint's identity: the exact anchor the captured row names, which is
/// the block the frame states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointIdentity {
    height: u64,
    hash: B256,
}

impl CheckpointIdentity {
    /// The identity of the checkpoint `record` carries.
    #[must_use]
    pub fn of(record: &CheckpointRecord) -> Self {
        let metadata = record.metadata();
        Self {
            height: metadata.height(),
            hash: metadata.hash(),
        }
    }

    /// The block the checkpoint captured.
    #[must_use]
    pub const fn height(self) -> u64 {
        self.height
    }

    /// The block hash the checkpoint captured.
    #[must_use]
    pub const fn hash(self) -> B256 {
        self.hash
    }
}

/// Every knob a continuous block engine is parameterized by: the widest block
/// range one log request may span, the run's verification policy, the checkpoint
/// cadence, the progress sink, the injected provider, and the clock its registry
/// writes are stated against.
pub struct ContinuousEngineSpec {
    /// The widest block range a single `eth_getLogs` request may span. Must be
    /// non-zero.
    pub max_block_range: u64,
    /// The run's pre-commit verification policy. Its completion half never fires
    /// here: an ordinary block is not a run's completion.
    pub verify: VerifyPolicy,
    /// The block cadence checkpoints are captured at.
    pub cadence: CheckpointCadence,
    /// The run's evidence policy: the hard block and byte bounds a candidate
    /// block is judged against.
    pub limits: EvidenceLimits,
    /// The per-block progress sink.
    pub progress: Arc<dyn ProgressSink>,
    /// The injected provider (ADR-068 D5), in the erased shape the console and
    /// cassette replay build.
    pub provider: Arc<dyn Provider<Ethereum>>,
    /// When the engine's acquisition happened, in Unix milliseconds.
    pub now_ms: i64,
}

/// What one candidate block did.
///
/// The three arms are the run's whole progress vocabulary. A block either commits
/// its evidence and the branch cursor that proves it, crosses the run's
/// evidence policy — too many unfinalized blocks, or too many retained bytes —
/// and records `Paused`: no error, no stop reason, and no cursor move, because
/// cap pressure is not a failure of the run but a wait on finality or a prune; or
/// it names a parent the branch does not hold and hands the run back for a fresh
/// observation and a recovery pass. A discontinuity is an outcome, not an error:
/// the block's transaction never opened, so nothing moved, and the caller proves
/// the branch again before it recovers.
#[expect(
    clippy::large_enum_variant,
    reason = "the committed arm is the run's steady path: boxing it would allocate on every \
              block to shrink a value returned once per block"
)]
#[derive(Debug)]
pub enum ContinuousBlockOutcome {
    /// The block committed: one transaction over its frame, deltas, checkpoint,
    /// both cursors, the numeric mirror, and the run status.
    Committed(ContinuousBlockReport),
    /// The candidate was refused before it started, or rolled back whole before
    /// it committed, and the run stays fenced and paused.
    Paused(EvidencePressure),
    /// The candidate's exact anchor names another parent than the branch's own
    /// block: the chain reorged between the round's branch proof and this
    /// height's anchor read. The caller takes a fresh observation and recovers
    /// under it.
    RecoveryDue(BranchDiscontinuity),
}

/// The facts one branch discontinuity states: the branch the run held and the
/// parent the candidate named instead of its block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchDiscontinuity {
    /// The height the run's branch holds.
    pub branch_height: u64,
    /// The hash the run's branch holds.
    pub branch_hash: B256,
    /// The candidate block's height.
    pub terminal: u64,
    /// The parent hash the candidate states.
    pub parent: B256,
}

impl ContinuousBlockOutcome {
    /// Whether the candidate paused on evidence-cap pressure.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        matches!(self, Self::Paused(_))
    }

    /// Whether the candidate handed the run back for recovery.
    #[must_use]
    pub const fn is_recovery_due(&self) -> bool {
        matches!(self, Self::RecoveryDue(_))
    }

    /// The committed block's report, or `None` for a paused or recovery-due
    /// candidate.
    #[must_use]
    pub fn committed(self) -> Option<ContinuousBlockReport> {
        match self {
            Self::Committed(report) => Some(report),
            Self::Paused(_) | Self::RecoveryDue(_) => None,
        }
    }

    /// The pressure a paused candidate recorded, or `None` for a commit.
    #[must_use]
    pub fn pressure(&self) -> Option<EvidencePressure> {
        match self {
            Self::Committed(_) | Self::RecoveryDue(_) => None,
            Self::Paused(pressure) => Some(*pressure),
        }
    }
}

/// What one committed block reports: its exact deltas, the branch cursor it
/// installed, the checkpoint it captured, and the progress it observed.
#[derive(Debug)]
pub struct ContinuousBlockReport {
    pub chain_id: i64,
    pub market_id: i64,
    /// The block the chunk applied: its start and its terminal alike.
    pub block: u64,
    /// The canonical deltas the block applied, in emission order.
    pub deltas: Vec<CanonicalDelta>,
    /// The branch position the block's commit installed.
    pub cursor: BranchCursor,
    /// The checkpoint the block captured, when the cadence selected it.
    pub checkpoint: Option<CheckpointIdentity>,
    /// The block's own per-chunk numbers, as reported to the sink: an empty block
    /// states zero deltas and its exact range end.
    pub progress: AaveChunkProgress,
    /// The recovery evidence the market retains after the commit pruned it.
    pub retained: RetainedEvidence,
}

impl ContinuousBlockReport {
    /// The number of canonical deltas the block applied.
    #[must_use]
    pub fn events_applied(&self) -> usize {
        self.deltas.len()
    }
}

/// One market's continuous block engine: the run's continuous writer, its fetch
/// plan, the verification policy, the checkpoint cadence, and the progress
/// sink.
///
/// The engine borrows the caller's handle for the writer's whole life and takes
/// its lock only inside each synchronous window, so no caller holds a connection,
/// a transaction, or a fence across the block's chain reads.
pub struct ContinuousBlockEngine<'a, 'db: 'a> {
    db: &'a AaveUpdaterDb<'db>,
    provider: Arc<AlloyProvider>,
    fetcher: LogFetcher,
    writer: ContinuousWriter<'db>,
    /// The loop-carried fetch plan: refreshed in place from the committed rows
    /// this block must fetch from.
    fetch: crate::aave_fetch::AaveFetchSpec,
    verify: VerifyPolicy,
    cadence: CheckpointCadence,
    progress: Arc<dyn ProgressSink>,
    chain: u64,
    chain_id: i64,
    market_id: i64,
    now_ms: i64,
    started: Instant,
}

impl<'a, 'db: 'a> ContinuousBlockEngine<'a, 'db> {
    /// The engine over an already-proven continuous writer.
    ///
    /// The writer's own market and chain are the engine's, and the fetch plan is
    /// the rows that market stores, so no identity is restated by the caller.
    ///
    /// # Errors
    ///
    /// A zero `max_block_range` ([`ProviderError::InvalidBlockRange`]), a chain
    /// identifier the market row cannot state, the endpoint's own chain binding,
    /// and the fetch plan's substrate read.
    #[expect(clippy::result_large_err)]
    pub async fn new(
        db: &'a AaveUpdaterDb<'db>,
        writer: ContinuousWriter<'db>,
        spec: ContinuousEngineSpec,
    ) -> Result<Self, RunError> {
        Self::try_new(db, writer, spec)
            .await
            .map_err(|(_writer, error)| error)
    }

    /// The recoverable constructor: the same engine, with the still-fenced
    /// writer handed back beside a refusal.
    ///
    /// A console composing a refusal owns the run's terminal outcome, and a
    /// constructor that consumed the writer would leave an active `Starting`
    /// record behind a released fence. Every refusal above therefore returns the
    /// writer unchanged, so the caller can record the stop and release the fence.
    ///
    /// # Errors
    ///
    /// As [`Self::new`], paired with the writer it left usable.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal carries the fenced writer the caller must record a stop through"
    )]
    pub async fn try_new(
        db: &'a AaveUpdaterDb<'db>,
        writer: ContinuousWriter<'db>,
        spec: ContinuousEngineSpec,
    ) -> Result<Self, (ContinuousWriter<'db>, RunError)> {
        if spec.max_block_range == 0 {
            return Err((
                writer,
                RunError::Provider(ProviderError::InvalidBlockRange { from: 1, to: 0 }),
            ));
        }
        let limits = spec.limits;
        let writer = writer.with_limits(limits);
        let market_id = writer.market_id();
        let chain = writer.cursor().chain_id();
        let Ok(chain_id) = i64::try_from(chain) else {
            return Err((
                writer,
                RunError::Db(DbError::Decode(format!(
                    "market {market_id} trades on chain {chain}, which is not a chain identifier"
                ))),
            ));
        };
        let provider = Arc::new(AlloyProvider::from_provider(Arc::clone(&spec.provider)));
        if let Err(error) = provider.bind_to_chain(chain).await {
            return Err((writer, RunError::Provider(error)));
        }
        let fetcher = LogFetcher::new(Arc::clone(&provider), spec.max_block_range);
        let fetch = match build_fetch_spec(db, market_id, chain_id) {
            Ok(spec) => spec.0,
            Err(error) => return Err((writer, error)),
        };
        Ok(Self {
            db,
            provider,
            fetcher,
            writer,
            fetch,
            verify: spec.verify,
            cadence: spec.cadence,
            progress: spec.progress,
            chain,
            chain_id,
            market_id,
            now_ms: spec.now_ms,
            started: Instant::now(),
        })
    }

    /// The exact branch position the next block extends.
    #[must_use]
    pub const fn branch(&self) -> BranchCursor {
        self.writer.branch()
    }

    /// The lifecycle the run has committed.
    #[must_use]
    pub const fn lifecycle(&self) -> Lifecycle {
        self.writer.driver().lifecycle()
    }

    /// The chain the engine's market trades on, as the report states it.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The `aave_v3_markets.id` the engine projects.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The branch cursor as a chain height, or the decode refusal a canonical
    /// round over it would state.
    ///
    /// # Errors
    ///
    /// [`RunError::Db`] when the branch height is not a chain height.
    #[expect(clippy::result_large_err)]
    pub fn cursor_height(&self) -> Result<i64, RunError> {
        let branch = self.writer.branch();
        i64::try_from(branch.height()).map_err(|_| {
            RunError::Db(DbError::Decode(format!(
                "market {} branch height {} is not a chain height",
                self.market_id,
                branch.height()
            )))
        })
    }

    /// The committed run this engine advances.
    #[must_use]
    pub const fn run(&self) -> &StartedRun {
        self.writer.run()
    }

    /// The engine's clock: the acquisition time advanced by the engine's own
    /// elapsed time, so every registry write states a monotonic wall time.
    fn now(&self) -> i64 {
        let elapsed = i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        self.now_ms.saturating_add(elapsed)
    }

    /// Apply ONE observed block: advance the lifecycle driver, resolve and apply
    /// exactly `start = end = terminal.number()`, append the frame with that
    /// block's deltas, capture a checkpoint when the cadence selects the block,
    /// and install the branch cursor — in one transaction.
    ///
    /// The block extends the branch the writer holds, so a block on any other
    /// parent is refused before a transaction opens. A refusal anywhere in the
    /// block leaves the branch cursor and every evidence row where they were, so a
    /// retry extends the same branch; the round the block already applied may have
    /// moved the run's lifecycle and observed head, and it moves nothing else.
    ///
    /// The run's evidence policy is judged twice, at the two points the facts
    /// exist. Before anything is fetched, a candidate that would leave more
    /// unfinalized blocks than [`EvidenceLimits::max_unfinalized_blocks`] admits
    /// records `Paused` and returns without a chunk read. And the commit itself
    /// rolls a candidate back whole when its projected post-reaper evidence
    /// crosses [`EvidenceLimits::max_evidence_bytes`], records the run's `Paused`
    /// status with the measurement it takes once the candidate is gone, and
    /// answers the pressure it measured. Neither is an error: the run stays
    /// fenced, its branch, cursor, and evidence are unchanged, and the caller
    /// retries the same block under a fresh observation once finality or a prune
    /// admits it.
    ///
    /// # Errors
    ///
    /// The typed round refusal, the run's own writer refusals, the chunk read
    /// phase's fetch/evidence/seed/resolve/verification refusals, the recovery
    /// evidence's disagreements, the checkpoint capture's refusal, and the apply's
    /// own [`RunError`]s. A candidate the evidence policy refuses is
    /// [`ContinuousBlockOutcome::Paused`] and a candidate whose anchor names
    /// another parent is [`ContinuousBlockOutcome::RecoveryDue`], never an error.
    #[expect(clippy::too_many_lines)]
    #[expect(clippy::result_large_err)]
    pub async fn process_block(
        &mut self,
        terminal: ChainAnchor,
        observation: Observation,
    ) -> Result<ContinuousBlockOutcome, RunError> {
        self.require_chain(terminal)?;
        let branch = self.writer.branch();
        let number = terminal.number();
        if number == branch.height().saturating_add(1) && terminal.parent_hash() != branch.hash() {
            return Ok(ContinuousBlockOutcome::RecoveryDue(BranchDiscontinuity {
                branch_height: branch.height(),
                branch_hash: branch.hash(),
                terminal: number,
                parent: terminal.parent_hash(),
            }));
        }

        let round = CanonicalRound::new(observation, self.cursor_height()?)?;
        let limits = self.writer.limits();
        if !limits.admits_block(number, round.observed_finalized()) {
            let pressure = CapPressure::unfinalized_blocks(
                number,
                round.observed_finalized(),
                limits,
                observation,
            );
            let now_ms = self.now();
            let paused = self.writer.pause(pressure, now_ms)?;
            return Ok(ContinuousBlockOutcome::Paused(paused));
        }
        let round_outcome = self
            .writer
            .advance(ObservationRound::Canonical(round), self.now())?;
        let lifecycle = self.writer.driver().lifecycle();
        if round_outcome.is_terminal() || !self.writer.driver().admits_unit() {
            return Err(RunError::Dormant { lifecycle });
        }

        let prepared = ChunkStage {
            db: self.db,
            provider: &self.provider,
            fetcher: &self.fetcher,
            spec: &mut self.fetch,
            chain_id: self.chain_id,
            market_id: self.market_id,
            start: number,
            end: number,
            terminal,
            fence_terminal: true,
            is_final: false,
            verify: self.verify,
        }
        .prepare(&mut self.writer)
        .await?;
        let PreparedChunk {
            fetch_time,
            mut resolution,
            truths,
        } = prepared;

        let deltas: Vec<CanonicalDeltaEncoding> = resolution
            .deltas
            .iter()
            .map(|delta| CanonicalDeltaEncoding::new(DELTA_ENCODING_VERSION, delta.encode()))
            .collect::<Result<_, _>>()?;
        let evidence = ContinuousChunkEvidence::new(
            branch,
            BlockFrame::new(self.market_id, terminal)?,
            deltas,
            None,
            observation,
        )?;
        let metadata = CheckpointMetadata::new(
            self.market_id,
            number,
            terminal.hash(),
            AAVE_MARKET_CHECKPOINT_VERSION,
        )?;

        let market_id = self.market_id;
        let chain_id = self.chain_id;
        let sink = Arc::clone(&self.progress);
        let cadence = self.cadence;
        let now_ms = self.now();
        let mut chunk_progress =
            AaveChunkProgress::from_chunk(chain_id, market_id, number, number, fetch_time);
        let mut verify_time = Duration::ZERO;
        let rpc_round_trips_at_open = degenbot_rpc::provider::rpc_round_trips();
        let lock_started = Instant::now();
        let outcome = self.writer.chunk(evidence)?.commit_capturing_with(
            |chunk| {
                let core = process::apply_journal_free_chunk(
                    chunk,
                    &mut resolution,
                    &truths,
                    ChunkScope {
                        market_id,
                        chain_id,
                        start: number,
                        end: number,
                    },
                    &mut verify_time,
                )?;
                let captured = if cadence.selects(number) {
                    Some(chunk.capture_checkpoint(&metadata, branch)?)
                } else {
                    None
                };
                Ok((
                    (core, captured.as_ref().map(CheckpointIdentity::of)),
                    captured,
                ))
            },
            now_ms,
        );
        let lock_held = lock_started.elapsed();

        let (committed, (core, checkpoint)) = match outcome {
            Ok(ContinuousChunkOutcome::Committed { committed, output }) => (committed, output),
            Ok(ContinuousChunkOutcome::Capped(pressure)) => {
                chunk_progress.verify_time = verify_time;
                process::report_rolled_back_chunk(
                    &mut chunk_progress,
                    lock_held,
                    rpc_round_trips_at_open,
                    sink.as_ref(),
                );
                return Ok(ContinuousBlockOutcome::Paused(pressure));
            }
            Err(error) => {
                chunk_progress.verify_time = verify_time;
                process::report_rolled_back_chunk(
                    &mut chunk_progress,
                    lock_held,
                    rpc_round_trips_at_open,
                    sink.as_ref(),
                );
                return Err(commit_error(error));
            }
        };
        process::report_committed_chunk(
            &mut chunk_progress,
            &core,
            false,
            lock_held,
            rpc_round_trips_at_open,
            sink.as_ref(),
        );
        Ok(ContinuousBlockOutcome::Committed(ContinuousBlockReport {
            chain_id,
            market_id,
            block: number,
            deltas: core.deltas,
            cursor: committed.branch(),
            checkpoint,
            progress: chunk_progress,
            retained: committed.retained(),
        }))
    }

    /// Feed ONE acquisition-classified observation round to the run's driver and
    /// persist what it decided: the round the caller's seam classified as a spent
    /// provider budget or a null finalized watermark, or the canonical round that
    /// resumes a run one of those pauses struck. The block path feeds its own
    /// canonical round per block, so this door serves the full-lifecycle runner.
    ///
    /// # Errors
    ///
    /// See [`degenbot_db::sync::ContinuousWriter::advance`].
    #[expect(clippy::result_large_err)]
    pub fn advance_round(&mut self, round: ObservationRound) -> Result<RoundOutcome, RunError> {
        let now_ms = self.now();
        Ok(self.writer.advance(round, now_ms)?)
    }

    /// Bound this run's recovery evidence by the finalized watermark a completed
    /// observation reports, with no block: the writer's one fenced transaction
    /// prunes to the recovery base, measures what survives, and writes the run's
    /// observation, watermark, evidence usage, and heartbeat together.
    ///
    /// The reap is also where a `Paused` run re-evaluates the policy that paused
    /// it. Once the prune has settled what survives, a next branch height and a
    /// retained measurement both inside [`EvidenceLimits`] advance the same
    /// canonical round the observation states — resuming `Following` or
    /// `CatchingUp` by the run's lag — so the next candidate is attempted under a
    /// run that already admits it. Any limit still refusing leaves the run
    /// `Paused` and commits nothing, and the engine itself adds nothing to the
    /// writer's prune beyond its own clock: it takes no RPC and moves neither the
    /// branch cursor nor the observed block span. A run whose lifecycle is
    /// `Starting` or `Stopping` admits no reap at all: the block commit is what
    /// establishes the lifecycle the reaper needs.
    ///
    /// # Errors
    ///
    /// See [`ContinuousWriter::reap_idle`], and the round and writer refusals of
    /// the resume it decides.
    #[expect(clippy::result_large_err)]
    pub fn reap_idle(&mut self, observation: Observation) -> Result<IdleReapReport, RunError> {
        let now_ms = self.now();
        let report = self.writer.reap_idle(observation, now_ms)?;
        self.resume_admitted_candidate(observation, report.retained())?;
        Ok(report)
    }

    /// Resume a paused run whose evidence policy now admits its next candidate:
    /// the canonical round this observation states, over the branch the run
    /// already holds, and nothing else.
    ///
    /// The candidate's facts are the two the policy judges: the next branch
    /// height against the observed finalized watermark, and the evidence the reap
    /// left retained against the byte bound. Both must admit; a run the reap did
    /// not leave `Paused`, or one an observation cannot place, stays as it is.
    #[expect(clippy::result_large_err)]
    fn resume_admitted_candidate(
        &mut self,
        observation: Observation,
        retained: RetainedEvidence,
    ) -> Result<(), RunError> {
        if self.writer.driver().lifecycle() != Lifecycle::Paused {
            return Ok(());
        }
        let Some(finalized) = observation.finalized() else {
            return Ok(());
        };
        let limits = self.writer.limits();
        let candidate = self.writer.branch().height().saturating_add(1);
        if !limits.admits_block(candidate, finalized)
            || !limits.admits_evidence_bytes(retained.bytes())
        {
            return Ok(());
        }
        let round = CanonicalRound::new(observation, self.cursor_height()?)?;
        let now_ms = self.now();
        self.writer
            .advance(ObservationRound::Canonical(round), now_ms)?;
        Ok(())
    }

    /// End this run at its block boundary: request the stop, record the terminal
    /// outcome, and release the fence by consuming the engine.
    ///
    /// # Errors
    ///
    /// The lifecycle machine's refusal of the stop edge, and the writer's fence,
    /// supersession, registry, and database refusals.
    #[expect(clippy::result_large_err)]
    pub fn finish(
        self,
        reason: StopReason,
        last_error: Option<String>,
        now_ms: i64,
    ) -> Result<degenbot_db::sync::StopOutcome, RunError> {
        self.terminate(reason, last_error, now_ms)
            .into_stop()
            .map_err(RunError::from)
    }

    /// End the run: one terminal record and the fence release, exactly once,
    /// through the writer's one termination door. A run whose record already
    /// states its end writes nothing and says so.
    #[must_use]
    pub fn terminate(
        self,
        reason: StopReason,
        last_error: Option<String>,
        now_ms: i64,
    ) -> degenbot_db::sync::ClosedOutcome {
        degenbot_db::sync::terminate(self.writer, reason, last_error, now_ms)
    }

    /// Refuse an anchor from another chain: an anchor is chain-local evidence.
    #[expect(clippy::result_large_err)]
    fn require_chain(&self, anchor: ChainAnchor) -> Result<(), RunError> {
        if anchor.chain_id() == self.chain {
            return Ok(());
        }
        Err(RunError::TerminalAnchor(
            ChainEvidenceError::CrossChainTerminal {
                number: anchor.number(),
                expected: self.chain,
                served: anchor.chain_id(),
            },
        ))
    }
}

/// Every knob one journal-free catch-up run is parameterized by: how to chunk the
/// approach to the baseline, the verification policy, the cooperative cancel
/// flag, the progress sink, the injected provider, and the clock.
pub struct CatchUpSpec {
    /// The chunk width in blocks. Must be non-zero.
    pub chunk_size: u64,
    /// The widest block range a single `eth_getLogs` request may span. Must be
    /// non-zero.
    pub max_block_range: u64,
    /// Stop after committing this many chunks; `None` runs through the baseline.
    pub max_chunks: Option<usize>,
    /// The run's pre-commit verification policy.
    pub verify: VerifyPolicy,
    /// The cooperative cancel flag, checked at each chunk boundary.
    pub cancel: Arc<AtomicBool>,
    /// The per-chunk progress sink.
    pub progress: Arc<dyn ProgressSink>,
    /// The injected provider (ADR-068 D5).
    pub provider: Arc<dyn Provider<Ethereum>>,
    /// When the run's acquisition happened, in Unix milliseconds.
    pub now_ms: i64,
    /// The stop the run's policy named, when it named one: the catch-up's target
    /// is the lower of this and the observed finalized watermark.
    pub stop: Option<ResolvedStop>,
}

/// What one catch-up run committed on its way to the baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatchUpReport {
    pub chain_id: i64,
    pub market_id: i64,
    /// The first block the catch-up processed.
    pub from_block: u64,
    /// The finalized block the baseline sits at.
    pub to_block: u64,
    /// The chunks this catch-up committed.
    pub chunks_committed: usize,
    /// The canonical deltas those chunks applied.
    pub total_events_applied: usize,
}

/// One completed catch-up: the continuous writer its baseline minted, and the
/// progress the forward chunks made.
#[derive(Debug)]
pub struct CatchUpBaseline<'db> {
    pub writer: ContinuousWriter<'db>,
    pub report: CatchUpReport,
}

/// What one catch-up run left behind: a baseline to follow from, or a run whose
/// own policy stop ended it below the watermark.
#[derive(Debug)]
pub enum CatchUpDone<'db> {
    /// The catch-up reached the finalized anchor and minted the writer the follow
    /// phase continues from.
    Baselined(CatchUpBaseline<'db>),
    /// The run's policy named a stop below the watermark, so the catch-up ended
    /// there and no follow phase follows it.
    Completed {
        writer: CatchUpWriter<'db>,
        report: CatchUpReport,
    },
}

impl<'db> CatchUpDone<'db> {
    /// The baseline this catch-up minted, or [`None`] when the run's policy stop
    /// ended it below the watermark and no follow phase follows.
    #[must_use]
    pub fn baseline(self) -> Option<CatchUpBaseline<'db>> {
        match self {
            Self::Baselined(baseline) => Some(baseline),
            Self::Completed { .. } => None,
        }
    }
}

/// A catch-up that did not reach its baseline: the refusal, and the catch-up
/// writer that still holds the run's fence for a corrected retry or a recorded
/// terminal outcome.
#[derive(Debug)]
pub struct CatchUpRefusal<'db> {
    writer: Box<CatchUpWriter<'db>>,
    error: RunError,
}

impl<'db> CatchUpRefusal<'db> {
    fn new(writer: CatchUpWriter<'db>, error: RunError) -> Self {
        Self {
            writer: Box::new(writer),
            error,
        }
    }

    /// Why the catch-up could not reach its baseline.
    #[must_use]
    pub const fn error(&self) -> &RunError {
        &self.error
    }

    /// The writer that still holds the run's fence, and the refusal.
    #[must_use]
    pub fn into_parts(self) -> (CatchUpWriter<'db>, RunError) {
        (*self.writer, self.error)
    }
}

/// Drive an already classified catch-up writer to its finalized baseline over the
/// shared forward chunk loop, then commit the baseline and hand back the
/// continuous writer it mints. The sync entry point: ONE `block_on` of the
/// process-wide shared runtime.
///
/// # Errors
///
/// See [`run_aave_catch_up_async`].
#[expect(clippy::result_large_err)]
pub fn run_aave_catch_up<'db>(
    db: &'db AaveUpdaterDb<'db>,
    writer: CatchUpWriter<'db>,
    spec: CatchUpSpec,
) -> Result<CatchUpDone<'db>, CatchUpRefusal<'db>> {
    if spec.chunk_size == 0 || spec.max_block_range == 0 {
        return Err(CatchUpRefusal::new(
            writer,
            RunError::Provider(ProviderError::InvalidBlockRange { from: 1, to: 0 }),
        ));
    }
    get_runtime().block_on(run_aave_catch_up_async(db, writer, spec))
}

/// The async body of [`run_aave_catch_up`], for a caller that already drives a
/// runtime: the continuous runner's journal-free catch-up handoff runs inside its
/// own `block_on` and takes no nested one.
///
/// # Errors
///
/// Every forward chunk refusal the shared loop reports, a cancelled run, and the
/// baseline commit's own refusal, each handed back with the writer that still
/// holds the run's fence.
#[expect(clippy::result_large_err)]
pub async fn run_aave_catch_up_async<'db>(
    db: &'db AaveUpdaterDb<'db>,
    writer: CatchUpWriter<'db>,
    spec: CatchUpSpec,
) -> Result<CatchUpDone<'db>, CatchUpRefusal<'db>> {
    if spec.chunk_size == 0 || spec.max_block_range == 0 {
        return Err(CatchUpRefusal::new(
            writer,
            RunError::Provider(ProviderError::InvalidBlockRange { from: 1, to: 0 }),
        ));
    }
    run_aave_catch_up_driver(db, writer, spec).await
}

/// The shared body of [`run_aave_catch_up`] and [`run_aave_catch_up_async`].
///
/// # Errors
///
/// Every forward chunk refusal the shared loop reports, a cancelled run, and the
/// baseline commit's own refusal, each handed back with the writer that still
/// holds the run's fence.
#[expect(clippy::result_large_err)]
async fn run_aave_catch_up_driver<'db>(
    db: &'db AaveUpdaterDb<'db>,
    mut writer: CatchUpWriter<'db>,
    spec: CatchUpSpec,
) -> Result<CatchUpDone<'db>, CatchUpRefusal<'db>> {
    let CatchUpSpec {
        chunk_size,
        max_block_range,
        max_chunks,
        verify,
        cancel,
        progress,
        provider,
        now_ms,
        stop,
    } = spec;
    let market_id = writer.market_id();
    let chain = writer.cursor().chain_id();
    let Ok(chain_id) = i64::try_from(chain) else {
        return Err(CatchUpRefusal::new(
            writer,
            RunError::Db(DbError::Decode(format!(
                "market {market_id} trades on chain {chain}, which is not a chain identifier"
            ))),
        ));
    };
    let target = writer.target();
    // The policy names where the run stops and the watermark bounds how far it may
    // reach; the catch-up's target answers only the first question, capped by the
    // second (ADR-111 D1/D2).
    let journal_free = ForwardTarget::journal_free(JournalFreeTarget::resolve(
        stop.map_or_else(|| target.number(), ResolvedStop::block),
        FinalizedWatermark::observed(target.number()),
    ));
    let start = writer
        .cursor()
        .height()
        .map_or_else(deployment_start, |height| height.saturating_add(1));
    let alloy_provider = Arc::new(AlloyProvider::from_provider(Arc::clone(&provider)));
    let fetcher = LogFetcher::new(Arc::clone(&alloy_provider), max_block_range);
    let forward = ForwardLoop {
        db,
        provider: &alloy_provider,
        fetcher: &fetcher,
        chain,
        chain_id,
        market_id,
        chunk_size,
        max_chunks,
        verify,
        cancel: &cancel,
        progress: &progress,
        now_ms,
        started: Instant::now(),
    };
    if let Err(error) = alloy_provider.bind_to_chain(chain).await {
        return Err(CatchUpRefusal::new(writer, RunError::Provider(error)));
    }
    let progress = if start <= target.number() {
        match forward
            .drive_chunks(&mut writer, start, start, journal_free)
            .await
        {
            Ok(progress) => progress,
            Err(error) => return Err(CatchUpRefusal::new(writer, error)),
        }
    } else {
        ForwardProgress {
            chunks_committed: 0,
            total_events_applied: 0,
            terminal: None,
            to_block: target.number(),
            outcome: StopReason::TargetComplete,
        }
    };
    if progress.outcome == StopReason::Cancelled {
        return Err(CatchUpRefusal::new(writer, RunError::Cancelled));
    }
    if progress.outcome != StopReason::TargetComplete {
        return Err(CatchUpRefusal::new(
            writer,
            RunError::CapReached(progress.to_block),
        ));
    }
    let report = CatchUpReport {
        chain_id,
        market_id,
        from_block: start,
        to_block: journal_free.stop(),
        chunks_committed: progress.chunks_committed,
        total_events_applied: progress.total_events_applied,
    };
    if journal_free.stop() < target.number() {
        return Ok(CatchUpDone::Completed { writer, report });
    }
    let baseline_ms = forward.now_ms();
    match writer.finish_baseline(baseline_ms) {
        Ok(writer) => Ok(CatchUpDone::Baselined(CatchUpBaseline { writer, report })),
        Err(refusal) => {
            let (writer, error) = refusal.into_parts();
            Err(CatchUpRefusal::new(writer, RunError::Baseline(error)))
        }
    }
}
