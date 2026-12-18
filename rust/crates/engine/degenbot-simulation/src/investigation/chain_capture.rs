//! Chain-sourced state capture at a fixed block — the tick snapshot a pool
//! actually carries at `target_block`, without consulting the tracker database.
//!
//! Two retrieval vehicles for initialized ticks, both word-oriented and batched
//! through [`degenbot_rpc::multicall3`] `aggregate3`:
//!
//! - **`TickLens`** ([`ITickLens::getPopulatedTicksInWord`]): one call per bitmap
//!   word returns every initialized tick in the word with its
//!   (`liquidity_net`, `liquidity_gross`) — no waterfall.
//! - **Direct pool reads** (`tickBitmap(word)` + `ticks(tick)`), the lens-free
//!   path over the pool itself (and the natural cross-check of a lens).
//!
//! V4 pools have no periphery lens: their word scan rides the pool's `StateView`
//! (`getTickBitmap` / `getTickLiquidity`) — the V4-native twin of the lens.
//!
//! Scan math mirrors `TickLens.sol` exactly:
//! `initialized tick = ((word << 8) + bit) * tick_spacing`, with words covering
//! the usable range [`tick_math::min_usable_tick`..=`max_usable_tick`].

// Run-once investigation tooling: the word/bit arithmetic deliberately mirrors
// `TickLens.sol`'s C-style casts, the batch-degradation notes intentionally go
// to stderr, and the encoder pairing reads clearer inline than behind a type
// alias.
#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::print_stderr,
    clippy::type_complexity
)]

use std::collections::BTreeMap;

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use degenbot_core::errors::ProviderError;
use degenbot_math::concentrated_liquidity::tick_math::{max_usable_tick, min_usable_tick};
use degenbot_rpc::multicall3::{
    decode_aggregate3_results, encode_aggregate3, encode_try_aggregate, MulticallResult,
    MULTICALL3_ADDRESS, MULTICALL3_BATCH_SIZE,
};
use degenbot_rpc::provider::AlloyProvider;

use crate::investigation::capture::FetchedState;

alloy::sol! {
    /// The canonical Uniswap v3-periphery tick lens (interface verbatim from
    /// `Uniswap/v3-periphery` `contracts/interfaces/ITickLens.sol`).
    interface ITickLens {
        struct PopulatedTick {
            int24 tick;
            int128 liquidityNet;
            uint128 liquidityGross;
        }

        function getPopulatedTicksInWord(address pool, int16 tickBitmapIndex)
            external
            view
            returns (PopulatedTick[] memory populatedTicks);
    }
}

/// How initialized ticks are read for a V3-family pool at the capture block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickScan {
    /// `ITickLens.getPopulatedTicksInWord` against this lens deployment.
    Lens(Address),
    /// `tickBitmap(word)` + `ticks(tick)` against the pool itself. Costs one
    /// call per initialized tick but needs no external contract.
    DirectPool,
}

/// Safe width conversion for ticks: every usable tick fits `int24` by
/// construction (|tick| <= 887272 < 2^23).
fn i24(v: i32) -> Result<alloy::primitives::aliases::I24, String> {
    v.to_string()
        .parse()
        .map_err(|e| format!("tick {v} does not fit int24: {e}"))
}

/// Floor division by 256 on a signed tick index — bitmap words round DOWN for
/// negative indices (truncating Rust division does not).
const fn word_of_index(index: i32) -> i16 {
    ((index - index.rem_euclid(256)) / 256) as i16
}

/// The bitmap word and bit that index an initialized tick — the inverse of
/// `TickLens`'s `((word << 8) + bit) * spacing`.
#[must_use]
pub fn word_and_bit(tick: i32, tick_spacing: i32) -> (i16, u8) {
    let index = tick / tick_spacing;
    let word = word_of_index(index);
    let bit = (index - i32::from(word) * 256) as u8;
    (word, bit)
}

/// Every bitmap word that can hold initialized ticks for this spacing.
#[must_use]
pub fn word_positions(tick_spacing: i32) -> std::ops::RangeInclusive<i16> {
    let min_index = min_usable_tick(tick_spacing) / tick_spacing;
    let max_index = max_usable_tick(tick_spacing) / tick_spacing;
    word_of_index(min_index)..=word_of_index(max_index)
}

/// The initialized ticks a bitmap word holds (mirrors `TickLens`'s inner loop).
#[must_use]
pub fn ticks_from_bitmap_word(word: i16, bitmap: U256, tick_spacing: i32) -> Vec<i32> {
    let mut ticks = Vec::new();
    for bit in 0..256usize {
        if bitmap.bit(bit) {
            ticks.push((i32::from(word) * 256 + bit as i32) * tick_spacing);
        }
    }
    ticks
}

/// How sub-calls reach the node once batching is underway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchMode {
    /// Multicall3-compatible `aggregate3` (allowFailure per item).
    Aggregate3,
    /// Multicall2 `tryAggregate` (requireSuccess = false) — same return shape.
    TryAggregate,
    /// No batch contract usable: one `eth_call` per sub-call.
    Sequential,
}

impl BatchMode {
    /// The rung below this one, if the ladder has one.
    const fn fallback(self) -> Option<Self> {
        match self {
            Self::Aggregate3 => Some(Self::TryAggregate),
            Self::TryAggregate => Some(Self::Sequential),
            Self::Sequential => None,
        }
    }
}

/// What a failed batch attempt says about the CONTRACT at
/// [`MULTICALL3_ADDRESS`] — the ONE question the ladder may act on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BatchAbsence {
    /// The batch contract cannot answer this encoding: the call reverted there,
    /// or the answer is not a batch result (an address carrying no batch
    /// contract returns empty bytes). The ONLY class that selects a mode.
    UnusableContract { evidence: String },
    /// The attempt failed without saying anything about the contract.
    Attempt { evidence: String },
}

impl BatchAbsence {
    /// Whether this failure is a fact about the contract's CAPABILITY.
    const fn is_capability(&self) -> bool {
        matches!(self, Self::UnusableContract { .. })
    }

