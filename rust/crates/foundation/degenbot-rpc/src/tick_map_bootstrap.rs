//! Bootstrap reads for V3-family pools' whole tick maps: every initialized
//! tick at one pinned block, with the bitmap word that names it.
//!
//! [`crate::tick_bootstrap`] answers ONE word at a time — the shape a live walker
//! needs when it discovers a region mid-solve. A pool bootstrap needs the same
//! facts for the whole tick domain at one block, and a round trip per word is
//! the difference between a snapshot and a sweep. [`fetch_tick_maps`] flattens
//! three phases across pools through bounded Multicall3 concurrency:
//!
//! 1. `slot0()` identifies deployed-but-uninitialized pools, which need no
//!    bitmap or tick reads;
//! 2. `tickBitmap(int16)` covers only words that can contain a tick at each
//!    pool's spacing — 6932 words at spacing 1, 694 at 10, 116 at 60, and 36 at
//!    200;
//! 3. `ticks(int24)` resolves every set bit those words name.
//!
//! Calls from every pool fill each 1024-sub-call envelope. An empty initialized
//! pool reads only its spacing-bounded words and no tick rows; an uninitialized
//! pool costs only its slot0 sub-call.
//!
//! ## What an answer means
//!
//! A DECODED zero word is a known-empty region: nothing is recorded for it and
//! no tick inside it is read. That is the rule
//! [`crate::tick_bootstrap::fetch_tick_word_via`] already enforces one word at a
//! time, kept here so a bootstrapped map and a walker-filled map mean the same
//! thing.
//!
//! A word that fails to decode is NOT empty — it is a refusal. Folding a
//! malformed answer into "no ticks here" would hand every downstream walker an
//! authoritative-looking hole where the pool may hold liquidity, so the failure
//! propagates as the transport's own error, unchanged (decode failures surface as
//! [`ProviderError::DecodingError`], a transport fault as the fault itself).
//!
//! ## Result shape
//!
//! The answer is the crate's existing complete-map type, [`LiquidityMap`], built
//! through [`LiquidityMap::tracked_with_spacing`]: `coverage = Tracked` is what
//! [`crate::liquidity_verifier`] accepts as a full map, so a bootstrapped
//! snapshot can be checked against chain state through the seam that checks a
//! replay-built one.
//!
//! Only nonzero words appear in `bitmaps`: every spacing-admissible word absent
//! from that map was read at `block` and answered zero.

use std::num::NonZeroUsize;

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_math::concentrated_liquidity::tick_math::{MAX_TICK, MIN_TICK};
use degenbot_pools::TickInfo;
use hashbrown::HashMap;

use crate::abi::{ContractRead, IUniswapV3Pool, Slot0Prefix, TickLiquidity};
use crate::liquidity_verifier::LiquidityMap;
use crate::multicall3::{multicall3_batch_with_concurrency, MulticallOutcome};

/// `keccak256("tickBitmap(int16)")[0..4]` = `0x5339c296`.
pub const TICK_BITMAP_SELECTOR: [u8; 4] = [0x53, 0x39, 0xc2, 0x96];

/// The lowest bitmap word a valid tick can occupy: `MIN_TICK >> 8` for
/// `MIN_TICK = -887272`, i.e. `-3466`. Below it no bit can name a tick inside
/// the tick-math domain.
pub const LOWEST_BITMAP_WORD: i16 = -3466;

/// The highest bitmap word a valid tick can occupy: `MAX_TICK >> 8` for
/// `MAX_TICK = 887272`, i.e. `3465`.
pub const HIGHEST_BITMAP_WORD: i16 = 3465;

