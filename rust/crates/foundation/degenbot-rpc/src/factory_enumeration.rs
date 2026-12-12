//! Factory pool enumeration: the storage-only discovery path.
//!
//! A factory that keeps an append-only array of its pools answers
//! `allPairsLength()` + `allPairs(i)` (Uniswap V2 and forks) or
//! `allPoolsLength()` + `allPools(i)` (Solidly-style, e.g. Aerodrome), so the
//! pool set is a READ, not a log sweep. That matters on an endpoint that
//! refuses `eth_getLogs` or serves no history: the array read is batched through
//! [`multicall3_batch`], which already chunks at
//! [`MULTICALL3_BATCH_SIZE`](crate::multicall3::MULTICALL3_BATCH_SIZE).
//!
//! Not every factory enumerates: the canonical Uniswap V3 factory and its forks
//! revert both selectors (they expose only `getPool(token0, token1, fee)`, which
//! answers per known pair). A caller therefore probes the enumerator and falls
//! back to log discovery for the families that have none.
//!
//! The count is read first and every index in it is then read: an entry that
//! reverts or decodes short is an ERROR, never a skipped pool. A factory whose
//! array shrinks under a reorg must not silently yield a shorter set than the
//! count it just reported.
//!
//! ## Progressive enumeration
//!
//! A factory array is unbounded: the Uniswap V2 factory on Base holds 3.09 million
//! pairs, which is 3,018 batch legs before the first answer is usable. Reading
//! them behind one `await` leaves the longest phase of a bootstrap silent and
//! uninterruptible, so [`enumerate_factory_pools_with`] streams the array one
//! [`MULTICALL3_BATCH_SIZE`](crate::multicall3::MULTICALL3_BATCH_SIZE) leg at a
//! time between two cooperative seams: a cancel flag read before each leg, and a
//! progress callback invoked at each leg boundary. [`enumerate_factory_pools`] is
//! that same loop with no controls supplied.
//!
//! A cancelled run answers [`EnumerationOutcome::Cancelled`] with the boundary it
//! reached — a partial set is never returned as the whole set, because the caller
//! must not advance a chain-completeness marker over an unread tail.

use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{stream, StreamExt};

use alloy::primitives::{Address, Bytes, U256};
use degenbot_core::errors::{ProviderError, ProviderResult};

use crate::abi::ContractRead;
use crate::multicall3::{multicall3_batch, MulticallOutcome, MULTICALL3_BATCH_SIZE};

/// Which append-only pool array a factory exposes.
///
/// The two shapes differ only in their accessor names; both return one address
/// per index, so one caller reads either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactoryEnumerator {
    /// `allPairsLength()` + `allPairs(uint256)`: the Uniswap V2 family.
    AllPairs,
    /// `allPoolsLength()` + `allPools(uint256)`: the Solidly family (Aerodrome).
    AllPools,
}

impl FactoryEnumerator {
    /// The accessor family's name, for a caller's diagnostics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AllPairs => "allPairs",
            Self::AllPools => "allPools",
        }
    }

    /// `keccak256("allPairsLength()")[0..4]` / `keccak256("allPoolsLength()")[0..4]`,
    /// each confirmed against `eth_utils.keccak`.
    #[must_use]
    pub const fn count_selector(self) -> [u8; 4] {
        match self {
            Self::AllPairs => [0x57, 0x4f, 0x2b, 0xa3],
            Self::AllPools => [0xef, 0xde, 0x4e, 0x64],
        }
    }

    /// `keccak256("allPairs(uint256)")[0..4]` / `keccak256("allPools(uint256)")[0..4]`,
    /// each confirmed against `eth_utils.keccak`.
    #[must_use]
    pub const fn item_selector(self) -> [u8; 4] {
        match self {
            Self::AllPairs => [0x1e, 0x3d, 0xd1, 0x8b],
            Self::AllPools => [0x41, 0xd1, 0xde, 0x97],
        }
    }
}

