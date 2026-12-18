//! The driver's per-transaction log grouping and chunk write stages.
//! `persist_chunk` applies resolved deltas before verification, and the chunk's
//! commit closure cleans the verified zero-balance rows. Resolution lives in
//! `run::resolver`, outside the transaction.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use alloy::primitives::{Address, B256};
use alloy::rpc::types::Log;
use degenbot_core::canonical_head::{ChainAnchor, TxRef};
use degenbot_core::updater_telemetry::{UpdaterKind, UpdaterStage};
use degenbot_db::sync::{
    AaveChunkApply, AavePreparationTx, CatchUpWriter, ChunkPreparationError, ContinuousWriter,
};
use degenbot_db::{AaveUpdaterDb, DbError};
use degenbot_rpc::chain_evidence::BlockReads;
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use super::evidence::CandidateTransaction;
use super::resolver::{ChunkResolution, ChunkResolver};
use super::substrate::ChunkSubstrate;
use super::{AaveChunkProgress, ProgressSink, RunError, VerifyPolicy};
use crate::updater::aave_fetch::{
    fetch_aave_chunk_logs, fetch_scaled_token_logs, fetch_stk_aave_logs, merge_chunk_log_extension,
    ChunkLogFacts, LogIdentityRefusal,
};

/// One transaction's grouped logs, carrying the exact coordinates the group
/// occupies: its block (height AND hash) and its transaction index.
///
/// The coordinates are the GROUP's identity, not its first log's: a group is one
/// transaction of one block, and a transaction reference is built from these facts
/// plus the anchor the caller is filling (ADR-105 D1, D2). Groups are emitted in
/// first-seen order, which the fetcher's `(block_number, log_index)` sort makes
/// chronological.
#[derive(Debug)]
pub(super) struct TxGroup<'a> {
    pub(super) tx_hash: [u8; 32],
    pub(super) block_number: u64,
    block_hash: B256,
    transaction_index: u64,
    pub(super) logs: Vec<&'a Log>,
}

impl TxGroup<'_> {
    /// The group's exact transaction position in `anchor`'s block.
    ///
    /// # Errors
    ///
    /// [`LogIdentityRefusal::AnchorMismatch`] when the group's block is not the
    /// anchor's — a same-height branch, or a group lifted from another block.
    pub(super) fn tx_ref(&self, anchor: ChainAnchor) -> Result<TxRef, LogIdentityRefusal> {
        if anchor.number() != self.block_number || anchor.hash() != self.block_hash {
            return Err(LogIdentityRefusal::AnchorMismatch {
                block_number: self.block_number,
                block_hash: self.block_hash,
                anchor_number: anchor.number(),
                anchor_hash: anchor.hash(),
            });
        }
        TxRef::new(anchor, B256::from(self.tx_hash), self.transaction_index).map_err(|_| {
            LogIdentityRefusal::MissingTransactionHash {
                block_number: self.block_number,
            }
        })
    }
}

/// Group a chunk's logs by `transactionHash`, preserving the
/// `(block_number, log_index)` sort: the events are pre-sorted, then bucketed by
/// `tx_hash`; the groups are emitted in first-seen order (chronological, which the
/// fetcher's sort guarantees).
///
/// Every log must carry its exact position: a log with no transaction hash, no block
/// hash, no transaction index, or no block-wide log index has no coordinate to group
/// by, and a group whose logs disagree about their block or transaction is
/// contradictory evidence. One block-wide `(block_number, log_index)` also names ONE
/// log for the WHOLE chunk: a second transaction claiming it is contradictory evidence,
/// while the same log stated twice is the duplicate/order refusal. Every variant is
/// raised before the chunk's writes begin (ADR-105 D1).
///
/// # Errors
///
/// One [`LogIdentityRefusal`] per log that cannot be placed, plus the set-consistency
/// variants ([`LogIdentityRefusal::ConflictingCoordinates`],
/// [`LogIdentityRefusal::ForeignBlockInGroup`],
/// [`LogIdentityRefusal::ForeignTransactionInGroup`],
/// [`LogIdentityRefusal::LogsOutOfOrder`]).
pub(super) fn group_logs_by_tx(logs: &[Log]) -> Result<Vec<TxGroup<'_>>, LogIdentityRefusal> {
    let mut order: Vec<[u8; 32]> = Vec::new();
    let mut groups: HashMap<[u8; 32], TxGroup<'_>> = HashMap::new();
    let mut previous: HashMap<[u8; 32], u64> = HashMap::new();
    let mut claimed: HashMap<(u64, u64), ChunkLogFacts> = HashMap::new();
    for log in logs {
        let facts = ChunkLogFacts::of(log)?;
        let position = facts.position;
        let coordinate = (position.block_number, position.log_index);
        if let Some(existing) = claimed.get(&coordinate) {
            if *existing != facts {
                return Err(LogIdentityRefusal::ConflictingCoordinates {
                    block_number: position.block_number,
                    log_index: position.log_index,
                });
            }
            return Err(LogIdentityRefusal::LogsOutOfOrder {
                previous: position.log_index,
                actual: position.log_index,
            });
        }
        claimed.insert(coordinate, facts);
        let tx_hash = position.transaction_hash.0;
        let entry = groups.entry(tx_hash).or_insert_with(|| {
            order.push(tx_hash);
            TxGroup {
                tx_hash,
                block_number: position.block_number,
                block_hash: position.block_hash,
                transaction_index: position.transaction_index,
                logs: Vec::new(),
            }
        });
        if entry.block_number != position.block_number {
            return Err(LogIdentityRefusal::ForeignBlockInGroup {
                block_number: entry.block_number,
                actual: position.block_number,
            });
        }
        if entry.block_hash != position.block_hash
            || entry.transaction_index != position.transaction_index
        {
            return Err(LogIdentityRefusal::ForeignTransactionInGroup {
                transaction_hash: position.transaction_hash,
            });
        }
        if let Some(previous_index) = previous.insert(tx_hash, position.log_index) {
            if position.log_index <= previous_index {
                return Err(LogIdentityRefusal::LogsOutOfOrder {
                    previous: previous_index,
                    actual: position.log_index,
                });
            }
        }
        entry.logs.push(log);
    }
    Ok(order
        .into_iter()
        .map(|k| {
            #[expect(clippy::expect_used)] // `order` yields group keys known to `groups`
            groups.remove(&k).expect("present in order")
        })
        .collect())
}

