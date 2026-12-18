//! Contract-facing full liquidity-map verification for concentrated-liquidity pools.
//!
//! The verifier is deliberately family-neutral at its public seam. A caller
//! supplies a complete (`Tracked`) map and either a V3 pool address or a V4
//! `PoolManager` + `PoolId`; family-specific storage encoding is an internal
//! read adapter. Mutable slot0 scalars are outside this seam.

use alloy::dyn_abi::{DynSolType, DynSolValue};
use alloy::primitives::{keccak256, Address, Bytes, B256, U128, U256};
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_math::concentrated_liquidity::tick_math::{MAX_TICK, MIN_TICK};
use degenbot_pools::PoolTickCoverage;
use degenbot_pools::TickInfo;
use hashbrown::{HashMap, HashSet};

use alloy::sol_types::SolCall;

use crate::abi::{IUniswapV3Pool, TickLiquidity};
use crate::multicall3::{multicall3_batch, MulticallOutcome};
use crate::provider::AlloyProvider;

/// The contract identity targeted by a full-map verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiquidityMapTarget {
    /// A V3 pool contract exposing `ticks(int24)` and `tickBitmap(int16)`.
    V3(Address),
    /// A V4 pool's canonical storage owner and its `PoolId`.
    V4 {
        /// The V4 `PoolManager` singleton.
        pool_manager: Address,
        /// The V4 pool identity.
        pool_id: B256,
    },
}

/// A complete concentrated-liquidity map supplied to the verifier.
///
/// Two shapes reach the verifier, and they make different claims:
///
/// - **bitmap-bearing** (`bitmaps` non-empty): the map claims a spacing-bounded
///   bitmap domain. V4 verification then reads EVERY word of that domain, so a
///   word the map omitted cannot hide chain ticks, and the map itself must be
///   internally complete — every stored tick is named by its own word's bit.
/// - **rows-only** (`bitmaps` empty): the map claims nothing about bitmaps, so
///   only the supplied tick rows are read. This is the snapshot lifecycle's
///   mode; it cannot prove the absence of ticks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiquidityMap {
    /// Coverage provenance. Only [`PoolTickCoverage::Tracked`] is a valid
    /// full-map input; sparse maps remain bootstrap-only.
    pub coverage: PoolTickCoverage,
    /// Initialized tick rows.
    pub ticks: HashMap<i32, TickInfo>,
    /// Bitmap words, keyed by their V3/V4 signed word position. Absence from a
    /// bitmap-bearing map means a decoded zero word, never an unread word.
    pub bitmaps: HashMap<i32, U256>,
    /// Tick spacing used to expand bitmap words into tick keys, and to bound
    /// the bitmap word domain verification reads.
    pub tick_spacing: i32,
}

impl LiquidityMap {
    /// Construct a tracked full map with the pool's tick spacing.
    ///
    /// A spacing-free constructor would fabricate bitmap words when the map is
    /// used for discovery, so callers must supply the pool's real spacing.
    ///
    /// ```compile_fail
    /// use degenbot_rpc::liquidity_verifier::LiquidityMap;
    /// use hashbrown::HashMap;
    ///
    /// let _ = LiquidityMap::tracked_with_spacing(HashMap::new(), HashMap::new());
    /// ```
    #[must_use]
    pub fn tracked_with_spacing(
        ticks: HashMap<i32, TickInfo>,
        bitmaps: HashMap<i32, U256>,
        tick_spacing: i32,
    ) -> Self {
        Self {
            coverage: PoolTickCoverage::Tracked,
            ticks,
            bitmaps,
            tick_spacing,
        }
    }
}

/// One typed fact proving that a supplied map differs from chain state.
///
/// Facts are ordered deterministically by the verifier: tick facts first in
/// ascending tick order (`TickPresence`, then `TickGross`, then `TickNet`),
/// followed by bitmap facts in ascending word order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiquidityMapDivergence {
    /// The initialized-tick presence differs between map and chain.
    TickPresence {
        /// Tick index.
        tick: i32,
        /// Whether the supplied map contains the tick.
        stored: bool,
        /// Whether chain state contains the tick.
        observed: bool,
    },
    /// The tick exists on both sides but its gross liquidity differs.
    TickGross {
        /// Tick index.
        tick: i32,
        /// Supplied gross liquidity.
        expected: U128,
        /// Chain gross liquidity.
        actual: U128,
    },
    /// The tick exists on both sides but its net liquidity differs.
    TickNet {
        /// Tick index.
        tick: i32,
        /// Supplied net liquidity.
        expected: i128,
        /// Chain net liquidity.
        actual: i128,
    },
    /// A bitmap word differs from chain state. A word the supplied map omits
    /// reports `expected: U256::ZERO`, so an on-chain-only word is still named.
    BitmapWord {
        /// Signed bitmap word position.
        word: i32,
        /// Supplied bitmap, or zero when the map omits the word.
        expected: U256,
        /// Chain bitmap.
        actual: U256,
    },
}

/// A failure to complete a contract read or decode its response.
///
/// These remain separate from [`LiquidityMapDivergence`]: a mismatch is map
/// state evidence, while `Read` and `Decode` describe inability to establish
/// that evidence.
#[derive(Debug, thiserror::Error)]
pub enum LiquidityMapVerifyError {
    /// A sparse map cannot be used as a full verification input.
    #[error("full liquidity-map verification requires Tracked coverage")]
    SparseInput,
    /// The RPC read failed.
    #[error("liquidity-map RPC read failed: {reason}")]
    Read { reason: String, fault: ReadFault },
    /// The RPC response could not be decoded.
    #[error("liquidity-map response decode failed: {reason}")]
    Decode {
        reason: String,
        refusal: Option<MapDomainRefusal>,
    },
}

/// The structured refusal a malformed map carries ahead of any read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapDomainRefusal {
    /// Tick spacing outside [1, 32767].
    TickSpacingOutOfRange { tick_spacing: i32 },
    /// Tick outside the V3 integer tick bounds.
    TickOutOfRange { tick: i32 },
    /// Bitmap word outside int16.
    WordOutOfInt16 { word: i32 },
    /// Stored tick not a multiple of the map tick spacing.
    TickNotOnSpacing { tick: i32, tick_spacing: i32 },
    /// Stored tick named by a word the map omits.
    TickMissingWord { tick: i32, word: i32 },
    /// Stored tick expected a bit the supplied word leaves clear.
    TickBitClear { tick: i32, word: i32, bit: u8 },
    /// Bitmap word outside the spacing-bounded domain.
    WordOutsideDomain {
        word: i32,
        tick_spacing: i32,
        lowest: i32,
        highest: i32,
    },
    /// A word/bit pair produced an invalid tick or bit index.
    BitmapResult { word: i32, bit: u8 },
}

/// The class of a liquidity-map read failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFault {
    /// Transport/provider fault or other non-revert read error.
    Provider,
    /// A sub-call reverted.
    Reverted,
}

