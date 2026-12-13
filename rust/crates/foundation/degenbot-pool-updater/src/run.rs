//! The pool updater's shared chunk machinery: the relational apply, the read
//! pass, the pre-commit gate, and the public `run_pool_update` entry points.
//!
//! The chunk loop itself is the unified pool engine
//! ([`crate::backfill::run_pool_sync`], ADR-111): it owns the
//! exchange fences, the stored cursor classification, the stopping policy's
//! authoritative observation, and the ONE transaction per chunk that carries
//! the relational apply, every exchange marker/origin, every registry mirror,
//! and every held fence. This module owns what that driver composes:
//!
//! - the decoded chunk inputs ([`ChunkInputs`]) and the per-pool planned maps
//!   ([`PlannedLiquidityMap`], [`PreVerifiedLiquidity`]) the read pass computes
//!   BEFORE the chunk's transaction opens,
//! - [`apply_chunk_relations`], the relational half of a chunk: pool
//!   upserts + V3/V4 liquidity applies on the caller's transaction,
//! - [`compute_preverified_liquidity`] and [`verify_precomputed_maps`], the
//!   read pass and the on-chain-truth gate that runs with no lock held,
//! - [`run_pool_update`], the provider-injected entry point that states one
//!   [`PoolSyncSpec`](crate::PoolSyncSpec) over the run's own write handle and
//!   maps the driver's report onto [`UpdateReport`].
//!
//! # The chunk-atomicity invariants (`docs/architecture/chunk-atomicity.md`)
//!
//! - **Atomicity:** every write of a chunk goes through ONE transaction; the
//!   capability's commit is the single point of durability.
//! - **Restart-invariance:** the exchange cursor is stamped INSIDE that
//!   transaction, so a rolled-back chunk never advances it and a restart
//!   re-processes exactly the range it did not commit.
//! - **Idempotent re-run:** the driver derives each scope's next block from its
//!   persisted cursor, so a committed range is never re-processed.
//!
//! # The pre-commit gate is unconditional
//!
//! Every chunk's planned maps are compared against on-chain truth BEFORE its
//! transaction opens - there is no switch that skips it. `verify_all_*` (the
//! market-wide interval/completion policies) are ADDITIONAL checks over the
//! whole in-scope market, never a substitute for the per-chunk gate.
//!
//! # The transaction boundary (read pass + verify outside it)
//!
//! The per-pool O(map) compute and the pre-commit verify RPC run BEFORE the
//! chunk transaction opens, so zero RPC round trips - and none of the planned
//! pools' map SELECTs - sit between `transaction()` open and commit/drop:
//!
//! 1. The read pass computes each in-scope pool's map from the COMMITTED DB
//!    state and the apply persists that plan's delta — one derivation per
//!    pool, so the gated artifact IS the persisted artifact. A chunk-new pool's
//!    plan carries the sentinel `pool_id` 0 (no row existed at plan time) and
//!    the apply keys it to the id its own upsert assigned inside the tx.
//!    [`degenbot_db::sync::PoolChunkTx`] carries the caller's cursor
//!    compare-and-swap in the same transaction, so a cursor that moved under
//!    the chunk refuses the whole commit instead of stamping a stale range.
//! 2. A verification RED never opens the transaction. The observable contract
//!    is: [`RunError::Verification`] raised, ZERO rows written, the cursor
//!    unadvanced - the verification-gate probes assert exactly this triple.
//!
//! # D2: the shared `tokio` runtime
//!
//! [`run_pool_update`] blocks on the process-wide shared runtime
//! (`degenbot_core::runtime::get_runtime()`) — the `&'static` singleton, no
//! ad-hoc Builder. **It MUST NOT be called from within any tokio runtime
//! context** — `block_on` (the shared runtime included) panics there
//! ("Cannot start a runtime from within a runtime"). The `PyO3` seam is the
//! entry from Python: Python calls it from a worker thread (NO ambient tokio
//! runtime), so the constraint holds.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::{Address, B256};
use degenbot_core::errors::ProviderError;
use degenbot_db::sync::{PoolChunkApply, RunStop, StoppingPolicy, SyncError};
use degenbot_db::{
    derive_liquidity_delta_from_computed, ComputedLiquidityUpdate, DegenbotDb, LiquidityDelta,
    LiquidityWriteSet, PoolUpdaterDb, V2PoolRowInput, V3PoolRowInput, V4PoolRowInput,
};
use degenbot_rpc::abi::ContractRead;
use degenbot_rpc::block_target::BlockTargetError;
use degenbot_rpc::chain_evidence::ChainEvidenceError;
use degenbot_rpc::liquidity_verifier::LiquidityMapTarget;
use degenbot_rpc::provider::AlloyProvider;

use crate::backfill::PoolSyncReport;
use crate::verify::{gate_liquidity_map_on_chain, LiquidityDivergence, PoolMapDivergence};

use crate::fetch::{resolve_aerodrome_fee, DecodedPoolCreated};
use crate::registry::DiscoveredReplayWindow;
use crate::spec::ExchangeSpec;
#[cfg(test)]
use crate::v4_replay::RefusalCause;
use crate::v4_replay::{
    verify_range_digests, ProviderLogTransport, RatePacer, ReplayLogFuture, ReplayLogTransport,
    V4ReplayDigestError, V4ReplayReport, V4ReplayScanError, V4ReplaySpec, INVALID_FILTER_CODE,
    SCAN_LIMIT_MESSAGE,
};
use degenbot_db::v4_replay_sidecar::{
    v4_replay_sidecar_path, BlockRange, RangeCheckpoint, ReplayIdentity, ReplayStatus,
    V4ReplayError, V4ReplaySidecar,
};
use degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC;
use degenbot_rpc::provider::LogRangeOutcome;
use std::sync::atomic::AtomicUsize;

/// The cadence for the chunk loop's operator-facing progress line. A short
/// time-throttle keeps a long backfill's console output readable while still
/// proving forward progress; the final chunk always logs regardless of the
/// throttle (see the driver's log site).
pub(crate) const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(2);

// ── progress reporting ─────────────────────────────────────────────────

/// A per-chunk progress snapshot reported to [`ProgressSink`] at each chunk
/// boundary (after a successful commit OR a rollback).
#[derive(Debug, Clone, Copy)]
pub struct ChunkProgress {
    /// The chain this chunk advanced.
    pub chain_id: i64,
    /// Inclusive start block of the chunk.
    pub chunk_start: u64,
    /// Inclusive end block of the chunk.
    pub chunk_end: u64,
    /// Pools newly written this chunk (V2/V3/V4 pool-creation rows).
    pub pools_written: usize,
    /// Per-pool liquidity applies performed this chunk (V3 + V4).
    pub liquidity_apply_count: usize,
    /// `true` iff the chunk's transaction committed; `false` if it rolled
    /// back (an error mid-chunk → the whole chunk reverted → restart will
    /// re-process).
    pub committed: bool,
    /// `true` iff this is the run's final chunk (`chunk_end >= last_block`),
    /// reported post-commit so it names a chunk whose writes are durable. A
    /// shell's completion discriminator is the returned report's
    /// [`RunTerminal`] (its `status` dict key) + `committed_through`; the
    /// Rust completion full-verify computes finality inline.
    pub is_final: bool,
    /// Wall time of the chunk's RPC fetch passes (pool creations + the V3
    /// whole-chain + V4 per-manager liquidity scans). Plain `Instant` spans
    /// (the replay-driven baseline measurement; the telemetry chunk lands its own
    /// spans later).
    pub fetch_time: Duration,
    /// Wall time of the in-transaction per-pool full-map read + compute
    /// (`compute_v3/v4_liquidity_update_on_conn`) - the O(map) SQL shape.
    pub decode_compute_time: Duration,
    /// Wall time of the pre-commit on-chain-truth verification RPC (the
    /// per-pool gate + the market-wide gate). Zero when the gates are off.
    pub verify_time: Duration,
    /// Wall time of the remaining in-transaction SQL apply (pool upserts,
    /// persists, the stamp): the chunk's write-lock span minus
    /// [`Self::decode_compute_time`] and [`Self::verify_time`].
    pub apply_time: Duration,
    /// The write-lock hold: the span from `transaction()` open to
    /// commit/drop. The headline number for the hoist-RPC-out-of-the-tx
    /// fix (survey finding 1).
    pub write_lock_hold_time: Duration,
}

/// The sink the chunk loop reports per-chunk progress to. Implementations:
/// `NoProgress` (silent) or a programmatic consumer's sink (a test harness
/// collecting per-chunk state).
///
/// `report_chunk` is synchronous (called between chunks, off the async path).
pub trait ProgressSink: Send + Sync {
    /// Report a chunk's outcome. Called once per chunk (chunk boundary).
    fn report_chunk(&self, progress: &ChunkProgress);

    /// Report replay verification counts. Defaulted for sinks that only render
    /// committed chunks; the verifier passes the real cancel flag regardless.
    fn report_replay_verification(
        &self,
        _progress: &crate::v4_replay_verify::V4ReplayVerifyProgress,
    ) {
    }
}

/// A no-op [`ProgressSink`] — silent runs (the default for `run_pool_update`
/// when no sink is supplied).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoProgress;

impl ProgressSink for NoProgress {
    fn report_chunk(&self, _progress: &ChunkProgress) {}
}

/// The percentage (0–100) of the run's block span covered through
/// `working_end_block`. The denominator is the run's actual range
/// (`initial_start_block..=last_block`), so the estimate is meaningful even
/// when the run starts well below the chain tip. Saturating integer math keeps
/// a single-block (or already-complete) run at 100.
pub(crate) fn progress_percent(
    initial_start_block: u64,
    working_end_block: u64,
    last_block: u64,
) -> u64 {
    let total = last_block
        .saturating_sub(initial_start_block)
        .saturating_add(1);
    if total == 0 {
        return 100;
    }
    let processed = working_end_block
        .saturating_sub(initial_start_block)
        .saturating_add(1)
        .min(total);
    processed.saturating_mul(100) / total
}

// ── the pre-mapped, pre-fee-resolved chunk inputs ───────────────────────

/// A decoded pool-creation event already mapped to its DB `V*PoolRowInput`
/// (+ the `exchange_id` it belongs to) — the fruit of the driver's
/// `fetch_pool_created_logs_for_spec` + [`map_pool_creation`] (the latter takes
/// a per-pool RPC fee for an Aerodrome pool — V2's `getFee`, V3's `getSwapFee`).
/// The inner writer consumes these directly so it does no decode or RPC — it
/// just upserts.
#[derive(Debug, Clone)]
pub enum PoolCreationToWrite {
    /// A V2 pool row (canonical `Uniswap V2` / `PancakeSwap V2` / `SushiSwap V2` /
    /// `Swapbased V2` — constant fee from the spec's `v2_fee_token`; the
    /// `stable`-flag fork `Aerodrome V2` — fee from the factory's `getFee`).
    V2 {
        exchange_id: i64,
        row: V2PoolRowInput,
    },
    /// A V3 pool row (`Uniswap V3` / `PancakeSwap V3` / `SushiSwap V3` —
    /// fee + `tick_spacing` from the event; `Aerodrome V3` — `tick_spacing`
    /// from the event, fee from the factory's `getSwapFee`).
    V3 {
        exchange_id: i64,
        row: V3PoolRowInput,
    },
    /// A V4 pool row (`Uniswap V4` — fee + `tick_spacing` + hooks from the
    /// `Initialize` event).
    V4 {
        exchange_id: i64,
        row: V4PoolRowInput,
    },
}

/// A V4 pool's full follow identity: emitting PoolManager and PoolId hex.
pub type V4PoolIdentity = (Address, String);

/// The decoded chunk data the driver built from RPC — the input to
/// [`apply_chunk_relations`]. Carries NO RPC handle (the fetches
/// already happened); the apply writes it all under ONE transaction.
#[derive(Debug, Default)]
pub struct ChunkInputs {
    /// Pool-creation rows to upsert, pre-mapped + pre-fee-resolved.
    pub pool_creations: Vec<PoolCreationToWrite>,
    /// V3 liquidity events grouped by emitting pool address (whole-chain
    /// scan for the chunk range; the inner fn in-scope-filters).
    pub v3_liquidity: HashMap<Address, Vec<LiquidityDelta>>,
    /// V4 liquidity events grouped by emitting `(PoolManager, PoolId)`.
    pub v4_liquidity: HashMap<V4PoolIdentity, Vec<LiquidityDelta>>,
    /// The emitting manager recorded beside every full V4 identity. Keeping this
    /// beside the event groups makes missing or contradictory attribution loud.
    pub v4_manager_addresses: HashMap<V4PoolIdentity, Address>,
    /// The `pool_manager_chain` for V4 applies (the chain of the
    /// PoolManager(s) whose `ModifyLiquidity` events were scanned — equals
    /// `chain_id` for the per-chain chunk loop).
    pub pool_manager_chain: i64,
}

/// A pre-transaction-computed liquidity map for one in-scope pool - the
/// read pass's output and the artifact the apply persists. `is_new_pool`
/// marks a pool whose row is created by THIS chunk's pool-creation upsert: it
/// has no committed base state to read pre-transaction, so its planned map
/// (empty base + events) carries the sentinel `pool_id` 0 and the
/// in-transaction apply keys the delta to the id its upsert assigned.
#[derive(Debug, Clone)]
pub struct PlannedLiquidityMap {
    /// The FULL post-apply map the on-chain-truth gate consumes — the
    /// verifier's input contract is a complete map, and every plan is
    /// verified before its chunk commits. A chunk-new pool's persisted rows
    /// are exactly this map; an existing pool's are its event-touched
    /// projection.
    pub computed: ComputedLiquidityUpdate,
    /// The event-touched write set the apply persists: dirty
    /// survivors + drained keys, O(events) — the full map is verification
    /// input, the delta is the write set.
    pub delta: LiquidityWriteSet,
    /// `true` = chunk-new pool (the delta's sentinel `pool_id` 0 is keyed to
    /// the upserted row id before persist).
    pub is_new_pool: bool,
}

/// The read pass's output: per-pool planned maps for the chunk's in-scope
/// liquidity applies, computed BEFORE the chunk `Transaction` opens - the
/// O(map) full-map SELECTs leave the write lock.
/// The maps are then verified against on-chain truth pre-transaction (no lock
/// held across the RPC), and the apply persists only verified maps; a RED
/// never opens the transaction.
#[derive(Debug, Default, Clone)]
pub struct PreVerifiedLiquidity {
    /// V3 planned maps by pool address.
    pub v3: HashMap<Address, PlannedLiquidityMap>,
    /// Legacy PoolId-only plans for single-manager callers and the optional
    /// market-wide verifier. Manager-scoped plans take precedence.
    pub v4: HashMap<String, PlannedLiquidityMap>,
    /// V4 planned maps by emitting `(PoolManager, PoolId)`.
    pub v4_by_manager: HashMap<V4PoolIdentity, PlannedLiquidityMap>,
}