/// Read `pool`'s complete tick map at `block`.
///
/// The map is COMPLETE for the tick domain, not sparse: `slot0` skips a
/// deployed-but-uninitialized pool, every bitmap word that can contain a tick at
/// `tick_spacing` is read otherwise, and every set bit is resolved to its
/// `(liquidityGross, liquidityNet)` row. `block` is the snapshot height, named by
/// every sub-call, so the map is one block's map.
///
/// # Errors
///
/// - [`ProviderError::InvalidParams`] when `tick_spacing` is outside
///   `[1, 32767]` (a zero spacing collapses every bit onto tick `0`, and every
///   consumer of the map reads ticks as multiples of it), or when a bitmap bit
///   names a tick outside `[MIN_TICK, MAX_TICK]` — a pool cannot initialize
///   one, so the answer is refused rather than stored.
/// - The transport's own [`ProviderError`] when a call cannot be answered; it
///   crosses this read unchanged, so an outage never reads as an empty map.
/// - [`ProviderError::RpcError`] when a `tickBitmap(int16)` or `ticks(int24)`
///   sub-call reverts at `block` ("not initialized" is a `False` flag on a
///   zeroed row, never a revert).
/// - [`ProviderError::DecodingError`] when a word is not one 32-byte word or a
///   tick row is not the `(uint128, int128)` pair.
pub async fn fetch_tick_map(
    transport: &impl ContractRead,
    pool: Address,
    tick_spacing: i32,
    block: u64,
) -> ProviderResult<LiquidityMap> {
    let mut maps =
        fetch_tick_maps(transport, &[(pool, tick_spacing)], block, NonZeroUsize::MIN).await?;
    maps.pop().ok_or_else(|| ProviderError::DecodingError {
        message: format!("tick-map batch on {pool} returned no map"),
    })
}

/// Read complete maps for many pools through bounded RPC working sets.
///
/// The slot0 wave identifies deployed-but-uninitialized pools. Only initialized
/// pools contribute spacing-bounded bitmap calls, and only set bitmap bits
/// contribute tick calls. Calls flatten across pools into full Multicall3
/// envelopes, while transient word/tick vectors never exceed the wave budget
/// (apart from one pool whose own bitmap domain exceeds it).
///
/// # Errors
///
/// Returns [`ProviderError::InvalidParams`] for invalid spacing or tick math,
/// [`ProviderError::DecodingError`] for malformed or missing answers, and the
/// transport's own error when any required read fails.
pub async fn fetch_tick_maps(
    transport: &impl ContractRead,
    pools: &[(Address, i32)],
    block: u64,
    max_in_flight: NonZeroUsize,
) -> ProviderResult<Vec<LiquidityMap>> {
    fetch_tick_maps_with_progress(
        transport,
        pools,
        block,
        max_in_flight,
        &|_progress: V3SnapshotReadProgress| {},
    )
    .await
}

/// Which phase of a V3 snapshot read is reporting progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V3SnapshotReadStage {
    /// Slot0/liquidity bounds reads.
    Bounds,
    /// Tick-bitmap word reads.
    Bitmap,
    /// Initialized tick reads.
    Ticks,
}

impl V3SnapshotReadStage {
    /// The console-facing stage name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bounds => "bounds",
            Self::Bitmap => "bitmap",
            Self::Ticks => "ticks",
        }
    }
}

/// One subphase progress snapshot from a V3 tick-map read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V3SnapshotReadProgress {
    /// The phase currently reading.
    pub stage: V3SnapshotReadStage,
    /// Units completed in the phase.
    pub done: u64,
    /// Units expected in the phase, or `None` while the denominator is unknown.
    pub total: Option<u64>,
}