impl LiquidityMapVerifyError {
    fn provider(error: ProviderError) -> Self {
        match error {
            ProviderError::DecodingError { message }
            | ProviderError::InvalidResponse { message } => Self::Decode {
                reason: message,
                refusal: None,
            },
            other => Self::Read {
                fault: ReadFault::Provider,
                reason: other.to_string(),
            },
        }
    }
}

/// Verify one complete map against its contract target at `block_number`.
///
/// V3 reads supplied tick rows and bitmap words through the existing V3 ABI +
/// Multicall3 read behavior, then batch-reads any on-chain-only ticks discovered
/// from those words. V4 derives canonical `Pool.State` slots, reads the
/// supplied tick rows, then reads EVERY word of the spacing-bounded bitmap
/// domain — not only `map.bitmaps.keys()` — so a word the map omits still
/// surfaces its chain ticks as divergences, and a final batched call reads any
/// on-chain-only ticks those words name. The function does not read mutable
/// slot0 scalars and has no verification policy argument: callers decide
/// whether and when to invoke it.
///
/// V3 keeps its supplied-words read set: a V3 word costs one `tickBitmap`
/// sub-call, so a spacing-1 full domain (6932 words) is not the same read as
/// one batched V4 `extsload`. V4 is therefore the family that proves domain
/// completeness.
///
/// A map whose `bitmaps` are empty is the rows-only mode: it makes no bitmap
/// claim, so no domain is read and only the supplied rows are compared. An
/// entirely empty map is the vacuous case of that mode and returns no facts
/// without a read — proving a pool holds no initialized ticks needs a
/// bitmap-bearing map.
///
/// # Errors
///
/// Returns [`LiquidityMapVerifyError::SparseInput`] for a sparse map,
/// [`LiquidityMapVerifyError::Read`] when the RPC read cannot complete, and
/// [`LiquidityMapVerifyError::Decode`] when a response cannot be decoded.
pub async fn verify_liquidity_map(
    provider: &AlloyProvider,
    target: LiquidityMapTarget,
    map: &LiquidityMap,
    block_number: Option<u64>,
) -> Result<Vec<LiquidityMapDivergence>, LiquidityMapVerifyError> {
    if map.coverage != PoolTickCoverage::Tracked {
        return Err(LiquidityMapVerifyError::SparseInput);
    }
    validate_map_domains(map)?;
    if map.bitmaps.is_empty() {
        // Rows-only mode: no bitmap claim, so no domain to bound or read.
        if map.ticks.is_empty() {
            return Ok(Vec::new());
        }
    } else {
        let (lowest, highest) = bitmap_word_domain(map.tick_spacing)?;
        validate_bitmap_domain(map, lowest, highest)?;
    }

    match target {
        LiquidityMapTarget::V3(pool) => verify_v3(provider, pool, map, block_number).await,
        LiquidityMapTarget::V4 {
            pool_manager,
            pool_id,
        } => verify_v4(provider, pool_manager, pool_id, map, block_number).await,
    }
}

async fn verify_v3(
    provider: &AlloyProvider,
    pool: Address,
    map: &LiquidityMap,
    block_number: Option<u64>,
) -> Result<Vec<LiquidityMapDivergence>, LiquidityMapVerifyError> {
    let mut ticks: Vec<i32> = map.ticks.keys().copied().collect();
    ticks.sort_unstable();
    let mut words: Vec<i32> = map.bitmaps.keys().copied().collect();
    words.sort_unstable();

    // Read supplied rows and words together first. Bitmap discovery can then
    // add any on-chain-only ticks in the checked words and issue one follow-up
    // tick batch only when needed.
    let mut calls = Vec::with_capacity(ticks.len() + words.len());
    for &tick in &ticks {
        calls.push((pool, tick_calldata(tick)?));
    }
    for &word in &words {
        let word_i16 = i16::try_from(word).map_err(|_| LiquidityMapVerifyError::Decode {
            refusal: None,
            reason: format!("V3 bitmap word {word} does not fit int16"),
        })?;
        calls.push((pool, bitmap_calldata(word_i16)));
    }

    let results = multicall3_batch(provider, &calls, block_number)
        .await
        .map_err(LiquidityMapVerifyError::provider)?;
    let mut observed_ticks = HashMap::with_capacity(ticks.len());
    for (tick, result) in ticks.iter().zip(&results) {
        let (gross, net) = decode_v3_result(result, *tick)?;
        observed_ticks.insert(*tick, (gross, net));
    }
    let mut observed_bitmaps = HashMap::with_capacity(words.len());
    for (word, result) in words.iter().zip(results[ticks.len()..].iter()) {
        observed_bitmaps.insert(*word, decode_v3_bitmap_result(result, *word)?);
    }

    let mut discovered = HashSet::new();
    for (word, bitmap) in &observed_bitmaps {
        discovered.extend(bitmap_ticks(*word, *bitmap, map.tick_spacing)?);
    }
    let mut missing: Vec<i32> = discovered
        .into_iter()
        .filter(|tick| !observed_ticks.contains_key(tick))
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        let calls: Vec<_> = missing
            .iter()
            .map(|&tick| tick_calldata(tick).map(|data| (pool, data)))
            .collect::<Result<Vec<_>, _>>()?;
        let results = multicall3_batch(provider, &calls, block_number)
            .await
            .map_err(LiquidityMapVerifyError::provider)?;
        for (tick, result) in missing.iter().zip(&results) {
            let (gross, net) = decode_v3_result(result, *tick)?;
            observed_ticks.insert(*tick, (gross, net));
        }
    }
    Ok(compare_maps(map, &observed_ticks, &observed_bitmaps))
}

async fn verify_v4(
    provider: &AlloyProvider,
    pool_manager: Address,
    pool_id: B256,
    map: &LiquidityMap,
    block_number: Option<u64>,
) -> Result<Vec<LiquidityMapDivergence>, LiquidityMapVerifyError> {
    let mut ticks: Vec<i32> = map.ticks.keys().copied().collect();
    ticks.sort_unstable();

    let state_base = v4_state_base_slot(pool_id);
    let ticks_base = state_base + U256::from(4);
    let bitmap_base = state_base + U256::from(5);
    let tick_slots: Vec<B256> = ticks
        .iter()
        .map(|&tick| v4_nested_slot(tick, ticks_base))
        .collect();
    let values = read_v4_slots(provider, pool_manager, &tick_slots, block_number).await?;
    let mut observed_ticks = HashMap::with_capacity(ticks.len());
    for (&tick, value) in ticks.iter().zip(&values) {
        observed_ticks.insert(tick, decode_v4_tick_slot(*value));
    }

    // Read the whole spacing-bounded domain, seeded with the map's own words
    // (validated inside the domain above). A word the map omitted is read as a
    // zero expectation, so its chain ticks become named divergences instead of
    // unasked questions.
    let mut observed_bitmaps = HashMap::new();
    if !map.bitmaps.is_empty() {
        let (lowest, highest) = bitmap_word_domain(map.tick_spacing)?;
        let domain: Vec<i32> = (lowest..=highest).collect();
        let slots: Vec<B256> = domain
            .iter()
            .map(|&word| v4_nested_slot(word, bitmap_base))
            .collect();
        let values = read_v4_slots(provider, pool_manager, &slots, block_number).await?;
        for (&word, value) in domain.iter().zip(&values) {
            observed_bitmaps.insert(word, U256::from_be_bytes::<32>(value.0));
        }
    }

    let mut discovered = HashSet::new();
    for (word, bitmap) in &observed_bitmaps {
        discovered.extend(bitmap_ticks(*word, *bitmap, map.tick_spacing)?);
    }
    let mut missing: Vec<i32> = discovered
        .into_iter()
        .filter(|tick| !observed_ticks.contains_key(tick))
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        let slots: Vec<_> = missing
            .iter()
            .map(|&tick| v4_nested_slot(tick, ticks_base))
            .collect();
        let values = read_v4_slots(provider, pool_manager, &slots, block_number).await?;
        for (tick, value) in missing.iter().zip(&values) {
            observed_ticks.insert(*tick, decode_v4_tick_slot(*value));
        }
    }
    Ok(compare_maps(map, &observed_ticks, &observed_bitmaps))
}