/// What [`apply_chunk_relations`] wrote in the chunk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChunkWriteReport {
    /// V2/V3/V4 pool-creation rows upserted.
    pub pools_written: usize,
    /// Per-pool liquidity applies (V3 + V4) that found + mutated a pool row.
    pub liquidity_apply_count: usize,
    /// Wall time of the per-pool full-map read + compute spans
    /// (`compute_v3/v4_liquidity_update_on_conn`).
    pub decode_compute_time: Duration,
    /// Wall time of the per-pool on-chain verification spans.
    pub verify_time: Duration,
    /// Wall time of the remaining SQL apply (the fn's total span minus the
    /// compute + verify spans).
    pub apply_time: Duration,
}

/// An error from [`map_pool_creation`] — the pure decode→row-input mapping.
#[derive(Debug, thiserror::Error)]
pub enum MapError {
    /// An Aerodrome pool whose per-pool RPC fee wasn't supplied: `aerodrome_v2`
    /// answers `getFee(pool, stable)`, `aerodrome_v3` answers `getSwapFee(pool)`,
    /// and neither creation event carries a fee. Passing `None` for
    /// `aerodrome_fee` yields this error, so no pool is written with a fake or
    /// zero fee and none is silently dropped. Canonical V2/V3/V4 fees come from
    /// the event or the spec's constant and never reach this arm.
    #[error(
        "Aerodrome pool {pool_address} needs a per-pool RPC fee resolution \
         (aerodrome_fee is None); the caller must resolve it before mapping"
    )]
    AerodromeFeeNeeded {
        /// The pool whose fee couldn't be resolved.
        pool_address: Address,
    },
}

/// Map a decoded `PoolCreated`/`Initialize` event to its DB `V*PoolRowInput`,
/// carrying the `exchange_id` context (which [`DecodedPoolCreated`] correctly
/// avoids — it's decode-pure). Pure (no RPC): an Aerodrome pool's fee is the
/// caller's on-chain answer, supplied through `aerodrome_fee` and ignored by
/// every non-Aerodrome family.
///
/// # Errors
///
/// Returns [`MapError::AerodromeFeeNeeded`] if the event is an Aerodrome pool
/// (V2 or V3) and `aerodrome_fee` is `None` (the caller did not resolve the fee).
pub fn map_pool_creation(
    spec: &ExchangeSpec,
    event: &DecodedPoolCreated,
    aerodrome_fee: Option<i64>,
) -> Result<PoolCreationToWrite, MapError> {
    match event {
        DecodedPoolCreated::V2(e) => {
            // Canonical V2: constant fee from the spec's `v2_fee_token`
            // (uniswap_v2: 3, pancakeswap_v2: 25, sushiswap_v2/swapbased_v2: 3).
            let fee = spec.v2_fee_token.unwrap_or(0);
            Ok(PoolCreationToWrite::V2 {
                exchange_id: spec.id,
                row: V2PoolRowInput {
                    address: e.pool_address,
                    token0_address: e.token0,
                    token1_address: e.token1,
                    fee_token0: fee,
                    fee_token1: fee,
                    stable: None,
                },
            })
        }
        DecodedPoolCreated::AerodromeV2(e) => {
            let fee = aerodrome_fee.ok_or(MapError::AerodromeFeeNeeded {
                pool_address: e.pool_address,
            })?;
            Ok(PoolCreationToWrite::V2 {
                exchange_id: spec.id,
                row: V2PoolRowInput {
                    address: e.pool_address,
                    token0_address: e.token0,
                    token1_address: e.token1,
                    fee_token0: fee,
                    fee_token1: fee,
                    stable: Some(e.stable),
                },
            })
        }
        DecodedPoolCreated::V3(e) => Ok(PoolCreationToWrite::V3 {
            exchange_id: spec.id,
            row: V3PoolRowInput {
                address: e.pool_address,
                token0_address: e.token0,
                token1_address: e.token1,
                fee: i64::from(e.fee),
                tick_spacing: i64::from(e.tick_spacing),
            },
        }),
        DecodedPoolCreated::AerodromeV3(e) => {
            let fee = aerodrome_fee.ok_or(MapError::AerodromeFeeNeeded {
                pool_address: e.pool_address,
            })?;
            Ok(PoolCreationToWrite::V3 {
                exchange_id: spec.id,
                row: V3PoolRowInput {
                    address: e.pool_address,
                    token0_address: e.token0,
                    token1_address: e.token1,
                    fee,
                    tick_spacing: i64::from(e.tick_spacing),
                },
            })
        }
        DecodedPoolCreated::V4(e) => Ok(PoolCreationToWrite::V4 {
            exchange_id: spec.id,
            row: V4PoolRowInput {
                pool_hash: B256::from(e.pool_id).to_string(),
                hooks: e.hooks,
                currency0_address: e.currency0,
                currency1_address: e.currency1,
                fee: i64::from(e.fee),
                tick_spacing: i64::from(e.tick_spacing),
            },
        }),
    }
}

/// The relational half of one chunk: the pool-creation upserts and the V3/V4
/// liquidity applies, written through the chunk's typed [`PoolChunkApply`]
/// (the `Transaction` the capability hands the apply) with no stamp and no
/// cursor write.
///
/// This is the chunk-atomicity invariant's enforcement point: every relational
/// write of the chunk goes through here on ONE connection, and the caller's
/// `Transaction` commit/rollback is the single point of durability. Any `?`
/// early-return (a `UNIQUE` violation, a decode failure, ...) leaves the
/// caller's `Transaction` uncommitted → it drops → the whole chunk reverts.
///
/// The cursor is the caller's: every scope's cursor, registry mirror, and fence
/// reconciliation are written through
/// [`degenbot_db::sync::PoolChunkTx`] after the same relational work,
/// in the same transaction.
///
/// # The RPC and the map compute live OUTSIDE this fn
///
/// The per-pool map compute + the on-chain-truth verification RPC run
/// in the pre-transaction read pass ([`compute_preverified_liquidity`] plus
/// the driver's gate), NOT here: zero RPC round trips (and none of the
/// per-pool read SELECTs for planned pools) sit between the caller's
/// `transaction()` open and its commit/drop. Every planned pool persists the
/// plan's DELTA (only the event-touched keys — dirty survivors upserted,
/// drained keys deleted by key, or the drained-pool complement delete-all when
/// the verified map is empty): one derivation per pool, so a gated run
/// persists exactly what the gate verified. A chunk-new plan carries the
/// sentinel `pool_id` 0 and the apply keys it to the id its own upsert
/// assigned. The fused dirty compute survives ONLY as the no-plan fallback
/// seam (the atomicity contract's `run_chunk`), where the just-upserted empty
/// row makes the dirty map the whole map. The chunk's cursor write is the
/// capability's compare-and-swap, so the restart invariant is structural: a
/// cursor that moved under the chunk refuses the whole commit.
///
/// # The V3 liquidity in-scope filter
///
/// The whole-chain V3 scan returns pools across ALL V3 exchanges. The
/// in-scope set is `specs_to_update` (the chunk's laggard subset). The
/// read pass applies the SAME filter pre-transaction; pools it filtered
/// out (unknown or out-of-scope) are skipped here with no in-transaction
/// fetch - their scope fetch moved pre-`BEGIN` with the rest of the pass.
///
/// # Errors
///
/// Returns [`DbError`](degenbot_db::DbError) on any write/query failure - the
/// caller drops the `Transaction` (rollback) on `Err`.
pub fn apply_chunk_relations(
    apply: &PoolChunkApply<'_>,
    chain_id: i64,
    specs_to_update: &[ExchangeSpec],
    inputs: &ChunkInputs,
    preverified: &PreVerifiedLiquidity,
) -> Result<ChunkWriteReport, degenbot_db::DbError> {
    let fn_started = Instant::now();
    let mut report = ChunkWriteReport::default();

    // 1. Pool creations - group by (exchange_id, family) + upsert per batch.
    upsert_pool_creations(
        apply,
        chain_id,
        specs_to_update,
        &inputs.pool_creations,
        &mut report,
    )?;

    // 2. V3 liquidity - in-scope filter per pool, then per-pool apply.
    //    The whole-chain scan grouped by emitter; the read pass already
    //    kept only in-scope pools (and computed their maps pre-transaction).
    //    Deterministic per-pool order: the map iteration is hashbrown-random,
    //    but each pool issues its own statements (the row-id read + persist on
    //    the planned path, the scope-filter fetch on the fallback path), so
    //    the chunk apply's statement sequence - and the row ids its upserts
    //    assign - must not depend on it (golden-capture replay, ADR-068
    //    D3/D6).
    let mut v3_pools: Vec<(Address, &Vec<LiquidityDelta>)> =
        inputs.v3_liquidity.iter().map(|(a, e)| (*a, e)).collect();
    v3_pools.sort_by_key(|(a, _)| *a);
    for (pool_address, events) in &v3_pools {
        // A planned pool persists its verified map's delta: the read pass's
        // compute SELECTs ran before `BEGIN`, not under the write lock, and
        // (gated) the map is the one the verify RPC checked.
        if let Some(plan) = preverified.v3.get(pool_address) {
            let keyed;
            let delta = if plan.is_new_pool {
                keyed =
                    plan.delta
                        .with_pool_id(chunk_new_v3_pool_id(apply, chain_id, *pool_address)?);
                &keyed
            } else {
                &plan.delta
            };
            apply.persist_v3_liquidity_delta(delta)?;
            report.liquidity_apply_count += 1;
            continue;
        }
        if in_scope_v3_creation_tick_spacing(pool_address, specs_to_update, &inputs.pool_creations)
            .is_none()
        {
            // Not planned and not created by this chunk: the read pass already
            // scope-filtered this pool (its fetch ran pre-transaction) and
            // found it unknown or out-of-scope - skip with no in-transaction
            // fetch (the fetch moved pre-`BEGIN`).
            continue;
        }
        // The no-plan fallback seam (the atomicity contract's `run_chunk`):
        // the row exists - the upsert above created it - so the dirty compute
        // over the just-upserted empty row is the whole map.
        let pool = apply.pool_row(*pool_address, chain_id)?;
        let in_scope = pool
            .as_ref()
            .and_then(|r| specs_to_update.iter().find(|s| s.id == r.exchange_id))
            .is_some();
        if !in_scope {
            continue; // pool belongs to an exchange not being updated this chunk
        }
        let compute_started = Instant::now();
        // The fallback seam's dirty compute — the base is the just-upserted
        // EMPTY row, so the dirty read (the touched keys' rows) is the whole
        // read and the delta is the whole write set. Byte-equal to the plan's
        // derivation (same empty base, same events, same spacing).
        let Some(delta) =
            apply.compute_v3_liquidity_delta(chain_id, &pool_address.to_checksum(None), events)?
        else {
            report.decode_compute_time += compute_started.elapsed();
            continue;
        };
        report.decode_compute_time += compute_started.elapsed();
        apply.persist_v3_liquidity_delta(&delta)?;
        report.liquidity_apply_count += 1;
    }

    // 3. V4 liquidity - per-pool apply (the V4 fetch is per-PoolManager,
    //    already per-exchange-scoped). Same split as the V3 loop.
    //    Deterministic per-pool order (same reason as the V3 loop above).
    let mut v4_pools: Vec<_> = inputs.v4_liquidity.iter().collect();
    v4_pools.sort_by_key(|(identity, _)| *identity);
    for (identity, events) in v4_pools {
        let (manager, pool_hash) = identity;
        if let Some(plan) = preverified
            .v4_by_manager
            .get(identity)
            .or_else(|| preverified.v4.get(pool_hash))
        {
            let keyed;
            let delta = if plan.is_new_pool {
                keyed = plan.delta.with_pool_id(chunk_new_v4_pool_id(
                    apply,
                    pool_hash,
                    inputs.pool_manager_chain,
                    *manager,
                )?);
                &keyed
            } else {
                &plan.delta
            };
            apply.persist_v4_liquidity_delta(delta)?;
            report.liquidity_apply_count += 1;
            continue;
        }
        if in_scope_v4_creation_tick_spacing(
            *manager,
            pool_hash,
            specs_to_update,
            &inputs.pool_creations,
        )
        .is_none()
        {
            // Not planned and not created by this chunk - the read pass
            // filtered it (its state fetch ran pre-transaction).
            continue;
        }
        let compute_started = Instant::now();
        // The fallback seam's dirty compute (the V4 mirror of the V3 arm
        // above).
        let Some(delta) = apply.compute_v4_liquidity_delta_for_manager(
            pool_hash,
            inputs.pool_manager_chain,
            *manager,
            events,
        )?
        else {
            report.decode_compute_time += compute_started.elapsed();
            continue;
        };
        report.decode_compute_time += compute_started.elapsed();
        apply.persist_v4_liquidity_delta(&delta)?;
        report.liquidity_apply_count += 1;
    }

    report.apply_time = fn_started
        .elapsed()
        .saturating_sub(report.decode_compute_time);

    Ok(report)
}

