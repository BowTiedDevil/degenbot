//! Complete Uniswap V4 pool snapshots read directly from `PoolManager` storage.
//!
//! Each input supplies the manager-scoped pool id and its complete immutable
//! [`V4PoolKey`]. The reader validates that identity before issuing one two-slot
//! `extsload` for [`V4Slot0`] and active liquidity, then reads every bitmap word
//! that can contain a tick at the key's spacing and only the tick slots named by
//! set bits. Every sub-call names the same numeric block.
//!
//! Zero active liquidity is valid and still requires the full bitmap phase:
//! initialized ticks can exist away from the current price. A zero Slot0 price
//! is different — V4 Initialize atomically initializes the pool, so it is
//! malformed state or wrong-manager evidence and aborts the whole batch.
//!
//! Requests contain at most 1024 slots. Each aggregate3 envelope contains at
//! most 128 requests and 16,384 slots to stay within the node's aggregate gas
//! cap. Bitmap and tick planning drain through 16K-entry waves over the existing
//! bounded Multicall3 concurrency helper, so transient RPC work does not grow
//! with the registry. The returned maps retain
//! only nonzero bitmap words; absence from a tracked map means a decoded zero.
//!
//! That absence-means-zero reading is what forces the exactly-once accounting in
//! the bitmap word ledger: a wave or request dropped from the plan would
//! otherwise return a complete-looking [`PoolTickCoverage::Tracked`] map whose
//! missing words silently claim "no initialized ticks here". The ledger fails at
//! the word instead — for a duplicate, an out-of-domain word, and any word left
//! unanswered.

use std::num::NonZeroUsize;

use alloy::primitives::{Address, Bytes, B256, U256};
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_math::concentrated_liquidity::tick_math::{
    MAX_SQRT_RATIO, MAX_TICK, MIN_SQRT_RATIO, MIN_TICK,
};
use degenbot_pools::{
    decode_v4_slot0, v4_liquidity_slot, v4_pool_id, v4_pool_state_base_slot, v4_slot0_slot,
    v4_tick_bitmap_word_slot, v4_tick_mapping_slot, TickInfo, V4PoolKey, V4_DYNAMIC_FEE_FLAG,
};
use futures_util::{stream, StreamExt};
use hashbrown::{HashMap, HashSet};

use crate::abi::{ContractRead, V4Slot0};
use crate::liquidity_verifier::{
    decode_extsload, decode_v4_tick_slot, encode_extsload, LiquidityMap,
};
use crate::multicall3::{multicall3_batch_with_concurrency, MulticallOutcome};

/// One manager-scoped V4 identity to read at a snapshot block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4PoolSnapshotSpec {
    /// The `PoolManager` that owns the pool's storage.
    pub pool_manager: Address,
    /// The pool id, which must equal the hash of `pool_key`.
    pub pool_id: B256,
    /// The complete immutable key discovered from the Initialize event.
    pub pool_key: V4PoolKey,
}

/// One V4 pool's mutable scalars and complete initialized-tick map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4PoolSnapshot {
    /// The `PoolManager` that supplied every storage word.
    pub pool_manager: Address,
    /// The manager-scoped pool identity.
    pub pool_id: B256,
    /// The validated immutable key. A dynamic pool retains the exact sentinel.
    pub pool_key: V4PoolKey,
    /// The decoded Slot0 word.
    pub slot0: V4Slot0,
    /// The pool's current active liquidity.
    pub liquidity: u128,
    /// Every initialized tick named by the spacing-bounded bitmap domain.
    pub liquidity_map: LiquidityMap,
}

/// Read one complete V4 snapshot through the bounded multi-pool reader.
///
/// # Errors
///
/// Returns [`ProviderError::InvalidParams`] for an invalid PoolKey/pool-id pair,
/// [`ProviderError::DecodingError`] for malformed or inconsistent chain state,
/// and the transport's own error when any required read fails.
pub async fn fetch_v4_snapshot(
    transport: &impl ContractRead,
    pool: &V4PoolSnapshotSpec,
    block: u64,
) -> ProviderResult<V4PoolSnapshot> {
    let mut snapshots = fetch_v4_snapshots(
        transport,
        std::slice::from_ref(pool),
        block,
        NonZeroUsize::MIN,
    )
    .await?;
    snapshots.pop().ok_or_else(|| {
        decode_error(format!(
            "V4 snapshot batch on {} returned no snapshot",
            pool.pool_id
        ))
    })
}

/// Read complete V4 snapshots in input order through bounded Multicall3 waves.
///
/// Static fees must equal Slot0's `lpFee`. Exactly `0x800000` marks a dynamic
/// key; its current `lpFee` may differ and the returned key retains the sentinel.
///
/// # Errors
///
/// Returns [`ProviderError::InvalidParams`] for invalid identity, spacing, fee,
/// or bitmap tick arithmetic, [`ProviderError::DecodingError`] for malformed
/// responses, zero Slot0, reserved bits, or inconsistent scalars, and the
/// transport's own error when any required read fails.
pub async fn fetch_v4_snapshots(
    transport: &impl ContractRead,
    pools: &[V4PoolSnapshotSpec],
    block: u64,
    max_in_flight: NonZeroUsize,
) -> ProviderResult<Vec<V4PoolSnapshot>> {
    fetch_v4_snapshots_with_progress(
        transport,
        pools,
        block,
        max_in_flight,
        &|_progress: V4SnapshotReadProgress| {},
    )
    .await
}

/// Which phase of a V4 snapshot read is reporting progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V4SnapshotReadStage {
    /// Slot0/liquidity scalar reads.
    Scalars,
    /// Spacing-bounded tick-bitmap word reads.
    Bitmap,
    /// Initialized tick slot reads.
    Ticks,
}

impl V4SnapshotReadStage {
    /// The console-facing stage name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scalars => "scalars",
            Self::Bitmap => "bitmap",
            Self::Ticks => "ticks",
        }
    }
}

/// One subphase progress snapshot from a V4 snapshot read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4SnapshotReadProgress {
    /// The phase currently reading.
    pub stage: V4SnapshotReadStage,
    /// Units completed in the phase.
    pub done: u64,
    /// Units expected in the phase, or `None` while the denominator is unknown.
    pub total: Option<u64>,
}