/// Read complete V3 tick maps with a subphase progress callback.
///
/// # Errors
///
/// As [`fetch_tick_maps`].
#[expect(
    clippy::too_many_lines,
    reason = "one ordered tick-map read reports bounds, bitmap, and tick progress at the same awaits"
)]
pub async fn fetch_tick_maps_with_progress<F: Fn(V3SnapshotReadProgress)>(
    transport: &impl ContractRead,
    pools: &[(Address, i32)],
    block: u64,
    max_in_flight: NonZeroUsize,
    on_progress: &F,
) -> ProviderResult<Vec<LiquidityMap>> {
    let pool_count = u64::try_from(pools.len()).unwrap_or(u64::MAX);
    on_progress(V3SnapshotReadProgress {
        stage: V3SnapshotReadStage::Bounds,
        done: 0,
        total: Some(pool_count),
    });
    let bounds = read_initialized_bounds(transport, pools, block, max_in_flight).await?;
    on_progress(V3SnapshotReadProgress {
        stage: V3SnapshotReadStage::Bounds,
        done: pool_count,
        total: Some(pool_count),
    });
    let total_bitmap_words = u64::try_from(
        bounds
            .iter()
            .filter_map(|bound| bound.map(|(low, high)| i32::from(high) - i32::from(low) + 1))
            .sum::<i32>(),
    )
    .unwrap_or(u64::MAX);
    let mut bitmap_words_done = 0u64;
    let mut ticks_read = 0u64;
    on_progress(V3SnapshotReadProgress {
        stage: V3SnapshotReadStage::Bitmap,
        done: 0,
        total: Some(total_bitmap_words),
    });
    let mut bitmaps: Vec<HashMap<i32, U256>> = (0..pools.len()).map(|_| HashMap::new()).collect();
    let mut ticks: Vec<HashMap<i32, TickInfo>> = (0..pools.len()).map(|_| HashMap::new()).collect();
    let mut tick_keys = Vec::with_capacity(READ_WAVE_CALL_BUDGET);
    for (start, end) in bitmap_wave_ranges(&bounds) {
        let mut word_keys = Vec::new();
        let mut word_calls = Vec::new();
        for (index, bound) in bounds.iter().enumerate().take(end).skip(start) {
            let Some((lowest, highest)) = bound else {
                continue;
            };
            let (pool, tick_spacing) = pools[index];
            for word in *lowest..=*highest {
                word_keys.push((index, pool, tick_spacing, word));
                word_calls.push((pool, tick_bitmap_calldata(word)));
            }
        }
        if word_calls.is_empty() {
            continue;
        }
        let wave_words = u64::try_from(word_calls.len()).unwrap_or(u64::MAX);
        let word_outcomes =
            multicall3_batch_with_concurrency(transport, &word_calls, Some(block), max_in_flight)
                .await?;
        if word_outcomes.len() != word_calls.len() {
            return Err(ProviderError::DecodingError {
                message: format!(
                    "tickBitmap batch answered {} of {} words",
                    word_outcomes.len(),
                    word_calls.len()
                ),
            });
        }
        for ((index, pool, tick_spacing, word), outcome) in word_keys.iter().zip(&word_outcomes) {
            let bitmap = decode_bitmap_word(outcome, *pool, *word)?;
            if bitmap.is_zero() {
                continue;
            }
            let word_key = i32::from(*word);
            bitmaps[*index].insert(word_key, bitmap);
            for tick in initialized_ticks(word_key, bitmap, *tick_spacing)? {
                tick_keys.push((*index, *pool, tick));
                if tick_keys.len() == READ_WAVE_CALL_BUDGET {
                    let batch = u64::try_from(tick_keys.len()).unwrap_or(u64::MAX);
                    on_progress(V3SnapshotReadProgress {
                        stage: V3SnapshotReadStage::Ticks,
                        done: ticks_read,
                        total: None,
                    });
                    flush_tick_wave(transport, &mut tick_keys, &mut ticks, block, max_in_flight)
                        .await?;
                    ticks_read = ticks_read.saturating_add(batch);
                    on_progress(V3SnapshotReadProgress {
                        stage: V3SnapshotReadStage::Ticks,
                        done: ticks_read,
                        total: None,
                    });
                }
            }
        }
        bitmap_words_done = bitmap_words_done.saturating_add(wave_words);
        on_progress(V3SnapshotReadProgress {
            stage: V3SnapshotReadStage::Bitmap,
            done: bitmap_words_done,
            total: Some(total_bitmap_words),
        });
    }
    if !tick_keys.is_empty() {
        let batch = u64::try_from(tick_keys.len()).unwrap_or(u64::MAX);
        on_progress(V3SnapshotReadProgress {
            stage: V3SnapshotReadStage::Ticks,
            done: ticks_read,
            total: Some(ticks_read.saturating_add(batch)),
        });
        flush_tick_wave(transport, &mut tick_keys, &mut ticks, block, max_in_flight).await?;
        ticks_read = ticks_read.saturating_add(batch);
        on_progress(V3SnapshotReadProgress {
            stage: V3SnapshotReadStage::Ticks,
            done: ticks_read,
            total: Some(ticks_read),
        });
    }

    Ok(pools
        .iter()
        .enumerate()
        .map(|(index, (_, tick_spacing))| {
            LiquidityMap::tracked_with_spacing(
                std::mem::take(&mut ticks[index]),
                std::mem::take(&mut bitmaps[index]),
                *tick_spacing,
            )
        })
        .collect())
}