/// Group [`PoolCreationToWrite`]s by (`exchange_id`, family) + upsert each batch
/// bound to the chunk's transaction. V2 + Aerodrome V2 share the V2 row shape;
/// V3 (incl. Aerodrome V3) + V4 are distinct. Pools for exchanges not in the
/// chunk's in-scope set are skipped (defensive — the fetch phase filters too).
fn upsert_pool_creations(
    apply: &PoolChunkApply<'_>,
    chain_id: i64,
    specs_to_update: &[ExchangeSpec],
    pool_creations: &[PoolCreationToWrite],
    report: &mut ChunkWriteReport,
) -> Result<(), degenbot_db::DbError> {
    let mut v2_by_exchange: HashMap<i64, (String, i64, Vec<V2PoolRowInput>)> = HashMap::new();
    let mut v3_by_exchange: HashMap<i64, (String, i64, Vec<V3PoolRowInput>)> = HashMap::new();
    let mut v4_by_exchange: HashMap<i64, (String, i64, Vec<V4PoolRowInput>)> = HashMap::new();
    for creation in pool_creations {
        let Some(spec) = specs_to_update
            .iter()
            .find(|s| s.id == exchange_id_of(creation))
        else {
            continue;
        };
        match creation {
            PoolCreationToWrite::V2 { exchange_id, row } => {
                v2_by_exchange
                    .entry(*exchange_id)
                    .or_insert_with(|| (spec.name.clone(), spec.fee_denominator, Vec::new()))
                    .2
                    .push(row.clone());
            }
            PoolCreationToWrite::V3 { exchange_id, row } => {
                v3_by_exchange
                    .entry(*exchange_id)
                    .or_insert_with(|| (spec.name.clone(), spec.fee_denominator, Vec::new()))
                    .2
                    .push(row.clone());
            }
            PoolCreationToWrite::V4 { exchange_id, row } => {
                v4_by_exchange
                    .entry(*exchange_id)
                    .or_insert_with(|| (spec.name.clone(), spec.fee_denominator, Vec::new()))
                    .2
                    .push(row.clone());
            }
        }
    }
    for (exchange_id, (kind, fee_denominator, rows)) in v2_by_exchange {
        apply.upsert_v2_pools(chain_id, &kind, exchange_id, fee_denominator, &rows)?;
        report.pools_written += rows.len();
    }
    for (exchange_id, (kind, fee_denominator, rows)) in v3_by_exchange {
        apply.upsert_v3_pools(chain_id, &kind, exchange_id, fee_denominator, &rows)?;
        report.pools_written += rows.len();
    }
    for (exchange_id, (_, _, rows)) in v4_by_exchange {
        // V4 upserts `uniswap_v4_pools` keyed by the manager address (the
        // spec's `factory`), so the collected kind and denominator go unread:
        // V4 is `uniswap_v4` only, at the protocol's `1_000_000` denominator.
        apply.upsert_v4_pools(
            chain_id,
            &specs_to_update
                .iter()
                .find(|s| s.id == exchange_id)
                .map_or_default(|s| s.factory.to_checksum(None)),
            1_000_000,
            &rows,
        )?;
        report.pools_written += rows.len();
    }
    Ok(())
}

/// Extract the `exchange_id` from a [`PoolCreationToWrite`] (a small helper
/// to keep the in-scope lookup in [`apply_chunk_relations`] readable).
fn exchange_id_of(creation: &PoolCreationToWrite) -> i64 {
    match creation {
        PoolCreationToWrite::V2 { exchange_id, .. }
        | PoolCreationToWrite::V3 { exchange_id, .. }
        | PoolCreationToWrite::V4 { exchange_id, .. } => *exchange_id,
    }
}

// ── chunk in-scope / per-exchange fetch-range decision ────────────────────

/// The tick spacing of an in-scope V3 `PoolCreated` row for `pool_address`,
/// when this chunk's creations upsert it (the chunk-new-pool classifier:
/// the read pass and the apply must agree on which pools the chunk creates -
/// a pool both planned and created would double-persist).
fn in_scope_v3_creation_tick_spacing(
    pool_address: &Address,
    specs_to_update: &[ExchangeSpec],
    pool_creations: &[PoolCreationToWrite],
) -> Option<i64> {
    pool_creations.iter().find_map(|c| match c {
        PoolCreationToWrite::V3 { exchange_id, row }
            if row.address == *pool_address
                && specs_to_update.iter().any(|s| s.id == *exchange_id) =>
        {
            Some(row.tick_spacing)
        }
        _ => None,
    })
}

/// The V4 twin of [`in_scope_v3_creation_tick_spacing`], keyed by manager and PoolId.
fn in_scope_v4_creation_tick_spacing(
    manager: Address,
    pool_hash: &str,
    specs_to_update: &[ExchangeSpec],
    pool_creations: &[PoolCreationToWrite],
) -> Option<i64> {
    pool_creations.iter().find_map(|c| match c {
        PoolCreationToWrite::V4 { exchange_id, row }
            if row.pool_hash == pool_hash
                && specs_to_update
                    .iter()
                    .any(|s| s.id == *exchange_id && s.factory == manager) =>
        {
            Some(row.tick_spacing)
        }
        _ => None,
    })
}

/// The `pools.id` this chunk's V3 pool upsert assigned — the key a chunk-new
/// plan's delta persists under (the plan itself carries the sentinel 0: no row
/// existed when it was computed).
fn chunk_new_v3_pool_id(
    apply: &PoolChunkApply<'_>,
    chain_id: i64,
    pool_address: Address,
) -> Result<i64, degenbot_db::DbError> {
    apply
        .pool_row(pool_address, chain_id)?
        .map(|row| row.id)
        .ok_or_else(|| {
            degenbot_db::DbError::Decode(format!(
                "chunk-new pool {pool_address} has no row after this chunk's upsert"
            ))
        })
}

/// The V4 twin of [`chunk_new_v3_pool_id`]: the `managed_pools.id` this
/// chunk's V4 upsert assigned.
fn chunk_new_v4_pool_id(
    apply: &PoolChunkApply<'_>,
    pool_hash: &str,
    pool_manager_chain: i64,
    manager: Address,
) -> Result<i64, degenbot_db::DbError> {
    apply
        .v4_pool_update_state_for_manager(pool_hash, pool_manager_chain, manager)?
        .map(|state| state.pool_id)
        .ok_or_else(|| {
            degenbot_db::DbError::Decode(format!(
                "chunk-new pool {pool_hash} has no managed-pool row after this chunk's upsert"
            ))
        })
}

/// The pre-transaction read pass: compute every in-scope
/// pool's post-chunk liquidity state BEFORE the chunk `Transaction` opens.
/// The per-pool map SELECTs (the baseline's in-lock compute) and the per-pool
/// scope fetches run through the run handle's typed read doors - each takes the
/// connection's lock only for its own short synchronous read and drops it, and a
/// WAL reader takes no write lock - so the plans come back owned by the caller
/// and the verify RPC and the apply's persists run with the write lock free.
///
/// **The map read is the FULL map.** The per-chunk gate's contract is a
/// complete map vs chain, so every existing in-scope pool's read is the
/// full-map reconstitution + apply (`compute_v3/v4_liquidity_update_on_conn`)
/// and the delta is derived from it in memory (the projection is lossless:
/// the apply loop only ever mutates the event-touched keys).
///
/// Per V3 pool (address-sorted): a chunk-new pool (this chunk's creations
/// upsert it) has no committed base, so its planned map (empty base + events)
/// is what feeds the pre-transaction verify and what the apply persists (keyed
/// to the id its own upsert assigns).
/// An existing in-scope pool is scope-fetched + computed exactly as the
/// in-transaction path did - same SELECTs, moved out of the lock.
/// Unknown/out-of-scope pools are dropped here (the apply skips them without
/// re-fetching).
pub(crate) fn compute_preverified_liquidity(
    db: &PoolUpdaterDb<'_>,
    chain_id: i64,
    chunk_specs: &[ExchangeSpec],
    inputs: &ChunkInputs,
) -> Result<PreVerifiedLiquidity, degenbot_db::DbError> {
    let mut preverified = PreVerifiedLiquidity::default();

    let mut v3_pools: Vec<(Address, &Vec<LiquidityDelta>)> =
        inputs.v3_liquidity.iter().map(|(a, e)| (*a, e)).collect();
    v3_pools.sort_by_key(|(a, _)| *a);
    for (pool_address, events) in &v3_pools {
        if let Some(tick_spacing) =
            in_scope_v3_creation_tick_spacing(pool_address, chunk_specs, &inputs.pool_creations)
        {
            // Chunk-new pool: no committed base to read. The planned map
            // (empty base + events, sentinel `pool_id`) is what the
            // pre-transaction verify RPC checks and what the apply persists,
            // keyed to the id its upsert assigns.
            // The creation row carries the event's tick spacing (i64); the
            // map math is i32-keyed. A spacing outside i32 is a decode-
            // level impossibility - fail loud, never clamp.
            let spacing = i32::try_from(tick_spacing).map_err(|e| {
                degenbot_db::DbError::Decode(format!(
                    "pool {pool_address} creation tick_spacing {tick_spacing} out of i32: {e}"
                ))
            })?;
            let computed = DegenbotDb::compute_v3_liquidity_update_for_new_pool(spacing, events)?;
            let delta = derive_liquidity_delta_from_computed(&computed, events);
            preverified.v3.insert(
                *pool_address,
                PlannedLiquidityMap {
                    computed,
                    delta,
                    is_new_pool: true,
                },
            );
            continue;
        }
        let Some(pool) = db.pool_by_address(*pool_address, chain_id)? else {
            continue; // unknown pool - the apply skips it without re-fetching
        };
        if !chunk_specs.iter().any(|s| s.id == pool.exchange_id) {
            continue; // out-of-scope - the apply skips it too
        }
        // The gate consumes the FULL map: the full-map read + compute, with
        // the delta derived from it in memory.
        let Some(c) = db.v3_liquidity_update(chain_id, &pool_address.to_checksum(None), events)?
        else {
            continue;
        };
        let delta = derive_liquidity_delta_from_computed(&c, events);
        preverified.v3.insert(
            *pool_address,
            PlannedLiquidityMap {
                computed: c,
                delta,
                is_new_pool: false,
            },
        );
    }

    let mut v4_pools: Vec<_> = inputs.v4_liquidity.iter().collect();
    v4_pools.sort_by_key(|(identity, _)| *identity);
    for (identity, events) in v4_pools {
        let (manager, pool_hash) = identity;
        if let Some(tick_spacing) = in_scope_v4_creation_tick_spacing(
            *manager,
            pool_hash,
            chunk_specs,
            &inputs.pool_creations,
        ) {
            let spacing = i32::try_from(tick_spacing).map_err(|e| {
                degenbot_db::DbError::Decode(format!(
                    "pool_hash {pool_hash} creation tick_spacing {tick_spacing} out of i32: {e}"
                ))
            })?;
            let computed = DegenbotDb::compute_v4_liquidity_update_for_new_pool(spacing, events)?;
            let delta = derive_liquidity_delta_from_computed(&computed, events);
            preverified.v4_by_manager.insert(
                identity.clone(),
                PlannedLiquidityMap {
                    computed,
                    delta,
                    is_new_pool: true,
                },
            );
            continue;
        }
        let Some(c) = db.v4_liquidity_update_for_manager(
            pool_hash,
            inputs.pool_manager_chain,
            *manager,
            events,
        )?
        else {
            continue; // unknown managed pool - the apply skips it too
        };
        let delta = derive_liquidity_delta_from_computed(&c, events);
        preverified.v4_by_manager.insert(
            identity.clone(),
            PlannedLiquidityMap {
                computed: c,
                delta,
                is_new_pool: false,
            },
        );
    }

    Ok(preverified)
}

/// The pre-transaction verify gate: compare each planned map against
/// on-chain truth at `block_number` with NO lock held (the read pass's guard
/// is long dropped by the time this runs). A non-empty divergence list
/// surfaces [`RunError::Verification`] - the chunk transaction never opens,
/// so the observable RED contract (error raised, zero rows written, stamp
/// unadvanced) holds with the RPC out of the lock. Per-pool order is the
/// read pass's sorted order (the in-transaction gate's relative order).
pub(crate) fn verify_precomputed_maps(
    provider: &AlloyProvider,
    rt: &'static tokio::runtime::Runtime,
    block_number: u64,
    preverified: &PreVerifiedLiquidity,
    inputs: &ChunkInputs,
) -> Result<(), RunError> {
    let mut v3_addrs: Vec<&Address> = preverified.v3.keys().collect();
    v3_addrs.sort();
    for addr in v3_addrs {
        let plan = &preverified.v3[addr];
        gate_liquidity_map_on_chain(
            rt,
            provider,
            &addr.to_checksum(None),
            LiquidityMapTarget::V3(*addr),
            &plan.computed,
            block_number,
        )?;
    }
    let mut v4_identities: Vec<_> = preverified.v4_by_manager.keys().collect();
    v4_identities.sort();
    for identity in v4_identities {
        let (pool_manager_address, pool_hash) = identity;
        let plan = &preverified.v4_by_manager[identity];
        let emitting_manager = inputs
            .v4_manager_addresses
            .get(identity)
            .copied()
            .ok_or_else(|| {
                RunError::Provider(ProviderError::DecodingError {
                    message: format!("v4 verify: no PoolManager address for identity {identity:?}"),
                })
            })?;
        if emitting_manager != *pool_manager_address {
            return Err(RunError::Provider(ProviderError::DecodingError {
                message: format!(
                    "v4 verify: PoolManager attribution {emitting_manager} does not match {pool_manager_address}"
                ),
            }));
        }
        let pool_id = B256::from_str(pool_hash).map_err(|e| ProviderError::DecodingError {
            message: format!("v4 verify: bad pool_hash {pool_hash:?}: {e}"),
        })?;
        gate_liquidity_map_on_chain(
            rt,
            provider,
            pool_hash,
            LiquidityMapTarget::V4 {
                pool_manager: *pool_manager_address,
                pool_id,
            },
            &plan.computed,
            block_number,
        )?;
    }
    Ok(())
}

// ── the outer chunk loop (RPC-bound; integration-tested) ─────────────────

/// How a run ended.
///
/// A cooperative cancel is a TERMINAL OUTCOME of a successful run, not a
/// failure: the chunks it committed are durable and the report carries them
/// (`docs/architecture/chunk-atomicity.md`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RunTerminal {
    /// The run advanced every in-scope exchange to the requested target.
    #[default]
    Completed,
    /// The `cancel` flag was set at a chunk boundary. The committed chunks
    /// stay durable; no further chunk's writes were started.
    Cancelled,
    /// The run stopped before completion for an administrative reason (a
    /// bootstrap batch limit, or pools left unprocessed with no marker):
    /// neither completion nor an operator cancel. Committed work stays
    /// durable; a rerun resumes it.
    Stopped,
}

impl RunTerminal {
    /// The pool shell's rendering of one [`RunStop`]. Only an operator's cancel is
    /// distinguishable at this seam, so every other stop is the run's completion.
    #[must_use]
    pub const fn of(stop: RunStop) -> Self {
        match stop {
            RunStop::Cancelled => Self::Cancelled,
            RunStop::Completed | RunStop::Stopped(_) => Self::Completed,
        }
    }

    /// The wire spelling (completed / cancelled / stopped) the shell seams report.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Stopped => "stopped",
        }
    }
}

/// The final report from a [`run_pool_update`] run.
#[derive(Debug, Default, Clone, Copy)]
pub struct UpdateReport {
    /// The chain advanced.
    pub chain_id: i64,
    /// The first block processed (inclusive).
    pub from_block: u64,
    /// The requested target block — the run's upper bound, whether or not the
    /// run reached it. Durable progress is [`Self::committed_through`].
    pub to_block: u64,
    /// The terminal outcome. [`RunTerminal::Cancelled`] means the run stopped
    /// cooperatively at a chunk boundary with its committed work intact.
    pub terminal: RunTerminal,
    /// The highest chunk end this run committed, or `0` when no chunk
    /// committed. Never overstates progress: a cancelled run reports the last
    /// durable chunk, not [`Self::to_block`].
    pub committed_through: u64,
    /// Total chunks committed.
    pub chunks_committed: usize,
    /// Total pools written across all chunks.
    pub total_pools_written: usize,
    /// Total per-pool liquidity applies across all chunks.
    pub total_liquidity_applies: usize,
}