/// Read complete V4 snapshots with a subphase progress callback.
///
/// # Errors
///
/// As [`fetch_v4_snapshots`].
#[expect(
    clippy::too_many_lines,
    reason = "one ordered snapshot read reports scalar, bitmap, and tick progress at the same awaits"
)]
pub async fn fetch_v4_snapshots_with_progress<F: Fn(V4SnapshotReadProgress)>(
    transport: &impl ContractRead,
    pools: &[V4PoolSnapshotSpec],
    block: u64,
    max_in_flight: NonZeroUsize,
    on_progress: &F,
) -> ProviderResult<Vec<V4PoolSnapshot>> {
    validate_specs(pools)?;
    if pools.is_empty() {
        return Ok(Vec::new());
    }
    let pool_count = u64::try_from(pools.len()).unwrap_or(u64::MAX);
    on_progress(V4SnapshotReadProgress {
        stage: V4SnapshotReadStage::Scalars,
        done: 0,
        total: Some(pool_count),
    });
    let states = read_scalar_states(transport, pools, block, max_in_flight).await?;
    on_progress(V4SnapshotReadProgress {
        stage: V4SnapshotReadStage::Scalars,
        done: pool_count,
        total: Some(pool_count),
    });
    let bounds: Vec<(i16, i16)> = states.iter().map(|state| state.bounds).collect();
    let total_bitmap_words = u64::try_from(
        bounds
            .iter()
            .map(|(low, high)| i32::from(*high) - i32::from(*low) + 1)
            .sum::<i32>(),
    )
    .unwrap_or(u64::MAX);
    let mut bitmap_words_done = 0u64;
    let mut ticks_read = 0u64;
    on_progress(V4SnapshotReadProgress {
        stage: V4SnapshotReadStage::Bitmap,
        done: 0,
        total: Some(total_bitmap_words),
    });
    let mut ledger = BitmapWordLedger::new(pools, &bounds)?;
    let mut bitmaps: Vec<HashMap<i32, U256>> = (0..pools.len()).map(|_| HashMap::new()).collect();
    let mut ticks: Vec<HashMap<i32, TickInfo>> = (0..pools.len()).map(|_| HashMap::new()).collect();
    let mut tick_keys = Vec::new();
    // Bound one bitmap wave to enough requests to fill every configured
    // in-flight lane: previously each wave held only ~one envelope and the
    // outer loop awaited it before starting the next, serializing the whole
    // snapshot batch regardless of max_in_flight.
    let wave_budget = READ_WAVE_CALL_BUDGET.saturating_mul(max_in_flight.get());

    for (start, end) in bitmap_wave_ranges(&bounds, wave_budget)? {
        let (calls, requests) = bitmap_requests(pools, &bounds, start, end)?;
        if requests.len() != calls.len() {
            return Err(decode_error(format!(
                "V4 bitmap planning produced {} requests for {} extsload calls",
                requests.len(),
                calls.len()
            )));
        }
        let wave_words = requests
            .iter()
            .map(|request| u64::try_from(request.word_count).unwrap_or(u64::MAX))
            .sum::<u64>();
        let slot_counts: Vec<usize> = requests.iter().map(|request| request.word_count).collect();
        let outcomes = extsload_batch_with_concurrency(
            transport,
            &calls,
            &slot_counts,
            Some(block),
            max_in_flight,
        )
        .await?;
        if outcomes.len() != calls.len() {
            return Err(decode_error(format!(
                "V4 bitmap batch answered {} of {} extsload calls",
                outcomes.len(),
                calls.len()
            )));
        }
        for (request, outcome) in requests.iter().zip(&outcomes) {
            let data = returned_data(outcome, request.manager, "V4 tickBitmap extsload")?;
            let values = decode_extsload(data, request.word_count)?;
            for (offset, value) in values.iter().enumerate() {
                let word = request
                    .first_word
                    .checked_add(offset_to_i16(offset)?)
                    .ok_or_else(|| {
                        decode_error("V4 bitmap word overflow while decoding a response")
                    })?;
                let bitmap = U256::from_be_bytes::<32>(value.0);
                let word_key = i32::from(word);
                // Counted before the zero shortcut: a decoded zero word is
                // coverage too, so only counting nonzero words would let an
                // unanswered zero word slip through.
                ledger.decoded(request.pool_index, word_key)?;
                if bitmap.is_zero() {
                    continue;
                }
                bitmaps[request.pool_index].insert(word_key, bitmap);
                let tick_spacing = pools[request.pool_index].pool_key.tick_spacing;
                for tick in initialized_ticks(word_key, bitmap, tick_spacing)? {
                    tick_keys.push((
                        request.pool_index,
                        request.manager,
                        v4_pool_state_base_slot(pools[request.pool_index].pool_id),
                        tick,
                    ));
                    if tick_keys.len() >= wave_budget {
                        let batch = u64::try_from(tick_keys.len()).unwrap_or(u64::MAX);
                        on_progress(V4SnapshotReadProgress {
                            stage: V4SnapshotReadStage::Ticks,
                            done: ticks_read,
                            total: None,
                        });
                        flush_tick_wave(
                            transport,
                            &mut tick_keys,
                            &mut ticks,
                            block,
                            max_in_flight,
                        )
                        .await?;
                        ticks_read = ticks_read.saturating_add(batch);
                        on_progress(V4SnapshotReadProgress {
                            stage: V4SnapshotReadStage::Ticks,
                            done: ticks_read,
                            total: None,
                        });
                    }
                }
            }
        }
        bitmap_words_done = bitmap_words_done.saturating_add(wave_words);
        on_progress(V4SnapshotReadProgress {
            stage: V4SnapshotReadStage::Bitmap,
            done: bitmap_words_done,
            total: Some(total_bitmap_words),
        });
    }
    ledger.verify()?;
    if !tick_keys.is_empty() {
        let batch = u64::try_from(tick_keys.len()).unwrap_or(u64::MAX);
        on_progress(V4SnapshotReadProgress {
            stage: V4SnapshotReadStage::Ticks,
            done: ticks_read,
            total: Some(ticks_read.saturating_add(batch)),
        });
        flush_tick_wave(transport, &mut tick_keys, &mut ticks, block, max_in_flight).await?;
        ticks_read = ticks_read.saturating_add(batch);
        on_progress(V4SnapshotReadProgress {
            stage: V4SnapshotReadStage::Ticks,
            done: ticks_read,
            total: Some(ticks_read),
        });
    }

    Ok(pools
        .iter()
        .enumerate()
        .map(|(index, pool)| {
            let state = states[index];
            V4PoolSnapshot {
                pool_manager: pool.pool_manager,
                pool_id: pool.pool_id,
                pool_key: pool.pool_key.clone(),
                slot0: state.slot0,
                liquidity: state.liquidity,
                liquidity_map: LiquidityMap::tracked_with_spacing(
                    std::mem::take(&mut ticks[index]),
                    std::mem::take(&mut bitmaps[index]),
                    pool.pool_key.tick_spacing,
                ),
            }
        })
        .collect())
}

const EXTSLOAD_SLOT_BATCH: usize = 1024;
const EXTSLOAD_ENVELOPE_CALL_BATCH: usize = 128;
/// The largest aggregate3 `eth_call` request the reader puts on the wire,
/// counting the JSON-RPC wrapper and the hex-encoded calldata (two characters
/// per byte). The default Base endpoint's WebSocket gateway rejects request
/// bodies above ~500,000 bytes with a nonstandard
/// `{"jsonrpc":"2.0","result":null,"id":-1}` reply (measured: 499,918 bytes
/// answered, 500,120 bytes returned that reply), which alloy cannot parse
/// because its `Id` rejects negative numbers; above 1 MiB it closes the socket
/// with code 1009 `Size`. `alloy-pubsub` treats both failures as retryable
/// backend deaths and redispatches the same request forever, so the envelope
/// is split before it leaves the process. 256 KiB keeps a ~2x margin under the
/// lower gateway cliff. This also subsumes the previous 16,384-slot
/// aggregate-gas envelope, since 16,384 slots is already ~512 KiB of calldata
/// before hex encoding.
const EXTSLOAD_ENVELOPE_REQUEST_BYTES: usize = 256 * 1024;
/// Wire bytes outside the hex `data` field: the JSON-RPC method/id/params
/// wrapper and the `eth_call` transaction object and block pin.
const EXTSLOAD_ENVELOPE_WRAPPER_BYTES: usize = 1024;
/// The aggregate3 calldata a Multicall3 Call3[] header costs: selector,
/// offset, and array length.
const EXTSLOAD_ENVELOPE_HEADER_BYTES: usize = 4 + 32 + 32;
const READ_WAVE_CALL_BUDGET: usize = 16 * 1024;

type TickKey = (usize, Address, U256, i32);

/// Keep V4 storage reads inside the node's request-size cap without changing
/// the Multicall3 batching policy used by other protocol readers.
async fn extsload_batch_with_concurrency(
    transport: &impl ContractRead,
    calls: &[(Address, Bytes)],
    slot_counts: &[usize],
    block: Option<u64>,
    max_in_flight: NonZeroUsize,
) -> ProviderResult<Vec<MulticallOutcome>> {
    debug_assert_eq!(calls.len(), slot_counts.len());
    let envelopes = extsload_envelope_ranges(slot_counts);
    let mut pending = stream::iter(envelopes.into_iter().map(|(start, end)| {
        multicall3_batch_with_concurrency(transport, &calls[start..end], block, max_in_flight)
    }))
    .buffered(max_in_flight.get());
    let mut outcomes = Vec::with_capacity(calls.len());
    while let Some(envelope) = pending.next().await {
        outcomes.extend(envelope?);
    }
    Ok(outcomes)
}

/// The aggregate3 calldata one `extsload(bytes32[])` subcall costs: the
/// selector plus offset, length and `slots` 32-byte words; inside an
/// aggregate3 `(address,bool,bytes)[]` array that payload is padded to 32
/// bytes behind the item's element offset, target, bool, offset, and length
/// words.
fn extsload_envelope_item_bytes(slots: usize) -> usize {
    let inner = 4 + 32 + 32 + 32 * slots;
    5 * 32 + inner.next_multiple_of(32)
}

fn extsload_envelope_ranges(slot_counts: &[usize]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut call_count = 0;
    let mut envelope_bytes = EXTSLOAD_ENVELOPE_HEADER_BYTES;
    for (index, &request_slots) in slot_counts.iter().enumerate() {
        let item_bytes = extsload_envelope_item_bytes(request_slots);
        let next_request_bytes = EXTSLOAD_ENVELOPE_WRAPPER_BYTES
            .saturating_add(envelope_bytes.saturating_add(item_bytes).saturating_mul(2));
        if call_count > 0
            && (call_count == EXTSLOAD_ENVELOPE_CALL_BATCH
                || next_request_bytes > EXTSLOAD_ENVELOPE_REQUEST_BYTES)
        {
            ranges.push((start, index));
            start = index;
            call_count = 0;
            envelope_bytes = EXTSLOAD_ENVELOPE_HEADER_BYTES;
        }
        // Every producer caps one request at 1024 slots. Keeping the first
        // request unconditional also makes a future oversized request a
        // one-call envelope rather than dropping it or looping forever.
        call_count += 1;
        envelope_bytes = envelope_bytes.saturating_add(item_bytes);
    }
    if start < slot_counts.len() {
        ranges.push((start, slot_counts.len()));
    }
    ranges
}

#[derive(Clone, Copy)]
struct ScalarState {
    slot0: V4Slot0,
    liquidity: u128,
    bounds: (i16, i16),
}

struct BitmapRequest {
    pool_index: usize,
    manager: Address,
    first_word: i16,
    word_count: usize,
}

fn validate_specs(pools: &[V4PoolSnapshotSpec]) -> ProviderResult<()> {
    for pool in pools {
        let key = &pool.pool_key;
        if key.currency0 >= key.currency1 {
            return Err(ProviderError::InvalidParams {
                message: concat!(
                    "V4 currencies must be strictly ordered; ",
                    "native address zero is valid as currency0"
                )
                .into(),
            });
        }
        if !(1..=32_767).contains(&key.tick_spacing) {
            return Err(ProviderError::InvalidParams {
                message: format!("V4 tick spacing {} is outside [1, 32767]", key.tick_spacing),
            });
        }
        if key.fee != V4_DYNAMIC_FEE_FLAG && key.fee > 1_000_000 {
            return Err(ProviderError::InvalidParams {
                message: format!(
                    "V4 static fee {:#x} exceeds 1000000; only exact 0x800000 is dynamic",
                    key.fee
                ),
            });
        }
        let expected = v4_pool_id(key);
        if pool.pool_id != expected {
            return Err(ProviderError::InvalidParams {
                message: format!(
                    "V4 pool id {} does not match its PoolKey hash {expected}",
                    pool.pool_id
                ),
            });
        }
    }
    Ok(())
}