/// Validate spacing and read slot0, returning compact bitmap bounds for every
/// initialized pool and `None` for every uninitialized pool.
async fn read_initialized_bounds(
    transport: &impl ContractRead,
    pools: &[(Address, i32)],
    block: u64,
    max_in_flight: NonZeroUsize,
) -> ProviderResult<Vec<Option<(i16, i16)>>> {
    for (_, tick_spacing) in pools {
        if !(1..=32_767).contains(tick_spacing) {
            return Err(ProviderError::InvalidParams {
                message: format!(
                    "tick spacing {tick_spacing} is outside [1, 32767]: bitmap bits would not name distinct ticks"
                ),
            });
        }
    }
    if pools.is_empty() {
        return Ok(Vec::new());
    }
    let slot0_calls: Vec<(Address, Bytes)> = pools
        .iter()
        .map(|(pool, _)| {
            (
                *pool,
                Bytes::from(IUniswapV3Pool::slot0Call {}.abi_encode()),
            )
        })
        .collect();
    let slot0_outcomes =
        multicall3_batch_with_concurrency(transport, &slot0_calls, Some(block), max_in_flight)
            .await?;
    if slot0_outcomes.len() != slot0_calls.len() {
        return Err(ProviderError::DecodingError {
            message: format!(
                "slot0 batch answered {} of {} calls",
                slot0_outcomes.len(),
                slot0_calls.len()
            ),
        });
    }
    pools
        .iter()
        .zip(&slot0_outcomes)
        .map(|((pool, tick_spacing), outcome)| {
            Ok(if decode_slot0_initialized(outcome, *pool)? {
                Some(bitmap_word_bounds(*tick_spacing)?)
            } else {
                None
            })
        })
        .collect()
}

/// Maximum transient bitmap or tick sub-calls held by one read wave. The
/// database batch may be wider; this bounds RPC calldata, keys, and outcomes.
const READ_WAVE_CALL_BUDGET: usize = 16 * 1024;

type TickKey = (usize, Address, i32);

/// Pool-index ranges whose combined bitmap domains fit the transient call
/// budget. A single spacing-1 pool is permitted to exceed it because its domain
/// cannot be split without losing cross-pool call ordering simplicity.
fn bitmap_wave_ranges(bounds: &[Option<(i16, i16)>]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut used = 0_usize;
    for (index, bound) in bounds.iter().enumerate() {
        let count = bound.map_or(0, |(lowest, highest)| {
            usize::try_from(i32::from(highest) - i32::from(lowest) + 1).unwrap_or_default()
        });
        if used > 0 && used.saturating_add(count) > READ_WAVE_CALL_BUDGET {
            ranges.push((start, index));
            start = index;
            used = 0;
        }
        used = used.saturating_add(count);
    }
    if start < bounds.len() {
        ranges.push((start, bounds.len()));
    }
    ranges
}

/// Execute and drain one bounded tick wave directly into its per-pool maps.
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
    let calls: Vec<(Address, Bytes)> = keys
        .iter()
        .map(|(_, pool, tick)| Ok((*pool, tick_calldata(*tick)?)))
        .collect::<ProviderResult<Vec<_>>>()?;
    let outcomes =
        multicall3_batch_with_concurrency(transport, &calls, Some(block), max_in_flight).await?;
    if outcomes.len() != calls.len() {
        return Err(ProviderError::DecodingError {
            message: format!(
                "ticks(int24) batch answered {} of {} ticks",
                outcomes.len(),
                calls.len()
            ),
        });
    }
    for ((index, pool, tick), outcome) in keys.drain(..).zip(outcomes) {
        let liquidity = decode_tick_liquidity(&outcome, pool, tick)?;
        ticks[index].insert(
            tick,
            TickInfo {
                liquidity_gross: liquidity.gross,
                liquidity_net: liquidity.net,
                block,
            },
        );
    }
    Ok(())
}

/// Whether slot0 proves the pool has been initialized.
fn decode_slot0_initialized(outcome: &MulticallOutcome, pool: Address) -> ProviderResult<bool> {
    let data = returned_data(outcome, pool, "slot0()")?;
    Ok(!Slot0Prefix::decode(data)?.sqrt_price_x96.is_zero())
}

/// The bitmap words that can contain a valid tick at `tick_spacing`.
///
/// The first and last usable ticks are rounded INTO the tick-math domain before
/// their word positions are derived with Euclidean (floor) division. Words
/// outside that interval cannot name a tick at this spacing and are not read.
/// Inclusive bitmap-word bounds for one spacing, without materializing every
/// word before the reader has formed a bounded wave.
fn bitmap_word_bounds(tick_spacing: i32) -> ProviderResult<(i16, i16)> {
    let min_compressed =
        MIN_TICK.div_euclid(tick_spacing) + i32::from(MIN_TICK.rem_euclid(tick_spacing) != 0);
    let max_compressed = MAX_TICK.div_euclid(tick_spacing);
    let lowest = min_compressed.div_euclid(256);
    let highest = max_compressed.div_euclid(256);
    let lowest = i16::try_from(lowest).map_err(|_| ProviderError::InvalidParams {
        message: format!("lowest bitmap word {lowest} does not fit int16"),
    })?;
    let highest = i16::try_from(highest).map_err(|_| ProviderError::InvalidParams {
        message: format!("highest bitmap word {highest} does not fit int16"),
    })?;
    Ok((lowest, highest))
}