/// Prove every group emitted at `terminal`'s height belongs to the terminal anchor's
/// own block, so each one states an exact transaction position under the run's
/// resolved anchor rather than a height that could have been re-resolved.
///
/// This is the per-transaction face of the terminal fence: the height's LOGS are
/// already checked against the anchor (`place_logs_at`), and this check extends that
/// identity to the transactions the parsed chunk is about to write, before any of it
/// touches the database.
///
/// # Errors
///
/// [`LogIdentityRefusal::AnchorMismatch`] for a terminal-height group whose block hash
/// is not the anchor's, or [`LogIdentityRefusal::MissingTransactionHash`] when the
/// group's transaction cannot be named.
pub(super) fn guard_terminal_transaction_identity(
    terminal: ChainAnchor,
    groups: &[TxGroup<'_>],
) -> Result<(), LogIdentityRefusal> {
    for group in groups {
        if group.block_number == terminal.number() {
            let _ = group.tx_ref(terminal)?;
        }
    }
    Ok(())
}

/// Apply one chunk's resolved deltas and flush its deferred reserve-data writes.
///
/// # Errors
///
/// Returns [`RunError::Db`] on any write failure; the caller drops the
/// transaction, rolling the whole chunk back.
#[hotpath::measure(label = "aave.apply.persist")]
#[expect(clippy::result_large_err)]
pub(super) fn persist_chunk(
    apply: &AaveChunkApply<'_>,
    resolution: &mut ChunkResolution,
    chain_id: i64,
) -> Result<ChunkCoreReport, RunError> {
    let apply_started = Instant::now();
    let mut substrate =
        std::mem::replace(&mut resolution.substrate, ChunkSubstrate::lazy(chain_id));
    apply_chunk_delta_batch(apply, &resolution.deltas, &mut substrate)?;
    let apply_time = apply_started.elapsed();
    resolution.substrate = substrate;
    Ok(ChunkCoreReport {
        events_applied: resolution.deltas.len(),
        touched_user_addresses: resolution.touched_user_addresses.clone(),
        deltas: resolution.deltas.clone(),
        decode_compute_time: resolution.decode_compute_time,
        apply_time,
        verify_time: Duration::ZERO,
    })
}

/// The shared relational apply body for one delta batch: write the deltas
/// through the one writer and flush their deferred reserve-data updates. Both
/// the chunk commit and the recovery replay call this; the chunk gates around
/// it (verify / cleanup) stay at their callers.
///
/// # Errors
///
/// Returns [`degenbot_db::DbError`] on any apply failure; the caller drops its
/// transaction (rollback) on `Err`.
pub(super) fn apply_chunk_delta_batch(
    apply: &AaveChunkApply<'_>,
    deltas: &[crate::projection::CanonicalDelta],
    substrate: &mut ChunkSubstrate,
) -> Result<crate::run::CanonicalDeltaWriteReport, DbError> {
    let writes = crate::run::apply_canonical_deltas(apply, deltas, substrate)?;
    substrate.flush_reserve_data_updates(apply)?;
    Ok(writes)
}

/// The per-chunk core's outcome: the applied event count, the two stage
/// timings, and the chunk's touched users.
#[derive(Debug, Clone, Default)]
pub(super) struct ChunkCoreReport {
    pub(super) events_applied: usize,
    /// Wall time of the chunk's resolution stages (the config dispatch, the
    /// operation parse, and the reduction), measured before the chunk's write
    /// transaction opens: resolution holds no connection and issues no SQL.
    pub(super) decode_compute_time: Duration,
    /// Wall time of the chunk's write stage: the delta apply, the reserve-data
    /// flush, and the zero-balance cleanup.
    pub(super) apply_time: Duration,
    /// Wall time of the chunk's pre-commit comparisons (the touched-position
    /// gate and the market-wide gate), measured on the uncommitted rows.
    pub(super) verify_time: Duration,
    /// Every canonical delta this chunk reduced, in emission order (per
    /// transaction: the configuration family as it was dispatched, then the
    /// operation family) — the chunk's write product. Each delta states its
    /// exact position, so a consumer can order the stream itself (the replay
    /// bench and the cross-chunk equality gates read it).
    pub(super) deltas: Vec<crate::projection::CanonicalDelta>,
    /// User addresses touched by ANY event in the chunk (topics[1]/[2] of every
    /// log extracted as addresses — cheap `O(num_logs * 2)` scan). Drives the
    /// drive harness's per-chunk value-correctness gate (the verify fn
    /// accepts a touched-users filter; verifying only touched users per chunk
    /// keeps the per-chunk RPC count bounded — multicall3 batching is the
    /// market-wide extension).
    pub(super) touched_user_addresses: HashSet<Address>,
}

// ── the chunk's read phase, shared by every driver ──

/// The market and block span one pre-commit comparison reads and states its
/// refusals against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ChunkScope {
    /// The market whose rows the comparison reads.
    pub(super) market_id: i64,
    /// The chain the full comparison's truth was acquired from.
    pub(super) chain_id: i64,
    /// The chunk's first block.
    pub(super) start: u64,
    /// The chunk's last block.
    pub(super) end: u64,
}

/// The chain truth one chunk's pre-commit comparisons read, acquired during
/// resolution so the chunk's write transaction issues no RPC (ADR-105 D3/D4).
#[derive(Default)]
pub(super) struct ChunkTruths {
    pub(super) touched: Option<Vec<crate::verify::PositionTruth>>,
    pub(super) full: Option<crate::verify::VerificationTruth>,
}

/// One chunk's complete read product, before any transaction opens: its
/// geometry, its resolution (deltas, substrate overlay, touched users and stage
/// time), the chain truth its verification reads, and the endpoint-replacement
/// observation the NEXT chunk's fetch plan depends on.
pub(super) struct PreparedChunk {
    pub(super) fetch_time: Duration,
    pub(super) resolution: ChunkResolution,
    pub(super) truths: ChunkTruths,
}

/// The preparation window every writer kind the chunk pipeline drives states:
/// one short synchronous transaction over that writer's own exact claim, opened
/// and committed around the chunk's relational read position.
///
/// A chunk's read side needs a relational starting point — the seed, which also
/// interns the identities resolution may name — and the rows its pre-commit
/// comparisons judge, while no transaction may span the chain reads beside them.
/// Each writer kind states that window itself, so the stage below is written once
/// and every driver reaches it through this seam.
pub(super) trait ChunkPreparation {
    fn prepare<T, E>(
        &mut self,
        prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
    ) -> Result<T, ChunkPreparationError<E>>;
}