/// Which disaster door suspect state routes to (ADR-111 D15).
///
/// The gate ROUTES to the door; it never repairs, rebases, or rewrites the rows
/// it found, and the reset itself is the operator's decision, not the run's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetDoor {
    /// The pool family's door: ONE exchange at a time, never every exchange.
    Pool {
        /// The chain whose committed map is suspect.
        chain_id: i64,
        /// The exchanges whose committed map the pass read.
        exchange_ids: Vec<i64>,
    },
}

impl std::fmt::Display for ResetDoor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pool {
                chain_id,
                exchange_ids,
            } => {
                let named: Vec<String> = exchange_ids
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect();
                write!(
                    formatter,
                    "the pool reset door for chain {chain_id} — one exchange at a time \
                     (exchanges [{}]); it purges that exchange's committed map and the next run \
                     takes the cold-boot path",
                    named.join(", ")
                )
            }
        }
    }
}

/// An error from [`run_pool_update`].
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// A DB error (open / spec load / chunk write / commit).
    #[error("database error: {0}")]
    Db(#[from] degenbot_db::DbError),
    /// An RPC error (block tip / log fetch).
    #[error("rpc error: {0}")]
    Provider(#[from] ProviderError),
    /// A tokio runtime build failure.
    #[error("runtime error: {0}")]
    Runtime(#[from] std::io::Error),
    /// The pre-commit on-chain-truth gate (Full per-pool verification) found
    /// divergences: the chunk's transaction was rolled back + the exchange's
    /// `last_update_block` was NOT advanced (the restart-invariant holds — the
    /// next run re-processes the same chunk). Carries the diverging pool's
    /// identifier + the verify-at block + the named divergence list (empty
    /// would be GREEN). Mirrors the aave `RunError::Verification`.
    #[error(
        "verification failed for pool {pool:?} at block {block_number} — see divergences field"
    )]
    Verification {
        /// The diverging pool's identifier — V3 checksummed address, V4 `pool_hash` hex.
        pool: String,
        /// The block number the on-chain truth was read at (= `chunk_end`).
        block_number: u64,
        /// The named, bisect-able divergences (empty = GREEN).
        divergences: Vec<LiquidityDivergence>,
    },
    /// The first-run pass over INHERITED data found a difference (ADR-111
    /// D13/D14, Q18): every row it read was written before the gate existed, so
    /// the difference is suspect state, not this run's writes. The run stops
    /// with the exact differences recorded and the typed reset-door route — it
    /// never rewrites the old rows to make its own gate pass.
    #[error(
        "inherited map suspect at block {block_number} — route: {reset}; see divergences field"
    )]
    InheritedMapSuspect {
        /// The inherited tip the maps were read at.
        block_number: u64,
        /// The exact differences, per diverging pool (empty would be GREEN).
        divergences: Vec<PoolMapDivergence>,
        /// The disaster door that owns the decision.
        reset: ResetDoor,
    },
    /// A V2 cold-start snapshot could not initialize at the run's target.
    #[error("snapshot initialization: {0}")]
    Bootstrap(#[from] crate::bootstrap::BootstrapError),
    /// The run's target was refused (ADR-111 D2): a target above the observed
    /// ceiling, an endpoint that cannot answer `finalized`, a failed
    /// `finalized` observation, or a malformed tag. No fallback target exists.
    #[error("block target: {0}")]
    Target(#[from] BlockTargetError),
    /// The run was refused before it advanced anything: a stored cursor state
    /// the driver cannot continue forward from, a held fence, or a competing
    /// scope owner. Nothing was written.
    #[error("coordination: {0}")]
    Sync(#[from] SyncError),
    /// The injected endpoint is not the run's chain: the run-scoped binding
    /// refused it before any chunk evidence, so nothing was fetched or written.
    #[error("chain evidence: {0}")]
    Chain(#[from] ChainEvidenceError),
}

/// A V4 replay update's refusal/failure, kept separate from [`RunError`] so
/// the forward engine's error taxonomy stays closed. Every message is
/// endpoint-free: the archive URL is never stored or rendered.
#[derive(Debug, thiserror::Error)]
pub enum V4ReplayRunError {
    /// The request was refused before any scan or bootstrap ran (missing
    /// validated V4 manifest window, several managers, a target below the
    /// registry pin, or no file-backed main database).
    #[error("v4 replay refused: {0}")]
    ReplayRefusal(String),
    /// The replay sidecar refused a create/open/read.
    #[error("v4 replay sidecar: {0}")]
    ReplaySidecar(#[from] V4ReplayError),
    /// The archive scan stopped loudly; committed ranges stay durable and
    /// the offending range stays uncovered for the next run.
    #[error("v4 replay scan: {0}")]
    ReplayScan(#[from] crate::v4_replay::V4ReplayScanError),
    /// The post-scan sampled digest audit refused: a refetched range did
    /// not reproduce its stored digest or log count (or could not be
    /// refetched at all), so no bootstrap ran on unaudited ranges.
    #[error("v4 replay digest audit: {0}")]
    ReplayDigest(#[from] V4ReplayDigestError),
    /// A database read/write failed.
    #[error("database error: {0}")]
    Db(#[from] degenbot_db::DbError),
    /// The bootstrap at the pin failed.
    #[error("snapshot initialization: {0}")]
    Bootstrap(#[from] crate::bootstrap::BootstrapError),
    /// The forward continuation (or another composed entry) failed.
    #[error("{0}")]
    Run(#[from] RunError),
}

impl V4ReplayRunError {
    /// Fold this error into the forward engine's [`RunError`] for shells that
    /// render one failure type: refusals and replay faults become a typed
    /// invalid-params failure carrying only the endpoint-free message.
    #[must_use]
    pub fn into_run_error(self) -> RunError {
        match self {
            Self::Run(error) => error,
            Self::Bootstrap(error) => RunError::Bootstrap(error),
            Self::Db(error) => RunError::Db(error),
            other => RunError::Provider(ProviderError::InvalidParams {
                message: other.to_string(),
            }),
        }
    }
}

/// The driver's refusal as this crate's error type: the target, coordination,
/// and chain classes keep their own variants, and a shared-pipeline failure
/// stays the failure it already was.
impl From<crate::backfill::PoolSyncError> for RunError {
    fn from(error: crate::backfill::PoolSyncError) -> Self {
        use crate::backfill::PoolSyncError;
        match error {
            PoolSyncError::Bootstrap(error) => Self::Bootstrap(error),
            PoolSyncError::Target(error) => Self::Target(error),
            PoolSyncError::Sync(error) => Self::Sync(error),
            PoolSyncError::Chain(error) => Self::Chain(error),
            PoolSyncError::Run(error) => error,
        }
    }
}

/// Run the forward pool backfill for `chain_id`, advancing every active
/// exchange's cursor to `to_block` — or to the finalized-bounded default
/// ceiling `min(finalized, latest - reorg horizon)` when no target is named.
///
/// See the [module docs](self) for the chunk-atomicity invariants + the
/// shared-runtime constraint (D2: do NOT call from within any tokio runtime
/// context).
///
/// # Arguments
///
/// - `db` — the run's write handle (`PoolUpdaterDb`): it owns the ONE
///   connection the run's reads and its chunk commits use, and it names the
///   file the run advances (already migrated to the Rust-owned schema; the run
///   does NOT migrate).
/// - `chain_id` — the chain to advance.
/// - `to_block` — `Some(n)` to advance to exactly block `n`; `None` for the
///   finalized-bounded default target, never the bare tip.
/// - `chunk_size` — blocks per chunk (the batch the chunk's single
///   transaction covers).
/// - `max_block_range` — the widest block range a single `eth_getLogs`
///   request may span (the `MAX_BLOCKS_PER_REQUEST` clamp), independent
///   of `chunk_size`: a chunk wider than this is fetched as several
///   `max_block_range`-sized requests: the per-request clamp
///   (`fetch_logs_retrying`'s `max_blocks_per_request`),
///   so an operator can point the run at a public RPC with a tighter
///   `eth_getLogs` range limit without shrinking the commit chunk.
/// - `provider` — the already-built [`AlloyProvider`] the whole run is
///   driven over (ADR-068 D5: injection, not an internal build). The CLI and
///   Python shells construct the live transport from their `rpc_url` in a
///   thin wrapper; an offline replay constructs a cassette provider instead.
/// - `cancel` — set to `true` to cooperatively stop at the next chunk boundary.
/// - `progress` — the per-chunk progress sink (use [`NoProgress`] for silent).
/// - `verify_all_interval` — the additional market-wide verification interval.
/// - `verify_all_at_completion` — run the market-wide verification on the
///   run's final chunk.
///
/// Every run verifies: the pre-commit on-chain-truth gate runs over each
/// chunk's planned maps before its persist commits, and a divergence rolls
/// back the chunk + surfaces [`RunError::Verification`].
///
/// # Errors
///
/// Returns [`RunError`] on a refusal or failure (the in-flight chunk is
/// rolled back before returning — the committed chunks stay durable). A
/// `cancel` flag set at a chunk boundary is NOT an error: the returned report
/// carries [`RunTerminal::Cancelled`] and the progress the run committed.
#[expect(clippy::too_many_arguments)]
pub fn run_pool_update(
    db: &PoolUpdaterDb<'_>,
    chain_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    provider: AlloyProvider,
    cancel: Arc<AtomicBool>,
    progress: Arc<dyn ProgressSink>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
) -> Result<UpdateReport, RunError> {
    run_pool_update_with_registry(
        db,
        chain_id,
        to_block,
        chunk_size,
        max_block_range,
        provider,
        cancel,
        progress,
        verify_all_interval,
        verify_all_at_completion,
        &crate::registry::DiscoveredPoolSets::default(),
    )
}

/// The provider-injected update entry with externally discovered registries
/// available to non-enumerable V3 factories and V4 PoolManagers (schema v2).
///
/// # Errors
///
/// Returns the same driver, coordination, RPC, verification, and database
/// errors as [`run_pool_update`].
#[expect(clippy::too_many_arguments)]
pub fn run_pool_update_with_registry(
    db: &PoolUpdaterDb<'_>,
    chain_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    provider: AlloyProvider,
    cancel: Arc<AtomicBool>,
    progress: Arc<dyn ProgressSink>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
    registry: &crate::registry::DiscoveredPoolSets,
) -> Result<UpdateReport, RunError> {
    let spec = crate::backfill::PoolSyncSpec {
        chain_id,
        stopping: to_block.map_or_else(StoppingPolicy::update_now, StoppingPolicy::update_at),
        chunk_size,
        max_block_range,
        max_chunks: None,
        verify_all_interval,
        verify_all_at_completion,
        cancel,
        progress,
        provider,
        now_ms: acquisition_ms(),
        poll_ms: 0,
        checkpoint_cadence: 0,
    };
    let report = crate::backfill::run_pool_sync_with_registry(db, spec, registry)?;
    let stop = RunStop::of(report.outcome);
    Ok(update_report(report, stop))
}

/// Default replay sidecar byte cap for a freshly created sidecar: 200 GiB.
/// An existing sidecar keeps the cap it was created with (the stored cap is
/// the better config and is never rewritten on open).
pub const V4_REPLAY_DEFAULT_SIDECAR_CAP_BYTES: u64 = 200 * 1024 * 1024 * 1024;

/// Default replay scan workers (the scanner's production posture).
pub const V4_REPLAY_DEFAULT_WORKERS: usize = crate::v4_replay::DEFAULT_WORKERS;

/// Default replay scan request rate (the scanner's production posture).
pub const V4_REPLAY_DEFAULT_REQUESTS_PER_SECOND: u32 = crate::v4_replay::MAX_REQUESTS_PER_SECOND;

/// Options for [`run_pool_update_with_v4_replay`]: the archive endpoint the
/// scan reads `ModifyLiquidity` logs from, plus the scanner/bootstrap bounds.
/// The archive provider is only ever used for replay logs; every other read
/// of the run stays on the pruned provider. No URL is stored or logged.
pub struct V4ReplayOptions {
    /// The archive-capable endpoint provider used only for replay logs.
    pub archive_provider: AlloyProvider,
    /// Scan workers; `0` selects the default (4, hard-capped by the scanner).
    pub workers: usize,
    /// Global scan requests/second; `None` is unpaced (scripted/offline).
    pub max_requests_per_second: Option<u32>,
    /// First scan tile width in blocks; `0` selects the scanner default.
    pub initial_tile_blocks: u64,
    /// Bounded-soak scan limit: stop issuing archive requests after this
    /// many requests and report the sidecar incomplete without running the
    /// bootstrap. `None` scans to completion.
    pub scan_range_limit: Option<usize>,
    /// Byte cap for a freshly created sidecar (200 GiB by default).
    pub max_sidecar_bytes: u64,
    /// Bootstrap batch size (pools per writer transaction); `0` selects
    /// [`crate::bootstrap::BOOTSTRAP_BATCH_SIZE`].
    pub batch_size: usize,
}

impl V4ReplayOptions {
    /// The production posture: 4 workers, 5 requests/second, 200 GiB cap.
    #[must_use]
    pub fn new(archive_provider: AlloyProvider) -> Self {
        Self {
            archive_provider,
            workers: V4_REPLAY_DEFAULT_WORKERS,
            max_requests_per_second: Some(V4_REPLAY_DEFAULT_REQUESTS_PER_SECOND),
            initial_tile_blocks: 0,
            scan_range_limit: None,
            max_sidecar_bytes: V4_REPLAY_DEFAULT_SIDECAR_CAP_BYTES,
            batch_size: 0,
        }
    }
}

/// What a replay update run did: the scan, the bootstrap, and the forward
/// continuation past the pin (when the run named a later target).
#[derive(Debug)]
pub enum V4ReplayRunOutcome {
    /// The sidecar completed (or already was complete), verification and
    /// bootstrap ran at the pin, and any forward target past the pin was
    /// adopted. `bootstrap` is `None` only when the V4 exchange marker
    /// already stood at the pin, so there was nothing left to bootstrap.
    Bootstrapped {
        /// The scan this run performed; `None` when the sidecar was already
        /// complete and scanning was skipped.
        scan: Option<V4ReplayReport>,
        /// The bootstrap report, when a bootstrap ran.
        bootstrap: Option<crate::bootstrap::PoolBootstrapReport>,
        /// The forward update past the pin, when the target named one.
        forward: Option<UpdateReport>,
    },
    /// A bounded scan stopped before completion: the sidecar holds the
    /// committed ranges, the gaps remain for the next run, and no bootstrap
    /// writer was acquired or batch committed.
    ScanIncomplete {
        /// First block of the replay window.
        from_block: u64,
        /// Pinned last block of the replay window.
        pin_block: u64,
        /// Ranges the sidecar holds in total after the bounded stop.
        committed_ranges: usize,
        /// Uncovered intervals remaining in the pinned window.
        gaps: usize,
        /// The stop was the run's cooperative cancel (one SIGINT), not the
        /// bounded scan limit.
        cancelled: bool,
    },
}

/// Derive the replay sidecar identity from a validated manifest window and
/// target: `coverage.fromBlock` (preserved on the registry setters) is both
/// the deploy and from block, the manifest target block/hash is the pin, and
/// the chain/PoolManager/topic come from the run, the registry key, and the
/// decoder leaf respectively. No second deployment input is asked for.
///
/// # Errors
///
/// [`V4ReplayRunError::ReplayRefusal`] for an unrepresentable chain id,
/// [`RunError::ReplaySidecar`] for inverted identity bounds.
pub fn v4_replay_identity(
    chain_id: i64,
    manager: Address,
    window: DiscoveredReplayWindow,
    target_block: u64,
    target_hash: B256,
) -> Result<ReplayIdentity, V4ReplayRunError> {
    let chain = u64::try_from(chain_id).map_err(|_| {
        V4ReplayRunError::ReplayRefusal(format!(
            "chain id {chain_id} cannot name a V4 replay identity"
        ))
    })?;
    Ok(ReplayIdentity::new(
        chain,
        manager,
        V4_MODIFY_LIQUIDITY_TOPIC,
        window.from_block,
        window.from_block,
        target_block,
        target_hash,
    )?)
}

/// A scan transport bounded by a request count: past the limit it answers a
/// non-retryable fault (no URL, no server text) so the scanner stops loudly
/// with the current claim uncovered, and the caller reports the sidecar
/// incomplete instead of entering the bootstrap.
/// Past the limit the bounded transport answers the scanner module's
/// explicit scan-limit fault ([`SCAN_LIMIT_MESSAGE`] at
/// [`INVALID_FILTER_CODE`]); `is_scan_limit_refusal` identifies exactly
/// that pair, so the two spellings can never drift apart.
/// Scan-liveness cadence: one progress report per this many issued requests.
const REPLAY_SCAN_PROGRESS_EVERY_REQUESTS: usize = 64;

struct BoundedReplayTransport {
    inner: Arc<dyn ReplayLogTransport>,
    limit: Option<usize>,
    issued: AtomicUsize,
    chain_id: i64,
    progress: Arc<dyn ProgressSink>,
}

impl ReplayLogTransport for BoundedReplayTransport {
    fn fetch_modify_liquidity_logs(&self, range: BlockRange) -> ReplayLogFuture<'_> {
        let issued = self
            .issued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if issued % REPLAY_SCAN_PROGRESS_EVERY_REQUESTS == 0 {
            // Liveness only: the scanner commits ranges in the sidecar after
            // this fetch returns, so this reports requests issued and the
            // range being fetched, never a fabricated commit.
            self.progress.report_chunk(&ChunkProgress {
                chain_id: self.chain_id,
                chunk_start: range.start,
                chunk_end: range.end,
                pools_written: 0,
                liquidity_apply_count: 0,
                committed: false,
                is_final: false,
                fetch_time: Duration::ZERO,
                decode_compute_time: Duration::ZERO,
                verify_time: Duration::ZERO,
                apply_time: Duration::ZERO,
                write_lock_hold_time: Duration::ZERO,
            });
        }
        if let Some(limit) = self.limit {
            if issued > limit {
                return Box::pin(async {
                    LogRangeOutcome::RpcFault {
                        code: INVALID_FILTER_CODE,
                        message: SCAN_LIMIT_MESSAGE.to_owned(),
                    }
                });
            }
        }
        self.inner.fetch_modify_liquidity_logs(range)
    }
}

/// Forward bootstrap/verifier progress (committed batches, with pool and
/// liquidity-map counts) to the run's chunk-progress sink, so a shell that
/// installs a real sink observes the replay bootstrap leg instead of silence.
/// Enumeration legs carry no block range, so they stay unreported here; the
/// verifier pre-phase completion line is emitted by the bootstrap itself.
struct BootstrapProgressBridge {
    inner: Arc<dyn ProgressSink>,
}

struct ReplayScanProgressBridge {
    chain_id: i64,
    inner: Arc<dyn ProgressSink>,
}

impl crate::v4_replay::V4ReplayProgressSink for ReplayScanProgressBridge {
    fn range_committed(&self, checkpoint: &degenbot_db::v4_replay_sidecar::RangeCheckpoint) {
        self.inner.report_chunk(&ChunkProgress {
            chain_id: self.chain_id,
            chunk_start: checkpoint.range_start,
            chunk_end: checkpoint.range_end,
            pools_written: 0,
            liquidity_apply_count: 0,
            committed: true,
            is_final: false,
            fetch_time: Duration::ZERO,
            decode_compute_time: Duration::ZERO,
            verify_time: Duration::ZERO,
            apply_time: Duration::ZERO,
            write_lock_hold_time: Duration::ZERO,
        });
    }
}

impl crate::bootstrap::BootstrapSink for BootstrapProgressBridge {
    fn report_replay_verification(
        &self,
        progress: &crate::v4_replay_verify::V4ReplayVerifyProgress,
    ) {
        self.inner.report_replay_verification(progress);
    }

    fn report_batch(&self, batch: &crate::bootstrap::BootstrapBatch) {
        self.inner.report_chunk(&ChunkProgress {
            chain_id: batch.chain_id,
            chunk_start: batch.block,
            chunk_end: batch.block,
            pools_written: batch.pools_committed,
            liquidity_apply_count: batch.liquidity_maps_committed,
            committed: true,
            is_final: batch.pools_remaining == 0,
            fetch_time: Duration::ZERO,
            decode_compute_time: Duration::ZERO,
            verify_time: Duration::ZERO,
            apply_time: Duration::ZERO,
            write_lock_hold_time: Duration::ZERO,
        });
    }
}

/// Whether a scan error is the bounded transport's own scan-limit refusal:
/// the only error shape that becomes a ScanIncomplete outcome. Every other
/// (genuine) scan error propagates even if the limit also tripped, so the
/// operator sees the real failure first.
fn is_scan_limit_refusal(error: &V4ReplayScanError) -> bool {
    crate::v4_replay::is_scan_limit_refusal(error)
}

/// Outcome of the post-scan digest audit: either the whole sample verified
/// against the stored checkpoints, or the run's cancel flag rose at a sample
/// boundary and the audit stopped without a verdict on the remaining ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestAuditOutcome {
    /// Every sampled range refetched to its stored digest and log count.
    Verified {
        /// Ranges audited.
        ranges_verified: u64,
        /// Logs re-validated across the sample.
        logs_verified: u64,
    },
    /// Cancel rose before a sample range was fetched; no bootstrap may run.
    Cancelled,
}

/// Cap on the post-scan digest-audit sample: at most this many committed
/// ranges are refetched per run, whatever the window size.
const DIGEST_AUDIT_SAMPLE_MAX: usize = 20;
/// Slots of the digest-audit sample reserved for the highest-log ranges;
/// the remaining slots spread deterministically over the remaining ranges.
const DIGEST_AUDIT_HIGHEST_LOG: usize = 10;

/// Choose the bounded digest-audit sample from committed checkpoints:
/// every range when there are at most DIGEST_AUDIT_SAMPLE_MAX, else the
/// DIGEST_AUDIT_HIGHEST_LOG highest-log ranges (ties by range order) plus
/// an evenly spread selection over the remaining ranges, endpoints
/// included. The result is in range order and duplicate-free, and because
/// it reads the sidecar's full checkpoint list it covers ranges committed
/// by resumed runs as well as ranges this run scanned.
fn digest_audit_sample(checkpoints: &[RangeCheckpoint]) -> Vec<BlockRange> {
    let mut ordered: Vec<&RangeCheckpoint> = checkpoints.iter().collect();
    ordered.sort_by_key(|checkpoint| (checkpoint.range_start, checkpoint.range_end));
    let to_range = |checkpoint: &RangeCheckpoint| BlockRange {
        start: checkpoint.range_start,
        end: checkpoint.range_end,
    };
    if ordered.len() <= DIGEST_AUDIT_SAMPLE_MAX {
        return ordered.into_iter().map(to_range).collect();
    }
    let mut by_logs: Vec<usize> = (0..ordered.len()).collect();
    by_logs.sort_by(|&left, &right| {
        ordered[right].logs.cmp(&ordered[left].logs).then_with(|| {
            (ordered[left].range_start, ordered[left].range_end)
                .cmp(&(ordered[right].range_start, ordered[right].range_end))
        })
    });
    let mut chosen = vec![false; ordered.len()];
    for &index in by_logs.iter().take(DIGEST_AUDIT_HIGHEST_LOG) {
        chosen[index] = true;
    }
    let spread_slots = DIGEST_AUDIT_SAMPLE_MAX - DIGEST_AUDIT_HIGHEST_LOG;
    let candidates: Vec<usize> = (0..ordered.len()).filter(|index| !chosen[*index]).collect();
    if spread_slots == 1 {
        chosen[candidates[candidates.len() / 2]] = true;
    } else {
        for slot in 0..spread_slots {
            let position = slot * (candidates.len() - 1) / (spread_slots - 1);
            chosen[candidates[position]] = true;
        }
    }
    ordered
        .iter()
        .zip(chosen.iter())
        .filter(|(_, keep)| **keep)
        .map(|(checkpoint, _)| to_range(checkpoint))
        .collect()
}

/// Audit the sampled committed ranges against their stored digests through
/// the given transport (the same archive-log transport the scan used),
/// pacing refetches at the scan's request rate and honouring cancel at
/// every sample boundary. Any digest or log-count mismatch, missing
/// checkpoint, or failed refetch propagates as the typed audit refusal;
/// a cancel returns DigestAuditOutcome::Cancelled instead, so the caller
/// can report the cancelled run without ever entering the bootstrap.
async fn audit_sampled_range_digests(
    sidecar: &V4ReplaySidecar,
    transport: Arc<dyn ReplayLogTransport>,
    sample: &[BlockRange],
    cancel: &AtomicBool,
    max_requests_per_second: Option<u32>,
) -> Result<DigestAuditOutcome, V4ReplayDigestError> {
    let mut pacer = match max_requests_per_second {
        Some(requests_per_second) => RatePacer::enforced(requests_per_second),
        None => RatePacer::unpaced(),
    };
    let epoch = Instant::now();
    let mut ranges_verified = 0_u64;
    let mut logs_verified = 0_u64;
    for range in sample {
        if cancel.load(Ordering::Acquire) {
            return Ok(DigestAuditOutcome::Cancelled);
        }
        let now_nanos = u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let wait = pacer.reserve(now_nanos);
        if wait > 0 {
            tokio::time::sleep(Duration::from_nanos(wait)).await;
            if cancel.load(Ordering::Acquire) {
                return Ok(DigestAuditOutcome::Cancelled);
            }
        }
        let report =
            verify_range_digests(sidecar, Arc::clone(&transport), std::slice::from_ref(range))
                .await?;
        ranges_verified += report.ranges_verified;
        logs_verified += report.logs_verified;
    }
    Ok(DigestAuditOutcome::Verified {
        ranges_verified,
        logs_verified,
    })
}

/// Run a `pool update` whose V4 cold bootstrap is sourced from an archive
/// `ModifyLiquidity` replay instead of the bitmap reader (the default).
///
/// The sidecar lives at `v4_replay_sidecar_path(main_db)`: created under the
/// manifest-derived identity when absent, opened and identity-checked when
/// present (a mismatch is refused, never reset). While its status is not
/// complete the archive scan runs to completion (or to the bounded soak
/// limit, which reports [`V4ReplayRunOutcome::ScanIncomplete`] without
/// acquiring the bootstrap writer); a complete sidecar skips scanning and
/// goes straight to verification/bootstrap. The bootstrap pins the
/// sidecar/registry target block explicitly, so a newer finalized ceiling
/// can never trigger the replay `RunBlock` refusal. A target past the pin
/// then continues forward through the ordinary update engine.
///
/// # Errors
///
/// [`V4ReplayRunError::ReplayRefusal`] before any scan when the registry names no
/// (or several) V4 replay windows, the target sits below the pin, or the
/// database has no file to derive the sidecar path from; otherwise the
/// sidecar, scan, bootstrap, and forward refusals of the composed entries.
/// No error string carries the archive endpoint.
#[expect(clippy::too_many_arguments)]
pub fn run_pool_update_with_v4_replay(
    db: &PoolUpdaterDb<'_>,
    chain_id: i64,
    to_block: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    provider: AlloyProvider,
    options: V4ReplayOptions,
    cancel: Arc<AtomicBool>,
    progress: Arc<dyn ProgressSink>,
    verify_all_interval: Option<u64>,
    verify_all_at_completion: bool,
    registry: &crate::registry::DiscoveredPoolSets,
) -> Result<V4ReplayRunOutcome, V4ReplayRunError> {
    let (manager, window) = match registry.v4_replay_windows().as_slice() {
        [(manager, window)] => (*manager, *window),
        [] => {
            return Err(V4ReplayRunError::ReplayRefusal(
                "v4 replay requires a validated V4 registry manifest stating a coverage window; supply --registry-manifest".to_owned(),
            ));
        }
        windows => {
            return Err(V4ReplayRunError::ReplayRefusal(format!(
                "v4 replay names exactly one PoolManager per run; the manifest windows cover {} managers",
                windows.len()
            )));
        }
    };
    let identities = registry.identities_for_factory(manager).ok_or_else(|| {
        V4ReplayRunError::ReplayRefusal(format!(
            "v4 replay registry window for PoolManager {manager} carries no identity set"
        ))
    })?;
    let pin_block = identities.target_block;
    let pin_hash = identities.target_hash;
    if let Some(to) = to_block {
        if to < pin_block {
            return Err(V4ReplayRunError::ReplayRefusal(format!(
                "the update target {to} sits below the registry pin {pin_block}; a replay bootstraps at its pin"
            )));
        }
    }
    // Cheap registry-vs-window sweep BEFORE the sidecar is opened or any
    // archive byte is fetched: a pool created before the window, a duplicate
    // identity, or out-of-domain spacing fails here, not after a full scan.
    registry
        .validate_v4_replay_window(manager, window)
        .map_err(|error| {
            V4ReplayRunError::ReplayRefusal(format!(
                "v4 replay registry refused before any scan or sidecar open: {error}"
            ))
        })?;
    let identity = v4_replay_identity(chain_id, manager, window, pin_block, pin_hash)?;
    let main_db = db.main_database_file().ok_or_else(|| {
        V4ReplayRunError::ReplayRefusal(
            "v4 replay needs a file-backed main database to derive the sidecar path".to_owned(),
        )
    })?;
    let sidecar_path = v4_replay_sidecar_path(main_db);
    let mut sidecar = match std::fs::metadata(&sidecar_path) {
        Ok(meta) if meta.len() > 0 => V4ReplaySidecar::open(&sidecar_path, &identity)?,
        _ => V4ReplaySidecar::create(&sidecar_path, identity.clone(), options.max_sidecar_bytes)?,
    };
    let mut scan_report = None;
    // The one archive-log transport for this run: the scan reaches it
    // through the bounded wrapper below, and the post-scan digest audit
    // refetches through it directly (the scan limit bounds scanning
    // only, never the audit's bounded sample).
    let audit_transport: Arc<dyn ReplayLogTransport> = Arc::new(ProviderLogTransport::new(
        options.archive_provider.clone(),
        manager,
        V4_MODIFY_LIQUIDITY_TOPIC,
    ));
    if sidecar.meta()?.status != ReplayStatus::Complete {
        let transport = Arc::new(BoundedReplayTransport {
            inner: Arc::clone(&audit_transport),
            limit: options.scan_range_limit,
            issued: AtomicUsize::new(0),
            chain_id,
            progress: Arc::clone(&progress),
        });
        let mut spec = V4ReplaySpec::new(identity);
        if options.workers != 0 {
            spec.workers = options.workers;
        }
        spec.max_requests_per_second = options.max_requests_per_second;
        if options.initial_tile_blocks != 0 {
            spec.initial_tile_blocks = options.initial_tile_blocks;
        }
        // The run's cooperative cancel threads into the scan: one SIGINT
        // stops scheduling new ranges at the next boundary, in-flight
        // commits land, and the sidecar stays `scanning` for resume.
        let scanned = degenbot_core::runtime::get_runtime().block_on(
            crate::v4_replay::run_v4_replay_scan_with_cancel_and_progress(
                &mut sidecar,
                transport,
                &spec,
                &cancel,
                Arc::new(ReplayScanProgressBridge {
                    chain_id,
                    inner: Arc::clone(&progress),
                }),
            ),
        );
        match scanned {
            Ok(report) if report.cancelled => {
                let coverage = sidecar.coverage()?;
                return Ok(V4ReplayRunOutcome::ScanIncomplete {
                    from_block: window.from_block,
                    pin_block,
                    committed_ranges: coverage.ranges.len(),
                    gaps: coverage.gaps.len(),
                    cancelled: true,
                });
            }
            Ok(report) => scan_report = Some(report),
            Err(error) if is_scan_limit_refusal(&error) => {
                let coverage = sidecar.coverage()?;
                return Ok(V4ReplayRunOutcome::ScanIncomplete {
                    from_block: window.from_block,
                    pin_block,
                    committed_ranges: coverage.ranges.len(),
                    gaps: coverage.gaps.len(),
                    cancelled: false,
                });
            }
            Err(error) => return Err(error.into()),
        }
    }
    if sidecar.meta()?.status != ReplayStatus::Complete {
        return Err(V4ReplayRunError::ReplayRefusal(format!(
            "v4 replay sidecar is not complete after the scan (status {}); rerun to resume",
            sidecar.meta()?.status.as_str()
        )));
    }
    // Post-scan digest audit (R1): before any bootstrap writer or batch,
    // refetch a bounded deterministic sample of the committed ranges -
    // highest-log ranges plus a spread, resumed ranges included because the
    // sample reads every checkpoint in the sidecar - and recompute their
    // stored digests. A mismatch propagates and blocks the bootstrap; a
    // cancel at a sample boundary reports the cancelled run instead. This
    // also runs when the sidecar was already complete at entry (the scan
    // was skipped above), so a stored digest is never left unread forever.
    {
        let checkpoints = sidecar.ranges()?;
        let sample = digest_audit_sample(&checkpoints);
        let audit = degenbot_core::runtime::get_runtime().block_on(audit_sampled_range_digests(
            &sidecar,
            Arc::clone(&audit_transport),
            &sample,
            &cancel,
            options.max_requests_per_second,
        ));
        match audit {
            Ok(DigestAuditOutcome::Verified { .. }) => {}
            Ok(DigestAuditOutcome::Cancelled) => {
                let coverage = sidecar.coverage()?;
                return Ok(V4ReplayRunOutcome::ScanIncomplete {
                    from_block: window.from_block,
                    pin_block,
                    committed_ranges: coverage.ranges.len(),
                    gaps: coverage.gaps.len(),
                    cancelled: true,
                });
            }
            Err(error) => return Err(error.into()),
        }
    }
    let already_bootstrapped = {
        let specs = crate::spec::load_active_exchange_specs(db, chain_id)?;
        let v4: Vec<&ExchangeSpec> = specs
            .iter()
            .filter(|spec| spec.family == crate::fetch::PoolFamily::V4 && spec.factory == manager)
            .collect();
        !v4.is_empty()
            && v4.iter().all(|spec| {
                spec.last_update_block
                    .is_some_and(|marker| marker >= i64::try_from(pin_block).unwrap_or(i64::MAX))
            })
    };
    let bootstrap = if already_bootstrapped {
        None
    } else {
        let batch_size = if options.batch_size == 0 {
            crate::bootstrap::BOOTSTRAP_BATCH_SIZE
        } else {
            options.batch_size
        };
        let report = crate::bootstrap::run_pool_bootstrap_with_registry_and_source(
            db,
            crate::bootstrap::PoolBootstrapSpec {
                chain_id,
                block: Some(pin_block),
                batch_size,
                max_batches: None,
                cancel: Arc::clone(&cancel),
                progress: Arc::new(BootstrapProgressBridge {
                    inner: Arc::clone(&progress),
                }) as Arc<dyn crate::bootstrap::BootstrapSink>,
                provider: provider.clone(),
                now_ms: acquisition_ms(),
            },
            registry,
            crate::bootstrap::V4TickSource::Replay(&sidecar),
        )?;
        Some(report)
    };
    let bootstrapped = bootstrap
        .as_ref()
        .is_none_or(|report| report.outcome == crate::bootstrap::BootstrapStop::Complete);
    let forward = if bootstrapped && to_block != Some(pin_block) {
        Some(run_pool_update_with_registry(
            db,
            chain_id,
            to_block,
            chunk_size,
            max_block_range,
            provider,
            cancel,
            progress,
            verify_all_interval,
            verify_all_at_completion,
            registry,
        )?)
    } else {
        None
    };
    Ok(V4ReplayRunOutcome::Bootstrapped {
        scan: scan_report,
        bootstrap,
        forward,
    })
}

/// The report shape the provider-injected entry points carry, stated from one
/// forward run.
fn update_report(report: PoolSyncReport, stop: RunStop) -> UpdateReport {
    UpdateReport {
        chain_id: report.chain_id,
        from_block: report.from_block,
        to_block: report.to_block,
        terminal: RunTerminal::of(stop),
        committed_through: report.committed_through.unwrap_or(0),
        chunks_committed: report.chunks_committed,
        total_pools_written: report.total_pools_written,
        total_liquidity_applies: report.total_liquidity_applies,
    }
}

/// When the run's acquisition happened, in Unix milliseconds — the wall clock
/// every registry write of the run is stated against.
fn acquisition_ms() -> i64 {
    i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX)
}

/// Price and map one exchange's decoded pool-creation events: the per-pool RPC
/// fee ([`resolve_aerodrome_fee`], Aerodrome only) then [`map_pool_creation`].
///
/// Both happen before the chunk's transaction opens, so the `eth_call` never
/// holds the write lock.
///
/// # Errors
///
/// Returns [`ProviderError`] from the fee `eth_call`, or
/// [`ProviderError::DecodingError`] when a decoded event cannot be mapped: a
/// chunk that cannot price its pools writes no row and drops no pool quietly.
pub async fn map_pool_creations(
    read: &impl ContractRead,
    spec: &ExchangeSpec,
    decoded: Vec<DecodedPoolCreated>,
    block: u64,
) -> Result<Vec<PoolCreationToWrite>, ProviderError> {
    let mut out = Vec::with_capacity(decoded.len());
    for event in &decoded {
        let fee = resolve_aerodrome_fee(read, spec, event, block).await?;
        out.push(map_pool_creation(spec, event, fee).map_err(|err| {
            ProviderError::DecodingError {
                message: err.to_string(),
            }
        })?);
    }
    Ok(out)
}

#[expect(clippy::panic)]
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::fetch::decode_pool_created_log;
    use crate::spec::load_active_exchange_specs;
    use crate::verify::LiquidityDivergence;
    use alloy::primitives::{I256, U256 as U256P};
    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::sql_ledger::LedgerDb;
    use degenbot_db::sync::{run_pool_chunk, Mode, PoolChunkEvidence, ProjectionId, RunStart};

    use crate::POOL_SYNC_FAMILY;
    use degenbot_decoders::pool_created_decoder::AERODROME_V3_POOL_CREATED_TOPIC;
    use std::sync::atomic::Ordering;
    use tempfile::TempDir;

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

    /// `RunError::Verification` carries the diverging pool id + the named
    /// divergences (the harness the pre-commit gate returns on a RED). This
    /// is the shape the chunk loop propagates (testing that the error chain
    /// conveys the divergence data the operator needs — no RPC).
    #[test]
    fn run_error_verification_carries_pool_and_divergences() {
        let divergences = vec![
            LiquidityDivergence::TickGross {
                tick: 12345,
                expected: alloy::primitives::U128::from(500u64),
                actual: alloy::primitives::U128::ZERO,
            },
            LiquidityDivergence::BitmapWord {
                word: 0,
                expected: U256P::from(1u64),
                actual: U256P::ZERO,
            },
        ];
        let err = RunError::Verification {
            pool: "0xdead..beef".to_string(),
            block_number: 42,
            divergences: divergences.clone(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("0xdead..beef"), "error names the pool: {msg}");
        assert!(msg.contains("42"), "error names the block: {msg}");
        match &err {
            RunError::Verification {
                pool: _,
                block_number: _,
                divergences: d,
            } => {
                assert_eq!(d, &divergences);
            }
            other => panic!("expected Verification, got {other:?}"),
        }
    }

    #[test]
    fn only_the_explicit_scan_limit_refusal_becomes_an_incomplete_scan() {
        let limit = V4ReplayScanError::RangeRefused {
            range_start: 0,
            range_end: 9,
            cause: RefusalCause::RpcFault {
                code: INVALID_FILTER_CODE,
                message: SCAN_LIMIT_MESSAGE.to_owned(),
            },
        };
        assert!(is_scan_limit_refusal(&limit));
        let genuine = V4ReplayScanError::RangeRefused {
            range_start: 0,
            range_end: 9,
            cause: RefusalCause::RpcFault {
                code: INVALID_FILTER_CODE,
                message: "some other refusal".to_owned(),
            },
        };
        assert!(
            !is_scan_limit_refusal(&genuine),
            "a genuine fault at the same code is not the scan limit"
        );
        let other_code = V4ReplayScanError::RangeRefused {
            range_start: 0,
            range_end: 9,
            cause: RefusalCause::RpcFault {
                code: -32_600,
                message: SCAN_LIMIT_MESSAGE.to_owned(),
            },
        };
        assert!(
            !is_scan_limit_refusal(&other_code),
            "the limit message at another code is not the limit refusal"
        );
        assert!(!is_scan_limit_refusal(&V4ReplayScanError::InvalidSpec(
            "bad spec".to_owned()
        )));
    }

    #[test]
    fn bootstrap_batches_bridge_to_committed_chunk_progress() {
        let sink = Arc::new(RecordedChunks::default());
        let bridge = BootstrapProgressBridge {
            inner: sink.clone() as Arc<dyn ProgressSink>,
        };
        crate::bootstrap::BootstrapSink::report_batch(
            &bridge,
            &crate::bootstrap::BootstrapBatch {
                chain_id: 8453,
                block: 4242,
                pools_committed: 7,
                pools_committed_total: 9,
                liquidity_maps_committed: 11,
                batches_committed: 2,
                pools_remaining: 0,
                elapsed: Duration::ZERO,
            },
        );
        let seen = sink.0.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].committed, "a committed batch is committed progress");
        assert!(seen[0].is_final, "no pools remaining is the final batch");
        assert_eq!(seen[0].pools_written, 7);
        assert_eq!(seen[0].liquidity_apply_count, 11);
        assert_eq!(seen[0].chunk_end, 4242);
    }

    /// A progress sink recording only replay-verification reports: the
    /// forwarding half of BootstrapProgressBridge needs its own witness
    /// because RecordedChunks captures chunk reports only.
    #[derive(Default)]
    struct RecordedVerifications(
        std::sync::Mutex<Vec<crate::v4_replay_verify::V4ReplayVerifyProgress>>,
    );

    impl ProgressSink for RecordedVerifications {
        fn report_chunk(&self, _progress: &ChunkProgress) {}

        fn report_replay_verification(
            &self,
            progress: &crate::v4_replay_verify::V4ReplayVerifyProgress,
        ) {
            self.0.lock().unwrap().push(*progress);
        }
    }

    /// R6: the bootstrap bridge forwards replay-verification progress to
    /// the installed run ProgressSink verbatim, so a shell rendering
    /// verification counts sees them through the run-level wiring.
    #[test]
    fn bootstrap_replay_verification_bridges_to_the_installed_progress_sink() {
        let sink = Arc::new(RecordedVerifications::default());
        let bridge = BootstrapProgressBridge {
            inner: sink.clone() as Arc<dyn ProgressSink>,
        };
        let progress = crate::v4_replay_verify::V4ReplayVerifyProgress {
            scalars_read: 3,
            pools_total: 10,
            pools_verified: 2,
            deltas_visited: 1_234,
            bitmap_samples_completed: 1,
            bitmap_samples_total: 5,
        };
        crate::bootstrap::BootstrapSink::report_replay_verification(&bridge, &progress);
        assert_eq!(
            *sink.0.lock().unwrap(),
            vec![progress],
            "the installed sink receives the exact verification snapshot"
        );
    }

    /// One committed-range checkpoint for sample-selection tests.
    fn audit_checkpoint(range_start: u64, range_end: u64, logs: u64) -> RangeCheckpoint {
        RangeCheckpoint {
            range_start,
            range_end,
            logs,
            digest: B256::ZERO,
            bytes: 0,
            requests: 1,
            retries: 0,
            completed_at: 0,
        }
    }

    /// R1 sample shape: with more ranges than the cap, the sample holds
    /// exactly the cap, in range order without duplicates, including the
    /// highest-log ranges and the spread's endpoints (so ranges committed
    /// by earlier resumed runs are sampled too, not only this run's).
    #[test]
    fn digest_audit_sample_covers_highest_logs_and_a_spread_within_the_cap() {
        let checkpoints: Vec<RangeCheckpoint> = (0..40_u64)
            .map(|index| audit_checkpoint(index * 10, index * 10 + 9, index))
            .collect();
        let sample = digest_audit_sample(&checkpoints);
        assert_eq!(sample.len(), DIGEST_AUDIT_SAMPLE_MAX);
        let starts: Vec<u64> = sample.iter().map(|range| range.start).collect();
        let mut sorted = starts.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(starts, sorted, "range order, no duplicates: {starts:?}");
        for index in 30..40_u64 {
            assert!(
                sample
                    .iter()
                    .any(|range| range.start == index * 10 && range.end == index * 10 + 9),
                "highest-log range {index} is sampled"
            );
        }
        assert_eq!(
            sample.first(),
            Some(&BlockRange { start: 0, end: 9 }),
            "the spread reaches the first committed range"
        );
        assert!(
            sample.iter().any(|range| range.start < 300),
            "early (resumed-run) ranges are sampled, not only the tail: {sample:?}"
        );
    }

    /// Below the cap every committed range is sampled, in range order.
    #[test]
    fn digest_audit_sample_keeps_every_range_below_the_cap() {
        let checkpoints = vec![
            audit_checkpoint(20, 29, 5),
            audit_checkpoint(0, 9, 1),
            audit_checkpoint(10, 19, 9),
        ];
        assert_eq!(
            digest_audit_sample(&checkpoints),
            vec![
                BlockRange { start: 0, end: 9 },
                BlockRange { start: 10, end: 19 },
                BlockRange { start: 20, end: 29 },
            ]
        );
    }

    /// A refetch transport answering an empty log set and counting calls.
    struct EmptyRefetchTransport {
        calls: Arc<AtomicUsize>,
    }

    impl ReplayLogTransport for EmptyRefetchTransport {
        fn fetch_modify_liquidity_logs(&self, _range: BlockRange) -> ReplayLogFuture<'_> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { LogRangeOutcome::Logs(Vec::new()) })
        }
    }

    /// An in-memory sidecar holding one empty committed range (0..=49)
    /// under the given stored digest.
    fn digest_audit_sidecar(stored_digest: B256) -> V4ReplaySidecar {
        let manager = Address::repeat_byte(0x49);
        let identity = ReplayIdentity::new(
            8453,
            manager,
            V4_MODIFY_LIQUIDITY_TOPIC,
            0,
            0,
            99,
            B256::repeat_byte(0x77),
        )
        .unwrap();
        let mut sidecar = V4ReplaySidecar::open_in_memory(identity, 1 << 30).unwrap();
        sidecar
            .commit_range(degenbot_db::v4_replay_sidecar::RangeCommit {
                range_start: 0,
                range_end: 49,
                logs: 0,
                digest: stored_digest,
                bytes: 0,
                requests: 1,
                retries: 0,
                deltas: Vec::new(),
            })
            .unwrap();
        sidecar
    }

    /// R1: a stored digest the refetch cannot reproduce propagates out of
    /// the audit helper as the typed mismatch (the run entry maps it to
    /// V4ReplayRunError::ReplayDigest and never bootstraps); the matching
    /// digest verifies; a preset cancel stops before any fetch.
    #[tokio::test]
    async fn digest_audit_propagates_mismatch_verifies_match_and_honours_cancel() {
        let range = BlockRange { start: 0, end: 49 };
        let manager = Address::repeat_byte(0x49);
        let matching = crate::v4_replay::aggregate_range_logs(manager, range, &[])
            .unwrap()
            .digest;

        let sidecar = digest_audit_sidecar(matching);
        let transport = Arc::new(EmptyRefetchTransport {
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let verified = audit_sampled_range_digests(
            &sidecar,
            transport.clone(),
            std::slice::from_ref(&range),
            &AtomicBool::new(false),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            verified,
            DigestAuditOutcome::Verified {
                ranges_verified: 1,
                logs_verified: 0,
            }
        );
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);

        let sidecar = digest_audit_sidecar(B256::repeat_byte(0xAB));
        let transport = Arc::new(EmptyRefetchTransport {
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let error = audit_sampled_range_digests(
            &sidecar,
            transport,
            std::slice::from_ref(&range),
            &AtomicBool::new(false),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                error,
                V4ReplayDigestError::DigestMismatch {
                    range_start: 0,
                    range_end: 49,
                    ..
                }
            ),
            "a diverged refetch is the typed mismatch, got {error:?}"
        );

        let transport = Arc::new(EmptyRefetchTransport {
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let cancelled = audit_sampled_range_digests(
            &sidecar,
            transport.clone(),
            std::slice::from_ref(&range),
            &AtomicBool::new(true),
            None,
        )
        .await
        .unwrap();
        assert_eq!(cancelled, DigestAuditOutcome::Cancelled);
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            0,
            "a cancelled audit issues no refetch"
        );
    }

    #[test]
    fn replay_identity_derives_from_the_manifest_window_and_pin() {
        let window = crate::registry::DiscoveredReplayWindow {
            deployment_block: 7,
            from_block: 42,
        };
        let identity = v4_replay_identity(
            8453,
            Address::repeat_byte(0x44),
            window,
            102,
            B256::repeat_byte(0x05),
        )
        .expect("the manifest window derives a replay identity");
        assert_eq!(identity.chain_id, 8453);
        assert_eq!(identity.manager, Address::repeat_byte(0x44));
        assert_eq!(identity.topic0, V4_MODIFY_LIQUIDITY_TOPIC);
        assert_eq!(identity.deploy_block, 42, "coverage.fromBlock is deploy");
        assert_eq!(identity.from_block, 42, "coverage.fromBlock is from");
        assert_eq!(identity.pin_block, 102);
        assert_eq!(identity.pin_hash, B256::repeat_byte(0x05));
        let refused = v4_replay_identity(
            -1,
            Address::repeat_byte(0x44),
            window,
            102,
            B256::repeat_byte(0x05),
        );
        assert!(
            matches!(refused, Err(V4ReplayRunError::ReplayRefusal(_))),
            "a negative chain id is a replay refusal, not a panic: {refused:?}"
        );
    }

    /// The ledger's capture session is ONE process-global slot: the two
    /// SQL-branch tests below take turns.
    static LEDGER_SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Drive one forward chunk through the production boundary: the ledger's
    /// exchange scope, its fence and run, and the caller's relational apply
    /// through the chunk's typed `PoolChunkApply`, returning what it reported.
    fn run_apply_chunk<R, F>(
        db: &PoolUpdaterDb<'_>,
        path: &Path,
        chain_id: i64,
        exchange_id: i64,
        relational: F,
    ) -> R
    where
        F: FnOnce(&PoolChunkApply<'_>) -> Result<R, degenbot_db::DbError>,
    {
        let projection = ProjectionId::pool_exchange(path, chain_id, exchange_id).unwrap();
        let request = RunStart {
            mode: Mode::Continuous,
            target_spec: Some("1..=200".to_string()),
            family: Some(POOL_SYNC_FAMILY.to_string()),
            pending_action_resolved: false,
            now_ms: 1_000,
        };
        let mut reported = None;
        run_pool_chunk(
            db,
            &projection,
            PoolChunkEvidence::new(200).starting(projection.clone(), 1),
            &request,
            |apply| {
                reported = Some(relational(apply)?);
                Ok::<(), degenbot_db::DbError>(())
            },
        )
        .unwrap();
        reported.unwrap()
    }

    /// One liquidity event; `liquidity_delta` is signed (Burn negative).
    fn liq_event(
        block_number: u64,
        log_index: u64,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i64,
    ) -> LiquidityDelta {
        LiquidityDelta::range(
            degenbot_db::ChainPosition::at_log(block_number, log_index),
            tick_lower,
            tick_upper,
            I256::try_from(liquidity_delta).unwrap(),
        )
    }

    /// A traced DB with one `uniswap_v3` exchange, the chunk-new pool row, and
    /// the chunk inputs that create that pool + apply `events` to it.
    fn chunk_new_v3_fixture(
        path: &Path,
        events: &[LiquidityDelta],
    ) -> (LedgerDb, ExchangeSpec, ChunkInputs, V3PoolRowInput) {
        let (ledger, _state) = LedgerDb::open_for_writes(path).unwrap();
        let factory = Address::from([0x1f; 20]);
        let exchange = ledger
            .db()
            .upsert_exchange(1, "uniswap_v3", factory, None)
            .unwrap();
        ledger.db().set_exchange_active(exchange.id, true).unwrap();
        let spec = ExchangeSpec {
            id: exchange.id,
            chain_id: 1,
            name: "uniswap_v3".to_string(),
            factory,
            family: crate::fetch::PoolFamily::V3,
            event_topic: B256::ZERO,
            fee_denominator: 1_000_000,
            v2_fee_token: None,
            rpc_fee_call: None,
            last_update_block: None,
            cursor_origin: Some("cold_boot".to_string()),
        };
        let row = V3PoolRowInput {
            address: Address::from([0x11; 20]),
            token0_address: Address::from([0x22; 20]),
            token1_address: Address::from([0x33; 20]),
            fee: 500,
            tick_spacing: 10,
        };
        let inputs = ChunkInputs {
            pool_creations: vec![PoolCreationToWrite::V3 {
                exchange_id: exchange.id,
                row: row.clone(),
            }],
            v3_liquidity: HashMap::from([(row.address, events.to_vec())]),
            ..Default::default()
        };
        (ledger, spec, inputs, row)
    }

    /// The plan the read pass hands the apply for a chunk-new pool: empty base +
    /// the chunk's events (the row does not exist yet, so the delta keeps the
    /// sentinel `pool_id`).
    fn chunk_new_v3_plan(
        events: &[LiquidityDelta],
    ) -> (ComputedLiquidityUpdate, LiquidityWriteSet) {
        let computed = DegenbotDb::compute_v3_liquidity_update_for_new_pool(10, events)
            .expect("new-pool compute");
        let delta = derive_liquidity_delta_from_computed(&computed, events);
        (computed, delta)
    }

    /// A chunk-new pool persists the map the gate verified: the plan's delta
    /// under the id the chunk's own upsert assigned, with no in-transaction
    /// re-derivation read.
    #[test]
    fn chunk_new_pool_persists_the_verified_plan_delta() {
        let _slot = LEDGER_SESSION.lock().unwrap();
        let dir = TempDir::new().unwrap();
        let events = vec![
            liq_event(100, 0, -10, 10, 1_000_000),
            liq_event(100, 1, 100, 110, 250_000),
            liq_event(101, 0, 100, 110, -250_000),
        ];
        let path = dir.path().join("plan.db");
        let (ledger, spec, inputs, row) = chunk_new_v3_fixture(&path, &events);
        let (computed, delta) = chunk_new_v3_plan(&events);
        assert_eq!(
            delta.pool_id, 0,
            "the plan keys nothing yet: sentinel pool_id"
        );
        let preverified = PreVerifiedLiquidity {
            v3: HashMap::from([(
                row.address,
                PlannedLiquidityMap {
                    computed: computed.clone(),
                    delta,
                    is_new_pool: true,
                },
            )]),
            ..Default::default()
        };

        let db = PoolUpdaterDb::borrow_fixture(ledger.db());
        let report = run_apply_chunk(&db, &path, 1, spec.id, |apply| {
            apply_chunk_relations(apply, 1, &[spec], &inputs, &preverified)
        });
        assert_eq!(report.liquidity_apply_count, 1, "one liquidity apply");

        let records = ledger.records().unwrap();
        assert!(
            !records
                .iter()
                .any(|r| r.normalized_sql.starts_with("SELECT")
                    && r.normalized_sql.contains("FROM liquidity_positions")),
            "the apply must persist the verified plan, never re-read the map: {:?}",
            records
                .iter()
                .map(|r| r.normalized_sql.as_str())
                .collect::<Vec<_>>()
        );

        let conn = ledger.db().lock();
        let pool_id: i64 = conn
            .query_row(
                "SELECT id FROM pools WHERE address = ?1",
                rusqlite::params![row.address.to_checksum(None)],
                |r| r.get(0),
            )
            .unwrap();
        let mut expected: Vec<(i32, String, String)> = computed
            .tick_data
            .iter()
            .map(|(tick, at)| {
                (
                    *tick,
                    at.liquidity_net.to_string(),
                    at.liquidity_gross.to_string(),
                )
            })
            .collect();
        expected.sort_by_key(|(tick, _, _)| *tick);
        let mut stmt = conn
            .prepare(
                "SELECT tick, liquidity_net, liquidity_gross FROM liquidity_positions                  WHERE pool_id = ?1 ORDER BY tick",
            )
            .unwrap();
        let persisted: Vec<(i32, String, String)> = stmt
            .query_map(rusqlite::params![pool_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            persisted, expected,
            "the persisted map IS the verified plan's map"
        );
        let last = computed.last_event.unwrap();
        let marker: (i64, i64) = conn
            .query_row(
                "SELECT liquidity_update_block, liquidity_update_log_index                  FROM uniswap_v3_pools WHERE pool_id = ?1",
                rusqlite::params![pool_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            marker,
            (
                i64::try_from(last.block).unwrap(),
                i64::try_from(last.log_index).unwrap()
            ),
            "the marker is the verified stamp"
        );
    }

    /// A chunk-new pool drained inside its creating chunk takes the drained-pool
    /// complement delete-all — the derive truth — instead of per-key deletes.
    #[test]
    fn chunk_new_full_drain_takes_the_complement_delete() {
        let _slot = LEDGER_SESSION.lock().unwrap();
        let dir = TempDir::new().unwrap();
        let events = vec![
            liq_event(100, 0, -10, 10, 500_000),
            liq_event(100, 1, 100, 110, 250_000),
            liq_event(101, 0, -10, 10, -500_000),
            liq_event(101, 1, 100, 110, -250_000),
        ];
        let path = dir.path().join("drain.db");
        let (ledger, spec, inputs, row) = chunk_new_v3_fixture(&path, &events);
        let (computed, delta) = chunk_new_v3_plan(&events);
        assert!(delta.drained_pool, "the verified map is empty");
        let preverified = PreVerifiedLiquidity {
            v3: HashMap::from([(
                row.address,
                PlannedLiquidityMap {
                    computed,
                    delta,
                    is_new_pool: true,
                },
            )]),
            ..Default::default()
        };
        let db = PoolUpdaterDb::borrow_fixture(ledger.db());
        run_apply_chunk(&db, &path, 1, spec.id, |apply| {
            apply_chunk_relations(apply, 1, &[spec], &inputs, &preverified).map(|_report| ())
        });

        let deletes: Vec<String> = ledger
            .records()
            .unwrap()
            .into_iter()
            .map(|r| r.normalized_sql)
            .filter(|sql| sql.starts_with("DELETE FROM liquidity_positions"))
            .collect();
        assert_eq!(deletes.len(), 1, "one delete statement: {deletes:?}");
        assert!(
            !deletes[0].contains(" IN ("),
            "the complement delete-all carries no per-key list: {}",
            deletes[0]
        );
        let conn = ledger.db().lock();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM liquidity_positions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "the fully-drained chunk-new pool holds no rows");
    }

    /// The chain these driver-level chunk tests advance.
    const TEST_CHAIN: i64 = 84_532;
    /// The ceiling the stub states: finality at the targets these tests use and
    /// the tip one reorg horizon above it, so every numeric target is admissible.
    const STUB_FINALIZED: u64 = 200;
    const STUB_LATEST: u64 = STUB_FINALIZED + 64;

    /// Every `eth_getLogs` the stub answered: `(scoped, fromBlock)`, where
    /// `scoped` marks the per-exchange creation fetch (the request carrying a
    /// factory `address` filter) as opposed to the whole-chain V3 scan.
    type ServedLogs = Arc<std::sync::Mutex<Vec<(bool, u64)>>>;

    /// A JSON-RPC stub serving empty `eth_getLogs` answers, the chain binding,
    /// and the latest/finalized pair the driver's target observation reads, with
    /// `on_logs` run on every answered log request — the hook a cancel arm flips
    /// its flag from, mid-chunk.
    struct EmptyLogsNode {
        url: String,
        shutdown: Arc<AtomicBool>,
        served: ServedLogs,
    }

    impl EmptyLogsNode {
        fn spawn(on_logs: Box<dyn Fn(bool, u64) + Send + Sync>) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let served: ServedLogs = Arc::new(std::sync::Mutex::new(Vec::new()));
            let flag = Arc::clone(&shutdown);
            let served_thread = Arc::clone(&served);
            let on_logs = Arc::from(on_logs);
            std::thread::spawn(move || {
                while !flag.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _peer)) => {
                            let _ = answer_rpc(&mut stream, &served_thread, &*on_logs);
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url,
                shutdown,
                served,
            }
        }

        fn served(&self) -> Vec<(bool, u64)> {
            self.served.lock().unwrap().clone()
        }

        fn creation_fetch_starts(&self) -> Vec<u64> {
            self.served()
                .into_iter()
                .filter(|(scoped, _)| *scoped)
                .map(|(_, from_block)| from_block)
                .collect()
        }
    }

    impl Drop for EmptyLogsNode {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
        }
    }

    fn answer_rpc(
        stream: &mut std::net::TcpStream,
        served: &ServedLogs,
        on_logs: &(dyn Fn(bool, u64) + Send + Sync),
    ) -> std::io::Result<()> {
        use std::io::Read;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let request: serde_json::Value =
            serde_json::from_slice(&buf[header_end..]).unwrap_or(serde_json::Value::Null);
        let id = request["id"].clone();
        let response = match request["method"].as_str().unwrap_or_default() {
            "eth_getLogs" => {
                let filter = &request["params"][0];
                let scoped = filter.get("address").is_some();
                let from_block = filter
                    .get("fromBlock")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|hex| {
                        u64::from_str_radix(hex.strip_prefix("0x").unwrap_or(hex), 16).ok()
                    })
                    .unwrap_or_default();
                served.lock().unwrap().push((scoped, from_block));
                on_logs(scoped, from_block);
                serde_json::json!({"jsonrpc": "2.0", "id": id, "result": []})
            }
            "eth_chainId" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": format!("0x{TEST_CHAIN:x}"),
            }),
            "eth_getBlockByNumber" => {
                let height = match request["params"][0].as_str().unwrap_or_default() {
                    "latest" => STUB_LATEST,
                    "finalized" => STUB_FINALIZED,
                    raw => raw
                        .strip_prefix("0x")
                        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                        .unwrap_or(STUB_LATEST),
                };
                serde_json::json!({"jsonrpc": "2.0", "id": id, "result": stub_block(height)})
            }
            _ => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"},
            }),
        };
        write_json_rpc(stream, &response)
    }

    fn write_json_rpc(
        stream: &mut std::net::TcpStream,
        response: &serde_json::Value,
    ) -> std::io::Result<()> {
        use std::io::Write;
        let body = response.to_string();
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(body.as_bytes())?;
        stream.flush()
    }

    /// A complete block body: every header field a provider's block
    /// deserialization requires, all pure functions of the height.
    fn stub_block(number: u64) -> serde_json::Value {
        let word = |fill: u8| format!("0x{}", alloy::hex::encode([fill; 32]));
        serde_json::json!({
            "number": format!("0x{number:x}"),
            "hash": format!("0x{}", alloy::hex::encode(alloy::primitives::keccak256(
                alloy::primitives::U256::from(number).to_be_bytes::<32>()
            ))),
            "parentHash": word(0xcd),
            "sha3Uncles": word(0x1d),
            "miner": format!("0x{}", alloy::hex::encode([0xee; 20])),
            "stateRoot": word(0x22),
            "transactionsRoot": word(0x33),
            "receiptsRoot": word(0x44),
            "logsBloom": format!("0x{}", alloy::hex::encode([0x00; 256])),
            "difficulty": "0x0",
            "gasLimit": "0x1c9c380",
            "gasUsed": "0x0",
            "timestamp": format!("0x{:x}", 1_700_000_000u64 + number),
            "extraData": "0x",
            "mixHash": word(0x55),
            "nonce": "0x0000000000000000",
        })
    }

    /// A temp DB with one ACTIVE `uniswap_v3` exchange claiming the cold-boot
    /// cursor: no position yet, so the run starts at block 1.
    fn seed_active_v3(path: &Path) {
        let (db, _state) = FixtureDb::open_for_writes(path).unwrap();
        let exchange = db
            .upsert_exchange(TEST_CHAIN, "uniswap_v3", Address::repeat_byte(0xf1), None)
            .unwrap();
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute(
            "UPDATE exchanges SET active = 1, cursor_origin = 'cold_boot' WHERE id = ?1",
            [exchange.id],
        )
        .unwrap();
    }

    /// The persisted marker — the value a refreshed spec reads.
    fn persisted_marker(path: &Path) -> Option<i64> {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.query_row(
            "SELECT last_update_block FROM exchanges WHERE chain_id = ?1 AND active = 1",
            [TEST_CHAIN],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// Drive `run_pool_update` over the stub node's injected transport with a
    /// caller-owned cancel flag — the flag a SIGINT policy flips, polled only at
    /// chunk boundaries.
    fn drive_with_cancel(
        path: &Path,
        node: &EmptyLogsNode,
        to_block: u64,
        chunk_size: u64,
        progress: Arc<dyn ProgressSink>,
        cancel: Arc<AtomicBool>,
    ) -> Result<UpdateReport, RunError> {
        let provider = degenbot_core::runtime::get_runtime()
            .block_on(AlloyProvider::new(&node.url, 5))
            .unwrap();
        let (db, _state) = PoolUpdaterDb::open(path).unwrap();
        run_pool_update(
            &db,
            TEST_CHAIN,
            Some(to_block),
            chunk_size,
            10_000,
            provider,
            cancel,
            progress,
            None,
            false,
        )
    }

    /// The chunks the run reported as committed, by boundary.
    #[derive(Default)]
    struct RecordedChunks(std::sync::Mutex<Vec<ChunkProgress>>);

    impl ProgressSink for RecordedChunks {
        fn report_chunk(&self, progress: &ChunkProgress) {
            self.0.lock().unwrap().push(*progress);
        }
    }

    impl RecordedChunks {
        fn committed(&self) -> Vec<(u64, u64)> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.committed)
                .map(|p| (p.chunk_start, p.chunk_end))
                .collect()
        }
    }

    /// Left-pad an address to a 32-byte word.
    fn addr_word(addr: Address) -> B256 {
        let mut word = [0u8; 32];
        word[12..32].copy_from_slice(addr.as_slice());
        B256::new(word)
    }

    /// Sign-extend an `int24` tick spacing into its 32-byte topic word.
    fn int24_word(tick: i32) -> B256 {
        B256::from(
            I256::try_from(i128::from(tick))
                .unwrap()
                .to_be_bytes::<32>(),
        )
    }

    /// The Aerodrome CL `PoolCreated` log: `token0`/`token1`/`tickSpacing`
    /// indexed, the new pool address in the single data word - no fee field.
    fn cl_pool_created_log(
        factory: Address,
        token0: Address,
        token1: Address,
        tick_spacing: i32,
        pool: Address,
    ) -> alloy::rpc::types::Log {
        let mut data = vec![0u8; 32];
        data[12..32].copy_from_slice(pool.as_slice());
        let inner = alloy::primitives::Log::new_unchecked(
            factory,
            vec![
                AERODROME_V3_POOL_CREATED_TOPIC,
                addr_word(token0),
                addr_word(token1),
                int24_word(tick_spacing),
            ],
            alloy::primitives::Bytes::from(data),
        );
        alloy::rpc::types::Log {
            inner,
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(0),
            removed: false,
        }
    }

    /// A log fetched on `aerodrome_v3`'s own `PoolCreated` topic decodes under
    /// the spec's family, maps, and upserts an `aerodrome_v3_pools` row: the
    /// `tick_spacing` is the event's indexed `tickSpacing` and the fee is the
    /// per-pool RPC value, because the CL event carries no fee at all.
    #[test]
    fn aerodrome_v3_cl_pool_created_log_lands_an_aerodrome_v3_row() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("aerodrome_v3.db");
        let (storage, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let chain = 8453;
        let factory = Address::from([0x5e; 20]);
        let exchange = storage
            .upsert_exchange(chain, "aerodrome_v3", factory, None)
            .unwrap();
        storage.set_exchange_active(exchange.id, true).unwrap();
        let spec = load_active_exchange_specs(&PoolUpdaterDb::borrow_fixture(&storage), chain)
            .unwrap()
            .remove(0);

        let pool = Address::from([0x99; 20]);
        let log = cl_pool_created_log(
            factory,
            Address::from([0x11; 20]),
            Address::from([0x22; 20]),
            100,
            pool,
        );

        let Some(decoded) = decode_pool_created_log(&log, spec.family) else {
            panic!("a log fetched on the spec's own PoolCreated topic must decode");
        };
        let creation = map_pool_creation(&spec, &decoded, Some(500)).unwrap();
        let inputs = ChunkInputs {
            pool_creations: vec![creation],
            ..Default::default()
        };

        run_apply_chunk(
            &PoolUpdaterDb::borrow_fixture(&storage),
            &path,
            chain,
            exchange.id,
            |apply| {
                apply_chunk_relations(
                    apply,
                    chain,
                    std::slice::from_ref(&spec),
                    &inputs,
                    &PreVerifiedLiquidity::default(),
                )
                .map(|_report| ())
            },
        );

        let conn = storage.lock();
        let (fee_token0, fee_token1, fee_denominator, tick_spacing): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT a.fee_token0, a.fee_token1, a.fee_denominator, a.tick_spacing
                 FROM aerodrome_v3_pools a JOIN pools p ON p.id = a.pool_id
                 WHERE p.address = ?1",
                rusqlite::params![pool.to_checksum(None)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (fee_token0, fee_token1, fee_denominator, tick_spacing),
            (500, 500, 1_000_000, 100),
            "the fee is the RPC answer and the tick spacing is the event's own field",
        );
    }

    /// A cancel raised DURING a chunk's fetch stops the run at the next
    /// boundary: the interrupt contract's mid-chunk half — the in-flight chunk
    /// completes atomically first — and the report the run returns is the
    /// terminal outcome carrying every committed chunk, not a failure that
    /// discards the counts.
    #[test]
    fn cancel_returns_the_partial_report_with_committed_through() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cancel_boundary.db");
        seed_active_v3(&path);
        let cancel = Arc::new(AtomicBool::new(false));
        let node = EmptyLogsNode::spawn({
            let cancel = Arc::clone(&cancel);
            Box::new(move |scoped, from_block| {
                if scoped && from_block == 11 {
                    cancel.store(true, Ordering::Release);
                }
            })
        });
        let sink = Arc::new(RecordedChunks::default());

        let report =
            drive_with_cancel(&path, &node, 30, 10, sink.clone(), Arc::clone(&cancel)).unwrap();

        assert_eq!(
            report.terminal,
            RunTerminal::Cancelled,
            "a boundary cancel is a terminal outcome, not an error",
        );
        assert_eq!(
            report.chunks_committed, 2,
            "the chunk in flight when the flag rose commits atomically first, and its commit \
             joins the earlier chunk's in the returned counts",
        );
        assert_eq!(
            report.committed_through, 20,
            "committed_through names the last durable chunk end",
        );
        assert_eq!(
            report.to_block, 30,
            "to_block stays the requested target; committed_through carries progress",
        );
        assert_eq!(
            sink.committed(),
            vec![(1, 10), (11, 20)],
            "the committed chunks are the run's durable progress",
        );
        assert_eq!(
            node.creation_fetch_starts(),
            vec![1, 11],
            "the cancelled boundary never fetches the next chunk's range",
        );
        assert_eq!(persisted_marker(&path), Some(20));
    }

    /// A cancel raised BEFORE the first chunk commits reports zero durable
    /// progress and no final-chunk progress: the completion signal (`is_final`)
    /// rides a committed chunk reaching the target, so a cancelled run's
    /// consumers see no completion.
    #[test]
    fn cancel_before_the_first_chunk_reports_no_committed_progress() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cancel_immediate.db");
        seed_active_v3(&path);
        let node = EmptyLogsNode::spawn(Box::new(|_scoped, _from_block| {}));
        let sink = Arc::new(RecordedChunks::default());

        let report = drive_with_cancel(
            &path,
            &node,
            20,
            10,
            sink.clone(),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap();

        assert_eq!(report.terminal, RunTerminal::Cancelled);
        assert_eq!(report.chunks_committed, 0);
        assert_eq!(
            report.committed_through, 0,
            "nothing committed means zero durable progress",
        );
        assert!(
            node.creation_fetch_starts().is_empty(),
            "a boundary cancel issues no RPC fetch",
        );
        assert!(
            sink.0.lock().unwrap().is_empty(),
            "no chunk progress is reported, so no completion signal can fire",
        );
        assert_eq!(persisted_marker(&path), None);
    }
}