#[expect(clippy::chunks_exact_to_as_chunks)]
async fn read_scalar_states(
    transport: &impl ContractRead,
    pools: &[V4PoolSnapshotSpec],
    block: u64,
    max_in_flight: NonZeroUsize,
) -> ProviderResult<Vec<ScalarState>> {
    let mut states = Vec::with_capacity(pools.len());
    let pools_per_call = EXTSLOAD_SLOT_BATCH / 2;
    for pool_wave in pools.chunks(READ_WAVE_CALL_BUDGET) {
        let mut calls = Vec::new();
        let mut requests = Vec::new();
        let mut wave_offset = 0;
        for manager_wave in
            pool_wave.chunk_by(|left, right| left.pool_manager == right.pool_manager)
        {
            for pool_group in manager_wave.chunks(pools_per_call) {
                let slots = pool_group
                    .iter()
                    .flat_map(|pool| {
                        let state = v4_pool_state_base_slot(pool.pool_id);
                        [
                            slot_word(v4_slot0_slot(state)),
                            slot_word(v4_liquidity_slot(state)),
                        ]
                    })
                    .collect::<Vec<_>>();
                let manager = pool_group[0].pool_manager;
                let end = wave_offset + pool_group.len();
                calls.push((manager, encode_extsload(&slots)));
                requests.push((manager, wave_offset, end, slots.len()));
                wave_offset = end;
            }
        }
        let slot_counts = requests
            .iter()
            .map(|(_, _, _, slot_count)| *slot_count)
            .collect::<Vec<_>>();
        let outcomes = extsload_batch_with_concurrency(
            transport,
            &calls,
            &slot_counts,
            Some(block),
            max_in_flight,
        )
        .await?;
        if outcomes.len() != calls.len() {
            return Err(decode_error(format!(
                "V4 scalar batch answered {} of {} extsload calls",
                outcomes.len(),
                calls.len()
            )));
        }
        for ((manager, start, end, slot_count), outcome) in requests.iter().zip(&outcomes) {
            let data = returned_data(outcome, *manager, "V4 slot0/liquidity extsload")?;
            let values = decode_extsload(data, *slot_count)?;
            for (pool, pair) in pool_wave[*start..*end].iter().zip(values.chunks_exact(2)) {
                let slot0_word = U256::from_be_bytes::<32>(pair[0].0);
                let liquidity_word = U256::from_be_bytes::<32>(pair[1].0);
                states.push(decode_scalar_state(pool, slot0_word, liquidity_word)?);
            }
        }
    }
    Ok(states)
}

fn decode_scalar_state(
    pool: &V4PoolSnapshotSpec,
    slot0_word: U256,
    liquidity_word: U256,
) -> ProviderResult<ScalarState> {
    if !(slot0_word >> 232u32).is_zero() {
        return Err(decode_error(format!(
            "V4 pool {} Slot0 has nonzero reserved bits [232, 256)",
            pool.pool_id
        )));
    }
    let parts = decode_v4_slot0(slot0_word);
    let slot0 = V4Slot0::from_storage_word(slot0_word);
    if slot0.sqrt_price_x96.is_zero() {
        return Err(decode_error(format!(
            "V4 pool {} returned zero Slot0 sqrtPriceX96; the identity or manager is not initialized there",
            pool.pool_id
        )));
    }
    if slot0.sqrt_price_x96 < U256::from(MIN_SQRT_RATIO)
        || slot0.sqrt_price_x96 >= U256::from(MAX_SQRT_RATIO)
    {
        return Err(decode_error(format!(
            "V4 pool {} sqrtPriceX96 {} is outside [{MIN_SQRT_RATIO}, {MAX_SQRT_RATIO})",
            pool.pool_id, slot0.sqrt_price_x96
        )));
    }
    if !(MIN_TICK..=MAX_TICK).contains(&parts.tick) {
        return Err(decode_error(format!(
            "V4 pool {} Slot0 tick {} is outside [{MIN_TICK}, {MAX_TICK}]",
            pool.pool_id, parts.tick
        )));
    }
    if pool.pool_key.fee != V4_DYNAMIC_FEE_FLAG && parts.lp_fee != pool.pool_key.fee {
        return Err(decode_error(format!(
            "V4 static pool {} Slot0 lpFee {} differs from PoolKey fee {}",
            pool.pool_id, parts.lp_fee, pool.pool_key.fee
        )));
    }
    let liquidity = u128::try_from(liquidity_word).map_err(|_| {
        decode_error(format!(
            "V4 pool {} liquidity word has nonzero high 128 bits",
            pool.pool_id
        ))
    })?;
    Ok(ScalarState {
        slot0,
        liquidity,
        bounds: bitmap_word_bounds(pool.pool_key.tick_spacing)?,
    })
}

/// The spacing-bounded word domain, taken from the verifier's one domain
/// definition: the reader that produces a map and the verifier that re-reads one
/// must agree on which words exist, or "absence means zero" would mean two
/// different things.
fn bitmap_word_bounds(tick_spacing: i32) -> ProviderResult<(i16, i16)> {
    let (lowest, highest) =
        crate::liquidity_verifier::bitmap_word_domain(tick_spacing).map_err(|_| {
            ProviderError::InvalidParams {
                message: format!("V4 tick spacing {tick_spacing} has no bitmap word domain"),
            }
        })?;
    let lowest = i16::try_from(lowest).map_err(|_| ProviderError::InvalidParams {
        message: format!("lowest V4 bitmap word {lowest} does not fit int16"),
    })?;
    let highest = i16::try_from(highest).map_err(|_| ProviderError::InvalidParams {
        message: format!("highest V4 bitmap word {highest} does not fit int16"),
    })?;
    Ok((lowest, highest))
}

fn bitmap_wave_ranges(
    bounds: &[(i16, i16)],
    wave_budget: usize,
) -> ProviderResult<Vec<(usize, usize)>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut used = 0usize;
    for (index, &(lowest, highest)) in bounds.iter().enumerate() {
        let count = word_count(lowest, highest)?;
        if used > 0 && used.saturating_add(count) > wave_budget {
            ranges.push((start, index));
            start = index;
            used = 0;
        }
        used = used.saturating_add(count);
    }
    if start < bounds.len() {
        ranges.push((start, bounds.len()));
    }
    Ok(ranges)
}

fn word_count(lowest: i16, highest: i16) -> ProviderResult<usize> {
    let span = i32::from(highest) - i32::from(lowest) + 1;
    usize::try_from(span).map_err(|_| {
        decode_error(format!(
            "V4 bitmap word span [{lowest}, {highest}] is not a readable length"
        ))
    })
}

/// Exactly-once accounting over every pool's spacing-bounded bitmap word domain.
///
/// A decoded map keeps only nonzero words, so absence means zero. That reading is
/// only sound when the read asked for, and decoded, every domain word exactly
/// once; this ledger is where a dropped request, a duplicated one, or a word
/// outside the pool's domain becomes a refusal instead of a quiet zero.
struct BitmapWordLedger {
    pool_ids: Vec<B256>,
    bounds: Vec<(i16, i16)>,
    expected: Vec<usize>,
    pending: Vec<HashSet<i32>>,
}

impl BitmapWordLedger {
    fn new(pools: &[V4PoolSnapshotSpec], bounds: &[(i16, i16)]) -> ProviderResult<Self> {
        let mut expected = Vec::with_capacity(bounds.len());
        let mut pending = Vec::with_capacity(bounds.len());
        for &(lowest, highest) in bounds {
            expected.push(word_count(lowest, highest)?);
            pending.push((i32::from(lowest)..=i32::from(highest)).collect());
        }
        Ok(Self {
            pool_ids: pools.iter().map(|pool| pool.pool_id).collect(),
            bounds: bounds.to_vec(),
            expected,
            pending,
        })
    }

    /// Claim one decoded word for a pool.
    fn decoded(&mut self, pool_index: usize, word: i32) -> ProviderResult<()> {
        if self.pending[pool_index].remove(&word) {
            return Ok(());
        }
        let (lowest, highest) = self.bounds[pool_index];
        Err(decode_error(format!(
            "V4 pool {} decoded bitmap word {word} twice or outside its spacing-bounded domain [{lowest}, {highest}]; coverage cannot be Tracked",
            self.pool_ids[pool_index]
        )))
    }

    /// Every expected word must have been claimed exactly once.
    fn verify(&self) -> ProviderResult<()> {
        for (index, pending) in self.pending.iter().enumerate() {
            let Some(&missing) = pending.iter().min() else {
                continue;
            };
            return Err(decode_error(format!(
                "V4 pool {} decoded {} of {} spacing-bounded bitmap words; word {missing} was never answered",
                self.pool_ids[index],
                self.expected[index] - pending.len(),
                self.expected[index]
            )));
        }
        Ok(())
    }
}