impl ChunkPreparation for CatchUpWriter<'_> {
    fn prepare<T, E>(
        &mut self,
        prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
    ) -> Result<T, ChunkPreparationError<E>> {
        CatchUpWriter::prepare(self, prepare)
    }
}

impl ChunkPreparation for ContinuousWriter<'_> {
    fn prepare<T, E>(
        &mut self,
        prepare: impl FnOnce(&AavePreparationTx<'_>) -> Result<T, E>,
    ) -> Result<T, ChunkPreparationError<E>> {
        ContinuousWriter::prepare(self, prepare)
    }
}

/// The per-chunk inputs one read phase borrows: the run's injected provider and
/// fetcher, the loop-carried fetch plan, and the chunk's own geometry.
pub(super) struct ChunkStage<'a> {
    pub(super) db: &'a AaveUpdaterDb<'a>,
    pub(super) provider: &'a AlloyProvider,
    pub(super) fetcher: &'a LogFetcher,
    /// The loop-carried fetch plan: refreshed in place from the committed rows
    /// this chunk must fetch from.
    pub(super) spec: &'a mut crate::aave_fetch::AaveFetchSpec,
    pub(super) chain_id: i64,
    pub(super) market_id: i64,
    /// The chunk's first block, inclusive.
    pub(super) start: u64,
    /// The chunk's terminal block, inclusive: the range end the commit advances
    /// to, never a last-event position.
    pub(super) end: u64,
    /// The exact anchor of [`Self::end`]: the range end the commit advances to,
    /// the evidence fence, and the one height the candidate binder reads no header
    /// for.
    pub(super) terminal: ChainAnchor,
    /// Whether this chunk's terminal-height evidence is fenced by
    /// [`Self::terminal`]. A chunk's terminal anchor is the cursor it commits, so
    /// every chunk is fenced, not only the run's last one.
    pub(super) fence_terminal: bool,
    /// Whether this is the run's final chunk (the completion-verification
    /// boundary).
    pub(super) is_final: bool,
    pub(super) verify: VerifyPolicy,
}