/// The calldata that reads the pool at `index` from `kind`'s array.
#[must_use]
pub fn item_calldata(kind: FactoryEnumerator, index: u64) -> Bytes {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&kind.item_selector());
    data.extend_from_slice(&U256::from(index).to_be_bytes::<32>());
    Bytes::from(data)
}

/// The calls that read every pool in `range` from `factory`'s array.
#[must_use]
pub fn enumeration_calls(
    factory: Address,
    kind: FactoryEnumerator,
    range: Range<u64>,
) -> Vec<(Address, Bytes)> {
    range
        .map(|index| (factory, item_calldata(kind, index)))
        .collect()
}

/// Decode one `allPairs(i)` / `allPools(i)` return word into an address.
///
/// A canonical word holding the zero address answers `Ok(None)`: a zero entry is
/// an absent pool, not a pool at the zero address.
///
/// # Errors
///
/// [`ProviderError::DecodingError`] when the answer is not exactly one 32-byte
/// word, or when its high twelve bytes are not zero. Both are malformed RPC
/// evidence, and masking them into an address would turn one failure into a
/// believable, DIFFERENT pool address — the same class as a short decode, which
/// this module already fails.
pub fn decode_pool_address(word: &Bytes) -> ProviderResult<Option<Address>> {
    let bytes = word.as_ref();
    if bytes.len() != 32 {
        return Err(ProviderError::DecodingError {
            message: format!("factory entry word is {} bytes, expected 32", bytes.len()),
        });
    }
    let (padded, address_bytes) = bytes.split_at(12);
    if padded.iter().any(|byte| *byte != 0) {
        return Err(ProviderError::DecodingError {
            message: format!(
                "factory entry word has nonzero high bytes 0x{}: not a canonical address word",
                alloy::hex::encode(bytes)
            ),
        });
    }
    let pool = Address::from_slice(address_bytes);
    Ok((!pool.is_zero()).then_some(pool))
}

/// Decode a `*Length()` return word into a count.
///
/// # Errors
///
/// [`ProviderError::DecodingError`] when the word is not exactly 32 bytes or
/// carries a value above `u64`.
pub fn decode_pool_count(word: &Bytes) -> ProviderResult<u64> {
    let bytes = word.as_ref();
    if bytes.len() != 32 {
        return Err(ProviderError::DecodingError {
            message: format!("factory count word is {} bytes, expected 32", bytes.len()),
        });
    }
    u64::try_from(U256::from_be_slice(bytes)).map_err(|_| ProviderError::DecodingError {
        message: "factory count exceeds u64".to_string(),
    })
}

/// Read how many pools `factory` has appended, or fail when it does not
/// enumerate at all (the accessor reverts).
///
/// # Errors
///
/// The transport's own [`ProviderError`] when the read fails, including the
/// revert that marks a factory with no enumerator.
pub async fn factory_pool_count(
    transport: &impl ContractRead,
    factory: Address,
    kind: FactoryEnumerator,
    block_number: Option<u64>,
) -> ProviderResult<u64> {
    let data = Bytes::from(kind.count_selector().to_vec());
    let word = transport.call(factory, data, block_number).await?;
    decode_pool_count(&word)
}

/// How far one enumeration leg reached: the entries read so far and the count
/// the factory reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumerationProgress {
    /// Entries whose entry word has been read and decoded.
    pub read: u64,
    /// The count `allPairsLength()` / `allPoolsLength()` answered at the start.
    pub total: u64,
}

/// How one enumeration run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnumerationOutcome {
    /// Every entry of the reported count was read, in index order.
    Complete(Vec<Address>),
    /// The cancel flag was raised at a leg boundary, after `read` of `total`
    /// entries. The caller keeps the boundary: a partial set is never dressed
    /// up as the whole set, so no completeness marker can claim the unread tail.
    Cancelled {
        /// Entries read before the cancellation was observed.
        read: u64,
        /// The count the factory reported.
        total: u64,
    },
}