    /// The refusal text a propagated error carries.
    fn evidence(&self) -> &str {
        match self {
            Self::UnusableContract { evidence } | Self::Attempt { evidence } => evidence,
        }
    }
}

/// The ladder's ONE transition: a capability fact selects the next rung, and
/// anything else yields `None` so the failure propagates and NO mode is
/// latched — an attempt's own failure says nothing about the contract.
fn advance(attempt: BatchMode, absence: &BatchAbsence) -> Option<BatchMode> {
    if absence.is_capability() {
        attempt.fallback()
    } else {
        None
    }
}

/// Classify a failed `eth_call` at the batch address by its typed refusal.
///
/// A REVERT is the capability evidence: the batch address carries code and that
/// code rejected the selector (`aggregate3` against a Multicall2 deployment
/// falls through to the empty revert). Every other refusal — a timeout, a rate
/// limit, a dropped connection, an exhausted retry budget, an RPC error about
/// the block or the state, an undecodable response — describes the ATTEMPT, so
/// it stays [`BatchAbsence::Attempt`] and the ladder never descends on it. That
/// catch-all IS the attempt class: it is the only honest default here because it
/// makes no capability claim at all.
fn batch_absence(refusal: &ProviderError) -> BatchAbsence {
    match refusal {
        ProviderError::ExecutionReverted { message, .. } => BatchAbsence::UnusableContract {
            evidence: format!("execution reverted: {message}"),
        },
        attempt => BatchAbsence::Attempt {
            evidence: attempt.to_string(),
        },
    }
}

/// One `eth_call` per sub-call, preserving order. A failed sub-call is reported
/// per item (the lens returns empty words rather than reverting, so a failure is
/// a real fault — surfaced, never elided).
async fn sequential_chunk(
    provider: &AlloyProvider,
    chunk: &[(Address, Bytes)],
    block: u64,
) -> Vec<MulticallResult> {
    let mut results = Vec::with_capacity(chunk.len());
    for (to, data) in chunk {
        match provider.eth_call(to, data.clone(), Some(block)).await {
            Ok(return_data) => results.push(MulticallResult {
                success: true,
                return_data,
            }),
            Err(_) => results.push(MulticallResult {
                success: false,
                return_data: Bytes::new(),
            }),
        }
    }
    results
}

/// Run `calls` in batches at `block`, preserving order. The batch vehicle is a
/// capability ladder — `aggregate3`, then Multicall2 `tryAggregate` (some nodes
/// carry only a Multicall2 deployment at the batch address), then one
/// `eth_call` per sub-call — chosen once per sequence.
///
/// The ladder descends ONLY on a capability fact ([`BatchAbsence`]): a
/// transient transport or timeout failure propagates, so a node that timed out
/// once is never re-labelled as one without a batch contract for the rest of the
/// sequence.
async fn aggregate3(
    provider: &AlloyProvider,
    calls: &[(Address, Bytes)],
    block: u64,
) -> Result<Vec<MulticallResult>, String> {
    let mut out = Vec::with_capacity(calls.len());
    let mut mode: Option<BatchMode> = None;
    for chunk in calls.chunks(MULTICALL3_BATCH_SIZE) {
        let mut attempt = mode.unwrap_or(BatchMode::Aggregate3);
        let results = loop {
            // Rung to encoding, in ONE place: a rung added to the ladder must
            // name its own encoding or declare itself unbatched here.
            let batch: Option<(&'static str, fn(&[(Address, Bytes)]) -> _)> = match attempt {
                BatchMode::Aggregate3 => Some(("aggregate3", encode_aggregate3)),
                BatchMode::TryAggregate => Some(("tryAggregate", encode_try_aggregate)),
                BatchMode::Sequential => None,
            };
            let Some((label, encoder)) = batch else {
                break sequential_chunk(provider, chunk, block).await;
            };
            let call = encoder(chunk).map_err(|e| format!("{label} encode: {e}"))?;
            let absence = match provider
                .eth_call(&MULTICALL3_ADDRESS, call, Some(block))
                .await
            {
                Ok(raw) => match decode_aggregate3_results(&raw, chunk.len()) {
                    Ok(results) => break results,
                    // The answer is not a batch result: an address carrying no
                    // batch contract returns empty bytes, so this is a fact
                    // about the ADDRESS, not about this attempt.
                    Err(refusal) => BatchAbsence::UnusableContract {
                        evidence: refusal.to_string(),
                    },
                },
                Err(refusal) => batch_absence(&refusal),
            };
            let Some(next) = advance(attempt, &absence) else {
                // No capability fact (or the ladder is spent): this attempt's
                // own failure propagates WITHOUT latching a mode.
                return Err(format!("{label} call: {}", absence.evidence()));
            };
            eprintln!(
                "note: {label} unusable at block {block} ({}); stepping down to the next batch rung",
                absence.evidence()
            );
            attempt = next;
        };
        mode = Some(attempt);
        out.extend(results);
    }
    Ok(out)
}

/// `getReserves()` at `block`. The V2 `block_number` field of the corpus is the
/// pair's `blockTimestampLast` (a timestamp — the key name the corpus records
/// it under, misleading but load-bearing).
///
/// # Errors
///
/// Errors when the `getReserves` call or its decode fails at `block`, or the
/// recorded timestamp does not parse as `u64`.
pub async fn scrape_v2_state(
    provider: &AlloyProvider,
    pair: Address,
    block: u64,
) -> Result<FetchedState, String> {
    use degenbot_rpc::abi::{self, ContractRead};
    let r = provider
        .read(pair, abi::IUniswapV2Pair::getReservesCall {}, Some(block))
        .await
        .map_err(|e| format!("getReserves: {e}"))?;
    Ok(FetchedState::V2 {
        reserve0: U256::from(r.reserve0),
        reserve1: U256::from(r.reserve1),
        block_number: r
            .blockTimestampLast
            .to_string()
            .parse()
            .map_err(|e| format!("blockTimestampLast: {e}"))?,
    })
}