impl ChunkStage<'_> {
    /// Fetch the chunk, bind its candidate evidence, load its relational seed,
    /// resolve it, and acquire the chain truth its verification reads.
    ///
    /// The chunk's read phase runs in three separate steps, so no transaction is
    /// ever stretched across a chain read:
    ///
    /// 1. the candidate and reserve-fact acquisition, over the chain,
    /// 2. the seed's reads and interning, in the writer's own short preparation
    ///    window — committed before resolution runs, so the identities resolution
    ///    may name are durable even when the chunk later refuses, and rolled back
    ///    whole when the seed itself refuses,
    /// 3. the resolution's own exact reads, with no connection open.
    ///
    /// No transaction, connection guard, or statement is open during any chain
    /// read: each window is entered and left inside one synchronous statement of
    /// this future.
    ///
    /// # Errors
    ///
    /// The fetch, log-identity, evidence, seed, dispatch, parse, and exact-read
    /// refusals the stages below report. Every one of them is raised before the
    /// chunk's write transaction opens, so no refusal can move a cursor.
    #[expect(clippy::result_large_err)]
    pub(super) async fn prepare<W: ChunkPreparation>(
        mut self,
        writer: &mut W,
    ) -> Result<PreparedChunk, RunError> {
        let provider = self.provider;
        let market_id = self.market_id;
        let start = self.start;
        let end = self.end;
        let terminal = self.terminal;
        let (logs, fetch_time) = self.fetch_logs().await?;
        let pool_address = self.spec.pool_address;
        let tx_groups = group_logs_by_tx(&logs)?;
        if self.fence_terminal {
            guard_terminal_transaction_identity(terminal, &tx_groups)?;
        }

        // The candidate-transaction evidence: every candidate pays its complete
        // receipt, and a call-named leg its trace, before any parse can see it.
        let evidence_span = tracing::info_span!(
            "degenbot.updater.aave.evidence",
            candidates.n = tracing::field::Empty,
            traces.n = tracing::field::Empty,
            rpc.round_trips = tracing::field::Empty,
        );
        let evidence_rt_start = degenbot_rpc::provider::rpc_round_trips();
        let candidates = {
            let _evidence_guard = evidence_span.enter();
            super::evidence::bind_chunk_evidence(provider, terminal, tx_groups)
                .await
                .map_err(|error| RunError::Evidence(Box::new(error)))?
        };
        evidence_span.record(
            "candidates.n",
            u64::try_from(candidates.len()).unwrap_or(u64::MAX),
        );
        evidence_span.record(
            "traces.n",
            u64::try_from(super::evidence::trace_backed_count(&candidates)).unwrap_or(u64::MAX),
        );
        evidence_span.record(
            "rpc.round_trips",
            degenbot_rpc::provider::rpc_round_trips().saturating_sub(evidence_rt_start),
        );

        let mut resolver = ChunkResolver::new();
        let seed = self.load_seed(writer, &mut resolver, &candidates).await?;

        let resolution = resolver
            .resolve(
                provider,
                seed,
                market_id,
                self.chain_id,
                pool_address,
                &candidates,
                start,
                end,
            )
            .await?;

        let truths = self
            .acquire_truths(writer, provider, terminal, &resolution, self.is_final)
            .await?;

        Ok(PreparedChunk {
            fetch_time,
            resolution,
            truths,
        })
    }

    /// The chunk's relational seed: the reserve facts its identities carry are
    /// acquired over the chain FIRST, and the seed's reads and interning then run
    /// in the writer's own short preparation window — committed before resolution
    /// begins, so the identities resolution may name outlive a chunk that later
    /// refuses, and rolled back whole when the seed itself refuses.
    ///
    /// An empty chunk names no candidate, so its seed is the empty read position
    /// and no preparation window opens at all.
    ///
    /// # Errors
    ///
    /// The reserve-fact acquisition's exact-read refusals (raised before the
    /// window opens), the seed's own read/intern/decode refusals, and the
    /// capability's coordination refusals.
    #[expect(clippy::result_large_err)]
    async fn load_seed<W: ChunkPreparation>(
        &self,
        writer: &mut W,
        resolver: &mut ChunkResolver,
        candidates: &[CandidateTransaction<'_>],
    ) -> Result<super::seed::ChunkSeed, RunError> {
        let chain_id = self.chain_id;
        if candidates.is_empty() {
            return Ok(super::seed::ChunkSeed::empty(chain_id));
        }
        let all_logs: Vec<&Log> = candidates
            .iter()
            .flat_map(|candidate| candidate.group.logs.iter().copied())
            .collect();
        let initializations = super::seed::collect_reserve_initializations(candidates);
        let reserve_facts = if initializations.is_empty() {
            Vec::new()
        } else {
            super::seed::acquire_reserve_facts(self.provider, resolver.memo_mut(), &initializations)
                .await?
        };
        let market_id = self.market_id;
        writer
            .prepare(|preparation| {
                super::seed::ChunkSeed::load(
                    preparation,
                    market_id,
                    chain_id,
                    &all_logs,
                    &reserve_facts,
                )
            })
            .map_err(preparation_error)
    }

    /// The chunk's fetch passes, in order:
    /// 1. the chunk-start spec refresh (scaled-token set, discount token, and
    ///    endpoint addresses);
    /// 2. the main fetch pass;
    /// 3. same-chunk supplemental passes when the main pass introduces a
    ///    scaled token, discount token, or endpoint replacement;
    /// 4. the terminal fence when enabled.
    ///
    /// # Errors
    ///
    /// The fetch refusals, a log set that contradicts its own coordinates, and a
    /// terminal-height log that names another branch.
    #[expect(clippy::result_large_err)]
    async fn fetch_logs(&mut self) -> Result<(Vec<Log>, Duration), RunError> {
        let db = self.db;
        let fetcher = self.fetcher;
        let chain_id = self.chain_id;
        let market_id = self.market_id;
        let start = self.start;
        let end = self.end;
        let terminal = self.terminal;
        let spec = &mut *self.spec;
        // Refresh the scaled-token address set at chunk start: the frozen
        // run-start set misses assets created in prior chunks.
        spec.scaled_token_addresses = db.fetch_aave_scaled_token_addresses(chain_id)?;
        // Refresh the discount token the same way: a cold-boot row whose
        // `v_gho_discount_token` is still NULL would otherwise keep every
        // later chunk's stkAAVE pass short-circuited.
        spec.stk_aave_address = match db
            .fetch_aave_gho_asset(chain_id)?
            .as_ref()
            .and_then(|gho| gho.v_gho_discount_token.as_deref())
        {
            Some(token) => Some(token.parse::<Address>().map_err(|error| {
                RunError::Db(degenbot_db::DbError::Decode(format!(
                    "stored v_gho_discount_token {token:?} is not an address: {error}"
                )))
            })?),
            None => None,
        };
        // Refresh the four fetch endpoint addresses from the rows this chunk
        // fetches from; the refresh is owned here on every chunk so a committed
        // replacement cannot be missed.
        super::fetch::refresh_chunk_fetch_spec(db, market_id, spec)?;

        let fetch_span = tracing::info_span!(
            "degenbot.updater.aave.fetch",
            rpc.round_trips = tracing::field::Empty,
            logs.n = tracing::field::Empty,
        );
        let fetch_rt_start = degenbot_rpc::provider::rpc_round_trips();
        let fetch_guard = fetch_span.enter();
        let fetch_started = Instant::now();
        let mut logs = hotpath::measure_block!("aave.fetch.chunk", {
            fetch_aave_chunk_logs(spec, fetcher, start, end).await
        })?;
        let mut fetch_time = fetch_started.elapsed();

        // Supplemental pass: an asset created mid-chunk has its scaled-token
        // logs outside the just-refreshed token set.
        let new_tokens = introduced_scaled_tokens(spec, &logs);
        if !new_tokens.is_empty() {
            let fetch_started = Instant::now();
            let extra = hotpath::measure_block!("aave.fetch.scaled_tokens.supplemental", {
                fetch_scaled_token_logs(fetcher, start, end, &new_tokens).await
            })?;
            fetch_time += fetch_started.elapsed();
            merge_chunk_log_extension(&mut logs, extra)?;
        }

        // Supplemental pass: the discount token the chunk introduces has stkAAVE
        // logs the chunk-start plan cannot see.
        let uncovered_generations = uncovered_discount_generations(spec, &logs);
        if !uncovered_generations.is_empty() {
            let fetch_started = Instant::now();
            let mut extra = Vec::new();
            for token in &uncovered_generations {
                extra.extend(hotpath::measure_block!(
                    "aave.fetch.stk_aave.supplemental",
                    fetch_stk_aave_logs(fetcher, start, end, Some(*token)).await
                )?);
            }
            fetch_time += fetch_started.elapsed();
            merge_chunk_log_extension(&mut logs, extra)?;
        }

        // Supplemental pass: an `AddressSet` rotation or a `PriceOracleUpdated`
        // in tx N repoints a fetch endpoint mid-chunk, so the replacement
        // endpoint's logs over the range need their own pass.
        let replacements = crate::aave_fetch::chunk_endpoint_replacements(&logs, spec);
        if !replacements.is_empty() {
            let fetch_started = Instant::now();
            let extra = hotpath::measure_block!("aave.fetch.endpoint_replacements", {
                crate::aave_fetch::fetch_endpoint_replacement_logs(
                    fetcher,
                    start,
                    end,
                    &replacements,
                )
                .await
            })?;
            fetch_time += fetch_started.elapsed();
            merge_chunk_log_extension(&mut logs, extra)?;
        }
        if self.fence_terminal {
            guard_terminal_evidence(terminal, &logs)?;
        }
        drop(fetch_guard);
        fetch_span.record(
            "rpc.round_trips",
            degenbot_rpc::provider::rpc_round_trips().saturating_sub(fetch_rt_start),
        );
        fetch_span.record("logs.n", u64::try_from(logs.len()).unwrap_or(u64::MAX));

        Ok((logs, fetch_time))
    }

    /// The verification gates' chain truth, acquired at the chunk's terminal
    /// anchor so the write transaction only compares rows it can already read.
    ///
    /// Both halves are prepared the same way, in the order the comparison
    /// consumes them: the TOUCHED rows' preparation window, then their chain
    /// read, then the FULL rows' preparation window, then its chain read. Each
    /// window is its own short writer transaction — never one stretched across
    /// the acquisition — and each is skipped entirely when its gate is off, so
    /// an empty chunk still opens none.
    #[expect(clippy::result_large_err)]
    async fn acquire_truths<W: ChunkPreparation>(
        &self,
        writer: &mut W,
        provider: &AlloyProvider,
        terminal: ChainAnchor,
        resolution: &ChunkResolution,
        is_final: bool,
    ) -> Result<ChunkTruths, RunError> {
        let policy = self.verify;
        let run_full = crate::verify::should_run_full_verify_at_interval(
            self.start,
            self.end,
            policy.verify_all_interval,
        ) || (policy.verify_all_at_completion && is_final);
        let touched = if policy.verify_chunk && !resolution.touched_user_addresses.is_empty() {
            let verify_span = tracing::info_span!(
                "degenbot.updater.aave.verify.acquire",
                verify.kind = "touched",
                rpc.round_trips = tracing::field::Empty,
            );
            let verify_rt_start = degenbot_rpc::provider::rpc_round_trips();
            let verify_guard = verify_span.enter();
            let touched: Vec<Address> = resolution.touched_user_addresses.iter().copied().collect();
            let positions = writer
                .prepare(|preparation| {
                    crate::verify::load_verification_positions(
                        preparation,
                        self.market_id,
                        Some(&touched),
                    )
                })
                .map_err(preparation_error)?;
            let truth = crate::verify::acquire_position_truth(
                &BlockReads::at(provider, terminal),
                &positions,
            )
            .await?;
            drop(verify_guard);
            verify_span.record(
                "rpc.round_trips",
                degenbot_rpc::provider::rpc_round_trips().saturating_sub(verify_rt_start),
            );
            Some(truth)
        } else {
            None
        };
        let full = if run_full {
            let verify_span = tracing::info_span!(
                "degenbot.updater.aave.verify.acquire",
                verify.kind = "full",
                rpc.round_trips = tracing::field::Empty,
            );
            let verify_rt_start = degenbot_rpc::provider::rpc_round_trips();
            let verify_guard = verify_span.enter();
            let rows = writer
                .prepare(|preparation| {
                    crate::verify::load_verification_truth_rows(
                        preparation,
                        self.market_id,
                        self.chain_id,
                        None,
                    )
                })
                .map_err(preparation_error)?;
            let truth = crate::verify::acquire_verification_truth(
                &rows,
                &BlockReads::at(provider, terminal),
            )
            .await?;
            drop(verify_guard);
            verify_span.record(
                "rpc.round_trips",
                degenbot_rpc::provider::rpc_round_trips().saturating_sub(verify_rt_start),
            );
            Some(truth)
        } else {
            None
        };
        Ok(ChunkTruths { touched, full })
    }
}