/// Read every pool `factory` has appended, streaming the array one
/// [`MULTICALL3_BATCH_SIZE`] leg at a time.
///
/// `cancel` is read before each leg, so a signal costs at most one in-flight
/// leg; `on_progress` runs at every leg boundary with that boundary and the
/// reported count. Both seams sit at deterministic points — a leg is one
/// `aggregate3` envelope — so a cancelled run's boundary is reproducible.
///
/// # Errors
///
/// The transport's own [`ProviderError`] when a read fails, and
/// [`ProviderError::DecodingError`] / [`ProviderError::RpcError`] when an entry
/// inside the reported count reverts, decodes short, or is not a canonical word
/// — a truncated or malformed set is never returned as the whole set.
pub async fn enumerate_factory_pools_with(
    transport: &impl ContractRead,
    factory: Address,
    kind: FactoryEnumerator,
    block_number: Option<u64>,
    cancel: &AtomicBool,
    on_progress: &impl Fn(EnumerationProgress),
) -> ProviderResult<EnumerationOutcome> {
    enumerate_factory_pools_with_concurrency(
        transport,
        factory,
        kind,
        block_number,
        NonZeroUsize::MIN,
        cancel,
        on_progress,
    )
    .await
}

/// Enumerate ordered factory legs with a bounded number of requests in flight.
/// Progress and decoded addresses retain index order; cancellation stops new
/// work at the next completed leg boundary.
///
/// # Errors
///
/// Returns the same transport and entry-decoding errors as the serial entry.
pub async fn enumerate_factory_pools_with_concurrency(
    transport: &impl ContractRead,
    factory: Address,
    kind: FactoryEnumerator,
    block_number: Option<u64>,
    max_in_flight: NonZeroUsize,
    cancel: &AtomicBool,
    on_progress: &impl Fn(EnumerationProgress),
) -> ProviderResult<EnumerationOutcome> {
    let total = factory_pool_count(transport, factory, kind, block_number).await?;
    // One leg is one batch. Reserved as one leg rather than as `total`: the count
    // is untrusted input, so a bogus billions-entry count must not become a
    // billions-entry allocation before the first leg answers.
    let mut pools = Vec::with_capacity(MULTICALL3_BATCH_SIZE);
    let leg_width = u64::try_from(MULTICALL3_BATCH_SIZE).unwrap_or(u64::MAX);
    let legs = (0..total).step_by(MULTICALL3_BATCH_SIZE).map(|start| {
        let end = start.saturating_add(leg_width).min(total);
        async move {
            let calls = enumeration_calls(factory, kind, start..end);
            let outcomes = multicall3_batch(transport, &calls, block_number).await?;
            Ok::<_, ProviderError>((start, end, calls.len(), outcomes))
        }
    });
    let mut pending = stream::iter(legs).buffered(max_in_flight.get());
    let mut read = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(EnumerationOutcome::Cancelled { read, total });
        }
        let Some(leg) = pending.next().await else {
            break;
        };
        let (start, end, expected, outcomes) = leg?;
        if outcomes.len() != expected {
            return Err(ProviderError::DecodingError {
                message: format!(
                    "{} on {factory}: leg {start}..{end} answered {} of {} entries",
                    kind.name(),
                    outcomes.len(),
                    expected
                ),
            });
        }
        pools.extend(decode_entries(&outcomes, kind, factory, start..end, total)?);
        read = end;
        on_progress(EnumerationProgress { read, total });
        if read >= total {
            break;
        }
    }
    Ok(EnumerationOutcome::Complete(pools))
}

