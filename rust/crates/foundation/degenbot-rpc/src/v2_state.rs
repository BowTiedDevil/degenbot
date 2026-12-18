//! One V2/Solidly pair's state at one block: the bootstrap READ layer's pair read.
//!
//! A pool bootstrap replaces history replay with a read at the head block, so a
//! pair's whole mutable identity has to arrive in a handful of `eth_call`s
//! instead of one call per getter. Both V2 families are read here because they
//! share `getReserves()`'s three-word `(reserve0, reserve1, blockTimestampLast)`
//! answer and differ only in what else they answer. Reserve words are decoded at
//! full `U256` width; the timestamp remains `uint32`.
//!
//! - Uniswap-V2-style: `getReserves()` + `token0()`/`token1()`.
//! - Solidly/Aerodrome-style: the same reserves plus a `stable()` flag and a
//!   per-pool fee the FACTORY owns (`getFee(address,bool)` — an Aerodrome pool
//!   contract has no fee getter and reverts one).
//!
//! The family is decided by `stable()`, never by a caller-supplied tag: a V2
//! pair has no such getter and reverts it, a Solidly pool answers it. That probe
//! rides the same `aggregate3` as the reserves, tokens and factory, so a Solidly
//! pool costs two round trips (state, then the fee the flag addresses) and a
//! plain Uniswap pair costs one.
//!
//! ## Live shape provenance
//!
//! Both shapes were read from Base mainnet through the LAN node before the
//! selectors were pinned. Aerodrome V2 pool
//! `0x723AEf6543aecE026a15662Be4D3fb3424D502A9` (`allPools(0)` of factory
//! `0x420DD381b31aEf6683db6B902084cB0FFECe40Da`) answers
//! `getReserves() = (6893373267540595, 319150228, 1796975452)`,
//! `token0() = 0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b`,
//! `token1() = 0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA`, `stable() = false`,
//! `factory() = 0x420d…40Da`, and that factory answers
//! `getFee(pool, false) = 30`; the pool reverts `getFee()` and `fees()`. A
//! Uniswap V2 pair on the same chain (`allPairs(0)` of
//! `0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6`) answers its reserves and tokens
//! and reverts `stable()`.
//!
//! The selectors are pinned as keccak literals computed with `eth_utils` — an
//! encoder this crate does not share — and a test asserts the module's own
//! calldata reproduces them.

use std::num::NonZeroUsize;

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::{SolCall, SolValue};
use degenbot_core::errors::{ProviderError, ProviderResult};

use crate::abi::{ContractRead, IAerodromeFactory, IPoolIdentity};
use crate::multicall3::{multicall3_batch_with_concurrency, MulticallOutcome};

/// `keccak256("getReserves()")[0..4]` = `0x0902f1ac`.
pub const GET_RESERVES_SELECTOR: [u8; 4] = [0x09, 0x02, 0xf1, 0xac];
/// `keccak256("token0()")[0..4]` = `0x0dfe1681`.
pub const TOKEN0_SELECTOR: [u8; 4] = [0x0d, 0xfe, 0x16, 0x81];
/// `keccak256("token1()")[0..4]` = `0xd21220a7`.
pub const TOKEN1_SELECTOR: [u8; 4] = [0xd2, 0x12, 0x20, 0xa7];
/// `keccak256("stable()")[0..4]` = `0x22be3de1`: the Solidly-family flag (and
/// the probe that names the family).
pub const STABLE_SELECTOR: [u8; 4] = [0x22, 0xbe, 0x3d, 0xe1];
/// `keccak256("factory()")[0..4]` = `0xc45a0155`.
pub const FACTORY_SELECTOR: [u8; 4] = [0xc4, 0x5a, 0x01, 0x55];
/// `keccak256("getFee(address,bool)")[0..4]` = `0xcc56b2c5`: the Solidly
/// factory's per-pool fee accessor.
pub const SOLIDLY_FEE_SELECTOR: [u8; 4] = [0xcc, 0x56, 0xb2, 0xc5];

