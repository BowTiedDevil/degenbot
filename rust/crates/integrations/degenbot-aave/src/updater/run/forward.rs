//! The acquired forward chunk loop: one market's cursor walked forward one chunk
//! at a time through the writer's own atomic chunk capability.
//!
//! The continuous run's journal-free catch-up drives it to its finalized baseline
//! through a [`CatchUpWriter`]: the chunk's exact first-block and terminal
//! anchors, the shared read phase, the one transaction, and the per-chunk progress
//! report are written once here, and nothing in this loop can write continuous
//! evidence.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use degenbot_core::canonical_head::ChainAnchor;
use degenbot_db::sync::{CatchUpWriter, ChunkCommitError, ChunkEvidence, StopReason};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::chain_evidence::{resolve_anchor_at_for_chain, ChainEvidenceError};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use super::activate::ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK;
use super::fetch::{bootstrap_pool_contracts, build_fetch_spec};
use super::process::{self, ChunkScope, ChunkStage, PreparedChunk};
use super::stopping::{journal_free_chunk, JournalFreeChunk, JournalFreeTarget};
use super::{AaveChunkProgress, ProgressSink, RunError, VerifyPolicy};
use crate::aave_fetch::AaveFetchSpec;

/// One acquired run's forward progress: the chunks it committed, the canonical
/// deltas they applied, the anchor its last commit names, and the disposition it
/// reached.
pub(super) struct ForwardProgress {
    /// The chunks this run committed.
    pub(super) chunks_committed: usize,
    /// The canonical deltas those chunks applied.
    pub(super) total_events_applied: usize,
    /// The exact anchor of the last committed chunk's range end.
    pub(super) terminal: Option<ChainAnchor>,
    /// The last block this run processed.
    pub(super) to_block: u64,
    /// The disposition the loop reached.
    pub(super) outcome: StopReason,
}

/// The stop one forward chunk loop walks to, and the selection its candidates
/// come from: the unified engine's journal-free selection, bounded by the
/// observed finalized watermark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForwardTarget {
    /// The unified engine's journal-free selection, bounded by the watermark.
    JournalFree(JournalFreeTarget),
}

impl ForwardTarget {
    /// The journal-free phase's target, whose stop the type already capped at the
    /// observed watermark.
    pub(super) const fn journal_free(target: JournalFreeTarget) -> Self {
        Self::JournalFree(target)
    }

    /// The last block this loop may commit.
    pub(super) const fn stop(self) -> u64 {
        match self {
            Self::JournalFree(target) => target.stop(),
        }
    }

    /// The next chunk this loop may commit at `start`, or [`None`] when the run has
    /// nothing left it may advance.
    fn next_chunk(self, start: u64, width: u64) -> Option<JournalFreeChunk> {
        match self {
            Self::JournalFree(target) => journal_free_chunk(start, width, target),
        }
    }
}

/// The acquired loop: the run's provider, fetcher, policies, and clock, over the
/// market its writer owns.
///
/// Everything here is a fact the acquisition already proved — the chain the
/// market trades on, the market's own id, the writer's fence — so the loop never
/// re-reads a market identity and never opens a second scope.
pub(super) struct ForwardLoop<'a> {
    pub(super) db: &'a AaveUpdaterDb<'a>,
    /// The provider the target API resolves over: the ERASED provider the console
    /// and cassette replay build.
    pub(super) provider: &'a Arc<AlloyProvider>,
    pub(super) fetcher: &'a LogFetcher,
    pub(super) chain: u64,
    pub(super) chain_id: i64,
    pub(super) market_id: i64,
    pub(super) chunk_size: u64,
    pub(super) max_chunks: Option<usize>,
    pub(super) verify: VerifyPolicy,
    pub(super) cancel: &'a AtomicBool,
    pub(super) progress: &'a Arc<dyn ProgressSink>,
    pub(super) now_ms: i64,
    pub(super) started: Instant,
}