/// The driver's reading of a refused preparation phase (ADR-112 D5): the
/// capability's own coordination verdict stays the coordination error it is, and
/// the seed's or verification loader's own failure stays the database error it
/// is, so a refused preparation is never reported as a divergence.
pub(super) fn preparation_error(error: ChunkPreparationError<DbError>) -> RunError {
    match error {
        ChunkPreparationError::Sync(error) => RunError::Sync(error),
        ChunkPreparationError::Prepare(error) => RunError::Db(error),
    }
}

/// The scaled tokens a chunk's own `ReserveInitialized` events introduce that the
/// fetch plan does not already cover, in first-seen order: the supplemental pass's
/// work list.
fn introduced_scaled_tokens(spec: &crate::aave_fetch::AaveFetchSpec, logs: &[Log]) -> Vec<Address> {
    let known: HashSet<Address> = spec.scaled_token_addresses.iter().copied().collect();
    let mut tokens: Vec<Address> = Vec::new();
    for log in logs {
        if let Some(event) =
            degenbot_decoders::aave_event_decoder::decode_aave_reserve_initialized_log(log)
        {
            if !known.contains(&event.a_token) {
                tokens.push(event.a_token);
            }
            if !known.contains(&event.variable_debt_token) {
                tokens.push(event.variable_debt_token);
            }
        }
    }
    tokens.sort_unstable();
    tokens.dedup();
    tokens
}

/// The discount-token generations a chunk's own `DiscountTokenUpdated` events
/// introduce that the fetch plan does not already cover, in first-seen order:
/// every generation stays reachable except the committed one.
fn uncovered_discount_generations(
    spec: &crate::aave_fetch::AaveFetchSpec,
    logs: &[Log],
) -> Vec<Address> {
    let mut uncovered: Vec<Address> = Vec::new();
    for log in logs {
        if let Some(event) =
            degenbot_decoders::aave_event_decoder::decode_aave_discount_token_updated_log(log)
        {
            let covered = spec
                .stk_aave_address
                .is_some_and(|committed| committed == event.new_discount_token)
                || uncovered.contains(&event.new_discount_token);
            if !covered {
                uncovered.push(event.new_discount_token);
            }
        }
    }
    uncovered
}

/// Refuse a chunk whose terminal-height logs were emitted in another block than
/// the chunk's terminal anchor.
///
/// The anchor is the range's CLOSING evidence (ADR-105 D1/D2): resolution named a
/// block, and a log at that height carrying another block's hash means the height
/// was re-resolved to a same-height branch between the two reads. Logs below the
/// terminal height belong to the chunk's own range rather than to the anchor, so
/// only the terminal height is fenced here.
#[expect(clippy::result_large_err)]
fn guard_terminal_evidence(terminal: ChainAnchor, logs: &[Log]) -> Result<(), RunError> {
    let at_terminal: Vec<Log> = logs
        .iter()
        .filter(|log| log.block_number == Some(terminal.number()))
        .cloned()
        .collect();
    degenbot_rpc::chain_evidence::place_logs_at(terminal, at_terminal)
        .map(|_placed| ())
        .map_err(RunError::TerminalEvidence)
}

// ── the chunk's pre-commit comparisons, inside the chunk's transaction ──

/// Compare the uncommitted rows the chunk just wrote against the chain truth
/// resolution acquired, returning the verification stage time.
///
/// The comparisons read the chunk's transaction through its typed apply and
/// issue no RPC, so a divergence is caught BEFORE the commit while the lock is
/// held by nothing but SQL: the chunk rolls back and the cursor does not
/// advance.
///
/// # Errors
///
/// [`RunError::Verification`] / [`RunError::FullVerification`] carrying the
/// divergences, and [`RunError::Db`] when a comparison cannot read its rows.
#[expect(clippy::result_large_err)]
pub(super) fn verify_chunk(
    apply: &AaveChunkApply<'_>,
    report: &ChunkCoreReport,
    truths: &ChunkTruths,
    scope: ChunkScope,
    verify_time: &mut Duration,
) -> Result<(), RunError> {
    let ChunkScope {
        market_id,
        chain_id,
        start: chunk_start,
        end: chunk_end,
    } = scope;
    if let Some(truth) = &truths.touched {
        let touched: Vec<Address> = report.touched_user_addresses.iter().copied().collect();
        let verify_started = Instant::now();
        let positions =
            crate::verify::load_verification_positions(apply, market_id, Some(&touched))?;
        let divergences = crate::verify::compare_position_truth(&positions, truth, chunk_end);
        *verify_time += verify_started.elapsed();
        if !divergences.is_empty() {
            return Err(RunError::Verification {
                chunk_start,
                chunk_end,
                divergences,
            });
        }
    }
    if let Some(truth) = &truths.full {
        let verify_started = Instant::now();
        let rows = crate::verify::load_verification_truth_rows(apply, market_id, chain_id, None)?;
        let divergences = crate::verify::compare_verification_truth(&rows, truth, chunk_end);
        *verify_time += verify_started.elapsed();
        if !divergences.is_empty() {
            return Err(RunError::FullVerification {
                chunk_start,
                chunk_end,
                divergences,
            });
        }
    }
    Ok(())
}