/// Which V2 family a pair belongs to, with the state only that family answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V2PairFamily {
    /// Uniswap-V2-style: reserves and tokens, no stable flag and no fee getter.
    UniswapV2,
    /// Solidly/Aerodrome-style: reserves, a `stable()` flag, and the factory's
    /// per-pool fee in the factory's own units (Aerodrome answers basis points:
    /// `30` = 0.30%, `5` = 0.05%).
    Solidly {
        /// The pool's own `stable()` answer — the flag the factory's `getFee`
        /// takes back.
        stable: bool,
        /// `getFee(pool, stable)` from the pool's factory.
        fee: U256,
    },
}

/// One pair's mutable state at one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2PoolState {
    /// The pair contract the state was read from.
    pub pool: Address,
    /// The pair's factory, as the pool names it (the fee owner for Solidly).
    pub factory: Address,
    /// The pair's first token.
    pub token0: Address,
    /// The pair's second token.
    pub token1: Address,
    /// `getReserves()`'s first reserve word.
    pub reserve0: U256,
    /// `getReserves()`'s second reserve word.
    pub reserve1: U256,
    /// `getReserves()`'s `blockTimestampLast`: the pair's own timestamp, which a
    /// bootstrap records but does not derive state from.
    pub block_timestamp_last: u32,
    /// The family the pair's answers named.
    pub family: V2PairFamily,
}

/// Read one pair's whole mutable state at `block`.
///
/// The state batch carries `getReserves()`, `token0()`, `token1()`, the
/// `stable()` family probe and `factory()` in ONE `aggregate3`; a Solidly pool
/// then costs a second `aggregate3` for `getFee(pool, stable)`, because the flag
/// the fee read takes back is only known once the first batch answers.
///
/// `block` is the snapshot height, not a hint: every sub-call names it, so the
/// pair's state is one block's state rather than a fan answered across several.
///
/// # Errors
///
/// - The transport's own [`ProviderError`] when a call cannot be answered (a
///   dropped connection, an exhausted retry budget).
/// - [`ProviderError::RpcError`] when `getReserves()`, `token0()`,
///   `token1()`, `factory()` or the Solidly fee reverts at `block`: the pair's
///   state is then not readable, and a reserve of zero would be invented state.
/// - [`ProviderError::DecodingError`] when an answer does not decode at its
///   declared width — a malformed reserve tuple or timestamp, a `stable()` word
///   outside `{0, 1}`, an address word with dirty high bytes.
pub async fn read_v2_pool_state(
    transport: &impl ContractRead,
    pool: Address,
    block: u64,
) -> ProviderResult<V2PoolState> {
    let mut states = read_v2_pool_states(transport, &[pool], block, NonZeroUsize::MIN).await?;
    states.pop().ok_or_else(|| ProviderError::DecodingError {
        message: format!("V2 state batch on {pool} returned no state"),
    })
}

/// Read many pairs at one block with two ordered, concurrency-bounded waves.
/// The first wave answers identity, reserves, and the family probe; the second
/// answers fees only for pairs whose stable flag exists.
///
/// # Errors
///
/// Returns the transport, revert, and decoding errors documented for a single
/// pair, identifying the pair or factory whose answer failed.
pub async fn read_v2_pool_states(
    transport: &impl ContractRead,
    pools: &[Address],
    block: u64,
    max_in_flight: NonZeroUsize,
) -> ProviderResult<Vec<V2PoolState>> {
    read_v2_pool_states_with_progress(
        transport,
        pools,
        block,
        max_in_flight,
        &|_progress: V2SnapshotReadProgress| {},
    )
    .await
}

/// Which phase of a V2 snapshot read is reporting progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V2SnapshotReadStage {
    /// Reserves/identity/family reads.
    States,
    /// Solidly per-pair fee reads.
    Fees,
}

impl V2SnapshotReadStage {
    /// The console-facing stage name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::States => "states",
            Self::Fees => "fees",
        }
    }
}

/// One subphase progress snapshot from a V2 state read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2SnapshotReadProgress {
    /// The phase currently reading.
    pub stage: V2SnapshotReadStage,
    /// Units completed in the phase.
    pub done: u64,
    /// Units expected in the phase.
    pub total: u64,
}