impl ForwardLoop<'_> {
    /// Whether the run's cooperative cancel flag is set.
    pub(super) fn cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The run's clock: the acquisition time advanced by the run's own elapsed
    /// time, so every registry write states a monotonic wall time.
    pub(super) fn now_ms(&self) -> i64 {
        let elapsed = i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        self.now_ms.saturating_add(elapsed)
    }

    /// Commit every chunk from `start` through `target`.
    ///
    /// The candidate comes from [`ForwardTarget::next_chunk`], so a journal-free
    /// run cannot name a chunk above its observed finalized watermark: the
    /// selection is where THE RULE is enforced (ADR-111 D2).
    ///
    /// # Errors
    ///
    /// Every stage refusal the chunk's read phase and commit report.
    #[expect(clippy::result_large_err)]
    pub(super) async fn drive_chunks(
        &self,
        writer: &mut CatchUpWriter<'_>,
        from_block: u64,
        start: u64,
        target: ForwardTarget,
    ) -> Result<ForwardProgress, RunError> {
        // Substrate completeness belongs to the market, not to the cursor mode:
        // a freshly activated market carries only POOL_ADDRESS_PROVIDER, and the
        // fetch spec cannot be built until the ProxyCreated bootstrap seeds POOL
        // and POOL_CONFIGURATOR. Idempotent, and a no-op on a warm boot.
        bootstrap_pool_contracts(
            self.db,
            writer,
            self.market_id,
            self.chain,
            self.provider,
            self.fetcher,
            start,
        )
        .await?;
        let stop = target.stop();
        let mut spec = build_fetch_spec(self.db, self.market_id, self.chain_id)?.0;
        let mut progress = ForwardProgress {
            chunks_committed: 0,
            total_events_applied: 0,
            terminal: None,
            to_block: stop,
            outcome: StopReason::TargetComplete,
        };
        let mut working_start = start;
        let mut last_progress_log = Instant::now();

        while let Some(chunk) = target.next_chunk(working_start, self.chunk_size) {
            if self.cancelled() {
                progress.outcome = StopReason::Cancelled;
                return Ok(progress);
            }
            let outcome = self
                .drive_chunk(writer, &mut spec, chunk, stop, progress.chunks_committed)
                .await?;
            progress.chunks_committed += 1;
            progress.total_events_applied += outcome.events_applied;
            progress.terminal = Some(outcome.terminal);

            if last_progress_log.elapsed() >= super::PROGRESS_LOG_INTERVAL || outcome.end >= stop {
                degenbot_core::op_info!(
                    domain = aave,
                    chain_id = self.chain_id,
                    market_id = self.market_id,
                    chunk_start = working_start,
                    chunk_end = outcome.end,
                    chunks_committed = progress.chunks_committed,
                    events_applied = outcome.events_applied,
                    progress_pct = super::progress_percent(from_block, outcome.end, stop),
                    "aave backfill: chunk committed"
                );
                last_progress_log = Instant::now();
            }

            working_start = outcome.end.saturating_add(1);
            if let Some(limit) = self.max_chunks {
                if progress.chunks_committed >= limit {
                    progress.to_block = outcome.end;
                    if outcome.end < stop {
                        // A cap that lands short of the request stops the run
                        // administratively; only the exact landing completes.
                        progress.outcome = StopReason::AdministrativeStop;
                    }
                    break;
                }
            }
        }
        Ok(progress)
    }

    /// Commit ONE chunk: its exact first-block and terminal anchors, its shared
    /// read phase, and its single transaction through the writer's capability.
    #[expect(clippy::result_large_err)]
    async fn drive_chunk(
        &self,
        writer: &mut CatchUpWriter<'_>,
        spec: &mut AaveFetchSpec,
        chunk: JournalFreeChunk,
        target: u64,
        committed: usize,
    ) -> Result<ChunkOutcome, RunError> {
        let working_start = chunk.start();
        let chunk_end = chunk.end();
        // The chunk's exact first block and terminal block: the terminal anchor
        // is the range end the commit advances to, and the first block's parent is
        // what proves the previous commit was not replaced.
        let first = self.anchor_at(working_start).await?;
        let terminal = if chunk_end == working_start {
            first
        } else {
            self.anchor_at(chunk_end).await?
        };
        self.require_chain(first)?;
        self.require_chain(terminal)?;

        let max_chunks_hit = self.max_chunks.is_some_and(|limit| committed + 1 >= limit);
        let is_final = crate::verify::is_final_chunk(chunk_end, target, max_chunks_hit);
        let prepared = self
            .stage(spec, working_start, chunk_end, terminal, is_final)
            .prepare(writer)
            .await?;
        let PreparedChunk {
            fetch_time,
            mut resolution,
            truths,
        } = prepared;

        let mut chunk_progress = AaveChunkProgress::from_chunk(
            self.chain_id,
            self.market_id,
            working_start,
            chunk_end,
            fetch_time,
        );
        let mut verify_time = Duration::ZERO;
        let rpc_round_trips_at_open = degenbot_rpc::provider::rpc_round_trips();
        // The window the capability owns: `commit_with` takes the handle's lock,
        // opens the chunk's transaction, and releases both before it returns.
        let lock_started = Instant::now();
        let outcome = writer
            .chunk(ChunkEvidence::new(first, terminal))?
            .commit_with(
                |transaction| {
                    process::apply_journal_free_chunk(
                        transaction,
                        &mut resolution,
                        &truths,
                        ChunkScope {
                            market_id: self.market_id,
                            chain_id: self.chain_id,
                            start: working_start,
                            end: chunk_end,
                        },
                        &mut verify_time,
                    )
                },
                self.now_ms(),
            );
        let lock_held = lock_started.elapsed();

        let core = match outcome {
            Ok(committed) => committed.into_output(),
            Err(error) => {
                // The refused comparison's wall time survives the rollback: the
                // chunk reports the verification work it actually did.
                chunk_progress.verify_time = verify_time;
                process::report_rolled_back_chunk(
                    &mut chunk_progress,
                    lock_held,
                    rpc_round_trips_at_open,
                    self.progress.as_ref(),
                );
                return Err(commit_error(error));
            }
        };
        process::report_committed_chunk(
            &mut chunk_progress,
            &core,
            is_final,
            lock_held,
            rpc_round_trips_at_open,
            self.progress.as_ref(),
        );
        Ok(ChunkOutcome {
            end: chunk_end,
            terminal,
            events_applied: core.events_applied,
        })
    }

    /// The shared read phase's parameterization for one chunk of this run: the
    /// run's own market, provider, and policies, plus the chunk's geometry.
    fn stage<'a>(
        &'a self,
        spec: &'a mut AaveFetchSpec,
        start: u64,
        end: u64,
        terminal: ChainAnchor,
        is_final: bool,
    ) -> ChunkStage<'a> {
        ChunkStage {
            db: self.db,
            provider: self.provider,
            fetcher: self.fetcher,
            spec,
            chain_id: self.chain_id,
            market_id: self.market_id,
            start,
            end,
            terminal,
            fence_terminal: true,
            is_final,
            verify: self.verify,
        }
    }

    /// Resolve one height to its exact anchor, under the run's own taxonomy.
    #[expect(clippy::result_large_err)]
    pub(super) async fn anchor_at(&self, number: u64) -> Result<ChainAnchor, RunError> {
        Ok(resolve_anchor_at_for_chain(self.provider, self.chain, number).await?)
    }

    /// Refuse an anchor from another chain: an anchor is chain-local evidence.
    #[expect(clippy::result_large_err)]
    pub(super) fn require_chain(&self, anchor: ChainAnchor) -> Result<(), RunError> {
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

/// What one committed chunk reports back to the loop.
struct ChunkOutcome {
    end: u64,
    /// The exact anchor of the committed range end, which the committed cursor
    /// triple names.
    terminal: ChainAnchor,
    events_applied: usize,
}

/// The first block a cold-boot run processes: the deployment block itself, one
/// past the parent block the activation seed names. A cold-boot row claims no
/// completeness, so its start is the deployment's own block and never a stored
/// number.
pub(super) fn deployment_start() -> u64 {
    u64::try_from(ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK)
        .unwrap_or(u64::MAX)
        .saturating_add(1)
}

/// The error a failed chunk commit becomes: the protocol's own refusal keeps its
/// concrete type, and the capability's refusal stays the coordination error it
/// is (ADR-112 D5).
pub(super) fn commit_error(error: ChunkCommitError<RunError>) -> RunError {
    match error {
        ChunkCommitError::Sync(error) => RunError::Sync(error),
        ChunkCommitError::Apply(error) => error,
    }
}
