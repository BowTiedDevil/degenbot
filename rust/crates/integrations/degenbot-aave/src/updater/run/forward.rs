//! The acquired forward chunk loop: one market's cursor walked forward one chunk
//! at a time through the writer's own atomic chunk capability.
//!
//! Two drivers reach it. The forward-only backfill drives it to its resolved
//! target through a [`BackfillWriter`]; the continuous run's journal-free
//! catch-up drives the same loop to its finalized baseline through a
//! [`CatchUpWriter`]. Both writers are one capability over one cursor, so the
//! chunk's exact first-block and terminal anchors, the shared read phase, the one
//! transaction, and the per-chunk progress report are written once here — and
//! nothing in this loop can write continuous evidence.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::network::Ethereum;
use alloy::providers::Provider;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_db::sync::{
    BackfillChunkTx, BackfillWriter, CatchUpWriter, ChunkCommitError, ChunkEvidence, MarketCursor,
    StopReason, SyncError,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::block_target::{observe_target_ceiling, ResolvedTarget, TargetObservations};
use degenbot_rpc::chain_evidence::{resolve_anchor_at, ChainEvidenceError};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use super::activate::ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK;
use super::fetch::{bootstrap_pool_contracts, build_fetch_spec};
use super::process::{self, ChunkPreparation, ChunkScope, ChunkStage, PreparedChunk};
use super::stopping::{journal_free_chunk, JournalFreeChunk, JournalFreeTarget};
use super::{AaveChunkProgress, ProgressSink, RunError, VerifyPolicy};
use crate::aave_fetch::AaveFetchSpec;

/// The capability the loop commits through: a writer whose chunk is the
/// forward-only atomic chunk, and whose preparation window the chunk's read phase
/// takes.
///
/// The forward-only backfill and the continuous run's catch-up are the only two
/// implementations. Both advance the same forward numeric cursor and neither
/// writes a frame, a delta, a checkpoint, or a branch row, which is why one loop
/// serves them.
pub(super) trait ForwardChunkWriter<'db>: ChunkPreparation {
    fn chunk(&mut self, evidence: ChunkEvidence) -> Result<BackfillChunkTx<'_, 'db>, SyncError>;
}

impl<'db> ForwardChunkWriter<'db> for BackfillWriter<'db> {
    fn chunk(&mut self, evidence: ChunkEvidence) -> Result<BackfillChunkTx<'_, 'db>, SyncError> {
        BackfillWriter::chunk(self, evidence)
    }
}

impl<'db> ForwardChunkWriter<'db> for CatchUpWriter<'db> {
    fn chunk(&mut self, evidence: ChunkEvidence) -> Result<BackfillChunkTx<'_, 'db>, SyncError> {
        CatchUpWriter::chunk(self, evidence)
    }
}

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
/// come from.
///
/// Two arms, and only one of them is the unified engine's: the retiring
/// forward-only arm names its resolved target alone (ADR-111 D1), while the
/// journal-free phase names a [`JournalFreeTarget`], whose candidate selection can
/// never exceed the observed finalized watermark (D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForwardTarget {
    /// The retiring forward-only arm's selection: the chunk width capped at the
    /// resolved target. It retires with the arm at the cutover card.
    Resolved(u64),
    /// The unified engine's journal-free selection, bounded by the watermark.
    JournalFree(JournalFreeTarget),
}

impl ForwardTarget {
    /// The retiring arm's target: the chunk width capped at `stop` and nothing
    /// else.
    pub(super) const fn target(stop: u64) -> Self {
        Self::Resolved(stop)
    }

    /// The journal-free phase's target, whose stop the type already capped at the
    /// observed watermark.
    pub(super) const fn journal_free(target: JournalFreeTarget) -> Self {
        Self::JournalFree(target)
    }

    /// The last block this loop may commit.
    pub(super) const fn stop(self) -> u64 {
        match self {
            Self::Resolved(stop) => stop,
            Self::JournalFree(target) => target.stop(),
        }
    }