#[expect(clippy::type_complexity)]
fn bitmap_requests(
    pools: &[V4PoolSnapshotSpec],
    bounds: &[(i16, i16)],
    start: usize,
    end: usize,
) -> ProviderResult<(Vec<(Address, Bytes)>, Vec<BitmapRequest>)> {
    let mut calls = Vec::new();
    let mut requests = Vec::new();
    for pool_index in start..end {
        let pool = &pools[pool_index];
        let state = v4_pool_state_base_slot(pool.pool_id);
        let (lowest, highest) = bounds[pool_index];
        let request_cap = i32::try_from(EXTSLOAD_SLOT_BATCH)
            .map_err(|_| decode_error("V4 extsload request cap does not fit i32"))?;
        let mut first = lowest;
        loop {
            let remaining = i32::from(highest) - i32::from(first) + 1;
            let word_count = usize::try_from(remaining.min(request_cap))
                .map_err(|_| decode_error("negative V4 bitmap request length"))?;
            let slots: Vec<B256> = (0..word_count)
                .map(|offset| {
                    let offset = i32::try_from(offset)
                        .map_err(|_| decode_error("V4 bitmap request offset does not fit i32"))?;
                    let word = i16::try_from(i32::from(first) + offset)
                        .map_err(|_| decode_error("V4 bitmap request word does not fit int16"))?;
                    Ok(slot_word(v4_tick_bitmap_word_slot(word, state)))
                })
                .collect::<ProviderResult<_>>()?;
            calls.push((pool.pool_manager, encode_extsload(&slots)));
            requests.push(BitmapRequest {
                pool_index,
                manager: pool.pool_manager,
                first_word: first,
                word_count,
            });
            if remaining <= request_cap {
                break;
            }
            let advance = i32::try_from(word_count)
                .map_err(|_| decode_error("V4 bitmap request length does not fit i32"))?;
            first = i16::try_from(i32::from(first) + advance)
                .map_err(|_| decode_error("V4 bitmap request advanced outside int16"))?;
        }
    }
    Ok((calls, requests))
}

async fn flush_tick_wave(
    transport: &impl ContractRead,
    keys: &mut Vec<TickKey>,
    ticks: &mut [HashMap<i32, TickInfo>],
    block: u64,
    max_in_flight: NonZeroUsize,
) -> ProviderResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut calls = Vec::new();
    let mut requests = Vec::new();
    let mut start = 0;
    while start < keys.len() {
        let manager = keys[start].1;
        let mut end = start;
        while end < keys.len() && end - start < EXTSLOAD_SLOT_BATCH && keys[end].1 == manager {
            end += 1;
        }
        let slots: Vec<B256> = keys[start..end]
            .iter()
            .map(|(_, _, state, tick)| slot_word(v4_tick_mapping_slot(*tick, *state)))
            .collect();
        calls.push((manager, encode_extsload(&slots)));
        requests.push((start, end));
        start = end;
    }

    let slot_counts: Vec<usize> = requests.iter().map(|(start, end)| end - start).collect();
    let outcomes = extsload_batch_with_concurrency(
        transport,
        &calls,
        &slot_counts,
        Some(block),
        max_in_flight,
    )
    .await?;
    if outcomes.len() != calls.len() {
        return Err(decode_error(format!(
            "V4 tick batch answered {} of {} extsload calls",
            outcomes.len(),
            calls.len()
        )));
    }
    for ((start, end), outcome) in requests.iter().zip(&outcomes) {
        let manager = keys[*start].1;
        let data = returned_data(outcome, manager, "V4 ticks extsload")?;
        let values = decode_extsload(data, end - start)?;
        for ((pool_index, _, _, tick), value) in keys[*start..*end].iter().zip(&values) {
            let (liquidity_gross, liquidity_net) = decode_v4_tick_slot(*value);
            ticks[*pool_index].insert(
                *tick,
                TickInfo {
                    liquidity_gross,
                    liquidity_net,
                    block,
                },
            );
        }
    }
    keys.clear();
    Ok(())
}

fn initialized_ticks(word: i32, bitmap: U256, tick_spacing: i32) -> ProviderResult<Vec<i32>> {
    let base = word.checked_mul(256);
    let mut ticks = Vec::new();
    for bit in 0u8..=255 {
        if !bitmap.bit(usize::from(bit)) {
            continue;
        }
        let tick = base
            .and_then(|base| base.checked_add(i32::from(bit)))
            .and_then(|compressed| compressed.checked_mul(tick_spacing))
            .ok_or_else(|| ProviderError::InvalidParams {
                message: format!(
                    "V4 bitmap word {word} bit {bit} with tick spacing {tick_spacing} overflows the tick domain"
                ),
            })?;
        if !(MIN_TICK..=MAX_TICK).contains(&tick) {
            return Err(ProviderError::InvalidParams {
                message: format!(
                    "V4 bitmap word {word} bit {bit} names tick {tick}, outside [{MIN_TICK}, {MAX_TICK}]"
                ),
            });
        }
        ticks.push(tick);
    }
    Ok(ticks)
}

fn returned_data<'a>(
    outcome: &'a MulticallOutcome,
    manager: Address,
    read: &str,
) -> ProviderResult<&'a [u8]> {
    match outcome {
        MulticallOutcome::Returned(data) => Ok(data),
        MulticallOutcome::Reverted(_) => Err(ProviderError::RpcError {
            code: -1,
            message: format!("{read} on PoolManager {manager} reverted at the read block"),
        }),
    }
}

fn slot_word(slot: U256) -> B256 {
    B256::from(slot.to_be_bytes::<32>())
}

fn offset_to_i16(offset: usize) -> ProviderResult<i16> {
    i16::try_from(offset).map_err(|_| decode_error("V4 response offset does not fit int16"))
}