/// Delete the chunk's verified zero-balance rows.
///
/// Shared by the chunk commit and the recovery replay: each caller invokes it
/// once per chunk (recovery's retained frame is one block chunk) so a zeroed
/// position is removed before a later chunk can recreate the same logical
/// position under a new identity.
///
/// # Errors
///
/// [`DbError`] on a write failure; the caller drops its transaction, so the
/// whole chunk rolls back.
pub(super) fn cleanup_zero_balances(
    apply: &AaveChunkApply<'_>,
    market_id: i64,
) -> Result<(), DbError> {
    hotpath::measure_block!("aave.apply.zero_balance_cleanup", {
        apply.delete_zero_balance_positions(market_id)
    })?;
    Ok(())
}

/// The whole journal-free chunk apply: persist the resolved deltas, run the
/// pre-commit comparisons, and delete the verified zero-balance rows. The
/// `verify_time` sink is stated by the caller per chunk and is filled before any
/// refusal propagates, so a rolled-back chunk still reports its comparison work. This is
/// the relational half of a backfill chunk's commit closure — a backfill chunk
/// writes no journal, no checkpoint, no global anchor, and no separate market
/// stamp, because the capability's own commit writes the cursor (ADR-111 D3).
///
/// # Errors
///
/// Every [`persist_chunk`], [`verify_chunk`], and
/// [`cleanup_zero_balances`] refusal, and the chunk's core report.
#[expect(clippy::result_large_err)]
pub(super) fn apply_journal_free_chunk(
    apply: &AaveChunkApply<'_>,
    resolution: &mut ChunkResolution,
    truths: &ChunkTruths,
    scope: ChunkScope,
    verify_time: &mut Duration,
) -> Result<ChunkCoreReport, RunError> {
    let mut report = persist_chunk(apply, resolution, scope.chain_id)?;
    verify_chunk(apply, &report, truths, scope, verify_time)?;
    report.verify_time = *verify_time;
    cleanup_zero_balances(apply, scope.market_id)?;
    Ok(report)
}

// ── the per-chunk progress report, shared by every driver ──

/// Fill a chunk's committed report, observe its telemetry, and deliver it: the
/// success half of the chunk boundary, written once for every driver.
pub(super) fn report_committed_chunk(
    progress: &mut AaveChunkProgress,
    report: &ChunkCoreReport,
    is_final: bool,
    lock_held: Duration,
    rpc_round_trips_at_open: u64,
    sink: &dyn ProgressSink,
) {
    progress.events_applied = report.events_applied;
    progress.deltas.clone_from(&report.deltas);
    progress.committed = true;
    progress.is_final = is_final;
    progress.touched_user_addresses = report.touched_user_addresses.iter().copied().collect();
    progress.decode_compute_time = report.decode_compute_time;
    progress.apply_time = report.apply_time;
    progress.verify_time = report.verify_time;
    progress.write_lock_hold_time = lock_held;
    progress.rpc_round_trips_in_lock =
        degenbot_rpc::provider::rpc_round_trips().saturating_sub(rpc_round_trips_at_open);
    if let Some(telemetry) = degenbot_core::updater_telemetry::updaters() {
        telemetry.observe_lock_hold(
            UpdaterKind::Aave,
            progress.write_lock_hold_time.as_secs_f64(),
        );
        telemetry.observe_stage(
            UpdaterKind::Aave,
            UpdaterStage::Fetch,
            progress.fetch_time.as_secs_f64(),
        );
        telemetry.observe_stage(
            UpdaterKind::Aave,
            UpdaterStage::Compute,
            progress.decode_compute_time.as_secs_f64(),
        );
        telemetry.observe_stage(
            UpdaterKind::Aave,
            UpdaterStage::Verify,
            progress.verify_time.as_secs_f64(),
        );
        telemetry.observe_stage(
            UpdaterKind::Aave,
            UpdaterStage::Apply,
            progress.apply_time.as_secs_f64(),
        );
    }
    sink.report_chunk(progress);
}

/// Deliver a chunk's FAILURE report after stamping `write_lock_hold_time` and
/// `rpc_round_trips_in_lock`. The caller supplies `progress` with the
/// committed-only fields at their failure defaults (e.g.
/// `AaveChunkProgress::from_chunk`); this fn does not reset them.
pub(super) fn report_rolled_back_chunk(
    progress: &mut AaveChunkProgress,
    lock_held: Duration,
    rpc_round_trips_at_open: u64,
    sink: &dyn ProgressSink,
) {
    progress.write_lock_hold_time = lock_held;
    progress.rpc_round_trips_in_lock =
        degenbot_rpc::provider::rpc_round_trips().saturating_sub(rpc_round_trips_at_open);
    if let Some(telemetry) = degenbot_core::updater_telemetry::updaters() {
        telemetry.observe_lock_hold(
            UpdaterKind::Aave,
            progress.write_lock_hold_time.as_secs_f64(),
        );
    }
    sink.report_chunk(progress);
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test fixtures fail loudly on an unconstructible prerequisite"
)]
mod tests {
    use super::*;

    // ── the `group_logs_by_tx` unit tests (the loop's pure
    //    tx-grouping seam).

    /// Build a minimal `alloy::rpc::types::Log` with the given tx hash,
    /// block number, + log index (the grouping key).
    fn make_tx_log(tx_hash: [u8; 32], block_number: u64, log_index: u64) -> Log {
        use alloy::primitives::{Bytes, Log as AlloyLog, B256, U256};
        let inner = AlloyLog::new_unchecked(Address::ZERO, vec![], Bytes::new());
        Log {
            inner,
            block_hash: Some(B256::from(U256::from(block_number))),
            block_number: Some(block_number),
            block_timestamp: None,
            transaction_hash: Some(B256::from(tx_hash)),
            transaction_index: Some(0),
            log_index: Some(log_index),
            removed: false,
        }
    }