/// Read every pool `factory` has appended, in index order —
/// [`enumerate_factory_pools_with`] with no cooperative controls supplied.
///
/// # Errors
///
/// The transport's own [`ProviderError`] when a read fails, and
/// [`ProviderError::DecodingError`] / [`ProviderError::RpcError`] when an entry
/// inside the reported count reverts or decodes short — a truncated set is
/// never returned as the whole set.
pub async fn enumerate_factory_pools(
    transport: &impl ContractRead,
    factory: Address,
    kind: FactoryEnumerator,
    block_number: Option<u64>,
) -> ProviderResult<Vec<Address>> {
    // This entry offers no controls, so it cannot observe a cancellation. A
    // `Cancelled` verdict here would mean the flag moved without a handle to it,
    // which is a refusal — never a partial set dressed as the whole set.
    let cancel = AtomicBool::new(false);
    let finished = enumerate_factory_pools_with(
        transport,
        factory,
        kind,
        block_number,
        &cancel,
        &|_progress: EnumerationProgress| {},
    )
    .await?;
    match finished {
        EnumerationOutcome::Complete(pools) => Ok(pools),
        EnumerationOutcome::Cancelled { read, total } => Err(ProviderError::Other {
            message: format!(
                "{} on {factory}: enumeration stopped at {read} of {total} entries with no cancel flag supplied",
                kind.name()
            ),
        }),
    }
}