/// A V3-family pool's state at `block`: scalars plus the full initialized-tick
/// set fetched word-wise. The snapshot is exact at `block` by construction.
///
/// # Errors
///
/// Errors when any scalar or tick sub-call fails, a decode returns failure, or
/// no batch contract is usable at `block`.
pub async fn scrape_v3_state(
    provider: &AlloyProvider,
    pool: Address,
    tick_spacing: i32,
    block: u64,
    scan: TickScan,
) -> Result<FetchedState, String> {
    use degenbot_rpc::abi::{ContractRead, IUniswapV3Pool, Slot0Prefix};
    let slot0 = Slot0Prefix::read(provider, pool, Some(block))
        .await
        .map_err(|e| format!("v3 slot0: {e}"))?;
    let liquidity = provider
        .read(pool, IUniswapV3Pool::liquidityCall {}, Some(block))
        .await
        .map_err(|e| format!("v3 liquidity: {e}"))?;
    let (sqrt_price_x96, tick) = (slot0.sqrt_price_x96, slot0.tick);
    let liquidity = U256::from(liquidity);
    let tick_data = match scan {
        TickScan::Lens(lens) => scan_v3_via_lens(provider, lens, pool, tick_spacing, block).await?,
        TickScan::DirectPool => scan_v3_direct(provider, pool, tick_spacing, block).await?,
    };
    Ok(FetchedState::V3 {
        liquidity_update_block: block,
        tick_data,
        sqrt_price_x96,
        tick: tick.to_string().parse().map_err(|e| format!("tick: {e}"))?,
        liquidity,
    })
}

async fn scan_v3_via_lens(
    provider: &AlloyProvider,
    lens: Address,
    pool: Address,
    tick_spacing: i32,
    block: u64,
) -> Result<BTreeMap<i32, (i128, u128)>, String> {
    let words: Vec<i16> = word_positions(tick_spacing).collect();
    let calls: Vec<(Address, Bytes)> = words
        .iter()
        .map(|word| {
            (
                lens,
                Bytes::from(
                    ITickLens::getPopulatedTicksInWordCall {
                        pool,
                        tickBitmapIndex: *word,
                    }
                    .abi_encode(),
                ),
            )
        })
        .collect();
    let results = aggregate3(provider, &calls, block).await?;
    let mut out = BTreeMap::new();
    for (word, result) in words.iter().zip(results) {
        if !result.success {
            return Err(format!(
                "TickLens.getPopulatedTicksInWord(pool={pool}, word={word}) returned failure"
            ));
        }
        let decoded = ITickLens::getPopulatedTicksInWordCall::abi_decode_returns_validate(
            &result.return_data,
        )
        .map_err(|e| format!("populated-ticks decode (word {word}): {e}"))?;
        for entry in decoded {
            let tick: i32 = entry
                .tick
                .to_string()
                .parse()
                .map_err(|e| format!("word {word} tick: {e}"))?;
            out.insert(tick, (entry.liquidityNet, entry.liquidityGross));
        }
    }
    Ok(out)
}

async fn scan_v3_direct(
    provider: &AlloyProvider,
    pool: Address,
    tick_spacing: i32,
    block: u64,
) -> Result<BTreeMap<i32, (i128, u128)>, String> {
    use degenbot_rpc::abi::IUniswapV3Pool;
    let words: Vec<i16> = word_positions(tick_spacing).collect();
    let bitmap_calls: Vec<(Address, Bytes)> = words
        .iter()
        .map(|word| {
            (
                pool,
                Bytes::from(
                    IUniswapV3Pool::tickBitmapCall {
                        wordPosition: *word,
                    }
                    .abi_encode(),
                ),
            )
        })
        .collect();
    let bitmap_results = aggregate3(provider, &bitmap_calls, block).await?;
    let mut bitmaps: Vec<(i16, U256)> = Vec::with_capacity(words.len());
    for (word, result) in words.iter().zip(bitmap_results) {
        if !result.success {
            return Err(format!("tickBitmap(word={word}) returned failure"));
        }
        // Single return: the decode is the bare word.
        let bitmap =
            IUniswapV3Pool::tickBitmapCall::abi_decode_returns_validate(&result.return_data)
                .map_err(|e| format!("bitmap decode (word {word}): {e}"))?;
        bitmaps.push((*word, bitmap));
    }
    let mut ticks: Vec<i32> = Vec::new();
    for (word, bitmap) in &bitmaps {
        ticks.extend(ticks_from_bitmap_word(*word, *bitmap, tick_spacing));
    }
    let mut tick_calls: Vec<(Address, Bytes)> = Vec::with_capacity(ticks.len());
    for tick in &ticks {
        tick_calls.push((
            pool,
            Bytes::from(IUniswapV3Pool::ticksCall { tick: i24(*tick)? }.abi_encode()),
        ));
    }
    let tick_results = aggregate3(provider, &tick_calls, block).await?;
    let mut out = BTreeMap::new();
    for (tick, result) in ticks.into_iter().zip(tick_results) {
        if !result.success {
            return Err(format!("ticks(tick={tick}) returned failure"));
        }
        let decoded = IUniswapV3Pool::ticksCall::abi_decode_returns_validate(&result.return_data)
            .map_err(|e| format!("tick decode ({tick}): {e}"))?;
        out.insert(tick, (decoded.liquidityNet, decoded.liquidityGross));
    }
    Ok(out)
}