/// The extsload chunk width for full-domain reads: a spacing-1 domain is 6932
/// words, so the read is split into calls no larger than this many slots.
pub(crate) const EXTSLOAD_DOMAIN_SLOT_BATCH: usize = 1024;

async fn read_v4_slots(
    provider: &AlloyProvider,
    pool_manager: Address,
    slots: &[B256],
    block_number: Option<u64>,
) -> Result<Vec<B256>, LiquidityMapVerifyError> {
    let mut out = Vec::with_capacity(slots.len());
    for chunk in slots.chunks(EXTSLOAD_DOMAIN_SLOT_BATCH) {
        let return_data = provider
            .eth_call(&pool_manager, encode_extsload(chunk), block_number)
            .await
            .map_err(LiquidityMapVerifyError::provider)?;
        out.extend(
            decode_extsload(&return_data, chunk.len())
                .map_err(LiquidityMapVerifyError::provider)?,
        );
    }
    Ok(out)
}

fn compare_maps(
    map: &LiquidityMap,
    observed_ticks: &HashMap<i32, (U128, i128)>,
    observed_bitmaps: &HashMap<i32, U256>,
) -> Vec<LiquidityMapDivergence> {
    let mut ticks: Vec<i32> = map
        .ticks
        .keys()
        .chain(observed_ticks.keys())
        .copied()
        .collect();
    ticks.sort_unstable();
    ticks.dedup();
    let mut out = Vec::new();
    for tick in ticks {
        let stored = map.ticks.get(&tick);
        let observed = observed_ticks.get(&tick);
        match (stored, observed) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => out.push(LiquidityMapDivergence::TickPresence {
                tick,
                stored: stored.is_some(),
                observed: observed.is_some(),
            }),
            (Some(stored), Some(observed)) => {
                if stored.liquidity_gross != observed.0 {
                    out.push(LiquidityMapDivergence::TickGross {
                        tick,
                        expected: stored.liquidity_gross,
                        actual: observed.0,
                    });
                }
                if stored.liquidity_net != observed.1 {
                    out.push(LiquidityMapDivergence::TickNet {
                        tick,
                        expected: stored.liquidity_net,
                        actual: observed.1,
                    });
                }
            }
        }
    }
    let mut words: Vec<i32> = map
        .bitmaps
        .keys()
        .chain(observed_bitmaps.keys())
        .copied()
        .collect();
    words.sort_unstable();
    words.dedup();
    for word in words {
        let expected = map.bitmaps.get(&word).copied().unwrap_or_default();
        let actual = observed_bitmaps.get(&word).copied().unwrap_or_default();
        if expected != actual {
            out.push(LiquidityMapDivergence::BitmapWord {
                word,
                expected,
                actual,
            });
        }
    }
    out
}

fn validate_map_domains(map: &LiquidityMap) -> Result<(), LiquidityMapVerifyError> {
    if !(1..=32_767).contains(&map.tick_spacing) {
        return Err(LiquidityMapVerifyError::Decode {
            refusal: Some(MapDomainRefusal::TickSpacingOutOfRange {
                tick_spacing: map.tick_spacing,
            }),
            reason: format!("tick spacing {} is outside [1, 32767]", map.tick_spacing),
        });
    }
    for &tick in map.ticks.keys() {
        validate_tick(tick, "V3/V4")?;
    }
    for &word in map.bitmaps.keys() {
        validate_word(word, "V3/V4")?;
    }
    Ok(())
}

/// The spacing-bounded bitmap word domain: every word that can hold a tick at
/// `tick_spacing`, and nothing else. Word `w` covers compressed ticks
/// `[w*256, w*256+255]`.
#[expect(clippy::missing_errors_doc)]
pub fn bitmap_word_domain(tick_spacing: i32) -> Result<(i32, i32), LiquidityMapVerifyError> {
    if !(1..=32_767).contains(&tick_spacing) {
        return Err(LiquidityMapVerifyError::Decode {
            refusal: Some(MapDomainRefusal::TickSpacingOutOfRange { tick_spacing }),
            reason: format!("tick spacing {tick_spacing} is outside [1, 32767]"),
        });
    }
    let min_compressed =
        MIN_TICK.div_euclid(tick_spacing) + i32::from(MIN_TICK.rem_euclid(tick_spacing) != 0);
    let max_compressed = MAX_TICK.div_euclid(tick_spacing);
    Ok((
        min_compressed.div_euclid(256),
        max_compressed.div_euclid(256),
    ))
}

/// Structural completeness a bitmap-bearing map must satisfy before any read:
/// its words live inside the spacing-bounded domain, and every stored tick is
/// named by its own word's bit.
///
/// A map that fails this is not incomplete *coverage* to be reported as a
/// divergence — it is a shape the map's own read path cannot produce, so it is
/// refused instead of compared against chain words.
fn validate_bitmap_domain(
    map: &LiquidityMap,
    lowest: i32,
    highest: i32,
) -> Result<(), LiquidityMapVerifyError> {
    for &word in map.bitmaps.keys() {
        if !(lowest..=highest).contains(&word) {
            return Err(LiquidityMapVerifyError::Decode {
                refusal: Some(MapDomainRefusal::WordOutsideDomain {
                    word,
                    tick_spacing: map.tick_spacing,
                    lowest,
                    highest,
                }),
                reason: format!(
                    "bitmap word {word} is outside the spacing-{}-bounded word domain [{lowest}, {highest}]",
                    map.tick_spacing
                ),
            });
        }
    }
    let mut ticks: Vec<i32> = map.ticks.keys().copied().collect();
    ticks.sort_unstable();
    for tick in ticks {
        if tick.rem_euclid(map.tick_spacing) != 0 {
            return Err(LiquidityMapVerifyError::Decode {
                refusal: Some(MapDomainRefusal::TickNotOnSpacing {
                    tick,
                    tick_spacing: map.tick_spacing,
                }),
                reason: format!(
                    "stored tick {tick} is not a multiple of tick spacing {}",
                    map.tick_spacing
                ),
            });
        }
        let compressed = tick.div_euclid(map.tick_spacing);
        let word = compressed >> 8;
        // The euclidean remainder of a 256 modulus is in [0, 255]; converting to
        // the bit index type here keeps the shift operand exact.
        let bit = u8::try_from(compressed.rem_euclid(256)).map_err(|_| {
            LiquidityMapVerifyError::Decode {
                refusal: None,
                reason: format!("stored tick {tick} produced bit index outside [0, 255]"),
            }
        })?;
        match map.bitmaps.get(&word) {
            None => {
                return Err(LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::TickMissingWord { tick, word }),
                    reason: format!(
                        "stored tick {tick} is named by bitmap word {word}, which the map omits; a bitmap-bearing map must carry every word that sets its own ticks"
                    ),
                });
            }
            Some(bitmap) if !bitmap.bit(usize::from(bit)) => {
                return Err(LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::TickBitClear { tick, word, bit }),
                    reason: format!(
                        "stored tick {tick} expects bit {bit} set in bitmap word {word}, but the supplied word leaves it clear"
                    ),
                });
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn validate_tick(tick: i32, family: &str) -> Result<(), LiquidityMapVerifyError> {
    if (MIN_TICK..=MAX_TICK).contains(&tick) {
        Ok(())
    } else {
        Err(LiquidityMapVerifyError::Decode {
            refusal: Some(MapDomainRefusal::TickOutOfRange { tick }),
            reason: format!("{family} tick {tick} is outside [{MIN_TICK}, {MAX_TICK}]"),
        })
    }
}