    #[test]
    fn group_logs_by_tx_empty_returns_empty() {
        let logs: Vec<Log> = vec![];
        let groups = group_logs_by_tx(&logs).expect("an empty chunk has no log to refuse");
        assert!(groups.is_empty());
    }

    #[test]
    fn group_logs_by_tx_single_tx_buckets_all_logs() {
        let tx = [0xaa; 32];
        let logs = vec![
            make_tx_log(tx, 100, 0),
            make_tx_log(tx, 100, 1),
            make_tx_log(tx, 100, 2),
        ];
        let groups = group_logs_by_tx(&logs).expect("the fixture logs carry exact coordinates");
        assert_eq!(groups.len(), 1, "one tx → one group");
        assert_eq!(groups[0].tx_hash, tx);
        assert_eq!(groups[0].logs.len(), 3);
        assert_eq!(groups[0].block_number, 100);
    }

    #[test]
    fn group_logs_by_tx_multi_tx_preserves_chronological_order() {
        // The fetcher pre-sorts by (block_number, log_index); the grouping is
        // stable → groups emitted in first-seen (chronological) order.
        let tx_a = [0x11; 32];
        let tx_b = [0x22; 32];
        let tx_c = [0x33; 32];
        let logs = vec![
            // block 100: tx_a's two logs, then tx_b's one.
            make_tx_log(tx_a, 100, 0),
            make_tx_log(tx_a, 100, 1),
            make_tx_log(tx_b, 100, 2),
            // block 101: tx_c's one log.
            make_tx_log(tx_c, 101, 0),
        ];
        let groups = group_logs_by_tx(&logs).expect("the fixture logs carry exact coordinates");
        assert_eq!(groups.len(), 3);
        // Chronological order: tx_a (block 100, log 0), tx_b (block 100, log 2),
        // tx_c (block 101, log 0).
        assert_eq!(groups[0].tx_hash, tx_a);
        assert_eq!(groups[0].block_number, 100);
        assert_eq!(groups[0].logs.len(), 2);
        assert_eq!(groups[1].tx_hash, tx_b);
        assert_eq!(groups[1].block_number, 100);
        assert_eq!(groups[1].logs.len(), 1);
        assert_eq!(groups[2].tx_hash, tx_c);
        assert_eq!(groups[2].block_number, 101);
    }

    /// The terminal fence extends to transactions: a group at the anchor's height
    /// must state an exact position under that anchor, and a same-height foreign
    /// group is refused before the chunk is written.
    #[test]
    fn the_terminal_fence_covers_terminal_height_transactions() {
        use degenbot_core::canonical_head::ChainAnchor;

        let tx = [0xaa; 32];
        let logs = vec![make_tx_log(tx, 100, 0)];
        let groups = group_logs_by_tx(&logs).expect("the fixture log carries its coordinates");
        let anchor = ChainAnchor::new(
            1,
            100,
            alloy::primitives::B256::from(alloy::primitives::U256::from(100u64)),
            alloy::primitives::B256::repeat_byte(0xaa),
        )
        .unwrap();

        assert_eq!(guard_terminal_transaction_identity(anchor, &groups), Ok(()));

        let elsewhere = ChainAnchor::new(
            1,
            100,
            alloy::primitives::B256::repeat_byte(0xcd),
            alloy::primitives::B256::repeat_byte(0xaa),
        )
        .unwrap();
        assert!(matches!(
            guard_terminal_transaction_identity(elsewhere, &groups).unwrap_err(),
            crate::updater::aave_fetch::LogIdentityRefusal::AnchorMismatch { .. }
        ));
    }

    /// A group's block is its own exact identity: the same-height branch a
    /// number-keyed grouping cannot see is a refusal, not a misplaced group.
    #[test]
    fn a_group_cannot_be_attributed_to_another_block_at_its_height() {
        use degenbot_core::canonical_head::ChainAnchor;

        let tx = [0xaa; 32];
        let logs = vec![make_tx_log(tx, 100, 0), make_tx_log(tx, 100, 1)];
        let groups = group_logs_by_tx(&logs).expect("the fixture logs carry exact coordinates");
        let group = &groups[0];

        let same_height_other_branch = ChainAnchor::new(
            1,
            100,
            alloy::primitives::B256::repeat_byte(0xbb),
            alloy::primitives::B256::repeat_byte(0xaa),
        )
        .unwrap();
        assert!(matches!(
            group.tx_ref(same_height_other_branch).unwrap_err(),
            crate::updater::aave_fetch::LogIdentityRefusal::AnchorMismatch { .. }
        ));

        let anchor = ChainAnchor::new(
            1,
            100,
            alloy::primitives::B256::from(alloy::primitives::U256::from(100u64)),
            alloy::primitives::B256::repeat_byte(0xaa),
        )
        .unwrap();
        let reference = group.tx_ref(anchor).expect("the group is this block's");
        assert_eq!(reference.hash(), alloy::primitives::B256::from(tx));
        assert_eq!(reference.index(), 0);
        assert_eq!(reference.anchor(), &anchor);
    }

    /// Two logs claiming one coordinate with different block hashes are
    /// contradictory evidence inside one chunk: the merge refuses instead of
    /// de-duplicating a same-height foreign log away.
    #[test]
    fn a_conflicting_coordinate_is_not_a_duplicate() {
        use alloy::primitives::B256;

        let tx = [0xaa; 32];
        let held = make_tx_log(tx, 100, 7);
        let mut stranger = held.clone();
        stranger.block_hash = Some(B256::repeat_byte(0xbb));
        let mut logs = vec![held];

        assert_eq!(
            crate::updater::aave_fetch::merge_chunk_log_extension(&mut logs, vec![stranger])
                .unwrap_err(),
            crate::updater::aave_fetch::LogIdentityRefusal::ConflictingCoordinates {
                block_number: 100,
                log_index: 7,
            }
        );
        assert_eq!(logs.len(), 1, "the held log is untouched");
    }

    /// One transaction is one transaction inside a block: logs sharing a tx hash
    /// and block number must also agree on the block hash and transaction index,
    /// or the group refuses instead of merging contradictory identity.
    #[test]
    fn a_transaction_group_refuses_a_foreign_block_hash_or_index() {
        use crate::updater::aave_fetch::LogIdentityRefusal;
        use alloy::primitives::B256;

        let tx = [0xaa; 32];
        let first = make_tx_log(tx, 100, 0);
        let mut other_index = make_tx_log(tx, 100, 1);
        other_index.transaction_index = Some(1);
        assert_eq!(
            group_logs_by_tx(&[first.clone(), other_index]).unwrap_err(),
            LogIdentityRefusal::ForeignTransactionInGroup {
                transaction_hash: B256::from(tx),
            },
            "a differing transaction index is a foreign transaction in the group"
        );
        let mut other_hash = make_tx_log(tx, 100, 1);
        other_hash.block_hash = Some(B256::repeat_byte(0xbb));
        assert_eq!(
            group_logs_by_tx(&[first, other_hash]).unwrap_err(),
            LogIdentityRefusal::ForeignTransactionInGroup {
                transaction_hash: B256::from(tx),
            },
            "a differing block hash at the same height is a foreign transaction in the group"
        );
    }