fn decode_error(message: impl Into<String>) -> ProviderError {
    ProviderError::DecodingError {
        message: message.into(),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::boot_read_test_support::ScriptedBootTransport;
    use crate::multicall3::MULTICALL3_ADDRESS;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use alloy::dyn_abi::{DynSolType, DynSolValue};
    use alloy::primitives::{Address, Bytes, U128, U256};
    use degenbot_pools::{
        encode_v4_slot0, encode_v4_tick_info_slot, v4_liquidity_slot, v4_pool_id,
        v4_pool_state_base_slot, v4_slot0_slot, v4_tick_bitmap_word_slot, v4_tick_mapping_slot,
        PoolTickCoverage, V4Slot0Parts,
    };

    const BLOCK: u64 = 42;

    fn spec(fee: u32) -> V4PoolSnapshotSpec {
        spec_at(fee, 60)
    }

    fn spec_at(fee: u32, tick_spacing: i32) -> V4PoolSnapshotSpec {
        spec_numbered(fee, tick_spacing, 1)
    }

    fn spec_numbered(fee: u32, tick_spacing: i32, currency: u8) -> V4PoolSnapshotSpec {
        let pool_key = V4PoolKey {
            currency0: Address::ZERO,
            currency1: Address::repeat_byte(currency),
            fee,
            tick_spacing,
            hooks: Address::ZERO,
        };
        let pool_id = v4_pool_id(&pool_key);
        V4PoolSnapshotSpec {
            pool_manager: Address::repeat_byte(2),
            pool_id,
            pool_key,
        }
    }

    fn extsload(slots: &[B256]) -> Bytes {
        let values = slots
            .iter()
            .map(|slot| DynSolValue::FixedBytes(*slot, 32))
            .collect();
        let params = DynSolValue::Tuple(vec![DynSolValue::Array(values)]);
        let mut calldata = vec![0xdb, 0xd0, 0x35, 0xff];
        calldata.extend_from_slice(&params.abi_encode_params());
        Bytes::from(calldata)
    }

    fn extsload_answer(words: &[U256]) -> Vec<u8> {
        DynSolValue::Array(
            words
                .iter()
                .map(|word| DynSolValue::FixedBytes(B256::from(word.to_be_bytes::<32>()), 32))
                .collect(),
        )
        .abi_encode()
    }

    fn extsload_slot_count(data: &[u8]) -> usize {
        let ty: DynSolType = "bytes32[]".parse().expect("valid bytes32[] type");
        match ty.abi_decode(&data[4..]).expect("extsload calldata") {
            DynSolValue::Array(values) => values.len(),
            _ => panic!("extsload calldata payload was not a byte32 array"),
        }
    }

    /// Total extsload slots each aggregate3 envelope carried. The envelope shape
    /// is the read's own claim about the node budget, so the multi-pool tests
    /// assert it rather than only counting round trips.
    fn aggregate3_envelope_slot_counts(transport: &ScriptedBootTransport) -> Vec<usize> {
        let ty: DynSolType = "(address,bool,bytes)[]"
            .parse()
            .expect("valid Call3 array type");
        transport
            .calls()
            .iter()
            .filter(|(target, _)| *target == MULTICALL3_ADDRESS)
            .map(|(_, data)| {
                let decoded = ty
                    .abi_decode(&data[4..])
                    .expect("scripted transport emitted valid aggregate3 calldata");
                let DynSolValue::Array(calls) = decoded else {
                    panic!("aggregate3 calldata was not a call array");
                };
                calls
                    .iter()
                    .map(|call| {
                        let DynSolValue::Tuple(fields) = call else {
                            panic!("aggregate3 item was not a tuple");
                        };
                        let [_, _, DynSolValue::Bytes(inner)] = fields.as_slice() else {
                            panic!("aggregate3 item was not (address,bool,bytes)");
                        };
                        extsload_slot_count(inner)
                    })
                    .sum()
            })
            .collect()
    }

    /// The JSON-RPC request bytes one aggregate3 `eth_call` spends on the
    /// wire: `0x` plus two hex characters per calldata byte, plus a 1 KiB
    /// allowance for the method/id/params wrapper (a deliberate overestimate;
    /// the wrapper is a few hundred bytes).
    fn aggregate3_request_bytes(transport: &ScriptedBootTransport) -> Vec<usize> {
        transport
            .calls()
            .iter()
            .filter(|(target, _)| *target == MULTICALL3_ADDRESS)
            .map(|(_, data)| 2 * data.len() + 1024)
            .collect()
    }

    fn aggregate3_call_counts(transport: &ScriptedBootTransport) -> Vec<usize> {
        let ty: DynSolType = "(address,bool,bytes)[]"
            .parse()
            .expect("valid Call3 array type");
        transport
            .calls()
            .iter()
            .filter(|(target, _)| *target == MULTICALL3_ADDRESS)
            .map(|(_, data)| {
                let decoded = ty
                    .abi_decode(&data[4..])
                    .expect("scripted transport emitted valid aggregate3 calldata");
                let DynSolValue::Array(calls) = decoded else {
                    panic!("aggregate3 calldata was not a call array");
                };
                calls.len()
            })
            .collect()
    }

    fn scalar_call(spec: &V4PoolSnapshotSpec) -> Bytes {
        let state = v4_pool_state_base_slot(spec.pool_id);
        extsload(&[
            B256::from(v4_slot0_slot(state).to_be_bytes::<32>()),
            B256::from((state + U256::from(3)).to_be_bytes::<32>()),
        ])
    }

    fn slot0_with_lp_fee(lp_fee: u32) -> U256 {
        encode_v4_slot0(V4Slot0Parts {
            sqrt_price_x96: U256::from(1u64) << 96,
            tick: 0,
            protocol_fee: 0,
            lp_fee,
        })
    }

    fn slot0_word(spec: &V4PoolSnapshotSpec) -> U256 {
        slot0_with_lp_fee(spec.pool_key.fee)
    }

    fn with_sqrt_price(slot0: U256, sqrt_price_x96: U256) -> U256 {
        let mask = U256::from_limbs([u64::MAX, u64::MAX, u64::from(u32::MAX), 0]);
        (slot0 & !mask) | sqrt_price_x96
    }

    fn bounds_oracle(tick_spacing: i32) -> (i16, i16) {
        match tick_spacing {
            1 => (-3466, 3465),
            10 => (-347, 346),
            60 => (-58, 57),
            200 => (-18, 17),
            _ => panic!("test has no independent bounds oracle for spacing {tick_spacing}"),
        }
    }

    fn bitmap_calls(spec: &V4PoolSnapshotSpec) -> Vec<(Bytes, Vec<i16>)> {
        let state = v4_pool_state_base_slot(spec.pool_id);
        let (lowest, highest) = bounds_oracle(spec.pool_key.tick_spacing);
        let words: Vec<i16> = (lowest..=highest).collect();
        words
            .chunks(1024)
            .map(|chunk| {
                let slots: Vec<B256> = chunk
                    .iter()
                    .map(|word| slot_word(v4_tick_bitmap_word_slot(*word, state)))
                    .collect();
                (extsload(&slots), chunk.to_vec())
            })
            .collect()
    }

    fn script_bitmaps(
        mut transport: ScriptedBootTransport,
        spec: &V4PoolSnapshotSpec,
        nonzero: &[(i16, U256)],
    ) -> ScriptedBootTransport {
        for (call, words) in bitmap_calls(spec) {
            let values: Vec<U256> = words
                .iter()
                .map(|word| {
                    nonzero
                        .iter()
                        .find(|(position, _)| position == word)
                        .map_or(U256::ZERO, |(_, bitmap)| *bitmap)
                })
                .collect();
            transport = transport.answer(spec.pool_manager, call, extsload_answer(&values));
        }
        transport
    }

    fn script_ticks(
        mut transport: ScriptedBootTransport,
        spec: &V4PoolSnapshotSpec,
        ticks: &[i32],
    ) -> ScriptedBootTransport {
        let state = v4_pool_state_base_slot(spec.pool_id);
        for chunk in ticks.chunks(1024) {
            let slots: Vec<B256> = chunk
                .iter()
                .map(|tick| slot_word(v4_tick_mapping_slot(*tick, state)))
                .collect();
            let row = encode_v4_tick_info_slot(&TickInfo {
                liquidity_gross: U128::from(7u64),
                liquidity_net: -3,
                block: 0,
            });
            transport = transport.answer(
                spec.pool_manager,
                extsload(&slots),
                extsload_answer(&vec![row; chunk.len()]),
            );
        }
        transport
    }

    fn initialized_empty_transport(spec: &V4PoolSnapshotSpec) -> ScriptedBootTransport {
        let transport = ScriptedBootTransport::new().answer(
            spec.pool_manager,
            scalar_call(spec),
            extsload_answer(&[slot0_word(spec), U256::ZERO]),
        );
        script_bitmaps(transport, spec, &[])
    }

    #[tokio::test]
    async fn native_zero_address_zero_fee_and_zero_liquidity_still_read_an_empty_map() {
        let pool = spec(0);
        let transport = initialized_empty_transport(&pool);

        let snapshots = fetch_v4_snapshots(
            &transport,
            std::slice::from_ref(&pool),
            BLOCK,
            NonZeroUsize::MIN,
        )
        .await
        .expect("native zero currency and static zero fee are valid");

        assert_eq!(snapshots.len(), 1);
        let snapshot = &snapshots[0];
        assert_eq!(snapshot.pool_key.currency0, Address::ZERO);
        assert_eq!(snapshot.pool_key.fee, 0);
        assert_eq!(snapshot.liquidity, 0);
        assert!(snapshot.liquidity_map.ticks.is_empty());
        assert!(snapshot.liquidity_map.bitmaps.is_empty());
        assert_eq!(snapshot.liquidity_map.tick_spacing, 60);
        assert_eq!(transport.batch_calls(), 2);
        assert_eq!(transport.calls_to(pool.pool_manager), 0);
    }

    #[tokio::test]
    async fn set_bits_resolve_packed_ticks_for_every_spacing_class() {
        for tick_spacing in [1, 10, 60, 200] {
            let pool = spec_at(3_000, tick_spacing);
            let negative_word = (U256::from(1u8) << 255) | U256::from(1u8);
            let transport = ScriptedBootTransport::new().answer(
                pool.pool_manager,
                scalar_call(&pool),
                extsload_answer(&[slot0_word(&pool), U256::from(123u64)]),
            );
            let mut transport = script_bitmaps(
                transport,
                &pool,
                &[(-1, negative_word), (0, U256::from(0b11u8))],
            );
            let expected = [-256 * tick_spacing, -tick_spacing, 0, tick_spacing];
            let state = v4_pool_state_base_slot(pool.pool_id);
            let tick_slots: Vec<B256> = expected
                .iter()
                .map(|tick| slot_word(v4_tick_mapping_slot(*tick, state)))
                .collect();
            let tick_values: Vec<U256> = expected
                .iter()
                .enumerate()
                .map(|(offset, _)| {
                    encode_v4_tick_info_slot(&TickInfo {
                        liquidity_gross: U128::from(1_000 + offset as u128),
                        liquidity_net: -(offset as i128) - 1,
                        block: 0,
                    })
                })
                .collect();
            transport = transport.answer(
                pool.pool_manager,
                extsload(&tick_slots),
                extsload_answer(&tick_values),
            );

            let snapshots = fetch_v4_snapshots(
                &transport,
                std::slice::from_ref(&pool),
                BLOCK,
                NonZeroUsize::MIN,
            )
            .await
            .expect("set bitmap bits resolve their packed tick rows");

            let snapshot = &snapshots[0];
            assert_eq!(snapshot.liquidity, 123);
            assert_eq!(snapshot.liquidity_map.coverage, PoolTickCoverage::Tracked);
            let mut actual: Vec<i32> = snapshot.liquidity_map.ticks.keys().copied().collect();
            actual.sort_unstable();
            assert_eq!(actual, expected, "spacing {tick_spacing}");
            for (offset, tick) in expected.iter().enumerate() {
                let row = &snapshot.liquidity_map.ticks[tick];
                assert_eq!(row.liquidity_gross, U128::from(1_000 + offset as u128));
                assert_eq!(row.liquidity_net, -(offset as i128) - 1);
                assert_eq!(row.block, BLOCK);
            }
            assert_eq!(snapshot.liquidity_map.bitmaps.len(), 2);
            let expected_batches = if tick_spacing == 1 { 4 } else { 3 };
            assert_eq!(
                transport.batch_calls(),
                expected_batches,
                "spacing {tick_spacing}: scalar, bitmap (the 6932-word spacing-1 domain splits under the request cap), and tick phases"
            );
            assert_eq!(transport.calls_to(pool.pool_manager), 0);
        }
    }

    #[tokio::test]
    async fn dynamic_fee_retains_the_sentinel_while_slot0_carries_the_current_fee() {
        let pool = spec(V4_DYNAMIC_FEE_FLAG);
        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[slot0_with_lp_fee(500), U256::from(9u64)]),
        );
        let transport = script_bitmaps(transport, &pool, &[]);

        let snapshot = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .expect("the exact dynamic sentinel permits a different current lpFee");

        assert_eq!(snapshot.pool_key.fee, V4_DYNAMIC_FEE_FLAG);
        assert_eq!(snapshot.slot0.lp_fee, U256::from(500u64));
        assert_eq!(snapshot.liquidity, 9);
        assert!(snapshot.liquidity_map.ticks.is_empty());
        assert_eq!(transport.batch_calls(), 2);
    }

    #[tokio::test]
    async fn a_static_fee_mismatch_is_refused_before_bitmap_reads() {
        let pool = spec(3_000);
        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[slot0_with_lp_fee(500), U256::ZERO]),
        );

        let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, ProviderError::DecodingError { message } if message.contains("differs from PoolKey fee")),
            "got {error:?}"
        );
        assert_eq!(transport.batch_calls(), 1);
    }

    #[tokio::test]
    async fn zero_slot0_is_refused_instead_of_becoming_an_empty_v4_map() {
        let pool = spec(3_000);
        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[U256::ZERO, U256::ZERO]),
        );

        let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, ProviderError::DecodingError { message } if message.contains("zero Slot0")),
            "got {error:?}"
        );
        assert_eq!(transport.batch_calls(), 1);
    }

    #[tokio::test]
    async fn malformed_scalar_payloads_and_value_counts_are_refused() {
        let pool = spec(3_000);
        let answers = [
            vec![0u8; 31],
            extsload_answer(&[slot0_word(&pool)]),
            extsload_answer(&[slot0_word(&pool), U256::ZERO, U256::ZERO]),
        ];
        for answer in answers {
            let transport =
                ScriptedBootTransport::new().answer(pool.pool_manager, scalar_call(&pool), answer);
            let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ProviderError::DecodingError { .. }),
                "got {error:?}"
            );
            assert_eq!(transport.batch_calls(), 1);
        }
    }

    #[tokio::test]
    async fn scalar_reserved_bits_price_tick_and_liquidity_domains_are_refused() {
        let pool = spec(3_000);
        let valid = decode_v4_slot0(slot0_word(&pool));
        let cases = [
            (
                slot0_word(&pool) | (U256::from(1u8) << 232),
                U256::ZERO,
                "reserved bits",
            ),
            (
                with_sqrt_price(
                    slot0_word(&pool),
                    U256::from(MIN_SQRT_RATIO) - U256::from(1u8),
                ),
                U256::ZERO,
                "sqrtPriceX96",
            ),
            (
                with_sqrt_price(slot0_word(&pool), U256::from(MAX_SQRT_RATIO)),
                U256::ZERO,
                "sqrtPriceX96",
            ),
            (
                encode_v4_slot0(V4Slot0Parts {
                    tick: MIN_TICK - 1,
                    ..valid
                }),
                U256::ZERO,
                "Slot0 tick",
            ),
            (
                encode_v4_slot0(V4Slot0Parts {
                    tick: MAX_TICK + 1,
                    ..valid
                }),
                U256::ZERO,
                "Slot0 tick",
            ),
            (slot0_word(&pool), U256::from(1u8) << 128, "high 128 bits"),
        ];
        for (case_index, (slot0, liquidity, expected)) in cases.into_iter().enumerate() {
            let transport = ScriptedBootTransport::new().answer(
                pool.pool_manager,
                scalar_call(&pool),
                extsload_answer(&[slot0, liquidity]),
            );
            let decoded_price = V4Slot0::from_storage_word(slot0).sqrt_price_x96;
            let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
                .await
                .unwrap_err();
            assert!(
                matches!(&error, ProviderError::DecodingError { message } if message.contains(expected)),
                "case {case_index} expected {expected}, decoded price {decoded_price}, max {MAX_SQRT_RATIO}, got {error:?}"
            );
            assert_eq!(transport.batch_calls(), 1);
        }
    }

    #[tokio::test]
    async fn malformed_bitmap_and_tick_value_counts_are_refused() {
        let pool = spec(3_000);
        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[slot0_word(&pool), U256::ZERO]),
        );
        let (bitmap_call, words) = bitmap_calls(&pool).remove(0);
        let transport = transport.answer(
            pool.pool_manager,
            bitmap_call,
            extsload_answer(&vec![U256::ZERO; words.len() - 1]),
        );
        let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ProviderError::DecodingError { message } if message.contains("returned 115 values for 116 slots")),
            "got {error:?}"
        );

        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[slot0_word(&pool), U256::ZERO]),
        );
        let transport = script_bitmaps(transport, &pool, &[(0, U256::from(1u8))]);
        let state = v4_pool_state_base_slot(pool.pool_id);
        let transport = transport.answer(
            pool.pool_manager,
            extsload(&[slot_word(v4_tick_mapping_slot(0, state))]),
            extsload_answer(&[]),
        );
        let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ProviderError::DecodingError { message } if message.contains("returned 0 values for 1 slots")),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn tick_domain_boundaries_are_inclusive_and_outside_bits_are_refused() {
        let pool = spec_at(3_000, 1);
        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[slot0_word(&pool), U256::ZERO]),
        );
        let transport = script_bitmaps(
            transport,
            &pool,
            &[
                (-3466, U256::from(1u8) << 24),
                (3465, U256::from(1u8) << 232),
            ],
        );
        let transport = script_ticks(transport, &pool, &[MIN_TICK, MAX_TICK]);
        let snapshot = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .expect("both inclusive tick-math boundaries are readable");
        let mut ticks: Vec<i32> = snapshot.liquidity_map.ticks.keys().copied().collect();
        ticks.sort_unstable();
        assert_eq!(ticks, [MIN_TICK, MAX_TICK]);
        assert_eq!(snapshot.liquidity_map.ticks[&MIN_TICK].block, BLOCK);
        assert_eq!(snapshot.liquidity_map.ticks[&MAX_TICK].block, BLOCK);

        for (word, bit) in [(-3466, 23), (3465, 255)] {
            let transport = ScriptedBootTransport::new().answer(
                pool.pool_manager,
                scalar_call(&pool),
                extsload_answer(&[slot0_word(&pool), U256::ZERO]),
            );
            let transport = script_bitmaps(transport, &pool, &[(word, U256::from(1u8) << bit)]);
            let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
                .await
                .unwrap_err();
            assert!(
                matches!(&error, ProviderError::InvalidParams { message } if message.contains("outside")),
                "word {word} bit {bit}: got {error:?}"
            );
            assert_eq!(
                transport.batch_calls(),
                3,
                "no tick read is attempted: scalar plus the two bitmap envelopes of the spacing-1 domain"
            );
        }
    }

    #[tokio::test]
    async fn highest_valid_sqrt_price_retains_every_uint160_bit() {
        let pool = spec(3_000);
        let price = U256::from(MAX_SQRT_RATIO) - U256::from(1u8);
        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[with_sqrt_price(slot0_word(&pool), price), U256::ZERO]),
        );
        let transport = script_bitmaps(transport, &pool, &[]);

        let snapshot = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .expect("MAX_SQRT_RATIO - 1 is inside the V4 price domain");

        assert_eq!(snapshot.slot0.sqrt_price_x96, price);
    }

    #[tokio::test]
    async fn scalar_extsload_groups_pools_and_bitmap_envelopes_split_without_losing_input_order() {
        let pools: Vec<V4PoolSnapshotSpec> = (1..=129)
            .map(|currency| spec_numbered(3_000, 60, currency))
            .collect();
        let scalar_slots = pools
            .iter()
            .flat_map(|pool| {
                let state = v4_pool_state_base_slot(pool.pool_id);
                [
                    slot_word(v4_slot0_slot(state)),
                    slot_word(v4_liquidity_slot(state)),
                ]
            })
            .collect::<Vec<_>>();
        let scalar_values = pools
            .iter()
            .enumerate()
            .flat_map(|(index, pool)| [slot0_word(pool), U256::from(index + 1)])
            .collect::<Vec<_>>();
        let mut transport = ScriptedBootTransport::new().answer(
            pools[0].pool_manager,
            extsload(&scalar_slots),
            extsload_answer(&scalar_values),
        );
        for pool in &pools {
            transport = script_bitmaps(transport, pool, &[]);
        }

        let snapshots = fetch_v4_snapshots(
            &transport,
            &pools,
            BLOCK,
            NonZeroUsize::new(4).expect("nonzero concurrency"),
        )
        .await
        .expect("129 bitmap calls split into 32-call envelopes under the request cap");

        for (index, (snapshot, pool)) in snapshots.iter().zip(&pools).enumerate() {
            assert_eq!(snapshot.pool_id, pool.pool_id, "input order is retained");
            assert_eq!(snapshot.liquidity, (index + 1) as u128);
        }
        assert_eq!(
            aggregate3_call_counts(&transport),
            [1, 32, 32, 32, 32, 1],
            "one scalar call covers 129 pools; bitmap calls split into 32-call envelopes under the 256 KiB request cap"
        );
        assert_eq!(
            aggregate3_envelope_slot_counts(&transport),
            [258, 32 * 116, 32 * 116, 32 * 116, 32 * 116, 116],
            "129 spacing-60 pools read 116 words each, split at the request-byte budget"
        );
        assert!(
            aggregate3_request_bytes(&transport)
                .iter()
                .all(|bytes| *bytes <= EXTSLOAD_ENVELOPE_REQUEST_BYTES),
            "every envelope stays inside the reader's request-byte budget"
        );
        assert_eq!(
            transport.calls_to(pools[0].pool_manager),
            0,
            "no oversized envelope fell back to one RPC per pool"
        );
    }

    #[tokio::test]
    async fn extsload_envelopes_split_at_128_calls_without_losing_input_order() {
        let manager = Address::repeat_byte(2);
        let request_count = 129;
        let mut calls = Vec::with_capacity(request_count);
        let mut transport = ScriptedBootTransport::new();
        for request in 0..request_count {
            let call = extsload(&[slot_word(U256::from(request + 1))]);
            let answer = U256::from(1_000 + request);
            transport = transport.answer(manager, call.clone(), extsload_answer(&[answer]));
            calls.push((manager, call));
        }
        let slot_counts = vec![1; request_count];

        let outcomes = extsload_batch_with_concurrency(
            &transport,
            &calls,
            &slot_counts,
            Some(BLOCK),
            NonZeroUsize::new(4).expect("nonzero concurrency"),
        )
        .await
        .expect("129 one-slot calls split at the 128-call envelope boundary");

        assert_eq!(outcomes.len(), request_count);
        for (request, outcome) in outcomes.iter().enumerate() {
            let data = returned_data(outcome, manager, "test extsload").expect("call returned");
            let values = decode_extsload(data, 1).expect("one returned slot");
            assert_eq!(
                U256::from_be_bytes::<32>(values[0].0),
                U256::from(1_000 + request),
                "outcome {request} retained its input position"
            );
        }
        assert_eq!(aggregate3_call_counts(&transport), [128, 1]);
        assert_eq!(transport.calls_to(manager), 0, "no per-call fallback");
    }

    #[tokio::test]
    async fn extsload_envelopes_split_at_the_request_byte_budget_and_flatten_in_order() {
        let manager = Address::repeat_byte(2);
        let request_count = 17;
        let mut calls = Vec::with_capacity(request_count);
        let mut transport = ScriptedBootTransport::new();
        for request in 0..request_count {
            let mut slots = vec![B256::ZERO; EXTSLOAD_SLOT_BATCH];
            slots[0] = slot_word(U256::from(request + 1));
            let call = extsload(&slots);
            let answer = U256::from(1_000 + request);
            transport = transport.answer(
                manager,
                call.clone(),
                extsload_answer(&vec![answer; EXTSLOAD_SLOT_BATCH]),
            );
            calls.push((manager, call));
        }
        let slot_counts = vec![EXTSLOAD_SLOT_BATCH; request_count];

        let outcomes = extsload_batch_with_concurrency(
            &transport,
            &calls,
            &slot_counts,
            Some(BLOCK),
            NonZeroUsize::new(4).expect("nonzero concurrency"),
        )
        .await
        .expect("17 requests of 1024 slots split at the request-byte budget");

        assert_eq!(outcomes.len(), request_count);
        for (request, outcome) in outcomes.iter().enumerate() {
            let data = returned_data(outcome, manager, "test extsload").expect("call returned");
            let values = decode_extsload(data, EXTSLOAD_SLOT_BATCH).expect("exact slot count");
            let expected = U256::from(1_000 + request);
            assert!(
                values
                    .iter()
                    .all(|value| U256::from_be_bytes::<32>(value.0) == expected),
                "outcome {request} retained its input position"
            );
        }
        assert_eq!(
            aggregate3_call_counts(&transport),
            [3, 3, 3, 3, 3, 2],
            "three 1024-slot requests fill the 256 KiB request budget; the rest split"
        );
        let requests = aggregate3_request_bytes(&transport);
        assert!(
            requests
                .iter()
                .all(|bytes| *bytes <= EXTSLOAD_ENVELOPE_REQUEST_BYTES),
            "every envelope stays inside the reader's request-byte budget: {requests:?}"
        );
        assert_eq!(transport.calls_to(manager), 0, "no per-call fallback");
    }

    /// The observed failure shape: the 8,192-pool scalar snapshot batch packs
    /// 16 `extsload` calls of 1,024 slots each. One aggregate3 envelope
    /// carrying all 16 is ~1.06 MB on the wire, over the 1 MiB public WS
    /// message cap, so the server closes with code 1009 and alloy-pubsub
    /// redispatches the same request forever. The batch must split into
    /// envelopes that each stay under the cap.
    #[tokio::test]
    async fn eight_thousand_pool_scalar_batch_fits_the_ws_message_cap() {
        const NODE_WS_MESSAGE_CAP: usize = 1024 * 1024;
        // Probed on the default Base endpoint: 499,918 bytes answered,
        // 500,120 bytes replied with the unparseable `{"result":null,"id":-1}`.
        const NODE_GATEWAY_REQUEST_CAP: usize = 500_000;
        let manager = Address::repeat_byte(2);
        let request_count = 16;
        let mut calls = Vec::with_capacity(request_count);
        let mut transport = ScriptedBootTransport::new();
        for request in 0..request_count {
            let mut slots = vec![B256::ZERO; EXTSLOAD_SLOT_BATCH];
            slots[0] = slot_word(U256::from(request + 1));
            let call = extsload(&slots);
            transport = transport.answer(
                manager,
                call.clone(),
                extsload_answer(&vec![U256::from(1_000 + request); EXTSLOAD_SLOT_BATCH]),
            );
            calls.push((manager, call));
        }
        let slot_counts = vec![EXTSLOAD_SLOT_BATCH; request_count];

        let outcomes = extsload_batch_with_concurrency(
            &transport,
            &calls,
            &slot_counts,
            Some(BLOCK),
            NonZeroUsize::new(4).expect("nonzero concurrency"),
        )
        .await
        .expect("16 x 1024-slot requests split under the node's WS cap");

        assert_eq!(outcomes.len(), request_count);
        for (request, outcome) in outcomes.iter().enumerate() {
            let data = returned_data(outcome, manager, "test extsload").expect("call returned");
            let values = decode_extsload(data, EXTSLOAD_SLOT_BATCH).expect("exact slot count");
            assert_eq!(
                values.len(),
                EXTSLOAD_SLOT_BATCH,
                "outcome {request} is complete"
            );
            assert_eq!(
                U256::from_be_bytes::<32>(values[0].0),
                U256::from(1_000 + request),
                "outcome {request} retained its input position"
            );
        }
        let requests = aggregate3_request_bytes(&transport);
        assert!(
            requests.len() > 1,
            "one 16-call envelope exceeds the node's WS message cap: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|bytes| *bytes <= EXTSLOAD_ENVELOPE_REQUEST_BYTES),
            "every envelope stays inside the reader's 256 KiB request budget: {requests:?}"
        );
        assert!(
            requests.iter().all(|bytes| *bytes < NODE_WS_MESSAGE_CAP),
            "every envelope stays below the node's 1 MiB WS message cap: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|bytes| *bytes < NODE_GATEWAY_REQUEST_CAP),
            "every envelope stays below the gateway's ~500 KB rejection cliff: {requests:?}"
        );
        assert_eq!(transport.calls_to(manager), 0, "no per-call fallback");
    }

    #[tokio::test]
    async fn spacing_one_multi_pool_waves_decode_every_domain_word_once() {
        // Three spacing-1 domains are 3 x 6932 = 20,796 words: more than one
        // 16,384-word wave, and more than one 1024-slot request per pool.
        let pools = [
            spec_numbered(3_000, 1, 1),
            spec_numbered(3_000, 1, 2),
            spec_numbered(3_000, 1, 3),
        ];
        let scalar_slots = pools
            .iter()
            .flat_map(|pool| {
                let state = v4_pool_state_base_slot(pool.pool_id);
                [
                    slot_word(v4_slot0_slot(state)),
                    slot_word(v4_liquidity_slot(state)),
                ]
            })
            .collect::<Vec<_>>();
        let scalar_values = pools
            .iter()
            .flat_map(|pool| [slot0_word(pool), U256::ZERO])
            .collect::<Vec<_>>();
        let mut transport = ScriptedBootTransport::new().answer(
            pools[0].pool_manager,
            extsload(&scalar_slots),
            extsload_answer(&scalar_values),
        );
        // The last pool carries an initialized tick, so the second wave's
        // words have to be decoded for the snapshot to report it.
        transport = script_bitmaps(transport, &pools[0], &[]);
        transport = script_bitmaps(transport, &pools[1], &[]);
        transport = script_bitmaps(transport, &pools[2], &[(-3466, U256::from(1u8) << 24)]);
        transport = script_ticks(transport, &pools[2], &[MIN_TICK]);

        let snapshots = fetch_v4_snapshots(&transport, &pools, BLOCK, NonZeroUsize::MIN)
            .await
            .expect("two dense pools fill one wave and the third forms the next");

        assert_eq!(snapshots.len(), 3);
        assert!(snapshots[0].liquidity_map.ticks.is_empty());
        assert!(snapshots[1].liquidity_map.ticks.is_empty());
        let mut wave_two_ticks: Vec<i32> =
            snapshots[2].liquidity_map.ticks.keys().copied().collect();
        wave_two_ticks.sort_unstable();
        assert_eq!(
            wave_two_ticks,
            [MIN_TICK],
            "the tail wave's words reach the returned map"
        );
        assert_eq!(snapshots[2].liquidity_map.ticks[&MIN_TICK].block, BLOCK);
        for (snapshot, pool) in snapshots.iter().zip(&pools) {
            assert_eq!(snapshot.pool_id, pool.pool_id, "input order is retained");
            assert_eq!(snapshot.liquidity_map.coverage, PoolTickCoverage::Tracked);
        }
        assert_eq!(
            aggregate3_call_counts(&transport),
            [1, 3, 4, 3, 4, 3, 4, 1],
            "one scalar call; each 6932-word bitmap domain splits under the request cap; one tick wave"
        );
        let envelope_slots = aggregate3_envelope_slot_counts(&transport);
        assert_eq!(
            envelope_slots,
            [6, 3_072, 3_860, 3_072, 3_860, 3_072, 3_860, 1],
            "the scalar envelope carries two slots per pool; each bitmap pool contributes its full 6932-word domain, split across envelopes by the request budget"
        );
        assert_eq!(
            envelope_slots[1]
                + envelope_slots[2]
                + envelope_slots[3]
                + envelope_slots[4]
                + envelope_slots[5]
                + envelope_slots[6],
            3 * 6_932,
            "every spacing-1 domain word is read exactly once"
        );
        assert_eq!(transport.calls_to(pools[0].pool_manager), 0);
    }

    #[test]
    fn bitmap_word_ledger_refuses_duplicate_out_of_domain_and_unanswered_words() {
        let pools = [spec_at(3_000, 60)];
        let mut ledger =
            BitmapWordLedger::new(&pools, &[(0i16, 2i16)]).expect("a three-word domain");

        ledger.decoded(0, 0).expect("first claim of word 0");
        let duplicate = ledger.decoded(0, 0).unwrap_err();
        assert!(
            matches!(&duplicate, ProviderError::DecodingError { message } if message.contains("word 0") && message.contains("twice")),
            "got {duplicate:?}"
        );
        let outside = ledger.decoded(0, 3).unwrap_err();
        assert!(
            matches!(&outside, ProviderError::DecodingError { message } if message.contains("[0, 2]")),
            "an out-of-domain word is a planning defect, got {outside:?}"
        );
        let unanswered = ledger.verify().unwrap_err();
        assert!(
            matches!(&unanswered, ProviderError::DecodingError { message } if message.contains("decoded 1 of 3") && message.contains("word 1")),
            "got {unanswered:?}"
        );

        ledger.decoded(0, 1).expect("word 1");
        ledger.decoded(0, 2).expect("word 2");
        ledger
            .verify()
            .expect("every domain word claimed exactly once");
    }

    #[tokio::test]
    async fn scripted_answers_are_keyed_by_the_whole_slot_list() {
        use crate::abi::ContractRead;

        let manager = Address::repeat_byte(2);
        let one_slot = extsload(&[slot_word(U256::from(1u8))]);
        let two_slots = extsload(&[slot_word(U256::from(1u8)), slot_word(U256::from(2u8))]);
        let transport = ScriptedBootTransport::new().answer(
            manager,
            one_slot.clone(),
            extsload_answer(&[U256::from(7u8)]),
        );

        transport
            .call(manager, one_slot, Some(BLOCK))
            .await
            .expect("the scripted slot list answers");
        let regrouped = transport
            .call(manager, two_slots, Some(BLOCK))
            .await
            .unwrap_err();
        assert!(
            matches!(regrouped, ProviderError::ConnectionFailed { .. }),
            "a different slot list must not be served from a nearby scripted answer, got {regrouped:?}"
        );
    }

    #[tokio::test]
    async fn tick_planning_flushes_at_sixteen_k_entries() {
        let pool = spec_at(3_000, 1);
        let nonzero: Vec<(i16, U256)> = (0..65).map(|word| (word, U256::MAX)).collect();
        let ticks: Vec<i32> = (0..16_640).collect();
        let transport = ScriptedBootTransport::new().answer(
            pool.pool_manager,
            scalar_call(&pool),
            extsload_answer(&[slot0_word(&pool), U256::ZERO]),
        );
        let transport = script_bitmaps(transport, &pool, &nonzero);
        let transport = script_ticks(transport, &pool, &ticks);

        let snapshot = fetch_v4_snapshot(&transport, &pool, BLOCK)
            .await
            .expect("16K entries flush before the final 256-tick wave");

        assert_eq!(snapshot.liquidity_map.ticks.len(), 16_640);
        assert_eq!(
            snapshot.liquidity_map.ticks[&0].liquidity_gross,
            U128::from(7u64)
        );
        assert_eq!(snapshot.liquidity_map.ticks[&16_639].liquidity_net, -3);
        assert_eq!(snapshot.liquidity_map.ticks[&16_639].block, BLOCK);
        assert_eq!(
            transport.batch_calls(),
            10,
            "scalar, the two bitmap envelopes of the spacing-1 domain, the six envelopes of the 16K tick wave, and the final 256-tick wave"
        );
    }

    #[tokio::test]
    async fn invalid_pool_identities_are_refused_before_any_read() {
        let mut wrong_id = spec(3_000);
        wrong_id.pool_id = B256::ZERO;
        let mut unordered = spec(3_000);
        unordered.pool_key.currency1 = Address::ZERO;
        let zero_spacing = spec_at(3_000, 0);
        let negative_spacing = spec_at(3_000, -1);

        for pool in [wrong_id, unordered, zero_spacing, negative_spacing] {
            let transport = ScriptedBootTransport::new();
            let error = fetch_v4_snapshot(&transport, &pool, BLOCK)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ProviderError::InvalidParams { .. }),
                "got {error:?}"
            );
            assert_eq!(transport.calls(), Vec::new());
        }
    }

    /// Wraps the scripted transport with a delay and active-request gauge to
    /// prove the V4 snapshot wave stream really runs requests concurrently at
    /// the configured `max_in_flight` bound.
    struct ConcurrencyProbeTransport {
        inner: Arc<ScriptedBootTransport>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    impl ContractRead for ConcurrencyProbeTransport {
        fn call(
            &self,
            to: Address,
            data: Bytes,
            block: Option<u64>,
        ) -> impl std::future::Future<Output = ProviderResult<Bytes>> + Send {
            let inner = Arc::clone(&self.inner);
            let active = Arc::clone(&self.active);
            let max_active = Arc::clone(&self.max_active);
            async move {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                let result = inner.call(to, data, block).await;
                active.fetch_sub(1, Ordering::SeqCst);
                result
            }
        }
    }

    #[tokio::test]
    async fn snapshot_bitmap_waves_fill_the_configured_in_flight_bound() {
        let manager = Address::repeat_byte(2);
        let pools: Vec<V4PoolSnapshotSpec> = (0..2_200_u32)
            .map(|index| {
                let pool_key = V4PoolKey {
                    currency0: Address::ZERO,
                    currency1: Address::repeat_byte(1),
                    fee: index + 1,
                    tick_spacing: 60,
                    hooks: Address::ZERO,
                };
                V4PoolSnapshotSpec {
                    pool_manager: manager,
                    pool_id: v4_pool_id(&pool_key),
                    pool_key,
                }
            })
            .collect();
        let mut scripted = ScriptedBootTransport::new();
        for group in pools.chunks(EXTSLOAD_SLOT_BATCH / 2) {
            let slots: Vec<B256> = group
                .iter()
                .flat_map(|pool| {
                    let state = v4_pool_state_base_slot(pool.pool_id);
                    [
                        slot_word(v4_slot0_slot(state)),
                        slot_word(v4_liquidity_slot(state)),
                    ]
                })
                .collect();
            let values: Vec<U256> = group
                .iter()
                .flat_map(|pool| [slot0_word(pool), U256::from(1u64)])
                .collect();
            scripted = scripted.answer(manager, extsload(&slots), extsload_answer(&values));
        }
        for pool in &pools {
            scripted = script_bitmaps(scripted, pool, &[]);
        }
        let probe = ConcurrencyProbeTransport {
            inner: Arc::new(scripted),
            active: Arc::new(AtomicUsize::new(0)),
            max_active: Arc::new(AtomicUsize::new(0)),
        };

        let snapshots = fetch_v4_snapshots(
            &probe,
            &pools,
            BLOCK,
            NonZeroUsize::new(64).expect("nonzero concurrency"),
        )
        .await
        .expect("all snapshot envelopes answer");

        assert_eq!(snapshots.len(), pools.len());
        let observed = probe.max_active.load(Ordering::SeqCst);
        assert!(
            observed > 16,
            "bitmap waves must not serialize below the old 16-request bound; observed {observed}"
        );
        assert!(
            observed <= 64,
            "in-flight requests must respect max_in_flight=64; observed {observed}"
        );
    }

    #[tokio::test]
    async fn only_the_exact_dynamic_fee_sentinel_is_dynamic() {
        let transport = ScriptedBootTransport::new();
        let error = fetch_v4_snapshots(&transport, &[spec(0x80_0001)], BLOCK, NonZeroUsize::MIN)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, ProviderError::InvalidParams { message } if message.contains("0x800000")),
            "got {error:?}"
        );
        assert_eq!(transport.calls(), Vec::new());
    }
}