fn validate_word(word: i32, family: &str) -> Result<(), LiquidityMapVerifyError> {
    if (i32::from(i16::MIN)..=i32::from(i16::MAX)).contains(&word) {
        Ok(())
    } else {
        Err(LiquidityMapVerifyError::Decode {
            refusal: Some(MapDomainRefusal::WordOutOfInt16 { word }),
            reason: format!("{family} bitmap word {word} does not fit int16"),
        })
    }
}

fn bitmap_ticks(
    word: i32,
    bitmap: U256,
    tick_spacing: i32,
) -> Result<Vec<i32>, LiquidityMapVerifyError> {
    validate_word(word, "V3/V4")?;
    let mut ticks = Vec::new();
    for bit in 0u8..=255 {
        if bitmap.bit(usize::from(bit)) {
            let compressed = word
                .checked_mul(256)
                .and_then(|value| value.checked_add(i32::from(bit)))
                .and_then(|value| value.checked_mul(tick_spacing))
                .ok_or_else(|| LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::BitmapResult { word, bit }),
                    reason: format!("bitmap word {word} bit {bit} produces an invalid tick"),
                })?;
            validate_tick(compressed, "V3/V4")?;
            ticks.push(compressed);
        }
    }
    Ok(ticks)
}

/// One sub-call's payload, or the map verifier's read failure for a revert —
/// this target has no "revert ⇒ zero" policy, so a reverted row cannot be
/// compared against the stored map at all.
fn returned_data<'a>(
    outcome: &'a MulticallOutcome,
    read: &str,
) -> Result<&'a [u8], LiquidityMapVerifyError> {
    match outcome {
        MulticallOutcome::Returned(data) => Ok(data),
        MulticallOutcome::Reverted(_) => Err(LiquidityMapVerifyError::Read {
            reason: format!("{read} reverted"),
            fault: ReadFault::Reverted,
        }),
    }
}

fn decode_v3_result(
    result: &MulticallOutcome,
    tick: i32,
) -> Result<(U128, i128), LiquidityMapVerifyError> {
    let data = returned_data(result, &format!("V3 ticks({tick})"))?;
    let liquidity = TickLiquidity::decode(data).map_err(|e| LiquidityMapVerifyError::Decode {
        refusal: None,
        reason: format!("V3 ticks({tick}): {e}"),
    })?;
    Ok((liquidity.gross, liquidity.net))
}

fn decode_v3_bitmap_result(
    result: &MulticallOutcome,
    word: i32,
) -> Result<U256, LiquidityMapVerifyError> {
    let data = returned_data(result, &format!("V3 tickBitmap({word})"))?;
    IUniswapV3Pool::tickBitmapCall::abi_decode_returns_validate(data).map_err(|e| {
        LiquidityMapVerifyError::Decode {
            refusal: None,
            reason: format!("V3 tickBitmap({word}): {e}"),
        }
    })
}

/// The `ticks(int24)` calldata for `tick`.
///
/// # Errors
///
/// [`LiquidityMapVerifyError::Decode`] when `tick` does not fit `int24`: the
/// refusal names the tick instead of truncating it or panicking.
pub fn tick_calldata(tick: i32) -> Result<Bytes, LiquidityMapVerifyError> {
    let call = IUniswapV3Pool::ticksCall {
        tick: tick
            .try_into()
            .map_err(|_| LiquidityMapVerifyError::Decode {
                refusal: None,
                reason: format!("V3 tick {tick} does not fit int24"),
            })?,
    };
    Ok(Bytes::from(call.abi_encode()))
}

/// The `tickBitmap(int16)` calldata for `word`.
fn bitmap_calldata(word: i16) -> Bytes {
    Bytes::from(IUniswapV3Pool::tickBitmapCall { wordPosition: word }.abi_encode())
}

const EXTSLOAD_SELECTOR: [u8; 4] = [0xdb, 0xd0, 0x35, 0xff];

#[must_use]
pub fn v4_state_base_slot(pool_id: B256) -> U256 {
    degenbot_pools::v4_pool_state_base_slot(pool_id)
}

#[must_use]
pub fn v4_nested_slot(key: i32, base: U256) -> B256 {
    let mut encoded = [0u8; 64];
    if key < 0 {
        encoded[..28].fill(0xff);
    }
    encoded[28..32].copy_from_slice(&key.to_be_bytes());
    encoded[32..].copy_from_slice(&base.to_be_bytes::<32>());
    keccak256(encoded)
}

pub(crate) fn encode_extsload(slots: &[B256]) -> Bytes {
    let values: Vec<DynSolValue> = slots
        .iter()
        .map(|slot| DynSolValue::FixedBytes(*slot, 32))
        .collect();
    let params = DynSolValue::Tuple(vec![DynSolValue::Array(values)]);
    let mut calldata = Vec::with_capacity(4 + 64 + 32 * slots.len());
    calldata.extend_from_slice(&EXTSLOAD_SELECTOR);
    calldata.extend_from_slice(&params.abi_encode_params());
    Bytes::from(calldata)
}

pub(crate) fn decode_extsload(data: &[u8], expected: usize) -> ProviderResult<Vec<B256>> {
    if expected == 0 {
        return Ok(Vec::new());
    }
    let decode = |message: String| ProviderError::DecodingError { message };
    let ty: DynSolType = "bytes32[]"
        .parse()
        .map_err(|e| decode(format!("bytes32[] type: {e}")))?;
    let decoded = ty
        .abi_decode(data)
        .map_err(|e| decode(format!("extsload return: {e}")))?;
    let DynSolValue::Array(values) = decoded else {
        return Err(decode("extsload return was not an array".into()));
    };
    if values.len() != expected {
        return Err(decode(format!(
            "extsload returned {} values for {expected} slots",
            values.len()
        )));
    }
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let DynSolValue::FixedBytes(bytes, 32) = value else {
            return Err(decode(
                "extsload return contained a non-bytes32 value".into(),
            ));
        };
        out.push(bytes);
    }
    Ok(out)
}