/// Read many pairs at one block with a subphase progress callback.
///
/// # Errors
///
/// As [`read_v2_pool_states`].
#[expect(
    clippy::too_many_lines,
    reason = "one ordered state read reports states and fees progress at the same awaits"
)]
#[expect(clippy::chunks_exact_to_as_chunks)]
pub async fn read_v2_pool_states_with_progress<F: Fn(V2SnapshotReadProgress)>(
    transport: &impl ContractRead,
    pools: &[Address],
    block: u64,
    max_in_flight: NonZeroUsize,
    on_progress: &F,
) -> ProviderResult<Vec<V2PoolState>> {
    let pool_count = u64::try_from(pools.len()).unwrap_or(u64::MAX);
    on_progress(V2SnapshotReadProgress {
        stage: V2SnapshotReadStage::States,
        done: 0,
        total: pool_count,
    });
    let mut calls = Vec::with_capacity(pools.len() * 5);
    for pool in pools {
        calls.extend([
            (*pool, selector_only(GET_RESERVES_SELECTOR)),
            (*pool, selector_only(TOKEN0_SELECTOR)),
            (*pool, selector_only(TOKEN1_SELECTOR)),
            (*pool, selector_only(STABLE_SELECTOR)),
            (*pool, selector_only(FACTORY_SELECTOR)),
        ]);
    }
    let outcomes =
        multicall3_batch_with_concurrency(transport, &calls, Some(block), max_in_flight).await?;
    if outcomes.len() != calls.len() {
        return Err(ProviderError::DecodingError {
            message: format!(
                "V2 state batch answered {} of {} calls",
                outcomes.len(),
                calls.len()
            ),
        });
    }
    on_progress(V2SnapshotReadProgress {
        stage: V2SnapshotReadStage::States,
        done: pool_count,
        total: pool_count,
    });

    let mut partials = Vec::with_capacity(pools.len());
    let mut fee_indexes = Vec::new();
    let mut fee_calls = Vec::new();
    for (pool, outcomes) in pools.iter().zip(outcomes.chunks_exact(5)) {
        let [reserves_outcome, token0_outcome, token1_outcome, stable_outcome, factory_outcome] =
            outcomes
        else {
            return Err(ProviderError::DecodingError {
                message: format!("V2 state batch on {pool} did not answer five calls"),
            });
        };
        let (reserve0, reserve1, block_timestamp_last) = decode_reserves(reserves_outcome, *pool)?;
        let token0 =
            decode_returns::<IPoolIdentity::token0Call>(token0_outcome, *pool, "token0()")?;
        let token1 =
            decode_returns::<IPoolIdentity::token1Call>(token1_outcome, *pool, "token1()")?;
        let factory =
            decode_returns::<IPoolIdentity::factoryCall>(factory_outcome, *pool, "factory()")?;
        let stable = match stable_outcome {
            MulticallOutcome::Reverted(_) => None,
            MulticallOutcome::Returned(data) => Some(bool::abi_decode_validate(data).map_err(
                |e| ProviderError::DecodingError {
                    message: format!("stable() on {pool} decode: {e}"),
                },
            )?),
        };
        if let Some(stable) = stable {
            let call = IAerodromeFactory::getFeeCall {
                pool: *pool,
                stable,
            };
            fee_indexes.push(partials.len());
            fee_calls.push((factory, Bytes::from(call.abi_encode())));
        }
        partials.push(PendingV2State {
            pool: *pool,
            factory,
            token0,
            token1,
            reserve0,
            reserve1,
            block_timestamp_last,
            stable,
            fee: None,
        });
    }

    if !fee_calls.is_empty() {
        let fee_count = u64::try_from(fee_calls.len()).unwrap_or(u64::MAX);
        on_progress(V2SnapshotReadProgress {
            stage: V2SnapshotReadStage::Fees,
            done: 0,
            total: fee_count,
        });
        let fee_outcomes =
            multicall3_batch_with_concurrency(transport, &fee_calls, Some(block), max_in_flight)
                .await?;
        if fee_outcomes.len() != fee_calls.len() {
            return Err(ProviderError::DecodingError {
                message: format!(
                    "Solidly fee batch answered {} of {} calls",
                    fee_outcomes.len(),
                    fee_calls.len()
                ),
            });
        }
        for (index, outcome) in fee_indexes.into_iter().zip(fee_outcomes.iter()) {
            let factory = partials[index].factory;
            partials[index].fee = Some(decode_returns::<IAerodromeFactory::getFeeCall>(
                outcome,
                factory,
                "getFee(address,bool)",
            )?);
        }
        on_progress(V2SnapshotReadProgress {
            stage: V2SnapshotReadStage::Fees,
            done: fee_count,
            total: fee_count,
        });
    }
    partials.into_iter().map(PendingV2State::finish).collect()
}

