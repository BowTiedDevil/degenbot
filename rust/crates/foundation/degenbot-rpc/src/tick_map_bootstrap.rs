//! The bootstrap read for a V3-family pool's whole tick map: every initialized
//! tick at one pinned block, with the bitmap word that names it.
//!
//! [`crate::tick_bootstrap`] answers ONE word at a time — the shape a live walker
//! needs when it discovers a region mid-solve. A pool bootstrap needs the same
//! facts for the whole tick domain at one block, and a round trip per word is
//! the difference between a snapshot and a sweep. So both phases batch through
//! [`multicall3_batch`], which chunks at
//! [`MULTICALL3_BATCH_SIZE`](crate::multicall3::MULTICALL3_BATCH_SIZE):
//!
//! 1. `tickBitmap(int16)` for every word from [`LOWEST_BITMAP_WORD`] to
//!    [`HIGHEST_BITMAP_WORD`] — 6932 words, 7 `aggregate3` round trips,
//!    independent of how many ticks the pool holds;
//! 2. `ticks(int24)` for every set bit those words name —
//!    `ceil(set_bits / 1024)` round trips.
//!
//! An empty pool therefore costs 7 round trips and reads no tick at all.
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
//! Only nonzero words appear in `bitmaps`: every word in
//! [`LOWEST_BITMAP_WORD`]`..=`[`HIGHEST_BITMAP_WORD`] that is absent from that
//! map was read at `block` and answered zero.

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_math::concentrated_liquidity::tick_math::{MAX_TICK, MIN_TICK};
use degenbot_pools::TickInfo;
use hashbrown::HashMap;