/// The `tickBitmap(int16)` calldata for `word`.
fn tick_bitmap_calldata(word: i16) -> Bytes {
    Bytes::from(IUniswapV3Pool::tickBitmapCall { wordPosition: word }.abi_encode())
}

/// The `ticks(int24)` calldata for `tick`.
fn tick_calldata(tick: i32) -> ProviderResult<Bytes> {
    let call = IUniswapV3Pool::ticksCall {
        tick: tick.try_into().map_err(|_| ProviderError::InvalidParams {
            message: format!("tick {tick} is outside the int24 range"),
        })?,
    };
    Ok(Bytes::from(call.abi_encode()))
}

/// The ticks `bitmap` initializes inside `word`, in ascending order.
///
/// The arithmetic is checked: a spacing that pushes a bit's tick past `i32` (or
/// past the tick-math domain) is refused instead of wrapping into a tick the
/// pool never mentioned.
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
                    "bitmap word {word} bit {bit} with tick spacing {tick_spacing} overflows the tick domain"
                ),
            })?;
        if !(MIN_TICK..=MAX_TICK).contains(&tick) {
            return Err(ProviderError::InvalidParams {
                message: format!(
                    "bitmap word {word} bit {bit} names tick {tick}, outside [{MIN_TICK}, {MAX_TICK}]"
                ),
            });
        }
        ticks.push(tick);
    }
    Ok(ticks)
}

/// Decode one word's payload as the getter's `uint256` answer.
fn decode_bitmap_word(
    outcome: &MulticallOutcome,
    pool: Address,
    word: i16,
) -> ProviderResult<U256> {
    let data = returned_data(outcome, pool, &format!("tickBitmap({word})"))?;
    IUniswapV3Pool::tickBitmapCall::abi_decode_returns_validate(data).map_err(|e| {
        ProviderError::DecodingError {
            message: format!("tickBitmap(int16) decode: {e}"),
        }
    })
}

/// Decode one tick row's payload as the `ticks(int24)` leading pair.
fn decode_tick_liquidity(
    outcome: &MulticallOutcome,
    pool: Address,
    tick: i32,
) -> ProviderResult<TickLiquidity> {
    let data = returned_data(outcome, pool, &format!("ticks({tick})"))?;
    TickLiquidity::decode(data)
}