struct PendingV2State {
    pool: Address,
    factory: Address,
    token0: Address,
    token1: Address,
    reserve0: U256,
    reserve1: U256,
    block_timestamp_last: u32,
    stable: Option<bool>,
    fee: Option<U256>,
}

impl PendingV2State {
    fn finish(self) -> ProviderResult<V2PoolState> {
        let family = match self.stable {
            None => V2PairFamily::UniswapV2,
            Some(stable) => V2PairFamily::Solidly {
                stable,
                fee: self.fee.ok_or_else(|| ProviderError::DecodingError {
                    message: format!("Solidly fee batch on {} returned no fee", self.factory),
                })?,
            },
        };
        Ok(V2PoolState {
            pool: self.pool,
            factory: self.factory,
            token0: self.token0,
            token1: self.token1,
            reserve0: self.reserve0,
            reserve1: self.reserve1,
            block_timestamp_last: self.block_timestamp_last,
            family,
        })
    }
}

/// The calldata of a no-argument getter, built from its pinned selector.
fn selector_only(selector: [u8; 4]) -> Bytes {
    Bytes::from(selector.to_vec())
}

/// Decode the three-word reserves answer at full U256 width. The timestamp keeps
/// its declared uint32 bound; no reserve value is narrowed through uint112.
fn decode_reserves(
    outcome: &MulticallOutcome,
    target: Address,
) -> ProviderResult<(U256, U256, u32)> {
    match outcome {
        MulticallOutcome::Returned(data) => {
            <(U256, U256, u32)>::abi_decode_validate(data).map_err(|e| {
                ProviderError::DecodingError {
                    message: format!("getReserves() on {target} decode: {e}"),
                }
            })
        }
        MulticallOutcome::Reverted(_) => Err(ProviderError::RpcError {
            code: -1,
            message: format!("getReserves() on {target} reverted at the read block"),
        }),
    }
}