pub(crate) fn decode_v4_tick_slot(word: B256) -> (U128, i128) {
    let bytes = word.0;
    let mut gross = [0u8; 16];
    gross.copy_from_slice(&bytes[16..]);
    let mut net = [0u8; 16];
    net.copy_from_slice(&bytes[..16]);
    (U128::from_be_bytes(gross), i128::from_be_bytes(net))
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use alloy::primitives::{address, hex_literal::hex};

    fn tick(gross: u128, net: i128) -> TickInfo {
        TickInfo {
            liquidity_gross: U128::from(gross),
            liquidity_net: net,
            block: 0,
        }
    }

    fn offline_empty_provider() -> AlloyProvider {
        crate::offline::OfflineProvider::from_json_str(
            &serde_json::json!({
                "chain_id": 1,
                "block_number": 1,
                "timestamp": 0,
                "calls": {},
                "code": {}
            })
            .to_string(),
        )
        .unwrap()
        .as_alloy_provider()
    }

    #[tokio::test]
    async fn tracked_empty_map_is_valid_without_rpc() {
        let map = LiquidityMap::tracked_with_spacing(HashMap::new(), HashMap::new(), 1);
        let provider = offline_empty_provider();
        let result = verify_liquidity_map(
            &provider,
            LiquidityMapTarget::V3(address!("0000000000000000000000000000000000000001")),
            &map,
            Some(1),
        )
        .await;
        assert_eq!(result.unwrap(), Vec::<LiquidityMapDivergence>::new());
    }

    #[tokio::test]
    async fn sparse_map_is_rejected() {
        let mut map = LiquidityMap::tracked_with_spacing(HashMap::new(), HashMap::new(), 1);
        map.coverage = PoolTickCoverage::Sparse;
        let provider = offline_empty_provider();
        let result = verify_liquidity_map(
            &provider,
            LiquidityMapTarget::V3(address!("0000000000000000000000000000000000000001")),
            &map,
            Some(1),
        )
        .await;
        assert!(matches!(result, Err(LiquidityMapVerifyError::SparseInput)));
    }

    fn call_key(to: Address, calldata: &[u8]) -> String {
        format!(
            "{}:0x{}",
            to.to_checksum(None).to_lowercase(),
            alloy::hex::encode(calldata)
        )
    }

    /// The spacing-bounded bitmap word domain, from an independent oracle rather
    /// than the production formula.
    fn domain_bounds_oracle(tick_spacing: i32) -> (i32, i32) {
        match tick_spacing {
            1 => (-3466, 3465),
            10 => (-347, 346),
            60 => (-58, 57),
            200 => (-18, 17),
            _ => panic!("test has no independent domain oracle for spacing {tick_spacing}"),
        }
    }

    fn domain_words(tick_spacing: i32) -> Vec<i32> {
        let (lowest, highest) = domain_bounds_oracle(tick_spacing);
        (lowest..=highest).collect()
    }

    fn bytes32_array(words: &[B256]) -> String {
        let values: Vec<DynSolValue> = words
            .iter()
            .map(|word| DynSolValue::FixedBytes(*word, 32))
            .collect();
        alloy::hex::encode(DynSolValue::Array(values).abi_encode())
    }

    fn packed_tick(gross: u128, net: i128) -> B256 {
        let mut packed = [0u8; 32];
        packed[..16].copy_from_slice(&net.to_be_bytes());
        packed[16..].copy_from_slice(&gross.to_be_bytes());
        B256::from(packed)
    }

    /// Recorded answers for one pool's tick rows in one extsload call: the
    /// verifier's read shape for a row set of 1024 slots or fewer.
    fn v4_tick_row_calls(
        manager: Address,
        pool_id: B256,
        rows: &[(i32, B256)],
    ) -> Vec<(String, String)> {
        let base = v4_state_base_slot(pool_id) + U256::from(4);
        let slots: Vec<B256> = rows
            .iter()
            .map(|(tick, _)| v4_nested_slot(*tick, base))
            .collect();
        let values: Vec<B256> = rows.iter().map(|(_, packed)| *packed).collect();
        vec![(
            call_key(manager, &encode_extsload(&slots)),
            bytes32_array(&values),
        )]
    }

    /// Recorded answers for every word of a spacing-bounded bitmap domain,
    /// chunked exactly as the verifier reads them: an unrecorded or differently
    /// shaped chunk is a hard read failure, so this pins the read shape too.
    fn v4_bitmap_domain_calls(
        manager: Address,
        pool_id: B256,
        tick_spacing: i32,
        chain: &[(i32, U256)],
    ) -> Vec<(String, String)> {
        let base = v4_state_base_slot(pool_id) + U256::from(5);
        domain_words(tick_spacing)
            .chunks(EXTSLOAD_DOMAIN_SLOT_BATCH)
            .map(|chunk| {
                let slots: Vec<B256> = chunk
                    .iter()
                    .map(|word| v4_nested_slot(*word, base))
                    .collect();
                let values: Vec<B256> = chunk
                    .iter()
                    .map(|word| {
                        chain
                            .iter()
                            .find(|(position, _)| position == word)
                            .map_or(B256::ZERO, |(_, bitmap)| {
                                B256::from(bitmap.to_be_bytes::<32>())
                            })
                    })
                    .collect();
                (
                    call_key(manager, &encode_extsload(&slots)),
                    bytes32_array(&values),
                )
            })
            .collect()
    }

    fn v4_provider(manager: Address, calls: Vec<(String, String)>) -> AlloyProvider {
        let _ = manager;
        let recorded: std::collections::HashMap<String, String> = calls.into_iter().collect();
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 42,
            "timestamp": 0,
            "calls": recorded,
            "code": {}
        });
        crate::offline::OfflineProvider::from_json_str(&json.to_string())
            .expect("recorded chain parses")
            .as_alloy_provider()
    }

    fn v4_target(manager: Address, pool_id: B256) -> LiquidityMapTarget {
        LiquidityMapTarget::V4 {
            pool_manager: manager,
            pool_id,
        }
    }

    fn aggregate_return(results: &[(bool, Vec<u8>)]) -> String {
        let values = results
            .iter()
            .map(|(success, data)| {
                DynSolValue::Tuple(vec![
                    DynSolValue::Bool(*success),
                    DynSolValue::Bytes(data.clone()),
                ])
            })
            .collect();
        alloy::hex::encode(DynSolValue::Array(values).abi_encode())
    }

    fn v3_map() -> LiquidityMap {
        LiquidityMap::tracked_with_spacing(
            HashMap::from([(120, tick(500, -100))]),
            HashMap::from([(0, U256::from(1u8) << 12)]),
            10,
        )
    }
    #[tokio::test]
    async fn v3_discovers_onchain_only_tick_from_supplied_bitmap_word() {
        let pool = address!("0000000000000000000000000000000000000001");
        let bitmap_calls = vec![(pool, bitmap_calldata(0))];
        let bitmap_batch = crate::multicall3::encode_aggregate3(&bitmap_calls).unwrap();
        let tick_calls = vec![(pool, tick_calldata(0).unwrap())];
        let tick_batch = crate::multicall3::encode_aggregate3(&tick_calls).unwrap();
        let ticks_return = {
            let mut data = vec![0u8; 64];
            data[16..32].copy_from_slice(&7u128.to_be_bytes());
            data[48..64].copy_from_slice(&3i128.to_be_bytes());
            data
        };
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 42,
            "timestamp": 0,
            "calls": {
                call_key(crate::multicall3::MULTICALL3_ADDRESS, &bitmap_batch): aggregate_return(&[(true, U256::from(1).to_be_bytes::<32>().to_vec())]),
                call_key(crate::multicall3::MULTICALL3_ADDRESS, &tick_batch): aggregate_return(&[(true, ticks_return)])
            },
            "code": {}
        });
        let provider = crate::offline::OfflineProvider::from_json_str(&json.to_string())
            .unwrap()
            .as_alloy_provider();
        let map =
            LiquidityMap::tracked_with_spacing(HashMap::new(), HashMap::from([(0, U256::ZERO)]), 1);
        let facts = verify_liquidity_map(&provider, LiquidityMapTarget::V3(pool), &map, Some(42))
            .await
            .unwrap();
        assert!(facts.contains(&LiquidityMapDivergence::TickPresence {
            tick: 0,
            stored: false,
            observed: true,
        }));
    }

    #[tokio::test]
    async fn v4_reads_the_whole_domain_and_names_the_ticks_of_an_omitted_word() {
        let manager = address!("0000000000000000000000000000000000000002");
        let pool_id = B256::with_last_byte(1);
        // The supplied map carries word 0 only. Word 5 is inside the spacing-10
        // domain, absent from the map, and initialized on chain.
        let map = LiquidityMap::tracked_with_spacing(
            HashMap::from([(120, tick(500, -100))]),
            HashMap::from([(0, U256::from(1u8) << 12)]),
            10,
        );
        let mut calls = v4_tick_row_calls(manager, pool_id, &[(120, packed_tick(500, -100))]);
        calls.extend(v4_bitmap_domain_calls(
            manager,
            pool_id,
            10,
            &[(0, U256::from(1u8) << 12), (5, U256::from(1u8))],
        ));
        calls.extend(v4_tick_row_calls(
            manager,
            pool_id,
            &[(12_800, packed_tick(7, 3))],
        ));
        let provider = v4_provider(manager, calls);

        let facts = verify_liquidity_map(&provider, v4_target(manager, pool_id), &map, Some(42))
            .await
            .unwrap();

        assert_eq!(
            facts,
            vec![
                LiquidityMapDivergence::TickPresence {
                    tick: 12_800,
                    stored: false,
                    observed: true,
                },
                LiquidityMapDivergence::BitmapWord {
                    word: 5,
                    expected: U256::ZERO,
                    actual: U256::from(1u8),
                },
            ],
            "an omitted domain word still reports the ticks it initializes"
        );
    }

    #[tokio::test]
    async fn v4_bitmap_domain_reads_chunk_at_the_slot_batch() {
        let manager = address!("0000000000000000000000000000000000000002");
        let pool_id = B256::with_last_byte(1);
        // Spacing 1 spans 6932 words: seven extsload calls of at most 1024 slots.
        let map = LiquidityMap::tracked_with_spacing(
            HashMap::from([(0, tick(1, 2))]),
            HashMap::from([(0, U256::from(1u8))]),
            1,
        );
        let mut calls = v4_tick_row_calls(manager, pool_id, &[(0, packed_tick(1, 2))]);
        let domain_calls = v4_bitmap_domain_calls(manager, pool_id, 1, &[(0, U256::from(1u8))]);
        assert_eq!(domain_calls.len(), 7, "6932 words in 1024-slot chunks");
        calls.extend(domain_calls);
        let provider = v4_provider(manager, calls);

        let facts = verify_liquidity_map(&provider, v4_target(manager, pool_id), &map, Some(42))
            .await
            .unwrap();

        assert_eq!(facts, Vec::<LiquidityMapDivergence>::new());
    }

    #[tokio::test]
    async fn v4_stored_tick_without_its_bitmap_word_is_refused_before_any_read() {
        let manager = address!("0000000000000000000000000000000000000002");
        let pool_id = B256::with_last_byte(1);
        let provider = v4_provider(manager, Vec::new());

        let missing_word = LiquidityMap::tracked_with_spacing(
            HashMap::from([(120, tick(1, 0))]),
            HashMap::from([(1, U256::from(1u8) << 12)]),
            10,
        );
        let error = verify_liquidity_map(
            &provider,
            v4_target(manager, pool_id),
            &missing_word,
            Some(42),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, LiquidityMapVerifyError::Decode { reason, .. } if reason.contains("tick 120") && reason.contains("word 0")),
            "a stored tick whose bitmap word the map omits is incomplete coverage, got {error:?}"
        );

        let missing_bit = LiquidityMap::tracked_with_spacing(
            HashMap::from([(120, tick(1, 0))]),
            HashMap::from([(0, U256::from(1u8) << 13)]),
            10,
        );
        let error = verify_liquidity_map(
            &provider,
            v4_target(manager, pool_id),
            &missing_bit,
            Some(42),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, LiquidityMapVerifyError::Decode { reason, .. } if reason.contains("tick 120") && reason.contains("bit 12")),
            "a stored tick whose bit the map's word does not set is incomplete coverage, got {error:?}"
        );
    }

    #[tokio::test]
    async fn v4_off_grid_stored_tick_and_out_of_domain_word_are_refused() {
        let manager = address!("0000000000000000000000000000000000000002");
        let pool_id = B256::with_last_byte(1);
        let provider = v4_provider(manager, Vec::new());

        let off_grid = LiquidityMap::tracked_with_spacing(
            HashMap::from([(125, tick(1, 0))]),
            HashMap::from([(0, U256::from(1u8) << 12)]),
            10,
        );
        let error =
            verify_liquidity_map(&provider, v4_target(manager, pool_id), &off_grid, Some(42))
                .await
                .unwrap_err();
        assert!(
            matches!(&error, LiquidityMapVerifyError::Decode { reason, .. } if reason.contains("125") && reason.contains("spacing 10")),
            "got {error:?}"
        );

        let outside = LiquidityMap::tracked_with_spacing(
            HashMap::new(),
            HashMap::from([(3466, U256::from(1u8))]),
            60,
        );
        let error =
            verify_liquidity_map(&provider, v4_target(manager, pool_id), &outside, Some(42))
                .await
                .unwrap_err();
        assert!(
            matches!(&error, LiquidityMapVerifyError::Decode { reason, .. } if reason.contains("3466") && reason.contains("[-58, 57]")),
            "a bitmap word outside the spacing-bounded domain is not a Tracked map, got {error:?}"
        );
    }

    #[tokio::test]
    async fn rows_only_map_reads_supplied_rows_and_no_bitmap_domain() {
        let manager = address!("0000000000000000000000000000000000000002");
        let pool_id = B256::with_last_byte(1);
        // Empty bitmaps is the rows-only mode: it makes no bitmap claim, so it
        // never requests a domain word (an unrecorded call would fail loudly).
        let map =
            LiquidityMap::tracked_with_spacing(HashMap::from([(0, tick(1, 2))]), HashMap::new(), 1);
        let provider = v4_provider(
            manager,
            v4_tick_row_calls(manager, pool_id, &[(0, packed_tick(1, 2))]),
        );

        let facts = verify_liquidity_map(&provider, v4_target(manager, pool_id), &map, Some(42))
            .await
            .unwrap();

        assert_eq!(facts, Vec::<LiquidityMapDivergence>::new());
    }

    #[tokio::test]
    #[expect(clippy::too_many_lines)]
    async fn invalid_v3_v4_and_v4_bitmap_domains_are_rejected_before_reads() {
        let pool = address!("0000000000000000000000000000000000000001");
        let provider = crate::offline::OfflineProvider::from_json_str(
            &serde_json::json!({"chain_id": 1, "block_number": 42, "timestamp": 0, "calls": {}, "code": {}}).to_string(),
        )
        .unwrap()
        .as_alloy_provider();
        let v3 = LiquidityMap::tracked_with_spacing(
            HashMap::from([(887_273, tick(1, 0))]),
            HashMap::new(),
            1,
        );
        let error = verify_liquidity_map(&provider, LiquidityMapTarget::V3(pool), &v3, Some(42))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::TickOutOfRange { tick: 887_273 }),
                    ..
                }
            ),
            "an out-of-range V3 tick is refused before reads: {error:?}"
        );

        let v3_word = LiquidityMap::tracked_with_spacing(
            HashMap::new(),
            HashMap::from([(32_768, U256::ZERO)]),
            1,
        );
        let error =
            verify_liquidity_map(&provider, LiquidityMapTarget::V3(pool), &v3_word, Some(42))
                .await
                .unwrap_err();
        assert!(
            matches!(
                error,
                LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::WordOutOfInt16 { word: 32_768 }),
                    ..
                }
            ),
            "a word outside int16 is refused before reads: {error:?}"
        );

        let v4 = LiquidityMap::tracked_with_spacing(
            HashMap::from([(-887_273, tick(1, 0))]),
            HashMap::new(),
            1,
        );
        let manager = address!("0000000000000000000000000000000000000002");
        let error = verify_liquidity_map(
            &provider,
            LiquidityMapTarget::V4 {
                pool_manager: manager,
                pool_id: B256::with_last_byte(1),
            },
            &v4,
            Some(42),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                error,
                LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::TickOutOfRange { tick: -887_273 }),
                    ..
                }
            ),
            "an out-of-range V4 tick is refused before reads: {error:?}"
        );

        let word = LiquidityMap::tracked_with_spacing(
            HashMap::new(),
            HashMap::from([(32_768, U256::ZERO)]),
            1,
        );
        let error = verify_liquidity_map(
            &provider,
            LiquidityMapTarget::V4 {
                pool_manager: manager,
                pool_id: B256::with_last_byte(1),
            },
            &word,
            Some(42),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                error,
                LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::WordOutOfInt16 { word: 32_768 }),
                    ..
                }
            ),
            "a V4 word outside int16 is refused before reads: {error:?}"
        );

        let negative_word = LiquidityMap::tracked_with_spacing(
            HashMap::new(),
            HashMap::from([(-32_769, U256::ZERO)]),
            1,
        );
        let error = verify_liquidity_map(
            &provider,
            LiquidityMapTarget::V4 {
                pool_manager: manager,
                pool_id: B256::with_last_byte(1),
            },
            &negative_word,
            Some(42),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                error,
                LiquidityMapVerifyError::Decode {
                    refusal: Some(MapDomainRefusal::WordOutOfInt16 { word: -32_769 }),
                    ..
                }
            ),
            "a negative word outside int16 is refused before reads: {error:?}"
        );
    }

    #[tokio::test]
    async fn valid_negative_tick_boundaries_remain_accepted() {
        let pool = address!("0000000000000000000000000000000000000001");
        let tick_value = tick(0, 0);
        let ticks_return = {
            let mut data = vec![0u8; 64];
            data[16..32].copy_from_slice(&tick_value.liquidity_gross.to::<u128>().to_be_bytes());
            // ABI int128 net is sign-extended across its full 32-byte word.
            data[32..48].fill(if tick_value.liquidity_net < 0 {
                0xff
            } else {
                0
            });
            data[48..64].copy_from_slice(&tick_value.liquidity_net.to_be_bytes());
            data
        };
        let calls = vec![(pool, tick_calldata(-887_272).unwrap())];
        let batch = crate::multicall3::encode_aggregate3(&calls).unwrap();
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 42,
            "timestamp": 0,
            "calls": { call_key(crate::multicall3::MULTICALL3_ADDRESS, &batch): aggregate_return(&[(true, ticks_return)]) },
            "code": {}
        });
        let provider = crate::offline::OfflineProvider::from_json_str(&json.to_string())
            .unwrap()
            .as_alloy_provider();
        let map = LiquidityMap::tracked_with_spacing(
            HashMap::from([(-887_272, tick_value)]),
            HashMap::new(),
            1,
        );
        let result =
            verify_liquidity_map(&provider, LiquidityMapTarget::V3(pool), &map, Some(42)).await;
        assert_eq!(
            result.unwrap(),
            Vec::<LiquidityMapDivergence>::new(),
            "the boundary tick is accepted and verified against chain state"
        );
    }

    #[tokio::test]
    async fn v3_reads_tick_rows_and_bitmap_through_existing_batch_behavior() {
        let pool = address!("0000000000000000000000000000000000000001");
        let calls = vec![
            (pool, tick_calldata(120).unwrap()),
            (pool, bitmap_calldata(0)),
        ];
        let batch = crate::multicall3::encode_aggregate3(&calls).unwrap();
        let ticks_return = {
            let mut data = vec![0u8; 64];
            data[16..32].copy_from_slice(&500u128.to_be_bytes());
            data[32..48].fill(0xff);
            data[48..64].copy_from_slice(&(-100i128).to_be_bytes());
            data
        };
        let bitmap_return = (U256::from(1u16) << 12usize).to_be_bytes::<32>().to_vec();
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 42,
            "timestamp": 0,
            "calls": {call_key(crate::multicall3::MULTICALL3_ADDRESS, &batch): aggregate_return(&[(true, ticks_return), (true, bitmap_return)])},
            "code": {}
        });
        let provider = crate::offline::OfflineProvider::from_json_str(&json.to_string())
            .unwrap()
            .as_alloy_provider();
        let result =
            verify_liquidity_map(&provider, LiquidityMapTarget::V3(pool), &v3_map(), Some(42))
                .await;
        assert_eq!(result.unwrap(), Vec::<LiquidityMapDivergence>::new());
    }

    #[tokio::test]
    async fn v3_reverted_subcall_is_read_not_divergence() {
        let pool = address!("0000000000000000000000000000000000000001");
        let calls = vec![(pool, tick_calldata(0).unwrap())];
        let batch = crate::multicall3::encode_aggregate3(&calls).unwrap();
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 42,
            "timestamp": 0,
            "calls": {call_key(crate::multicall3::MULTICALL3_ADDRESS, &batch): aggregate_return(&[(false, vec![])])},
            "code": {}
        });
        let provider = crate::offline::OfflineProvider::from_json_str(&json.to_string())
            .unwrap()
            .as_alloy_provider();
        let map =
            LiquidityMap::tracked_with_spacing(HashMap::from([(0, tick(1, 0))]), HashMap::new(), 1);
        let error = verify_liquidity_map(&provider, LiquidityMapTarget::V3(pool), &map, Some(42))
            .await
            .unwrap_err();
        assert!(matches!(error, LiquidityMapVerifyError::Read { .. }));
    }

    /// A dead transport is not a reverted tick: the batch propagates the
    /// provider's own fault and the verifier reports a read failure whose
    /// reason never claims a sub-call revert.
    #[tokio::test]
    async fn v3_dead_transport_is_a_read_failure_naming_the_rpc_fault() {
        let pool = address!("0000000000000000000000000000000000000001");
        // A recorded chain with no recorded calls: every eth_call misses.
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 42,
            "timestamp": 0,
            "calls": {},
            "code": {}
        });
        let provider = crate::offline::OfflineProvider::from_json_str(&json.to_string())
            .unwrap()
            .as_alloy_provider();

        let error =
            verify_liquidity_map(&provider, LiquidityMapTarget::V3(pool), &v3_map(), Some(42))
                .await
                .unwrap_err();

        assert!(
            matches!(
                &error,
                LiquidityMapVerifyError::Read {
                    fault: ReadFault::Provider,
                    ..
                }
            ),
            "an outage must surface as a provider read failure, not a revert, got {error:?}"
        );
    }

    #[tokio::test]
    async fn v4_targets_the_pool_manager_for_rows_and_the_bitmap_domain() {
        let manager = address!("0000000000000000000000000000000000000002");
        let pool_id = B256::with_last_byte(1);
        let mut calls = v4_tick_row_calls(manager, pool_id, &[(120, packed_tick(500, -100))]);
        calls.extend(v4_bitmap_domain_calls(
            manager,
            pool_id,
            10,
            &[(0, U256::from(1u16) << 12usize)],
        ));
        let provider = v4_provider(manager, calls);

        let result =
            verify_liquidity_map(&provider, v4_target(manager, pool_id), &v3_map(), Some(42)).await;

        assert_eq!(result.unwrap(), Vec::<LiquidityMapDivergence>::new());
    }

    #[tokio::test]
    async fn v4_malformed_extsload_is_decode_not_divergence() {
        let manager = address!("0000000000000000000000000000000000000002");
        let pool_id = B256::with_last_byte(1);
        let state = v4_state_base_slot(pool_id);
        let calldata = encode_extsload(&[v4_nested_slot(0, state + U256::from(4))]);
        let json = serde_json::json!({
            "chain_id": 1,
            "block_number": 42,
            "timestamp": 0,
            "calls": {call_key(manager, &calldata): "00"},
            "code": {}
        });
        let provider = crate::offline::OfflineProvider::from_json_str(&json.to_string())
            .unwrap()
            .as_alloy_provider();
        let map =
            LiquidityMap::tracked_with_spacing(HashMap::from([(0, tick(1, 0))]), HashMap::new(), 1);
        let error = verify_liquidity_map(
            &provider,
            LiquidityMapTarget::V4 {
                pool_manager: manager,
                pool_id,
            },
            &map,
            Some(42),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, LiquidityMapVerifyError::Decode { .. }));
    }

    #[test]
    fn comparison_orders_presence_gross_net_then_bitmap() {
        let mut ticks = HashMap::new();
        ticks.insert(-1, tick(1, 2));
        ticks.insert(4, tick(3, 4));
        let mut bitmaps = HashMap::new();
        bitmaps.insert(2, U256::from(1));
        let map = LiquidityMap::tracked_with_spacing(ticks, bitmaps, 1);
        let mut observed = HashMap::new();
        observed.insert(-1, (U128::from(9), 2));
        observed.insert(8, (U128::from(8), 8));
        let observed_bitmaps = HashMap::from([(2, U256::from(2))]);
        assert_eq!(
            compare_maps(&map, &observed, &observed_bitmaps),
            vec![
                LiquidityMapDivergence::TickGross {
                    tick: -1,
                    expected: U128::from(1),
                    actual: U128::from(9)
                },
                LiquidityMapDivergence::TickPresence {
                    tick: 4,
                    stored: true,
                    observed: false
                },
                LiquidityMapDivergence::TickPresence {
                    tick: 8,
                    stored: false,
                    observed: true
                },
                LiquidityMapDivergence::BitmapWord {
                    word: 2,
                    expected: U256::from(1),
                    actual: U256::from(2)
                },
            ]
        );
    }

    #[test]
    fn v4_slots_match_independent_oracle_vectors() {
        let pool_id = B256::with_last_byte(1);
        let state = v4_state_base_slot(pool_id);
        assert_eq!(
            B256::from(state.to_be_bytes::<32>()),
            B256::from(hex!(
                "3e5fec24aa4dc4e5aee2e025e51e1392c72a2500577559fae9665c6d52bd6a31"
            ))
        );
        assert_eq!(
            v4_nested_slot(0, state + U256::from(4)),
            B256::from(hex!(
                "071baefdc11a1a736f835256c2bc394c68d5ec5a0621b837dd5a1614ef57dbb2"
            ))
        );
        assert_eq!(
            v4_nested_slot(-100, state + U256::from(4)),
            B256::from(hex!(
                "0f335c0565e65bd65f7ae80502d13da8188bd2e85f79878450decf77501242af"
            ))
        );
        assert_eq!(
            v4_nested_slot(0, state + U256::from(5)),
            B256::from(hex!(
                "6395bb2e70acf609fb69050da9fdfeb703963b9ae70f663b6a5d53a413ed6684"
            ))
        );
    }

    #[test]
    fn v4_packed_gross_net_and_bitmap_decode() {
        let mut bytes = [0u8; 32];
        bytes[..16].fill(0xff);
        bytes[15] = 0x9c;
        bytes[30] = 1;
        bytes[31] = 0xf4;
        assert_eq!(
            decode_v4_tick_slot(B256::from(bytes)),
            (U128::from(500), -100)
        );
        assert_eq!(
            U256::from_be_bytes::<32>(B256::with_last_byte(0xef).0),
            U256::from(0xef)
        );
    }
}