/// A V4 pool's state at `block` via its `StateView`: scalars in one helper
/// pair, ticks word-wise (`getTickBitmap`) then per initialized tick
/// (`getTickLiquidity`). The snapshot is exact at `block` by construction.
///
/// # Errors
///
/// Errors when any scalar or tick sub-call fails, a decode returns failure, or
/// no batch contract is usable at `block`.
pub async fn scrape_v4_state(
    provider: &AlloyProvider,
    state_view: Address,
    pool_id: alloy::primitives::B256,
    tick_spacing: i32,
    block: u64,
) -> Result<FetchedState, String> {
    use degenbot_rpc::abi::{ContractRead, IUniswapV4StateView, V4Slot0};
    let slot0 = V4Slot0::read(provider, state_view, pool_id.0, Some(block))
        .await
        .map_err(|e| format!("v4 slot0: {e}"))?;
    let liquidity = provider
        .read(
            state_view,
            IUniswapV4StateView::getLiquidityCall { poolId: pool_id },
            Some(block),
        )
        .await
        .map_err(|e| format!("v4 liquidity: {e}"))?;
    let (sqrt_price_x96, tick, protocol_fee, lp_fee) = (
        slot0.sqrt_price_x96,
        slot0.tick,
        slot0.protocol_fee,
        slot0.lp_fee,
    );
    let liquidity = U256::from(liquidity);
    let words: Vec<i16> = word_positions(tick_spacing).collect();
    let bitmap_calls: Vec<(Address, Bytes)> = words
        .iter()
        .map(|word| {
            (
                state_view,
                Bytes::from(
                    IUniswapV4StateView::getTickBitmapCall {
                        poolId: pool_id,
                        wordPosition: *word,
                    }
                    .abi_encode(),
                ),
            )
        })
        .collect();
    let bitmap_results = aggregate3(provider, &bitmap_calls, block).await?;
    let mut ticks: Vec<i32> = Vec::new();
    for (word, result) in words.iter().zip(bitmap_results) {
        if !result.success {
            return Err(format!(
                "StateView.getTickBitmap(word={word}) returned failure"
            ));
        }
        let bitmap = IUniswapV4StateView::getTickBitmapCall::abi_decode_returns_validate(
            &result.return_data,
        )
        .map_err(|e| format!("bitmap decode (word {word}): {e}"))?;
        ticks.extend(ticks_from_bitmap_word(*word, bitmap, tick_spacing));
    }
    let mut tick_calls: Vec<(Address, Bytes)> = Vec::with_capacity(ticks.len());
    for tick in &ticks {
        tick_calls.push((
            state_view,
            Bytes::from(
                IUniswapV4StateView::getTickLiquidityCall {
                    poolId: pool_id,
                    tick: i24(*tick)?,
                }
                .abi_encode(),
            ),
        ));
    }
    let tick_results = aggregate3(provider, &tick_calls, block).await?;
    let mut tick_data = BTreeMap::new();
    for (tick, result) in ticks.into_iter().zip(tick_results) {
        if !result.success {
            return Err(format!(
                "StateView.getTickLiquidity(tick={tick}) returned failure"
            ));
        }
        let decoded = IUniswapV4StateView::getTickLiquidityCall::abi_decode_returns_validate(
            &result.return_data,
        )
        .map_err(|e| format!("tick decode ({tick}): {e}"))?;
        tick_data.insert(tick, (decoded.net, decoded.gross));
    }
    Ok(FetchedState::V4 {
        liquidity_update_block: block,
        tick_data,
        sqrt_price_x96,
        tick: tick.to_string().parse().map_err(|e| format!("tick: {e}"))?,
        liquidity,
        protocol_fee: protocol_fee
            .to_string()
            .parse()
            .map_err(|e| format!("protocol_fee: {e}"))?,
        lp_fee: lp_fee
            .to_string()
            .parse()
            .map_err(|e| format!("lp_fee: {e}"))?,
    })
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::expect_used,
        clippy::doc_markdown,
        clippy::too_many_lines,
        clippy::cast_lossless
    )]

    use super::*;
    use alloy::primitives::I256;
    use degenbot_rpc::abi::{IUniswapV3Pool, IUniswapV4StateView};
    /// The recorded-cassette key shape `OfflineProvider` reads: a lowercase
    /// `0x`-prefixed address, a colon, and the `0x`-prefixed calldata.
    fn recorded_call_key(to: Address, calldata: &[u8]) -> String {
        format!(
            "0x{}:0x{}",
            alloy::hex::encode(to.as_slice()),
            alloy::hex::encode(calldata)
        )
    }

    const FIXTURE_73385: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/path73385_v4_block25706469.json"
    );
    const FIXTURE_5000: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tests/fixtures/path5000_v2v4v3_block25704509.json"
    );

    #[test]
    fn word_and_bit_round_trips_lens_formula() {
        // `TickLens` inverts as `((word << 8) + bit) * spacing`.
        for (tick, spacing) in [
            (-887_272, 1),
            (-887_270, 10),
            (0, 1),
            (1, 1),
            (255, 1),
            (256, 1),
            (887_270, 10),
            (887_040, 1),
        ] {
            let (word, bit) = word_and_bit(tick, spacing);
            let back = (i32::from(word) * 256 + i32::from(bit)) * spacing;
            assert_eq!(back, tick, "tick={tick} spacing={spacing}");
        }
    }

    #[test]
    fn word_range_covers_the_usable_bounds() {
        let range = word_positions(1);
        assert_eq!(*range.start(), -3466, "-887272 floors to word -3466");
        assert_eq!(*range.end(), 3465, "887272 floors to word 3465");
        assert!(range.contains(&word_and_bit(-887_272, 1).0));
        assert!(range.contains(&word_and_bit(887_040, 1).0));
        let range10 = word_positions(10);
        assert_eq!((*range10.start(), *range10.end()), (-347, 346));
    }

    #[test]
    fn bitmap_words_enumerate_both_signs() {
        let mut bitmap = U256::ZERO;
        bitmap.set_bit(24, true);
        bitmap.set_bit(232, true);
        let ticks = ticks_from_bitmap_word(-3466, bitmap, 1);
        assert_eq!(ticks, vec![-887_272, -887_064]);
        let ticks = ticks_from_bitmap_word(0, bitmap, 10);
        assert_eq!(ticks, vec![240, 2320]);
    }

    // ---- pseudo-golden harness: the committed captures as recorded chain ----

    fn load(path: &str) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).expect("fixture readable"))
            .expect("fixture parses")
    }

    fn word_be_u(v: U256) -> [u8; 32] {
        v.to_be_bytes::<32>()
    }

    fn word_be_i(v: i128) -> [u8; 32] {
        I256::from_dec_str(&v.to_string())
            .expect("i128 fits i256")
            .into_raw()
            .to_be_bytes::<32>()
    }

    fn concat_words(words: &[[u8; 32]]) -> Vec<u8> {
        words.iter().flatten().copied().collect()
    }

    fn hex_str(data: &[u8]) -> String {
        alloy::hex::encode(data)
    }

    /// The golden's independent wire convention: 1024 sub-calls per canonical
    /// Multicall3 `aggregate3` batch, the Uniswap tick/spacing floor-division
    /// bitmap indexing, and a test-local ABI encoding of the int24 tick range.
    const GOLDEN_BATCH_SIZE: usize = 1024;

    fn golden_word_and_bit(tick: i32, tick_spacing: i32) -> (i16, u8) {
        let index = tick / tick_spacing;
        let word = index.div_euclid(256);
        let bit = index.rem_euclid(256) as u8;
        (i16::try_from(word).expect("bitmap word fits i16"), bit)
    }

    fn golden_word_positions(tick_spacing: i32) -> std::ops::RangeInclusive<i16> {
        let min_index = -887_272 / tick_spacing;
        let max_index = 887_272 / tick_spacing;
        (i16::try_from(min_index.div_euclid(256)).expect("min word fits i16"))
            ..=(i16::try_from(max_index.div_euclid(256)).expect("max word fits i16"))
    }

    fn golden_encode_aggregate3(calls: &[(Address, Bytes)]) -> Vec<u8> {
        use alloy::dyn_abi::DynSolValue;
        let tuples: Vec<DynSolValue> = calls
            .iter()
            .map(|(target, data)| {
                DynSolValue::Tuple(vec![
                    DynSolValue::Address(*target),
                    DynSolValue::Bool(true),
                    DynSolValue::Bytes(data.to_vec()),
                ])
            })
            .collect();
        let params = DynSolValue::Tuple(vec![DynSolValue::Array(tuples)]);
        let mut calldata = vec![0x82, 0xad, 0x56, 0xcb];
        calldata.extend_from_slice(&params.abi_encode_params());
        calldata
    }

    fn golden_aggregate_return(results: &[(bool, Vec<u8>)]) -> String {
        use alloy::dyn_abi::DynSolValue;
        let values: Vec<DynSolValue> = results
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

    /// Synthesize the recorded chain: scalars at `target_block` plus every word
    /// answer the harness will batch — chunked at the golden's own 1024-sub-call
    /// batch boundary and indexed by the golden's own tick/spacing arithmetic,
    /// independent of the production helpers under test.
    fn recorded_chain(
        doc: &serde_json::Value,
        scan: TickScan,
        state_view: Address,
    ) -> serde_json::Value {
        let target = doc["target_block"].as_u64().expect("target_block");
        let mut calls = serde_json::Map::new();
        // One recorded answer per golden-chunked batch.
        let record_batches = |chunk: &[(Address, Bytes)], results: Vec<(bool, Vec<u8>)>| {
            let mut by_batch: Vec<(String, serde_json::Value)> = Vec::new();
            for (batch, items) in chunk
                .chunks(GOLDEN_BATCH_SIZE)
                .zip(results.chunks(GOLDEN_BATCH_SIZE))
            {
                by_batch.push((
                    recorded_call_key(MULTICALL3_ADDRESS, &golden_encode_aggregate3(batch)),
                    serde_json::Value::String(golden_aggregate_return(items)),
                ));
            }
            by_batch
        };
        for (_key, entry) in doc["pools"].as_object().expect("pools") {
            let family = entry["family"].as_str().expect("family");
            let ticks: BTreeMap<i32, (i128, u128)> = match entry
                .get("tick_data")
                .and_then(serde_json::Value::as_object)
            {
                Some(map) => map
                    .iter()
                    .map(|(t, v)| {
                        (
                            t.parse().expect("tick"),
                            (
                                v["liquidity_net"]
                                    .as_str()
                                    .expect("net")
                                    .parse()
                                    .expect("net"),
                                v["liquidity_gross"]
                                    .as_str()
                                    .expect("gross")
                                    .parse()
                                    .expect("gross"),
                            ),
                        )
                    })
                    .collect(),
                None => BTreeMap::new(),
            };
            let spacing = entry["tick_spacing"].as_i64().unwrap_or(1) as i32;
            if family.ends_with("_v4") {
                let pid: alloy::primitives::B256 = entry["pool_id"]
                    .as_str()
                    .expect("pool_id")
                    .parse()
                    .expect("pid");
                let slot0 = concat_words(&[
                    word_be_u(
                        entry["sqrt_price_x96"]
                            .as_str()
                            .expect("sqrt")
                            .parse()
                            .expect("sqrt"),
                    ),
                    word_be_i(entry["tick"].as_i64().expect("tick") as i128),
                    word_be_u(U256::from(entry["protocol_fee"].as_u64().expect("pf"))),
                    word_be_u(U256::from(entry["lp_fee"].as_u64().expect("lf"))),
                ]);
                let liq = word_be_u(
                    entry["liquidity"]
                        .as_str()
                        .expect("liq")
                        .parse()
                        .expect("liq"),
                );
                calls.insert(
                    recorded_call_key(
                        state_view,
                        &IUniswapV4StateView::getSlot0Call { poolId: pid }.abi_encode(),
                    ),
                    serde_json::Value::String(hex_str(&slot0)),
                );
                calls.insert(
                    recorded_call_key(
                        state_view,
                        &IUniswapV4StateView::getLiquidityCall { poolId: pid }.abi_encode(),
                    ),
                    serde_json::Value::String(hex_str(&liq)),
                );
                let words: Vec<i16> = golden_word_positions(spacing).collect();
                let bitmaps: Vec<U256> = words
                    .iter()
                    .map(|word| {
                        let mut bitmap = U256::ZERO;
                        for t in ticks.keys() {
                            let (tick_word, bit) = golden_word_and_bit(*t, spacing);
                            if tick_word == *word {
                                bitmap.set_bit(usize::from(bit), true);
                            }
                        }
                        bitmap
                    })
                    .collect();
                let bitmap_calls: Vec<(Address, Bytes)> = words
                    .iter()
                    .map(|word| {
                        (
                            state_view,
                            Bytes::from(
                                IUniswapV4StateView::getTickBitmapCall {
                                    poolId: pid,
                                    wordPosition: *word,
                                }
                                .abi_encode(),
                            ),
                        )
                    })
                    .collect();
                let bitmap_results: Vec<(bool, Vec<u8>)> = bitmaps
                    .iter()
                    .map(|bitmap| (true, word_be_u(*bitmap).to_vec()))
                    .collect();
                for (k, v) in record_batches(&bitmap_calls, bitmap_results) {
                    calls.insert(k, v);
                }
                let all_ticks: Vec<i32> = ticks.keys().copied().collect();
                let tick_calls: Vec<(Address, Bytes)> = all_ticks
                    .iter()
                    .map(|t| {
                        (
                            state_view,
                            Bytes::from(
                                IUniswapV4StateView::getTickLiquidityCall {
                                    poolId: pid,
                                    tick: i24(*t).expect("tick"),
                                }
                                .abi_encode(),
                            ),
                        )
                    })
                    .collect();
                let tick_results: Vec<(bool, Vec<u8>)> = all_ticks
                    .iter()
                    .map(|t| {
                        let (net, gross) = ticks[t];
                        (
                            true,
                            concat_words(&[word_be_u(U256::from(gross)), word_be_i(net)]),
                        )
                    })
                    .collect();
                for (k, v) in record_batches(&tick_calls, tick_results) {
                    calls.insert(k, v);
                }
            } else if family.ends_with("_v3") {
                let pool: Address = entry["address"]
                    .as_str()
                    .expect("address")
                    .parse()
                    .expect("addr");
                let slot0 = concat_words(&[
                    word_be_u(
                        entry["sqrt_price_x96"]
                            .as_str()
                            .expect("sqrt")
                            .parse()
                            .expect("sqrt"),
                    ),
                    word_be_i(entry["tick"].as_i64().expect("tick") as i128),
                    word_be_u(U256::ZERO),
                    word_be_u(U256::ZERO),
                    word_be_u(U256::ZERO),
                    word_be_u(U256::ZERO),
                    word_be_u(U256::from(1)),
                ]);
                let liq = word_be_u(
                    entry["liquidity"]
                        .as_str()
                        .expect("liq")
                        .parse()
                        .expect("liq"),
                );
                calls.insert(
                    recorded_call_key(
                        pool,
                        &degenbot_rpc::abi::IUniswapV3Pool::slot0Call {}.abi_encode(),
                    ),
                    serde_json::Value::String(hex_str(&slot0)),
                );
                calls.insert(
                    recorded_call_key(
                        pool,
                        &degenbot_rpc::abi::IUniswapV3Pool::liquidityCall {}.abi_encode(),
                    ),
                    serde_json::Value::String(hex_str(&liq)),
                );
                let words: Vec<i16> = golden_word_positions(spacing).collect();
                let per_word = |word: i16| {
                    let mut entries = Vec::new();
                    for t in ticks.keys() {
                        if golden_word_and_bit(*t, spacing).0 == word {
                            let (net, gross) = ticks[t];
                            entries.push((*t, net, gross));
                        }
                    }
                    entries
                };
                match scan {
                    TickScan::Lens(lens) => {
                        let lens_calls: Vec<(Address, Bytes)> = words
                            .iter()
                            .map(|word| {
                                (
                                    lens,
                                    Bytes::from(
                                        ITickLens::getPopulatedTicksInWordCall {
                                            pool,
                                            tickBitmapIndex: *word,
                                        }
                                        .abi_encode(),
                                    ),
                                )
                            })
                            .collect();
                        let lens_results: Vec<(bool, Vec<u8>)> = words
                            .iter()
                            .map(|word| {
                                let entries: Vec<ITickLens::PopulatedTick> = per_word(*word)
                                    .into_iter()
                                    .map(|(t, net, gross)| ITickLens::PopulatedTick {
                                        tick: i24(t).expect("tick"),
                                        liquidityNet: net,
                                        liquidityGross: gross,
                                    })
                                    .collect();
                                (
                                    true,
                                    ITickLens::getPopulatedTicksInWordCall::abi_encode_returns(
                                        &entries,
                                    ),
                                )
                            })
                            .collect();
                        for (k, v) in record_batches(&lens_calls, lens_results) {
                            calls.insert(k, v);
                        }
                    }
                    TickScan::DirectPool => {
                        let bitmap_calls: Vec<(Address, Bytes)> = words
                            .iter()
                            .map(|word| {
                                (
                                    pool,
                                    Bytes::from(
                                        IUniswapV3Pool::tickBitmapCall {
                                            wordPosition: *word,
                                        }
                                        .abi_encode(),
                                    ),
                                )
                            })
                            .collect();
                        let bitmap_results: Vec<(bool, Vec<u8>)> = words
                            .iter()
                            .map(|word| {
                                let mut bitmap = U256::ZERO;
                                for (t, _, _) in per_word(*word) {
                                    bitmap.set_bit(
                                        usize::from(golden_word_and_bit(t, spacing).1),
                                        true,
                                    );
                                }
                                (true, word_be_u(bitmap).to_vec())
                            })
                            .collect();
                        for (k, v) in record_batches(&bitmap_calls, bitmap_results) {
                            calls.insert(k, v);
                        }
                        let all_ticks: Vec<i32> = ticks.keys().copied().collect();
                        let tick_calls: Vec<(Address, Bytes)> = all_ticks
                            .iter()
                            .map(|t| {
                                (
                                    pool,
                                    Bytes::from(
                                        IUniswapV3Pool::ticksCall {
                                            tick: i24(*t).expect("tick"),
                                        }
                                        .abi_encode(),
                                    ),
                                )
                            })
                            .collect();
                        let tick_results: Vec<(bool, Vec<u8>)> = all_ticks
                            .iter()
                            .map(|t| {
                                let (net, gross) = ticks[t];
                                let mut data =
                                    concat_words(&[word_be_u(U256::from(gross)), word_be_i(net)]);
                                data.extend(std::iter::repeat_n(0u8, 6 * 32));
                                (true, data)
                            })
                            .collect();
                        for (k, v) in record_batches(&tick_calls, tick_results) {
                            calls.insert(k, v);
                        }
                    }
                }
            } else {
                let pair: Address = entry["address"]
                    .as_str()
                    .expect("address")
                    .parse()
                    .expect("addr");
                let reserves = concat_words(&[
                    word_be_u(entry["reserve0"].as_str().expect("r0").parse().expect("r0")),
                    word_be_u(entry["reserve1"].as_str().expect("r1").parse().expect("r1")),
                    word_be_u(U256::from(entry["block_number"].as_u64().expect("ts"))),
                ]);
                calls.insert(
                    recorded_call_key(
                        pair,
                        &degenbot_rpc::abi::IUniswapV2Pair::getReservesCall {}.abi_encode(),
                    ),
                    serde_json::Value::String(hex_str(&reserves)),
                );
            }
        }
        serde_json::json!({
            "chain_id": 1,
            "block_number": target,
            "timestamp": 0,
            "calls": calls,
            "code": {},
        })
    }

    fn provider_for(recorded: &serde_json::Value) -> AlloyProvider {
        degenbot_rpc::offline::OfflineProvider::from_json_str(&recorded.to_string())
            .expect("recorded chain parses")
            .as_alloy_provider()
    }

    async fn scrape_all(
        provider: &AlloyProvider,
        doc: &serde_json::Value,
        state_view: Address,
        scan: TickScan,
    ) -> BTreeMap<String, FetchedState> {
        use crate::investigation::capture::pool_spec;
        let target = doc["target_block"].as_u64().expect("target_block");
        let mut out = BTreeMap::new();
        for (key, entry) in doc["pools"].as_object().expect("pools") {
            let spec = pool_spec(entry).expect("spec");
            let spacing = entry["tick_spacing"].as_i64().unwrap_or(1) as i32;
            let state = if spec.family.ends_with("_v4") {
                let pid = spec.pool_id.expect("pid");
                scrape_v4_state(provider, state_view, pid, spacing, target)
                    .await
                    .expect("v4 scrape")
            } else if spec.family.ends_with("_v3") {
                let pool = spec.address.expect("addr");
                scrape_v3_state(provider, pool, spacing, target, scan)
                    .await
                    .expect("v3 scrape")
            } else {
                let pair = spec.address.expect("addr");
                scrape_v2_state(provider, pair, target)
                    .await
                    .expect("v2 scrape")
            };
            out.insert(key.clone(), state);
        }
        out
    }

    /// The golden-wire chain answers built by the test-local ABI layout
    /// (independent of the production helpers under test), re-scraped through
    /// the real fetch path, must reproduce the document EXCEPT that a chain
    /// snapshot stamps its capture block as the liquidity-update marker where
    /// the corpus recorded the tracker's older marker (an intentional, documented
    /// delta).
    async fn pseudo_golden(path: &str, scan: TickScan) {
        use crate::investigation::capture::{diff_state, refresh_fixture};
        let doc = load(path);
        let state_view = Address::repeat_byte(0x5f);
        let recorded = recorded_chain(&doc, scan, state_view);
        let provider = provider_for(&recorded);
        let fetched = scrape_all(&provider, &doc, state_view, scan).await;
        let refreshed = refresh_fixture(&doc, &fetched).expect("refresh");
        assert_eq!(
            diff_state(&doc, &refreshed),
            vec!["pools.v4.liquidity_update_block".to_string()],
            "the only delta vs the corpus must be the v4 snapshot marker ({path})"
        );
    }

    #[tokio::test]
    async fn pseudo_golden_path73385_via_ticklens() {
        pseudo_golden(FIXTURE_73385, TickScan::Lens(Address::repeat_byte(0x1e))).await;
    }

    #[tokio::test]
    async fn pseudo_golden_path5000_via_ticklens() {
        pseudo_golden(FIXTURE_5000, TickScan::Lens(Address::repeat_byte(0x1e))).await;
    }

    #[tokio::test]
    async fn pseudo_golden_path73385_direct_pool_scan() {
        pseudo_golden(FIXTURE_73385, TickScan::DirectPool).await;
    }

    /// `scrape_v2_state` crosses the typed read verb: the calldata is the
    /// unchanged `getReserves()` selector (the recorded transport answers that
    /// exact key and nothing else), a canonical three-word answer is the
    /// snapshot, and an over-wide reserve word is refused rather than truncated
    /// into a plausible reserve.
    #[tokio::test]
    async fn scrape_v2_state_reads_three_words_and_refuses_an_oversized_reserve() {
        let pair = Address::repeat_byte(0x22);
        let block = 21_000_000u64;
        let chain = |reserve0: U256| {
            let mut calls = serde_json::Map::new();
            calls.insert(
                recorded_call_key(
                    pair,
                    &degenbot_rpc::abi::IUniswapV2Pair::getReservesCall {}.abi_encode(),
                ),
                serde_json::Value::String(hex_str(&concat_words(&[
                    word_be_u(reserve0),
                    word_be_u(U256::from(2_500u64)),
                    word_be_u(U256::from(1_700_000_000u64)),
                ]))),
            );
            serde_json::json!({
                "chain_id": 1,
                "block_number": block,
                "timestamp": 0,
                "calls": calls,
                "code": {},
            })
        };

        let provider = provider_for(&chain(U256::from(1_500u64)));
        let state = scrape_v2_state(&provider, pair, block)
            .await
            .expect("a recorded getReserves answer scrapes");
        let refreshed = state.state_json();
        assert!(
            matches!(
                state,
                FetchedState::V2 {
                    reserve0,
                    reserve1,
                    block_number,
                } if reserve0 == U256::from(1_500u64)
                    && reserve1 == U256::from(2_500u64)
                    && block_number == 1_700_000_000
            ),
            "the three words are the reserves and the timestamp the corpus records: {refreshed:?}"
        );

        // `2^112`: one past the pair's reserve field, which the unvalidated
        // decode would report as a zero reserve.
        let over = provider_for(&chain(U256::from(1u8) << 112));
        let err = scrape_v2_state(&over, pair, block)
            .await
            .expect_err("an over-wide reserve word is refused");
        assert!(
            err.contains("getReserves"),
            "the failure names the read it could not decode: {err}"
        );
    }

    /// Drift-gate discipline: a missing batch answer must fail the scrape
    /// loudly (OfflineProvider's unrecorded-key contract), never silently
    /// under-capture.
    #[tokio::test]
    async fn missing_word_answer_fails_the_scrape() {
        let doc = load(FIXTURE_5000);
        let state_view = Address::repeat_byte(0x5f);
        let lens = Address::repeat_byte(0x1e);
        let mut recorded = recorded_chain(&doc, TickScan::Lens(lens), state_view);
        // Punch the hole where the v3_2 lens scan will look: its FIRST encoded
        // aggregate3 batch (MULTICALL3_BATCH_SIZE word sub-calls).
        let spacing0 = doc["pools"]["v3_2"]["tick_spacing"]
            .as_i64()
            .expect("spacing") as i32;
        let words: Vec<i16> = word_positions(spacing0).collect();
        let pool0 = {
            let spec =
                crate::investigation::capture::pool_spec(&doc["pools"]["v3_2"]).expect("spec");
            spec.address.expect("addr")
        };
        let lens_calls: Vec<(Address, Bytes)> = words
            .iter()
            .map(|word| {
                (
                    lens,
                    Bytes::from(
                        ITickLens::getPopulatedTicksInWordCall {
                            pool: pool0,
                            tickBitmapIndex: *word,
                        }
                        .abi_encode(),
                    ),
                )
            })
            .collect();
        let first_batch = &lens_calls[..MULTICALL3_BATCH_SIZE.min(lens_calls.len())];
        let hole_key = recorded_call_key(
            MULTICALL3_ADDRESS,
            &encode_aggregate3(first_batch).expect("encode"),
        );
        let calls = recorded["calls"].as_object_mut().expect("calls");
        calls.remove(&hole_key);
        let provider = provider_for(&recorded);
        let pool = {
            let spec =
                crate::investigation::capture::pool_spec(&doc["pools"]["v3_2"]).expect("spec");
            spec.address.expect("addr")
        };
        let spacing = doc["pools"]["v3_2"]["tick_spacing"]
            .as_i64()
            .expect("spacing") as i32;
        let result = scrape_v3_state(
            &provider,
            pool,
            spacing,
            doc["target_block"].as_u64().expect("target"),
            TickScan::Lens(Address::repeat_byte(0x1e)),
        )
        .await;
        assert!(
            result.is_err(),
            "a missing word answer must fail the scrape"
        );
    }

    // --- the batch ladder's capability split (WGRVKK-F03) ---

    /// A REFUSAL is a fact about the contract only when the contract answered:
    /// a revert at the batch address is the capability evidence, and every
    /// transport/timeout class is not.
    #[test]
    fn only_a_contract_refusal_names_a_capability_absence() {
        let reverted = batch_absence(&ProviderError::ExecutionReverted {
            code: -32_000,
            message: "execution reverted".to_owned(),
        });
        assert!(
            reverted.is_capability(),
            "a revert at the batch address is the capability evidence"
        );
        for attempt in [
            ProviderError::Timeout {
                message: "timed out".to_owned(),
            },
            ProviderError::RateLimited {
                message: "rate limit exceeded".to_owned(),
            },
            ProviderError::ConnectionFailed {
                message: "connection reset".to_owned(),
            },
            ProviderError::RetryBudgetExhausted {
                attempt: 3,
                elapsed_ms: 5_000,
                budget_ms: 5_000,
                last_error: "timed out".to_owned(),
            },
            ProviderError::InvalidResponse {
                message: "bad json".to_owned(),
            },
            ProviderError::DecodingError {
                message: "bad answer".to_owned(),
            },
            ProviderError::RpcError {
                code: -32_000,
                message: "header not found".to_owned(),
            },
        ] {
            assert!(
                !batch_absence(&attempt).is_capability(),
                "{attempt} says nothing about the batch contract"
            );
        }
    }

    /// THE ACCEPTANCE PIN: a transient cause never selects a permanent mode.
    /// Each class below fails one attempt, and none of them may advance the
    /// ladder from ANY rung — so none of them can latch `tryAggregate` or
    /// `Sequential` for the rest of the sequence.
    #[test]
    fn a_transient_attempt_failure_never_advances_the_batch_ladder() {
        let transient = [
            ProviderError::Timeout {
                message: "timed out".to_owned(),
            },
            ProviderError::ConnectionFailed {
                message: "connection reset".to_owned(),
            },
            ProviderError::RateLimited {
                message: "rate limit exceeded".to_owned(),
            },
            ProviderError::RetryBudgetExhausted {
                attempt: 2,
                elapsed_ms: 5_000,
                budget_ms: 5_000,
                last_error: "timed out".to_owned(),
            },
            ProviderError::InvalidResponse {
                message: "bad json".to_owned(),
            },
            ProviderError::RpcError {
                code: -32_000,
                message: "missing trie node".to_owned(),
            },
        ];
        for rung in [
            BatchMode::Aggregate3,
            BatchMode::TryAggregate,
            BatchMode::Sequential,
        ] {
            for refusal in &transient {
                assert_eq!(
                    advance(rung, &batch_absence(refusal)),
                    None,
                    "{rung:?} advanced on a transient failure: {refusal}"
                );
            }
        }
    }

    /// And the capability fact DOES walk the ladder, which ends by propagating.
    #[test]
    fn a_capability_absence_selects_the_next_mode() {
        let absent = BatchAbsence::UnusableContract {
            evidence: "no aggregate3 at the batch address".to_owned(),
        };
        assert_eq!(
            advance(BatchMode::Aggregate3, &absent),
            Some(BatchMode::TryAggregate)
        );
        assert_eq!(
            advance(BatchMode::TryAggregate, &absent),
            Some(BatchMode::Sequential)
        );
        assert_eq!(advance(BatchMode::Sequential, &absent), None);
    }
}