/// Decode one sub-call's payload as `C`'s declared return, or name the read that
/// did not answer.
///
/// A revert is an error here: this read has no "revert ⇒ zero" policy, and a
/// fabricated zero reserve or zero fee is indistinguishable from a drained pool.
fn decode_returns<C: SolCall>(
    outcome: &MulticallOutcome,
    target: Address,
    read: &str,
) -> ProviderResult<C::Return> {
    match outcome {
        MulticallOutcome::Returned(data) => {
            C::abi_decode_returns_validate(data).map_err(|e| ProviderError::DecodingError {
                message: format!("{read} on {target} decode: {e}"),
            })
        }
        MulticallOutcome::Reverted(_) => Err(ProviderError::RpcError {
            code: -1,
            message: format!("{read} on {target} reverted at the read block"),
        }),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::abi::selector;
    use crate::boot_read_test_support::{
        word_address, word_bool, word_u256, word_uint, ScriptedBootTransport,
    };
    use alloy::primitives::address;

    const POOL: Address = address!("723AEf6543aecE026a15662Be4D3fb3424D502A9");
    const FACTORY: Address = address!("420DD381b31aEf6683db6B902084cB0FFECe40Da");
    const TOKEN0: Address = address!("236aa50979D5f3De3Bd1Eeb40E81137F22ab794b");
    const TOKEN1: Address = address!("d9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA");
    const BLOCK: u64 = 68_955_876;

    /// The live reserves and timestamp the LAN node answered for `POOL`.
    const LIVE_RESERVE0: u128 = 6_893_373_267_540_595;
    const LIVE_RESERVE1: u128 = 319_150_228;
    const LIVE_TIMESTAMP: u32 = 1_796_975_452;

    fn get_reserves() -> Bytes {
        Bytes::copy_from_slice(&selector(b"getReserves()"))
    }
    fn token0_call() -> Bytes {
        Bytes::copy_from_slice(&selector(b"token0()"))
    }
    fn token1_call() -> Bytes {
        Bytes::copy_from_slice(&selector(b"token1()"))
    }
    fn stable_call() -> Bytes {
        Bytes::copy_from_slice(&selector(b"stable()"))
    }
    fn factory_call() -> Bytes {
        Bytes::copy_from_slice(&selector(b"factory()"))
    }

    fn reserves_answer(reserve0: u128, reserve1: u128, timestamp: u32) -> Vec<u8> {
        let mut answer = word_uint(reserve0);
        answer.extend(word_uint(reserve1));
        answer.extend(word_uint(u128::from(timestamp)));
        answer
    }

    /// The selectors are keccak literals pinned from `eth_utils`, and the
    /// module's own calldata is built from them: a typo in a literal would send
    /// a different getter than the one this read documents.
    #[test]
    fn the_pinned_selectors_are_the_keccak_literals() {
        assert_eq!(GET_RESERVES_SELECTOR, selector(b"getReserves()"));
        assert_eq!(TOKEN0_SELECTOR, selector(b"token0()"));
        assert_eq!(TOKEN1_SELECTOR, selector(b"token1()"));
        assert_eq!(STABLE_SELECTOR, selector(b"stable()"));
        assert_eq!(FACTORY_SELECTOR, selector(b"factory()"));

        // The Solidly fee accessor lives on the factory and takes the flag, so
        // its pin is the encoded call's leading selector.
        let call = IAerodromeFactory::getFeeCall {
            pool: POOL,
            stable: false,
        };
        let encoded = call.abi_encode();
        assert_eq!(&encoded[..4], &SOLIDLY_FEE_SELECTOR);
        assert_eq!(SOLIDLY_FEE_SELECTOR, selector(b"getFee(address,bool)"));

        // Every no-argument read this module issues is its selector and nothing
        // else.
        assert_eq!(selector_only(GET_RESERVES_SELECTOR), get_reserves());
        assert_eq!(selector_only(TOKEN0_SELECTOR), token0_call());
        assert_eq!(selector_only(TOKEN1_SELECTOR), token1_call());
        assert_eq!(selector_only(STABLE_SELECTOR), stable_call());
        assert_eq!(selector_only(FACTORY_SELECTOR), factory_call());
    }

    /// A Uniswap-V2 pair: one `aggregate3` answers the whole state, and the
    /// reverted `stable()` probe names the family instead of failing the read.
    #[tokio::test]
    async fn a_uniswap_v2_pair_reads_in_one_batch_and_names_its_family() {
        let transport = ScriptedBootTransport::new()
            .answer(POOL, get_reserves(), reserves_answer(1_000, 2_000, 42))
            .answer(POOL, token0_call(), word_address(TOKEN0))
            .answer(POOL, token1_call(), word_address(TOKEN1))
            .answer(POOL, factory_call(), word_address(FACTORY))
            .revert(POOL, stable_call());

        let state = read_v2_pool_state(&transport, POOL, BLOCK).await.unwrap();

        assert_eq!(
            state,
            V2PoolState {
                pool: POOL,
                factory: FACTORY,
                token0: TOKEN0,
                token1: TOKEN1,
                reserve0: U256::from(1_000u64),
                reserve1: U256::from(2_000u64),
                block_timestamp_last: 42,
                family: V2PairFamily::UniswapV2,
            }
        );
        assert_eq!(
            transport.batch_calls(),
            1,
            "a pair without a stable flag costs one aggregate3 and no fee read"
        );
        assert_eq!(
            transport.calls_to(FACTORY),
            0,
            "no family-specific follow-up is addressed to the factory"
        );
    }

    /// A Solidly/Aerodrome pool at the live-probed addresses: the stable flag
    /// rides the state batch, then the factory answers the fee the flag
    /// addresses — two round trips, and the second one names the factory.
    #[tokio::test]
    async fn a_solidly_pair_reads_its_stable_flag_and_the_factory_fee() {
        let fee_call = IAerodromeFactory::getFeeCall {
            pool: POOL,
            stable: false,
        };
        let transport = ScriptedBootTransport::new()
            .answer(
                POOL,
                get_reserves(),
                reserves_answer(LIVE_RESERVE0, LIVE_RESERVE1, LIVE_TIMESTAMP),
            )
            .answer(POOL, token0_call(), word_address(TOKEN0))
            .answer(POOL, token1_call(), word_address(TOKEN1))
            .answer(POOL, stable_call(), word_bool(false))
            .answer(POOL, factory_call(), word_address(FACTORY))
            .answer(
                FACTORY,
                Bytes::from(fee_call.abi_encode()),
                word_u256(U256::from(30u8)),
            );

        let state = read_v2_pool_state(&transport, POOL, BLOCK).await.unwrap();

        assert_eq!(
            state.reserve0,
            U256::from(LIVE_RESERVE0),
            "the live volatile pool's reserve0"
        );
        assert_eq!(state.reserve1, U256::from(LIVE_RESERVE1));
        assert_eq!(state.block_timestamp_last, LIVE_TIMESTAMP);
        assert_eq!(state.token0, TOKEN0);
        assert_eq!(state.token1, TOKEN1);
        assert_eq!(state.factory, FACTORY);
        assert_eq!(
            state.family,
            V2PairFamily::Solidly {
                stable: false,
                fee: U256::from(30u8),
            },
            "Aerodrome's volatile fee is 30 basis points"
        );
        assert_eq!(
            transport.batch_calls(),
            2,
            "the state batch plus the fee batch the flag addresses"
        );
        assert_eq!(
            transport.calls_to(FACTORY),
            0,
            "the fee sub-call rides the batch envelope, not a sequential call"
        );
        // The fee answer is scripted on (factory, getFee(pool, false)): had the
        // read addressed the pool, named another factory, or passed the wrong
        // stable flag, the sub-call would be unscripted and the read would fail
        // instead of answering 30.
    }

    #[tokio::test]
    async fn multiple_pools_share_state_and_fee_batches_in_input_order() {
        let other = Address::repeat_byte(0x99);
        let fee_call = IAerodromeFactory::getFeeCall {
            pool: other,
            stable: true,
        };
        let transport = ScriptedBootTransport::new()
            .answer(POOL, get_reserves(), reserves_answer(1_000, 2_000, 42))
            .answer(POOL, token0_call(), word_address(TOKEN0))
            .answer(POOL, token1_call(), word_address(TOKEN1))
            .answer(POOL, factory_call(), word_address(FACTORY))
            .revert(POOL, stable_call())
            .answer(other, get_reserves(), reserves_answer(3_000, 4_000, 43))
            .answer(other, token0_call(), word_address(TOKEN1))
            .answer(other, token1_call(), word_address(TOKEN0))
            .answer(other, factory_call(), word_address(FACTORY))
            .answer(other, stable_call(), word_bool(true))
            .answer(
                FACTORY,
                Bytes::from(fee_call.abi_encode()),
                word_u256(U256::from(40u8)),
            );

        let states = read_v2_pool_states(
            &transport,
            &[POOL, other],
            BLOCK,
            std::num::NonZeroUsize::MIN,
        )
        .await
        .unwrap();

        assert_eq!(states.len(), 2);
        assert_eq!(states[0].pool, POOL);
        assert_eq!(states[0].family, V2PairFamily::UniswapV2);
        assert_eq!(states[1].pool, other);
        assert_eq!(states[1].reserve0, U256::from(3_000u16));
        assert_eq!(states[1].reserve1, U256::from(4_000u16));
        assert_eq!(
            states[1].family,
            V2PairFamily::Solidly {
                stable: true,
                fee: U256::from(40u8)
            }
        );
        assert_eq!(
            transport.batch_calls(),
            2,
            "ten state getters share one batch and the Solidly fee shares another"
        );
    }

    /// A reverted `getReserves()` refuses the read: returning zero reserves
    /// would be invented state, and a drained pool reads the same as a dead one.
    #[tokio::test]
    async fn a_reverted_reserves_read_is_an_error_never_zero_reserves() {
        let transport = ScriptedBootTransport::new()
            .revert(POOL, get_reserves())
            .answer(POOL, token0_call(), word_address(TOKEN0))
            .answer(POOL, token1_call(), word_address(TOKEN1))
            .answer(POOL, factory_call(), word_address(FACTORY))
            .revert(POOL, stable_call());

        let error = read_v2_pool_state(&transport, POOL, BLOCK)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                ProviderError::RpcError { message, .. } if message.contains("getReserves()")
            ),
            "the refusal names the read that did not answer, got {error:?}"
        );
    }

    /// A `stable()` answer that is not a canonical `bool` is a decode failure,
    /// never an absent flag: reading it as "no stable flag" would silently
    /// classify a Solidly pool as a Uniswap pair and skip its fee.
    #[tokio::test]
    async fn a_malformed_stable_answer_is_a_refusal_not_a_missing_flag() {
        let transport = ScriptedBootTransport::new()
            .answer(POOL, get_reserves(), reserves_answer(1_000, 2_000, 42))
            .answer(POOL, token0_call(), word_address(TOKEN0))
            .answer(POOL, token1_call(), word_address(TOKEN1))
            .answer(POOL, factory_call(), word_address(FACTORY))
            .answer(POOL, stable_call(), word_uint(2));

        let error = read_v2_pool_state(&transport, POOL, BLOCK)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ProviderError::DecodingError { message } if message.contains("stable()")),
            "got {error:?}"
        );
    }

    /// Base has a factory-enumerated pair whose reserve1 exceeds uint112 and U128.
    /// The three-word answer is still ABI-shaped, and `V2PoolState` stores U256, so
    /// the live value must survive without truncation.
    #[tokio::test]
    async fn an_over_wide_reserve_word_is_preserved() {
        let live_reserve =
            <U256 as std::str::FromStr>::from_str("922225000000032467032595911500925341283")
                .unwrap();
        let mut answer = word_uint(11);
        answer.extend(word_u256(live_reserve));
        answer.extend(word_uint(1_730_200_335));
        let transport = ScriptedBootTransport::new()
            .answer(POOL, get_reserves(), answer)
            .answer(POOL, token0_call(), word_address(TOKEN0))
            .answer(POOL, token1_call(), word_address(TOKEN1))
            .answer(POOL, factory_call(), word_address(FACTORY))
            .revert(POOL, stable_call());

        let state = read_v2_pool_state(&transport, POOL, BLOCK).await.unwrap();
        assert_eq!(state.reserve0, U256::from(11));
        assert_eq!(state.reserve1, live_reserve);
        assert_eq!(state.block_timestamp_last, 1_730_200_335);
    }

    /// A reverted fee read refuses the Solidly state: a fabricated zero fee
    /// would price every swap in that pool at zero.
    #[tokio::test]
    async fn a_reverted_solidly_fee_is_an_error() {
        let fee_call = IAerodromeFactory::getFeeCall {
            pool: POOL,
            stable: false,
        };
        let transport = ScriptedBootTransport::new()
            .answer(POOL, get_reserves(), reserves_answer(1_000, 2_000, 42))
            .answer(POOL, token0_call(), word_address(TOKEN0))
            .answer(POOL, token1_call(), word_address(TOKEN1))
            .answer(POOL, stable_call(), word_bool(false))
            .answer(POOL, factory_call(), word_address(FACTORY))
            .revert(FACTORY, Bytes::from(fee_call.abi_encode()));

        let error = read_v2_pool_state(&transport, POOL, BLOCK)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                ProviderError::RpcError { message, .. }
                    if message.contains("getFee(address,bool)")
            ),
            "got {error:?}"
        );
    }
}