    /// The next chunk this loop may commit at `start`, or [`None`] when the run has
    /// nothing left it may advance.
    fn next_chunk(self, start: u64, width: u64) -> Option<JournalFreeChunk> {
        match self {
            Self::Resolved(stop) => {
                if start > stop {
                    return None;
                }
                let last = start.saturating_add(width.saturating_sub(1));
                let end = if last < stop { last } else { stop };
                JournalFreeChunk::spanning(start, end)
            }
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
    pub(super) target_provider: &'a Arc<dyn Provider<Ethereum>>,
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
    /// The run's clock: the acquisition time advanced by the run's own elapsed
    /// time, so every registry write states a monotonic wall time.
    pub(super) fn now_ms(&self) -> i64 {
        let elapsed = i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        self.now_ms.saturating_add(elapsed)
    }

    /// Origin-first startup (ADR-111 D2/D4/D7): the stored completeness claim
    /// selects the mode, and a `Forward` claim proves its anchor is still
    /// canonical — both BEFORE any target or ceiling comparison.
    ///
    /// The returned pair is the first block this run may process, and the stored
    /// numeric cursor when the claim carries one.
    ///
    /// # Errors
    ///
    /// The stored-state refusals ([`RunError::ResetRequired`],
    /// [`RunError::ModeMismatch`]), a claim stating another chain, and the exact
    /// read that proves a `Forward` anchor canonical.
    pub(super) async fn startup(
        &self,
        cursor: &MarketCursor,
    ) -> Result<(u64, Option<u64>), RunError> {
        if cursor.chain_id() != self.chain {
            return Err(RunError::Db(degenbot_db::DbError::Decode(format!(
                "market {} stores chain {} but the run is chain {}",
                self.market_id,
                cursor.chain_id(),
                self.chain
            ))));
        }
        match cursor.origin() {
            degenbot_db::sync::CursorOrigin::Unknown => Err(RunError::ResetRequired),
            degenbot_db::sync::CursorOrigin::Continuous => Err(RunError::ModeMismatch),
            degenbot_db::sync::CursorOrigin::ColdBoot => Ok((deployment_start(), None)),
            degenbot_db::sync::CursorOrigin::Forward => {
                let height = cursor.height().ok_or(RunError::ResetRequired)?;
                let hash = cursor.hash().ok_or(RunError::ResetRequired)?;
                let anchor = resolve_anchor_at(self.provider, height).await?;
                if anchor.hash() != hash {
                    return Err(RunError::ResetRequired);
                }
                Ok((height.saturating_add(1), Some(height)))
            }
        }
    }

    /// The concrete block a run must reach, plus the authoritative observation it
    /// is judged against.
    ///
    /// The fresh latest/finalized observation wins any disagreement with an
    /// advisory preview taken before acquisition (ADR-111 D2). A default request
    /// IS the ceiling, so it is recomputed from the fresh pair; every other form
    /// keeps its previewed block and is validated against the fresh ceiling by
    /// the caller.
    ///
    /// # Errors
    ///
    /// The fresh observation's typed refusal.
    pub(super) async fn concrete_target(
        &self,
        target: degenbot_rpc::block_target::BlockTargetRequest,
        preview: ResolvedTarget,
    ) -> Result<(u64, TargetObservations), RunError> {
        let observations = observe_target_ceiling(self.target_provider).await?;
        let target = match target {
            degenbot_rpc::block_target::BlockTargetRequest::Default => observations.ceiling(),
            degenbot_rpc::block_target::BlockTargetRequest::Explicit(_) => preview.block,
        };
        Ok((target, observations))
    }

    /// Whether the run's cooperative cancel flag is set.
    pub(super) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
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
    pub(super) async fn drive_chunks<'db, W: ForwardChunkWriter<'db>>(
        &self,
        writer: &mut W,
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
            self.provider,
            self.fetcher,
            start,
        )
        .await?;
        let stop = target.stop();
        let mut spec = build_fetch_spec(self.db, self.market_id, self.chain_id)?.0;
        let mut endpoints_dirty = false;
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
                progress.outcome = StopReason::AdministrativeStop;
                return Ok(progress);
            }
            let outcome = self
                .drive_chunk(
                    writer,
                    &mut spec,
                    endpoints_dirty,
                    chunk,
                    stop,
                    progress.chunks_committed,
                )
                .await?;
            progress.chunks_committed += 1;
            progress.total_events_applied += outcome.events_applied;
            progress.terminal = Some(outcome.terminal);
            endpoints_dirty = outcome.endpoints_dirty;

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
    async fn drive_chunk<'db, W: ForwardChunkWriter<'db>>(
        &self,
        writer: &mut W,
        spec: &mut AaveFetchSpec,
        endpoints_dirty: bool,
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
            .stage(
                spec,
                endpoints_dirty,
                working_start,
                chunk_end,
                terminal,
                is_final,
            )
            .prepare(writer)
            .await?;
        let PreparedChunk {
            fetch_time,
            mut resolution,
            truths,
            endpoints_dirty: observed_replacements,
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
            endpoints_dirty: observed_replacements,
        })
    }

    /// The shared read phase's parameterization for one chunk of this run: the
    /// run's own market, provider, and policies, plus the chunk's geometry.
    fn stage<'a>(
        &'a self,
        spec: &'a mut AaveFetchSpec,
        endpoints_dirty: bool,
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
            endpoints_dirty,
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
    pub(super) async fn anchor_at(&self, number: u64) -> Result<ChainAnchor, RunError> {
        Ok(resolve_anchor_at(self.provider, number).await?)
    }

    /// Refuse an anchor from another chain: an anchor is chain-local evidence.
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
    endpoints_dirty: bool,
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