/// One sub-call's payload, or the refusal a revert is here: an unreadable word
/// would otherwise become an empty region, and this read has no
/// "revert ⇒ empty" policy.
fn returned_data<'a>(
    outcome: &'a MulticallOutcome,
    pool: Address,
    read: &str,
) -> ProviderResult<&'a [u8]> {
    match outcome {
        MulticallOutcome::Returned(data) => Ok(data),
        MulticallOutcome::Reverted(_) => Err(ProviderError::RpcError {
            code: -1,
            message: format!("{read} on {pool} reverted at the read block"),
        }),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::abi::selector;
    use crate::boot_read_test_support::{word_int, word_u256, word_uint, ScriptedBootTransport};
    use crate::multicall3::MULTICALL3_BATCH_SIZE;
    use alloy::primitives::{address, U128};
    use degenbot_pools::PoolTickCoverage;
    use std::num::NonZeroUsize;

    /// The Uniswap V2 pair `allPairs(0)` names on Base, reused here only as a
    /// stable pool address for the scripted transports.
    const POOL: Address = address!("88A43bbDF9D098eEC7bCEda4e2494615dfD9bB9C");
    const BLOCK: u64 = 68_955_876;

    fn word_count() -> usize {
        words().len()
    }

    fn words() -> Vec<i16> {
        (LOWEST_BITMAP_WORD..=HIGHEST_BITMAP_WORD).collect()
    }

    fn tick_bitmap_call(word: i16) -> Bytes {
        Bytes::from(IUniswapV3Pool::tickBitmapCall { wordPosition: word }.abi_encode())
    }

    fn slot0_call() -> Bytes {
        Bytes::from(IUniswapV3Pool::slot0Call {}.abi_encode())
    }

    fn slot0_answer(sqrt_price: u128) -> Vec<u8> {
        [
            word_uint(sqrt_price),
            word_int(0),
            word_uint(0),
            word_uint(0),
            word_uint(0),
            word_uint(0),
            word_uint(1),
        ]
        .concat()
    }

    fn tick_call(tick: i32) -> Bytes {
        Bytes::from(
            IUniswapV3Pool::ticksCall {
                tick: tick.try_into().expect("test tick must fit int24"),
            }
            .abi_encode(),
        )
    }

    /// Script every bitmap word: `bitmaps` names the nonzero ones, every other
    /// word answers a decoded zero.
    fn scripted_words(bitmaps: &[(i16, U256)]) -> ScriptedBootTransport {
        let mut transport =
            ScriptedBootTransport::new().answer(POOL, slot0_call(), slot0_answer(1));
        for word in words() {
            let bitmap = bitmaps
                .iter()
                .find(|(position, _)| *position == word)
                .map_or(U256::ZERO, |(_, bitmap)| *bitmap);
            transport = transport.answer(POOL, tick_bitmap_call(word), word_u256(bitmap));
        }
        transport
    }

    /// The word range is the tick-math domain's own: the constants encode
    /// `MIN_TICK >> 8` / `MAX_TICK >> 8`, and the phase costs 7 batches.
    #[test]
    fn the_word_range_covers_exactly_the_valid_tick_domain() {
        assert_eq!(i32::from(LOWEST_BITMAP_WORD), MIN_TICK >> 8);
        assert_eq!(i32::from(HIGHEST_BITMAP_WORD), MAX_TICK >> 8);
        assert_eq!(word_count(), 6_932, "6932 words span every valid tick");
        assert_eq!(
            word_count().div_ceil(MULTICALL3_BATCH_SIZE),
            7,
            "the word phase is a constant seven aggregate3 round trips"
        );

        assert_eq!(TICK_BITMAP_SELECTOR, selector(b"tickBitmap(int16)"));
        let negative = tick_bitmap_call(-1);
        assert_eq!(&negative[..4], &TICK_BITMAP_SELECTOR);
        assert!(
            negative[4..32].iter().all(|byte| *byte == 0xff),
            "a negative word sign-extends into its 32-byte argument"
        );
    }

    /// An empty pool is 7 word batches and no tick read: the all-zero words are
    /// decoded empty, so nothing is charged for liquidity that does not exist.
    #[tokio::test]
    async fn an_empty_pool_reads_slot0_and_seven_word_batches_and_no_ticks() {
        let transport = scripted_words(&[]);

        let map = fetch_tick_map(&transport, POOL, 1, BLOCK)
            .await
            .expect("scripted tick-map read");

        assert_eq!(transport.batch_calls(), 8);
        assert_eq!(
            transport.calls_to(POOL),
            0,
            "no sub-call is served individually: the whole read rode the batches"
        );
        assert!(map.ticks.is_empty());
        assert!(
            map.bitmaps.is_empty(),
            "a decoded zero word is not recorded"
        );
        assert_eq!(map.coverage, PoolTickCoverage::Tracked);
        assert_eq!(map.tick_spacing, 1);
    }

    /// A multi-pool read shares every phase. A zero sqrtPrice names a
    /// deployed-but-uninitialized pool: its complete map is empty and it spends
    /// no bitmap or tick sub-calls.
    #[tokio::test]
    async fn multi_pool_reads_skip_uninitialized_maps() {
        let other = Address::repeat_byte(0x11);
        let mut transport = ScriptedBootTransport::new()
            .answer(POOL, slot0_call(), slot0_answer(0))
            .answer(other, slot0_call(), slot0_answer(1));
        for word in -18..=17 {
            let bitmap = if word == 0 {
                U256::from(2u8)
            } else {
                U256::ZERO
            };
            transport = transport.answer(other, tick_bitmap_call(word), word_u256(bitmap));
        }
        transport = transport.answer(other, tick_call(200), [word_uint(7), word_int(-7)].concat());

        let maps = fetch_tick_maps(
            &transport,
            &[(POOL, 200), (other, 200)],
            BLOCK,
            NonZeroUsize::MIN,
        )
        .await
        .expect("scripted tick-map read");

        assert_eq!(transport.batch_calls(), 3);
        assert!(maps[0].ticks.is_empty());
        assert!(maps[0].bitmaps.is_empty());
        assert_eq!(maps[1].ticks.len(), 1);
        assert_eq!(maps[1].bitmaps.get(&0), Some(&U256::from(2u8)));
    }

    /// Bitmap reads cover only words that can contain a tick at the pool's
    /// spacing: 6932 words at spacing 1, 694 at spacing 10, 116 at spacing
    /// 60, and 36 at spacing 200. The first twelve words at spacing 1 need
    /// seven bitmap batches; the other spacing classes still fit one.
    #[tokio::test]
    async fn batch_counts_follow_the_spacing_bounded_domain() {
        // Two set bits in word 0: bits 1 and 2.
        let bitmap = U256::from(0b110u8);
        for tick_spacing in [1, 10, 60, 200] {
            let expected: Vec<i32> = [1, 2].iter().map(|bit| bit * tick_spacing).collect();
            let mut transport = scripted_words(&[(0, bitmap)]);
            for tick in &expected {
                transport = transport.answer(
                    POOL,
                    tick_call(*tick),
                    [word_uint(7), word_int(-7)].concat(),
                );
            }

            let map = fetch_tick_map(&transport, POOL, tick_spacing, BLOCK)
                .await
                .expect("scripted tick-map read");

            let expected_batches = if tick_spacing == 1 { 9 } else { 3 };
            assert_eq!(
                transport.batch_calls(),
                expected_batches,
                "spacing-bounded word batches plus one tick batch for spacing {tick_spacing}"
            );
            let mut ticks: Vec<i32> = map.ticks.keys().copied().collect();
            ticks.sort_unstable();
            assert_eq!(ticks, expected, "spacing {tick_spacing} scales the bits");
            assert_eq!(map.tick_spacing, tick_spacing);
        }
    }

    /// Set bits are resolved through the batched `ticks(int24)` phase at
    /// `ceil(set_bits / 1024)` round trips, and every row carries its gross,
    /// net and block.
    #[tokio::test]
    async fn set_bits_are_read_in_ceil_set_bits_over_1024_tick_batches() {
        // Five fully-set words: 1280 initialized ticks → two tick batches.
        let full = U256::MAX;
        let words_with_bits: Vec<(i16, U256)> = (0..5).map(|word| (word, full)).collect();
        let mut transport = scripted_words(&words_with_bits);
        let mut expected = Vec::new();
        for word in 0..5 {
            for bit in 0..=255u8 {
                let tick = (word * 256 + i32::from(bit)) * 10;
                expected.push(tick);
                transport = transport.answer(
                    POOL,
                    tick_call(tick),
                    [word_uint(1_000), word_int(-500)].concat(),
                );
            }
        }

        let map = fetch_tick_map(&transport, POOL, 10, BLOCK)
            .await
            .expect("scripted tick-map read");

        assert_eq!(
            transport.batch_calls(),
            1 + 1 + 2,
            "one slot0 batch, one spacing-10 word batch, and two tick batches"
        );
        assert_eq!(map.ticks.len(), expected.len());
        for tick in &expected {
            let row = &map.ticks[tick];
            assert_eq!(row.liquidity_gross, U128::from(1_000u64));
            assert_eq!(row.liquidity_net, -500);
            assert_eq!(row.block, BLOCK);
        }
        for word in 0..5 {
            assert_eq!(
                map.bitmaps.get(&word),
                Some(&full),
                "the exact word the contract answered is kept"
            );
        }
    }

    /// A decoded zero word is a known-empty region: the word is not recorded and
    /// no tick inside it is read, while the neighboring set word is.
    #[tokio::test]
    async fn a_decoded_zero_word_is_a_known_empty_region() {
        let transport = scripted_words(&[(0, U256::from(1u8) << 1)]).answer(
            POOL,
            tick_call(1),
            [word_uint(42), word_int(-7)].concat(),
        );

        let map = fetch_tick_map(&transport, POOL, 1, BLOCK)
            .await
            .expect("scripted tick-map read");

        assert_eq!(map.bitmaps.len(), 1, "only the nonzero word is recorded");
        assert_eq!(map.bitmaps.get(&0), Some(&(U256::from(1u8) << 1)));
        assert_eq!(map.ticks.len(), 1);
        assert_eq!(map.ticks[&1].liquidity_gross, U128::from(42u64));
        assert_eq!(map.ticks[&1].liquidity_net, -7);
        assert_eq!(
            transport.batch_calls(),
            9,
            "slot0 and the empty words cost no tick read at all"
        );
    }

    #[tokio::test]
    async fn slipstream_six_word_slot0_is_accepted() {
        let six_word_slot0 = slot0_answer(1)[..6 * 32].to_vec();
        let mut transport = ScriptedBootTransport::new().answer(POOL, slot0_call(), six_word_slot0);
        for word in -18..=17 {
            transport = transport.answer(POOL, tick_bitmap_call(word), word_u256(U256::ZERO));
        }

        let map = fetch_tick_map(&transport, POOL, 200, BLOCK)
            .await
            .expect("Slipstream six-word slot0 prefix reads");

        assert!(map.ticks.is_empty());
        assert!(map.bitmaps.is_empty());
        assert_eq!(transport.batch_calls(), 2);
    }

    #[test]
    fn dense_spacing_one_waves_bound_transient_call_vectors() {
        let bounds = vec![bitmap_word_bounds(1).ok(); 1_024];
        let waves = bitmap_wave_ranges(&bounds);
        assert_eq!(waves.len(), 512);
        for (start, end) in waves {
            assert_eq!(end - start, 2);
            let calls: usize = bounds[start..end]
                .iter()
                .map(|bound| {
                    let (lowest, highest) = bound.expect("initialized spacing bound");
                    usize::try_from(i32::from(highest) - i32::from(lowest) + 1)
                        .expect("positive word domain")
                })
                .sum();
            assert_eq!(calls, 13_864);
            assert!(calls <= READ_WAVE_CALL_BUDGET);
        }
    }

    /// A malformed word is a refusal: 31 bytes is a decode failure, never a
    /// zero bitmap. Reading it as empty would hand every walker a hole the pool
    /// may hold liquidity in.
    #[tokio::test]
    async fn a_malformed_word_answer_is_a_refusal_never_an_empty_map() {
        let mut transport =
            ScriptedBootTransport::new().answer(POOL, slot0_call(), slot0_answer(1));
        for word in words() {
            let answer = if word == 0 {
                vec![0u8; 31]
            } else {
                word_u256(U256::ZERO)
            };
            transport = transport.answer(POOL, tick_bitmap_call(word), answer);
        }

        let error = fetch_tick_map(&transport, POOL, 1, BLOCK)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, ProviderError::DecodingError { message } if message.contains("tickBitmap")),
            "the malformed word refuses the map, got {error:?}"
        );
    }

    /// A transport fault crosses the read unchanged: an outage never reads as an
    /// empty tick map.
    #[tokio::test]
    async fn a_transport_fault_propagates_unchanged() {
        let fault = ProviderError::Timeout {
            message: "the node stopped answering".into(),
        };
        let transport = ScriptedBootTransport::new().fault(fault);

        let error = fetch_tick_map(&transport, POOL, 10, BLOCK)
            .await
            .unwrap_err();

        assert!(
            matches!(
                &error,
                ProviderError::Timeout { message } if message == "the node stopped answering"
            ),
            "the fault must cross unchanged, got {error:?}"
        );
    }

    /// A zero tick spacing is refused before any call: every set bit would name
    /// tick zero, collapsing the map.
    #[tokio::test]
    async fn a_zero_tick_spacing_is_refused_before_any_read() {
        let transport = scripted_words(&[]);

        let error = fetch_tick_map(&transport, POOL, 0, BLOCK)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, ProviderError::InvalidParams { message } if message.contains("tick spacing")),
            "got {error:?}"
        );
        assert_eq!(
            transport.calls().len(),
            0,
            "the refusal costs no round trip"
        );
    }

    /// A set bit that names a tick outside the tick-math domain is refused: a
    /// pool cannot initialize one, so the answer is not stored as if it could.
    #[test]
    fn a_bit_outside_the_tick_domain_is_refused() {
        // Word 3465's last bit names tick 887295, past MAX_TICK.
        let error = initialized_ticks(3465, U256::from(1u8) << 255, 1).unwrap_err();
        assert!(
            matches!(&error, ProviderError::InvalidParams { message } if message.contains("outside")),
            "got {error:?}"
        );

        // The same bit at tick spacing 200 scales past MAX_TICK as well.
        let error = initialized_ticks(3465, U256::from(1u8) << 255, 200).unwrap_err();
        assert!(
            matches!(&error, ProviderError::InvalidParams { .. }),
            "got {error:?}"
        );
    }
}