use crate::abi::{ContractRead, IUniswapV3Pool, TickLiquidity};
use crate::liquidity_verifier::LiquidityMap;
use crate::multicall3::{multicall3_batch, MulticallOutcome};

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
/// The map is COMPLETE for the tick domain, not sparse: every bitmap word in
/// [`LOWEST_BITMAP_WORD`]`..=`[`HIGHEST_BITMAP_WORD`] is read, and every set bit
/// in them is resolved to its `(liquidityGross, liquidityNet)` row. `block` is
/// the snapshot height, named by every sub-call, so the map is one block's map.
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
    if !(1..=32_767).contains(&tick_spacing) {
        return Err(ProviderError::InvalidParams {
            message: format!(
                "tick spacing {tick_spacing} is outside [1, 32767]: bitmap bits would not name distinct ticks"
            ),
        });
    }

    let words: Vec<i16> = (LOWEST_BITMAP_WORD..=HIGHEST_BITMAP_WORD).collect();
    let word_calls: Vec<(Address, Bytes)> = words
        .iter()
        .map(|&word| (pool, tick_bitmap_calldata(word)))
        .collect();
    let word_outcomes = multicall3_batch(transport, &word_calls, Some(block)).await?;
    if word_outcomes.len() != word_calls.len() {
        return Err(ProviderError::DecodingError {
            message: format!(
                "tickBitmap batch on {pool} answered {} of {} words",
                word_outcomes.len(),
                word_calls.len()
            ),
        });
    }

    let mut bitmaps: HashMap<i32, U256> = HashMap::new();
    let mut tick_keys: Vec<i32> = Vec::new();
    for (word, outcome) in words.iter().zip(&word_outcomes) {
        let bitmap = decode_bitmap_word(outcome, pool, *word)?;
        if bitmap.is_zero() {
            continue;
        }
        let word_key = i32::from(*word);
        bitmaps.insert(word_key, bitmap);
        tick_keys.extend(initialized_ticks(word_key, bitmap, tick_spacing)?);
    }

    let mut ticks: HashMap<i32, TickInfo> = HashMap::with_capacity(tick_keys.len());
    if !tick_keys.is_empty() {
        let tick_calls: Vec<(Address, Bytes)> = tick_keys
            .iter()
            .map(|&tick| Ok((pool, tick_calldata(tick)?)))
            .collect::<ProviderResult<Vec<_>>>()?;
        let tick_outcomes = multicall3_batch(transport, &tick_calls, Some(block)).await?;
        if tick_outcomes.len() != tick_calls.len() {
            return Err(ProviderError::DecodingError {
                message: format!(
                    "ticks(int24) batch on {pool} answered {} of {} ticks",
                    tick_outcomes.len(),
                    tick_calls.len()
                ),
            });
        }
        for (tick, outcome) in tick_keys.iter().zip(&tick_outcomes) {
            let liquidity = decode_tick_liquidity(outcome, pool, *tick)?;
            ticks.insert(
                *tick,
                TickInfo {
                    liquidity_gross: liquidity.gross,
                    liquidity_net: liquidity.net,
                    block,
                },
            );
        }
    }

    Ok(LiquidityMap::tracked_with_spacing(
        ticks,
        bitmaps,
        tick_spacing,
    ))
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
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::abi::selector;
    use crate::boot_read_test_support::{word_int, word_u256, word_uint, ScriptedBootTransport};
    use crate::multicall3::MULTICALL3_BATCH_SIZE;
    use alloy::primitives::{address, U128};
    use degenbot_pools::PoolTickCoverage;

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

    fn tick_call(tick: i32) -> Bytes {
        Bytes::from(
            IUniswapV3Pool::ticksCall {
                tick: tick.try_into().unwrap(),
            }
            .abi_encode(),
        )
    }

    /// Script every bitmap word: `bitmaps` names the nonzero ones, every other
    /// word answers a decoded zero.
    fn scripted_words(bitmaps: &[(i16, U256)]) -> ScriptedBootTransport {
        let mut transport = ScriptedBootTransport::new();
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
    async fn an_empty_pool_reads_seven_word_batches_and_no_ticks() {
        let transport = scripted_words(&[]);

        let map = fetch_tick_map(&transport, POOL, 1, BLOCK).await.unwrap();

        assert_eq!(transport.batch_calls(), 7);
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

    /// The batch counts are the same for every tick spacing, because a bitmap
    /// word is a tick-domain region and not a spacing region — only the ticks a
    /// set bit names move.
    #[tokio::test]
    async fn batch_counts_are_independent_of_tick_spacing() {
        // Two set bits in word 0: bits 1 and 2.
        let bitmap = U256::from(0b110u8);
        for tick_spacing in [1, 10, 200] {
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
                .unwrap();

            assert_eq!(
                transport.batch_calls(),
                8,
                "seven word batches plus one tick batch for spacing {tick_spacing}"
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

        let map = fetch_tick_map(&transport, POOL, 10, BLOCK).await.unwrap();

        assert_eq!(
            transport.batch_calls(),
            7 + 2,
            "seven word batches plus ceil(1280 / 1024) = two tick batches"
        );
        assert_eq!(map.ticks.len(), expected.len());
        for tick in &expected {
            let row = map.ticks.get(tick).unwrap();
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

        let map = fetch_tick_map(&transport, POOL, 1, BLOCK).await.unwrap();

        assert_eq!(map.bitmaps.len(), 1, "only the nonzero word is recorded");
        assert_eq!(map.bitmaps.get(&0), Some(&(U256::from(1u8) << 1)));
        assert_eq!(map.ticks.len(), 1);
        assert_eq!(map.ticks[&1].liquidity_gross, U128::from(42u64));
        assert_eq!(map.ticks[&1].liquidity_net, -7);
        assert_eq!(
            transport.batch_calls(),
            8,
            "the empty words cost no tick read at all"
        );
    }

    /// A malformed word is a refusal: 31 bytes is a decode failure, never a
    /// zero bitmap. Reading it as empty would hand every walker a hole the pool
    /// may hold liquidity in.
    #[tokio::test]
    async fn a_malformed_word_answer_is_a_refusal_never_an_empty_map() {
        let mut transport = ScriptedBootTransport::new();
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