/// Decode one leg's outcomes into pools, naming the entry that refused.
fn decode_entries(
    outcomes: &[MulticallOutcome],
    kind: FactoryEnumerator,
    factory: Address,
    range: Range<u64>,
    count: u64,
) -> ProviderResult<Vec<Address>> {
    let mut pools = Vec::with_capacity(outcomes.len());
    for (index, outcome) in range.zip(outcomes) {
        let MulticallOutcome::Returned(word) = outcome else {
            return Err(ProviderError::RpcError {
                code: -1,
                message: format!(
                    "{} on {factory}: entry {index} reverted while the factory reported {count} entries",
                    kind.name()
                ),
            });
        };
        match decode_pool_address(word)? {
            Some(pool) => pools.push(pool),
            None => {
                return Err(ProviderError::DecodingError {
                    message: format!(
                        "{} on {factory}: entry {index} is the zero address, not a pool",
                        kind.name()
                    ),
                });
            }
        }
    }
    Ok(pools)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use std::cell::RefCell;

    use alloy::primitives::address;

    use super::*;
    use crate::boot_read_test_support::{word_address, word_u256, ScriptedBootTransport};

    const FACTORY: Address = address!("420DD381b31aEf6683db6B902084cB0FFECe40Da");

    /// The selectors are keccak-derived literals, pinned here so a typo in the
    /// constant is a test failure rather than an empty enumeration. Reference
    /// values come from `eth_utils.keccak`, not from this module.
    #[test]
    fn the_selectors_are_the_keccak_literals() {
        assert_eq!(
            FactoryEnumerator::AllPairs.count_selector(),
            [0x57, 0x4f, 0x2b, 0xa3]
        );
        assert_eq!(
            FactoryEnumerator::AllPairs.item_selector(),
            [0x1e, 0x3d, 0xd1, 0x8b]
        );
        assert_eq!(
            FactoryEnumerator::AllPools.count_selector(),
            [0xef, 0xde, 0x4e, 0x64]
        );
        assert_eq!(
            FactoryEnumerator::AllPools.item_selector(),
            [0x41, 0xd1, 0xde, 0x97]
        );
    }

    /// One entry read is the selector plus the index as a left-padded 32-byte
    /// word: index 1 must land in the word's LAST byte, which is what a
    /// little-endian or unpadded encoder gets wrong.
    #[test]
    fn item_calldata_is_a_selector_plus_a_left_padded_index() {
        let zero = item_calldata(FactoryEnumerator::AllPools, 0);
        assert_eq!(zero.len(), 36);
        assert_eq!(&zero[..4], &[0x41, 0xd1, 0xde, 0x97]);
        assert!(zero[4..].iter().all(|byte| *byte == 0));

        let one = item_calldata(FactoryEnumerator::AllPools, 1);
        assert_eq!(&one[..4], &[0x41, 0xd1, 0xde, 0x97]);
        assert_eq!(one[35], 1, "the index occupies the word's last byte");
        assert!(one[4..35].iter().all(|byte| *byte == 0));
    }

    /// The enumeration walks exactly the requested indices, in order, each
    /// addressed to the factory.
    #[test]
    fn enumeration_calls_cover_the_range_in_order() {
        let calls = enumeration_calls(FACTORY, FactoryEnumerator::AllPairs, 2..5);
        assert_eq!(calls.len(), 3);
        for (offset, (target, data)) in calls.iter().enumerate() {
            assert_eq!(*target, FACTORY);
            assert_eq!(&data[..4], &[0x1e, 0x3d, 0xd1, 0x8b]);
            assert_eq!(data[35], u8::try_from(2 + offset).unwrap());
        }
        assert_eq!(
            enumeration_calls(FACTORY, FactoryEnumerator::AllPairs, 0..0),
            Vec::<(alloy::primitives::Address, alloy::primitives::Bytes)>::new(),
            "an empty index range plans no calls"
        );
    }

    /// An entry word decodes to its low 20 bytes, and the zero address is an
    /// absent entry; a word of any other length is malformed evidence.
    #[test]
    fn a_pool_word_decodes_or_is_refused() {
        let mut word = [0_u8; 32];
        word[12..].copy_from_slice(FACTORY.as_slice());
        assert_eq!(
            decode_pool_address(&Bytes::from(word.to_vec())).unwrap(),
            Some(FACTORY)
        );

        assert_eq!(
            decode_pool_address(&Bytes::from(vec![0_u8; 32])).unwrap(),
            None,
            "the zero address is an absent pool"
        );
        assert!(decode_pool_address(&Bytes::from(vec![0_u8; 31])).is_err());
        assert!(decode_pool_address(&Bytes::from(vec![0_u8; 33])).is_err());
    }

    /// A word whose high twelve bytes are dirty is not an address with its
    /// padding ignored: truncating it would manufacture a different pool.
    #[test]
    fn a_dirty_high_byte_word_is_malformed_evidence() {
        let mut word = [0_u8; 32];
        word[12..].copy_from_slice(FACTORY.as_slice());
        word[11] = 1;
        let error = decode_pool_address(&Bytes::from(word.to_vec())).unwrap_err();
        assert!(
            matches!(&error, ProviderError::DecodingError { message } if message.contains("nonzero high bytes")),
            "got {error:?}"
        );
    }

    /// The count word is a 32-byte unsigned integer; the live values this repo
    /// measured are pinned as worked examples (Aerodrome V2 = 30,085 pools).
    #[test]
    fn a_count_word_decodes() {
        let word = Bytes::from(U256::from(30_085_u64).to_be_bytes::<32>().to_vec());
        assert_eq!(decode_pool_count(&word).unwrap(), 30_085);
        assert!(decode_pool_count(&Bytes::from(vec![0_u8; 31])).is_err());
        assert!(decode_pool_count(&Bytes::from(vec![0xff_u8; 32])).is_err());
    }

    const BLOCK: u64 = 21_000_000;

    /// Script a factory that reports `count` and answers index `i` with
    /// `pools[i]`, so one transport drives a whole enumeration.
    fn scripted_factory(
        kind: FactoryEnumerator,
        count: u64,
        listed: &[Address],
    ) -> ScriptedBootTransport {
        let mut transport = ScriptedBootTransport::new().answer(
            FACTORY,
            Bytes::from(kind.count_selector().to_vec()),
            word_u256(U256::from(count)),
        );
        for (index, pool) in listed.iter().enumerate() {
            transport = transport.answer(
                FACTORY,
                item_calldata(kind, u64::try_from(index).unwrap()),
                word_address(*pool),
            );
        }
        transport
    }

    fn pools(count: usize) -> Vec<Address> {
        (0..count)
            .map(|index| Address::repeat_byte(u8::try_from(index % 251 + 1).unwrap()))
            .collect()
    }

    /// A run that spans several legs reports each leg boundary with the
    /// factory's own count, and answers every entry in index order.
    #[tokio::test]
    async fn progress_is_reported_once_per_leg_and_every_pool_is_returned() {
        let total = 2_500usize;
        let listed = pools(total);
        let transport = scripted_factory(
            FactoryEnumerator::AllPairs,
            u64::try_from(total).unwrap(),
            &listed,
        );
        let cancel = AtomicBool::new(false);
        let seen = RefCell::new(Vec::new());

        let outcome = enumerate_factory_pools_with(
            &transport,
            FACTORY,
            FactoryEnumerator::AllPairs,
            Some(BLOCK),
            &cancel,
            &|progress| seen.borrow_mut().push(progress),
        )
        .await
        .unwrap();

        assert_eq!(outcome, EnumerationOutcome::Complete(listed));
        assert_eq!(
            seen.into_inner(),
            vec![
                EnumerationProgress {
                    read: 1_024,
                    total: 2_500
                },
                EnumerationProgress {
                    read: 2_048,
                    total: 2_500
                },
                EnumerationProgress {
                    read: 2_500,
                    total: 2_500
                },
            ],
            "one progress event per leg, at the deterministic leg boundary"
        );
        assert_eq!(
            transport.batch_calls(),
            3,
            "three aggregate3 legs: 1024 + 1024 + 452 entries"
        );
    }

    /// A cancel observed at a leg boundary stops before the next batch: the
    /// boundary is returned, never a partial pool set, and no further leg runs.
    #[tokio::test]
    async fn cancellation_at_a_leg_boundary_stops_before_the_next_batch() {
        let total = 3_000usize;
        let listed = pools(total);
        let transport = scripted_factory(
            FactoryEnumerator::AllPools,
            u64::try_from(total).unwrap(),
            &listed,
        );
        let cancel = AtomicBool::new(false);
        let seen = RefCell::new(Vec::new());

        let outcome = enumerate_factory_pools_with(
            &transport,
            FACTORY,
            FactoryEnumerator::AllPools,
            Some(BLOCK),
            &cancel,
            &|progress| {
                seen.borrow_mut().push(progress);
                cancel.store(true, Ordering::Relaxed);
            },
        )
        .await
        .unwrap();

        assert_eq!(
            outcome,
            EnumerationOutcome::Cancelled {
                read: 1_024,
                total: 3_000
            },
            "the boundary is the last completed leg, never a partial pool set"
        );
        assert_eq!(seen.into_inner().len(), 1, "exactly one leg ran");
        assert_eq!(
            transport.batch_calls(),
            1,
            "the cancelled leg is not followed by another batch"
        );
    }

    /// A cancellation that precedes the first leg costs no batch at all — only
    /// the count read that names the total.
    #[tokio::test]
    async fn cancellation_before_the_first_leg_reads_no_batch() {
        let transport = scripted_factory(FactoryEnumerator::AllPairs, 1_000_000, &[]);
        let cancel = AtomicBool::new(true);

        let outcome = enumerate_factory_pools_with(
            &transport,
            FACTORY,
            FactoryEnumerator::AllPairs,
            Some(BLOCK),
            &cancel,
            &|_progress| {},
        )
        .await
        .unwrap();

        assert_eq!(
            outcome,
            EnumerationOutcome::Cancelled {
                read: 0,
                total: 1_000_000
            }
        );
        assert_eq!(transport.batch_calls(), 0, "no leg is issued");
        assert_eq!(transport.calls_to(FACTORY), 1, "only the count read");
    }

    /// The non-hooked entry is the same loop with no controls: it returns the
    /// whole set in index order, and five entries still ride one batch.
    #[tokio::test]
    async fn the_non_hooked_entry_returns_every_pool_in_index_order() {
        let listed = pools(5);
        let transport = scripted_factory(FactoryEnumerator::AllPairs, 5, &listed);

        let enumerated = enumerate_factory_pools(
            &transport,
            FACTORY,
            FactoryEnumerator::AllPairs,
            Some(BLOCK),
        )
        .await
        .unwrap();

        assert_eq!(enumerated, listed);
        assert_eq!(
            transport.batch_calls(),
            1,
            "five entries ride one aggregate3 leg, not five direct calls"
        );
        assert_eq!(
            transport.calls_to(FACTORY),
            1,
            "the only direct call is the count read"
        );
    }
}