    /// One coordinate holds ONE log: a repeat whose content differs is a second log
    /// claiming the same position, so the merge refuses and leaves the held set
    /// untouched rather than silently taking the first.
    #[test]
    fn mutated_content_at_one_coordinate_is_not_a_duplicate() {
        let tx = [0xaa; 32];
        let held = make_tx_log(tx, 100, 7);
        let mut mutated = held.clone();
        mutated.inner = alloy::primitives::Log::new_unchecked(
            Address::repeat_byte(0x42),
            vec![alloy::primitives::B256::repeat_byte(0x11)],
            alloy::primitives::Bytes::from(vec![0x01]),
        );
        let mut logs = vec![held.clone()];

        assert_eq!(
            crate::updater::aave_fetch::merge_chunk_log_extension(&mut logs, vec![mutated])
                .unwrap_err(),
            crate::updater::aave_fetch::LogIdentityRefusal::ConflictingCoordinates {
                block_number: 100,
                log_index: 7,
            }
        );
        assert_eq!(logs.len(), 1, "the held log is untouched");
        assert_eq!(logs[0].address(), held.address());
    }

    /// A removed log is not canonical evidence: it describes a log the chain no longer
    /// states, so it has no position and is refused at the coordinate seam — before
    /// grouping, merging, or any write.
    #[test]
    fn a_removed_log_has_no_coordinate() {
        use crate::updater::aave_fetch::{ChunkLogPosition, LogIdentityRefusal};

        let tx = [0xaa; 32];
        let mut log = make_tx_log(tx, 100, 7);
        log.removed = true;

        assert_eq!(
            ChunkLogPosition::of(&log).unwrap_err(),
            LogIdentityRefusal::RemovedLog {
                block_number: 100,
                log_index: 7,
            }
        );
        assert_eq!(
            group_logs_by_tx(&[log]).unwrap_err(),
            LogIdentityRefusal::RemovedLog {
                block_number: 100,
                log_index: 7,
            }
        );
    }

    /// The same log answered twice is one log: the exact coordinate collapses it.
    #[test]
    fn an_answered_twice_log_is_one_log() {
        let tx = [0xaa; 32];
        let mut logs = vec![make_tx_log(tx, 100, 7)];

        crate::updater::aave_fetch::merge_chunk_log_extension(
            &mut logs,
            vec![make_tx_log(tx, 100, 7)],
        )
        .expect("an identical coordinate is the same log");

        assert_eq!(logs.len(), 1);
    }

    /// One block-wide index names ONE log in the whole chunk: two transactions
    /// claiming the same (block, index) is contradictory evidence, and a number-only or
    /// per-transaction check cannot see it.
    #[test]
    fn two_transactions_cannot_claim_one_block_wide_index() {
        use crate::updater::aave_fetch::LogIdentityRefusal;

        let first = make_tx_log([0xaa; 32], 100, 7);
        let mut other_transaction = make_tx_log([0xbb; 32], 100, 7);
        let mut other_block_hash = other_transaction.clone();
        other_block_hash.block_hash = Some(alloy::primitives::B256::repeat_byte(0xbb));

        for second in [&mut other_transaction, &mut other_block_hash] {
            let logs = vec![first.clone(), second.clone()];
            assert_eq!(
                group_logs_by_tx(&logs).unwrap_err(),
                LogIdentityRefusal::ConflictingCoordinates {
                    block_number: 100,
                    log_index: 7,
                },
                "one block-wide index, two claims: {second:?}"
            );
        }
    }

    /// The same log repeated at its own coordinate is still the order refusal: it is
    /// one transaction claiming one position twice, not two different logs.
    #[test]
    fn a_repeated_log_in_one_transaction_is_out_of_order() {
        use crate::updater::aave_fetch::LogIdentityRefusal;

        let log = make_tx_log([0xaa; 32], 100, 7);

        assert_eq!(
            group_logs_by_tx(&[log.clone(), log]).unwrap_err(),
            LogIdentityRefusal::LogsOutOfOrder {
                previous: 7,
                actual: 7,
            }
        );
    }

    /// The held set is validated even when no supplemental batch arrives: two logs of
    /// one coordinate with different content are contradictory evidence, and the merge
    /// refuses without touching the held logs.
    #[test]
    fn a_held_set_conflict_is_refused_without_an_extension() {
        use crate::updater::aave_fetch::{merge_chunk_log_extension, LogIdentityRefusal};

        let held = make_tx_log([0xaa; 32], 100, 7);
        let mut stranger = held.clone();
        stranger.inner = alloy::primitives::Log::new_unchecked(
            Address::repeat_byte(0x42),
            vec![alloy::primitives::B256::repeat_byte(0x11)],
            alloy::primitives::Bytes::from(vec![0x01]),
        );
        let mut logs = vec![held.clone(), stranger];

        assert_eq!(
            merge_chunk_log_extension(&mut logs, Vec::new()).unwrap_err(),
            LogIdentityRefusal::ConflictingCoordinates {
                block_number: 100,
                log_index: 7,
            }
        );
        assert_eq!(logs.len(), 2, "the held set is untouched");
        assert_eq!(logs[0].address(), held.address());
    }

    #[test]
    fn group_logs_by_tx_refuses_logs_without_tx_hash() {
        // A fetched log always carries a tx hash; one without a hash has no
        // transaction identity to group by, so the chunk is refused rather than
        // silently parsed without that log.
        let tx = [0xaa; 32];
        let log_with_tx = make_tx_log(tx, 100, 0);
        let mut log_no_tx = make_tx_log([0x00; 32], 100, 1);
        log_no_tx.transaction_hash = None;
        let logs = vec![log_with_tx.clone(), log_no_tx, log_with_tx];
        assert_eq!(
            group_logs_by_tx(&logs).unwrap_err(),
            crate::updater::aave_fetch::LogIdentityRefusal::MissingTransactionHash {
                block_number: 100,
            }
        );
    }
}
