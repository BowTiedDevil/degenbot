//! Shared pool-updater primitives retained after the forward-engine cutover.
//!
//! The coordinator (`run_exchange_sync` / `run_exchange_forever`) owns
//! scheduling, fences, per-pool cursor transactions, canonical verification, and
//! reorg recovery. This module keeps the decoded chunk inputs, relational apply,
//! planned map types, and pool-creation mapping the coordinator/family adapters
//! still use. The legacy forward loop and its unconditional planned-map
//! pre-commit gate are retired; `verify_liquidity_map_on_chain` remains the
//! shared on-chain-truth helper for `pool verify`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use alloy::primitives::{Address, B256};
use degenbot_core::errors::ProviderError;
use degenbot_db::sync::{PoolChunkApply, RunStop};
use degenbot_db::{
    ComputedLiquidityUpdate, LiquidityDelta, LiquidityWriteSet, V2PoolRowInput, V3PoolRowInput,
    V4PoolRowInput,
};
use degenbot_rpc::abi::ContractRead;

use crate::verify::{LiquidityDivergence, PoolMapDivergence};

use crate::fetch::{resolve_aerodrome_fee, DecodedPoolCreated};
use crate::spec::ExchangeSpec;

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
}

/// A no-op [`ProgressSink`] — silent runs
/// when no sink is supplied).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoProgress;

impl ProgressSink for NoProgress {
    fn report_chunk(&self, _progress: &ChunkProgress) {}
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

/// A V4 pool's full follow identity: emitting `PoolManager` and `PoolId` hex.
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
    /// A canonical V2 pool whose spec carries no constant `v2_fee_token`: the
    /// fee would otherwise be written as zero and every quote priced as free.
    #[error(
        "canonical V2 pool {pool_address} on exchange {exchange} needs a constant v2_fee_token; \
         the spec carries none and no pool may be written with a fake zero fee"
    )]
    V2FeeNeeded {
        /// The pool whose fee couldn't be resolved.
        pool_address: Address,
        /// The exchange whose spec omitted the constant fee.
        exchange: String,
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
            let fee = spec.v2_fee_token.ok_or_else(|| MapError::V2FeeNeeded {
                pool_address: e.pool_address,
                exchange: spec.name.clone(),
            })?;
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
/// The cursor is the caller's: per-subject cursors, registry mirrors, and fence
/// reconciliation are written by the coordinator's own transaction after the
/// same relational work, in the same transaction.
///
/// # The RPC and the map compute live OUTSIDE this fn
///
/// The per-pool map compute + the on-chain-truth verification RPC run
/// in the pre-transaction read pass by the coordinator read pass, NOT here: zero RPC round trips (and none of the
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
#[expect(clippy::too_many_lines)]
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

/// The V4 twin of [`in_scope_v3_creation_tick_spacing`], keyed by manager and `PoolId`.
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
    /// The run stopped before completion for an administrative reason (for
    /// example a max-chunks cap): neither completion nor an operator cancel.
    /// Committed work stays durable; a rerun resumes it.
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
                     (exchanges [{}]); it purges that exchange's committed map, and the \
                     exchange must be cold-started again through the pool update coordinator",
                    named.join(", ")
                )
            }
        }
    }
}

/// An error from the shared pool-updater pipeline.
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
    /// divergences: the chunk's transaction was rolled back (the restart-invariant
    /// holds — the next run re-processes the same chunk). Carries the diverging
    /// pool's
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
