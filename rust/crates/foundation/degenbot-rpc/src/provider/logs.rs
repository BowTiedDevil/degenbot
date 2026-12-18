//! Log reads: the pre-resolved `LogFilter`, the retry-aware `get_logs`,
//! `LogFetcher`'s concurrent chunked range fetch, and its ordered bounded-chunk
//! streaming API.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::ops::ControlFlow;
use std::str::FromStr;
use std::sync::Arc;

use alloy::eips::BlockNumberOrTag;
use alloy::primitives::{Address, B256};
use alloy::rpc::types::{Filter, Log};

use degenbot_core::canonical_head::AnchorLinkError;
use degenbot_core::errors::{ProviderError, ProviderResult};

use super::AlloyProvider;
use crate::error_class::IntoProviderError;

/// Maximum allowed concurrent requests in `LogFetcher`.
///
/// Prevents file-descriptor exhaustion and RPC rate-limit bans from
/// spawning thousands of simultaneous connections.
const MAX_CONCURRENT_REQUESTS_CAP: usize = 32;

/// Node errors that mean "the requested block range produced too many
/// results / too large a response"; the range is split and retried instead of
/// being surfaced as unavailable history.
const RESULT_CAP_MARKERS: [&str; 13] = [
    "exceeds max results",
    "too many results",
    "query returned more than",
    "response size",
    "response too large",
    "response is too large",
    "response too big",
    "result limit",
    "max results",
    "too many logs",
    "range is too large",
    "block range is too large",
    "block range exceeds",
];

/// Maximum addresses one client-side `eth_getLogs` filter carries before the
/// fetcher chunks it proactively (Reth's default cap is 1000).
const DEFAULT_MAX_ADDRESSES_PER_FILTER: usize = 1000;

/// Default cap on leaf response branches held in one streaming merge step.
const DEFAULT_MAX_MERGE_BRANCHES: usize = 16;

/// Default cap on logs carried by one streamed `LogChunk`; a wider block range
/// is split before it is yielded.
const DEFAULT_MAX_MERGED_LOGS: usize = 10_000;

/// Node errors that mean the filter carried too many addresses; the address
/// set is split and retried instead of failing the scan.
const ADDRESS_CAP_MARKERS: [&str; 6] = [
    "max addresses",
    "maximum addresses",
    "too many addresses",
    "address limit",
    "address count limit",
    "maximum number of addresses",
];

/// Canonical `(block_number, log_index)` key for log ordering.
fn canonical_log_key(log: &Log) -> (u64, u64) {
    (log.block_number.unwrap_or(0), log.log_index.unwrap_or(0))
}

/// Sort logs in the canonical `(block_number, log_index)` order.
fn sort_logs_canonically(logs: &mut [Log]) {
    logs.sort_by_key(canonical_log_key);
}

/// Whether `error` is a node result-cap/response-size refusal that a narrower
/// block range can satisfy.
fn is_log_result_cap_error(error: &ProviderError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    RESULT_CAP_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
}

/// Whether `error` is a node address-count refusal that a smaller address set
/// can satisfy.
fn is_log_address_cap_error(error: &ProviderError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    ADDRESS_CAP_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
        // PublicNode states the cap as "A maximum of 10 addresses is allowed".
        || (text.contains("maximum of") && text.contains("addresses"))
}

/// Fetch one chunk, recursively splitting on address-cap or result-cap errors
/// until each request fits the node's limits. A leaf request that still fails
/// propagates its error unchanged instead of dropping logs.
async fn fetch_chunk_with_split(
    provider: &AlloyProvider,
    base_filter: &LogFilter,
    address_chunks: &[Arc<[Address]>],
    start_block: u64,
    end_block: u64,
) -> ProviderResult<Vec<Log>> {
    let mut pending: Vec<(u64, u64, Arc<[Address]>)> = address_chunks
        .iter()
        .rev()
        .map(|addresses| (start_block, end_block, Arc::clone(addresses)))
        .collect();
    let mut logs = Vec::new();
    while let Some((from_block, to_block, addresses)) = pending.pop() {
        let chunk_filter = LogFilter {
            from_block: Some(from_block),
            to_block: Some(to_block),
            addresses: Arc::clone(&addresses),
            topics: Arc::clone(&base_filter.topics),
        };
        match provider.get_logs(&chunk_filter).await {
            Ok(mut chunk_logs) => logs.append(&mut chunk_logs),
            Err(error) if is_log_address_cap_error(&error) && addresses.len() > 1 => {
                let midpoint = addresses.len() / 2;
                let left: Arc<[Address]> = Arc::from(&addresses[..midpoint]);
                let right: Arc<[Address]> = Arc::from(&addresses[midpoint..]);
                pending.push((from_block, to_block, right));
                pending.push((from_block, to_block, left));
            }
            Err(error) if is_log_result_cap_error(&error) && from_block < to_block => {
                let midpoint = from_block + (to_block - from_block) / 2;
                // Push the right half first so the left half is visited next
                // (deterministic request order within the permit).
                pending.push((midpoint + 1, to_block, Arc::clone(&addresses)));
                pending.push((from_block, midpoint, addresses));
            }
            Err(error) if is_log_result_cap_error(&error) && addresses.len() > 1 => {
                let midpoint = addresses.len() / 2;
                let left: Arc<[Address]> = Arc::from(&addresses[..midpoint]);
                let right: Arc<[Address]> = Arc::from(&addresses[midpoint..]);
                pending.push((from_block, to_block, right));
                pending.push((from_block, to_block, left));
            }
            Err(error) => return Err(error),
        }
    }
    sort_logs_canonically(&mut logs);
    Ok(logs)
}
/// Filter criteria for log fetching with pre-resolved typed values.
///
/// All address and topic strings are validated and parsed at construction
/// time so that `to_alloy_filter()` is infallible and cheap — no redundant
/// parsing on every retry or across concurrent chunk tasks.
#[derive(Debug, Clone)]
pub struct LogFilter {
    from_block: Option<u64>,
    to_block: Option<u64>,
    addresses: Arc<[Address]>,
    topics: Arc<[Vec<B256>]>,
}

impl LogFilter {
    /// Create a new `LogFilter`, validating and parsing all inputs eagerly.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::InvalidBlockRange` if `from_block > to_block`,
    /// `ProviderError::InvalidAddress` if any address string is malformed, or
    /// `ProviderError::InvalidTopic` if any topic string is malformed or out of
    /// range.
    pub fn new(
        from_block: u64,
        to_block: u64,
        addresses: Option<Vec<String>>,
        topics: Option<Vec<Vec<String>>>,
    ) -> ProviderResult<Self> {
        if from_block > to_block {
            return Err(ProviderError::InvalidBlockRange {
                from: from_block,
                to: to_block,
            });
        }

        // Parse addresses eagerly — fail fast on bad input
        let parsed_addresses: Vec<Address> = addresses
            .unwrap_or_default()
            .into_iter()
            .map(|addr| {
                degenbot_core::address_utils::parse_address(&addr).map_err(|e| {
                    ProviderError::InvalidAddress {
                        address: addr,
                        reason: format!("{e}"),
                    }
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Parse topics eagerly — each element maps to a topic position (0-3)
        let parsed_topics: Vec<Vec<B256>> = topics
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, topic_list)| {
                if topic_list.is_empty() {
                    return Ok(vec![]);
                }
                if i > 3 {
                    return Err(ProviderError::InvalidTopic {
                        topic: String::new(),
                        reason: format!("topic position {i} is out of range (max 3)"),
                    });
                }
                topic_list
                    .into_iter()
                    .map(|t| {
                        B256::from_str(&t).map_err(|e| ProviderError::InvalidTopic {
                            topic: t,
                            reason: format!("{e}"),
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            from_block: Some(from_block),
            to_block: Some(to_block),
            addresses: parsed_addresses.into(),
            topics: parsed_topics.into(),
        })
    }

    /// Returns the `from_block` value.
    #[must_use]
    pub const fn from_block(&self) -> Option<u64> {
        self.from_block
    }

    /// Returns the `to_block` value.
    #[must_use]
    pub const fn to_block(&self) -> Option<u64> {
        self.to_block
    }

    /// Convert to Alloy `Filter` (infallible — all parsing done at construction).
    #[must_use]
    pub fn to_alloy_filter(&self) -> Filter {
        let mut filter = Filter::new();

        if let Some(from) = self.from_block {
            filter = filter.from_block(from);
        }

        if let Some(to) = self.to_block {
            filter = filter.to_block(to);
        }

        if !self.addresses.is_empty() {
            filter = filter.address(self.addresses.to_vec());
        }

        for (i, topic_list) in self.topics.iter().enumerate() {
            if topic_list.is_empty() {
                continue;
            }
            filter = match i {
                0 => filter.event_signature(topic_list.clone()),
                1 => filter.topic1(topic_list.clone()),
                2 => filter.topic2(topic_list.clone()),
                3 => filter.topic3(topic_list.clone()),
                _ => break, // validated at construction; unreachable
            };
        }

        filter
    }

    /// Returns the addresses as EIP-55 checksummed strings.
    ///
    /// Re-serialises the pre-parsed `Address` values back to checksummed
    /// strings. Used by the `PyO3` `__repr__` and property getters.
    #[must_use]
    pub fn address_strings(&self) -> Vec<String> {
        self.addresses
            .iter()
            .map(degenbot_core::address_utils::address_to_checksum_string)
            .collect()
    }

    /// Returns the topics as hex strings.
    ///
    /// Re-serialises the pre-parsed `B256` values back to hex strings.
    /// Used by the `PyO3` property getters.
    #[must_use]
    pub fn topic_strings(&self) -> Vec<Vec<String>> {
        self.topics
            .iter()
            .map(|list| list.iter().map(|t| format!("{t}")).collect())
            .collect()
    }
}

impl AlloyProvider {
    /// Fetch logs with retry logic.
    ///
    /// The request goes to the raw client rather than through alloy's response
    /// cache: every degenbot log filter is a numeric block range, and alloy's
    /// request-keyed cache has no reorg invalidation, so a repeated post-reorg
    /// range would replay the orphaned branch's log set. State snapshot reads
    /// keep the cache layer; only reorgable log ranges bypass it.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError` if the RPC call fails or filter is invalid.
    pub async fn get_logs(&self, filter: &LogFilter) -> ProviderResult<Vec<Log>> {
        let alloy_filter = filter.to_alloy_filter();

        self.retry_with_backoff(|| async {
            let result: Vec<Log> = self
                .inner
                .client()
                .request("eth_getLogs", (&alloy_filter,))
                .await
                .map_err(|e| e.into_provider_error("Failed to get logs"))?;
            Ok(result)
        })
        .await
    }
}

/// Canonical identity and parent linkage of one block at a [`LogChunk`] boundary.
///
/// Mirrors `ChainAnchor`'s identity fields but permits the genesis block's zero
/// parent hash, so a stream that starts at block 0 still carries boundary
/// evidence. Every other height requires a non-zero block hash and parent hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LogChunkBlockLink {
    chain_id: u64,
    block_number: u64,
    block_hash: B256,
    parent_hash: B256,
}

impl LogChunkBlockLink {
    fn from_parts(
        chain_id: u64,
        block_number: u64,
        block_hash: B256,
        parent_hash: B256,
    ) -> ProviderResult<Self> {
        if chain_id == 0 {
            return Err(ProviderError::InvalidResponse {
                message: "block header names chain id 0".to_string(),
            });
        }
        if block_hash.is_zero() {
            return Err(ProviderError::InvalidResponse {
                message: format!("block header at block {block_number} has no hash"),
            });
        }
        if block_number != 0 && parent_hash.is_zero() {
            return Err(ProviderError::InvalidResponse {
                message: format!("block header at block {block_number} has no parent hash"),
            });
        }
        Ok(Self {
            chain_id,
            block_number,
            block_hash,
            parent_hash,
        })
    }

    /// The chain this boundary block belongs to.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// The boundary block's height.
    #[must_use]
    pub const fn block_number(&self) -> u64 {
        self.block_number
    }

    /// The boundary block's canonical hash.
    #[must_use]
    pub const fn block_hash(&self) -> B256 {
        self.block_hash
    }

    /// The hash of the block this boundary block builds on.
    #[must_use]
    pub const fn parent_hash(&self) -> B256 {
        self.parent_hash
    }

    /// Verify this block immediately follows `parent` on the same chain and
    /// names `parent`'s own hash as its parent.
    ///
    /// # Errors
    ///
    /// The same refusal vocabulary as `ChainAnchor::links_from`: chain
    /// mismatch, non-consecutive height, or parent-hash mismatch.
    pub fn links_from(&self, parent: &Self) -> Result<(), AnchorLinkError> {
        if self.chain_id != parent.chain_id {
            return Err(AnchorLinkError::ChainMismatch {
                head: self.chain_id,
                parent: parent.chain_id,
            });
        }
        if parent.block_number.checked_add(1) != Some(self.block_number) {
            return Err(AnchorLinkError::NotConsecutive {
                head: self.block_number,
                parent: parent.block_number,
            });
        }
        if self.parent_hash != parent.block_hash {
            return Err(AnchorLinkError::ParentHashMismatch {
                expected: parent.block_hash,
                actual: self.parent_hash,
            });
        }
        Ok(())
    }
}

/// One canonical merged log unit covering `from_block..=to_block`.
///
/// All address-cap and result-cap splits for the block range are merged in
/// `(block_number, log_index)` order before the unit is yielded. The envelope
/// also carries the canonical first and last block identities and their parent
/// links, so contiguous chunks prove one ancestry and empty-log chunks still
/// carry the blocks they covered.
#[derive(Debug, Clone)]
pub struct LogChunk {
    from_block: u64,
    to_block: u64,
    logs: Vec<Log>,
    first_block: LogChunkBlockLink,
    last_block: LogChunkBlockLink,
}

impl LogChunk {
    /// The first block height this chunk covers.
    #[must_use]
    pub const fn from_block(&self) -> u64 {
        self.from_block
    }

    /// The last block height this chunk covers.
    #[must_use]
    pub const fn to_block(&self) -> u64 {
        self.to_block
    }

    /// The chunk's logs in canonical order.
    #[must_use]
    pub fn logs(&self) -> &[Log] {
        &self.logs
    }

    /// Consume the chunk and return its logs in canonical order.
    #[must_use]
    pub fn into_logs(self) -> Vec<Log> {
        self.logs
    }

    /// The canonical identity and parent link of the chunk's first block.
    #[must_use]
    pub const fn first_block(&self) -> &LogChunkBlockLink {
        &self.first_block
    }

    /// The canonical identity and parent link of the chunk's last block.
    #[must_use]
    pub const fn last_block(&self) -> &LogChunkBlockLink {
        &self.last_block
    }

    /// Verify this chunk immediately follows `previous`: its first block is
    /// the next height and names `previous`'s last block hash as its parent.
    ///
    /// # Errors
    ///
    /// [`AnchorLinkError`] when the boundary is not one canonical ancestry: a
    /// chain mismatch, a gap/rewind, or a changed parent hash.
    pub fn continues_from(&self, previous: &Self) -> Result<(), AnchorLinkError> {
        self.first_block.links_from(&previous.last_block)
    }
}

/// K-way merge of sorted log runs by `(block_number, log_index)`.
fn merge_log_runs(mut runs: Vec<Vec<Log>>) -> Vec<Log> {
    if runs.len() <= 1 {
        return runs.into_iter().next().unwrap_or_default();
    }
    let total: usize = runs.iter().map(Vec::len).sum();
    for run in &mut runs {
        run.reverse();
    }
    let mut heap: BinaryHeap<Reverse<(u64, u64, usize)>> = BinaryHeap::new();
    for (run_index, run) in runs.iter().enumerate() {
        if let Some(log) = run.last() {
            let (block, index) = canonical_log_key(log);
            heap.push(Reverse((block, index, run_index)));
        }
    }
    let mut merged = Vec::with_capacity(total);
    while let Some(Reverse((_, _, run_index))) = heap.pop() {
        if let Some(log) = runs[run_index].pop() {
            merged.push(log);
            if let Some(next) = runs[run_index].last() {
                let (next_block, next_index) = canonical_log_key(next);
                heap.push(Reverse((next_block, next_index, run_index)));
            }
        }
    }
    merged
}

fn flush_log_wave(merged: &mut Vec<Log>, wave: &mut Vec<Vec<Log>>) {
    if wave.is_empty() {
        return;
    }
    let mut runs = Vec::with_capacity(wave.len() + usize::from(!merged.is_empty()));
    if !merged.is_empty() {
        runs.push(std::mem::take(merged));
    }
    runs.append(wave);
    *merged = merge_log_runs(runs);
}

#[derive(Debug, Clone, Copy)]
struct StreamMergeBudget {
    max_branches: usize,
    max_logs: usize,
}

/// Fetch one block range's logs within the streaming merge budget.
///
/// `Ok(None)` means the range's leaf fan-out or buffered response volume
/// exceeds the budget and the range is splittable; the caller replaces it with
/// its two halves instead of buffering the oversized unit. A single-block range
/// is irreducible and is returned whole.
async fn fetch_range_bounded(
    provider: &AlloyProvider,
    base_filter: &LogFilter,
    address_chunks: &[Arc<[Address]>],
    start_block: u64,
    end_block: u64,
    budget: StreamMergeBudget,
    splittable: bool,
) -> ProviderResult<Option<Vec<Log>>> {
    let mut pending: Vec<(u64, u64, Arc<[Address]>)> = address_chunks
        .iter()
        .rev()
        .map(|addresses| (start_block, end_block, Arc::clone(addresses)))
        .collect();
    if splittable && pending.len() > budget.max_branches {
        return Ok(None);
    }
    let mut merged: Vec<Log> = Vec::new();
    let mut wave: Vec<Vec<Log>> = Vec::new();
    let mut buffered_logs = 0usize;
    while let Some((from_block, to_block, addresses)) = pending.pop() {
        let chunk_filter = LogFilter {
            from_block: Some(from_block),
            to_block: Some(to_block),
            addresses: Arc::clone(&addresses),
            topics: Arc::clone(&base_filter.topics),
        };
        match provider.get_logs(&chunk_filter).await {
            Ok(mut chunk_logs) => {
                if splittable && merged.len() + buffered_logs + chunk_logs.len() > budget.max_logs {
                    return Ok(None);
                }
                sort_logs_canonically(&mut chunk_logs);
                buffered_logs += chunk_logs.len();
                wave.push(chunk_logs);
                if wave.len() >= budget.max_branches {
                    flush_log_wave(&mut merged, &mut wave);
                    buffered_logs = 0;
                }
            }
            Err(error) if is_log_address_cap_error(&error) && addresses.len() > 1 => {
                if splittable && pending.len() + 2 > budget.max_branches {
                    return Ok(None);
                }
                let midpoint = addresses.len() / 2;
                let left: Arc<[Address]> = Arc::from(&addresses[..midpoint]);
                let right: Arc<[Address]> = Arc::from(&addresses[midpoint..]);
                pending.push((from_block, to_block, right));
                pending.push((from_block, to_block, left));
            }
            Err(error) if is_log_result_cap_error(&error) && from_block < to_block => {
                if splittable && pending.len() + 2 > budget.max_branches {
                    return Ok(None);
                }
                let midpoint = from_block + (to_block - from_block) / 2;
                pending.push((midpoint + 1, to_block, Arc::clone(&addresses)));
                pending.push((from_block, midpoint, addresses));
            }
            Err(error) if is_log_result_cap_error(&error) && addresses.len() > 1 => {
                if splittable && pending.len() + 2 > budget.max_branches {
                    return Ok(None);
                }
                let midpoint = addresses.len() / 2;
                let left: Arc<[Address]> = Arc::from(&addresses[..midpoint]);
                let right: Arc<[Address]> = Arc::from(&addresses[midpoint..]);
                pending.push((from_block, to_block, right));
                pending.push((from_block, to_block, left));
            }
            Err(error) => return Err(error),
        }
    }
    flush_log_wave(&mut merged, &mut wave);
    Ok(Some(merged))
}

/// The three header fields the genesis boundary decode needs.
#[derive(Debug, serde::Deserialize)]
struct HeaderLineage {
    number: Option<serde_json::Value>,
    hash: Option<B256>,
    #[serde(rename = "parentHash")]
    parent_hash: Option<B256>,
}

/// A header's height in every quantity form a node or recorded cassette states.
fn stated_number(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::String(text) => text.strip_prefix("0x").map_or_else(
            || text.parse().ok(),
            |hex| u64::from_str_radix(hex, 16).ok(),
        ),
        serde_json::Value::Number(number) => number.as_u64(),
        _ => None,
    }
}

/// The canonical header identity at a chunk boundary.
///
/// Non-genesis heights use `AlloyProvider::get_block_lineage_at` (the shared
/// canonical header read). Genesis's zero parent hash is a real ancestry
/// terminator, so block 0 is read with the same header decode and retry policy
/// without `ChainAnchor`'s zero-parent refusal.
async fn boundary_link(
    provider: &AlloyProvider,
    chain_id: u64,
    block_number: u64,
) -> ProviderResult<LogChunkBlockLink> {
    if block_number != 0 {
        let Some(anchor) = provider.get_block_lineage_at(block_number).await? else {
            return Err(ProviderError::InvalidResponse {
                message: format!("no canonical block lineage at block {block_number}"),
            });
        };
        return LogChunkBlockLink::from_parts(
            chain_id,
            block_number,
            anchor.hash(),
            anchor.parent_hash(),
        );
    }

    let header: Option<HeaderLineage> = provider
        .retry_with_backoff(|| async {
            provider
                .inner
                .client()
                .request("eth_getBlockByNumber", (BlockNumberOrTag::Number(0), false))
                .await
                .map_err(|error| error.into_provider_error("Failed to get block lineage"))
        })
        .await?;
    let Some(header) = header else {
        return Err(ProviderError::InvalidResponse {
            message: "no canonical block lineage at block 0".to_string(),
        });
    };
    match (
        header.number.as_ref().and_then(stated_number),
        header.hash,
        header.parent_hash,
    ) {
        (Some(0), Some(hash), Some(parent_hash)) => {
            LogChunkBlockLink::from_parts(chain_id, 0, hash, parent_hash)
        }
        _ => Err(ProviderError::InvalidResponse {
            message: "incomplete canonical block lineage at block 0".to_string(),
        }),
    }
}

fn validate_boundary_logs(
    logs: &[Log],
    start_block: u64,
    end_block: u64,
    first: &LogChunkBlockLink,
    last: &LogChunkBlockLink,
) -> ProviderResult<()> {
    for log in logs {
        let Some(number) = log.block_number else {
            return Err(ProviderError::InvalidResponse {
                message: "streamed log carries no block number".to_string(),
            });
        };
        if number < start_block || number > end_block {
            return Err(ProviderError::InvalidResponse {
                message: format!(
                    "streamed log at block {number} is outside chunk {start_block}..={end_block}"
                ),
            });
        }
        if log.log_index.is_none() {
            return Err(ProviderError::InvalidResponse {
                message: format!("streamed log at block {number} carries no log index"),
            });
        }
        if let Some(hash) = log.block_hash {
            if number == start_block && hash != first.block_hash() {
                return Err(ProviderError::InvalidResponse {
                    message: format!(
                        "streamed log at block {number} carries hash {hash}, but the boundary header hashes to {}",
                        first.block_hash()
                    ),
                });
            }
            if number == end_block && hash != last.block_hash() {
                return Err(ProviderError::InvalidResponse {
                    message: format!(
                        "streamed log at block {number} carries hash {hash}, but the boundary header hashes to {}",
                        last.block_hash()
                    ),
                });
            }
        }
    }
    Ok(())
}

async fn drain_join_set<T: 'static>(join_set: &mut tokio::task::JoinSet<T>) {
    join_set.abort_all();
    while join_set.join_next().await.is_some() {}
}

/// Log fetcher with fixed chunk sizing.
pub struct LogFetcher {
    provider: Arc<AlloyProvider>,
    max_blocks_per_request: u64,
    max_addresses_per_filter: usize,
    max_concurrent_requests: usize,
    max_merge_branches: usize,
    max_merged_logs: usize,
}

impl LogFetcher {
    /// Create a new log fetcher.
    #[must_use]
    pub const fn new(provider: Arc<AlloyProvider>, max_blocks_per_request: u64) -> Self {
        Self {
            provider,
            max_blocks_per_request,
            max_addresses_per_filter: DEFAULT_MAX_ADDRESSES_PER_FILTER,
            max_concurrent_requests: 4, // Default concurrency limit
            max_merge_branches: DEFAULT_MAX_MERGE_BRANCHES,
            max_merged_logs: DEFAULT_MAX_MERGED_LOGS,
        }
    }

    /// Set the proactive address cap per `eth_getLogs` filter.
    ///
    /// The default stays at Reth's 1000-address cap. A node that accepts more
    /// addresses can take one wider filter per block sub-range; a strict node's
    /// address-cap error still splits the list adaptively in `fetch_range_bounded`.
    #[must_use]
    pub fn with_max_addresses_per_filter(mut self, max_addresses: usize) -> Self {
        self.max_addresses_per_filter = max_addresses.max(1);
        self
    }

    /// Set the maximum number of concurrent requests.
    ///
    /// The value is capped at [`MAX_CONCURRENT_REQUESTS_CAP`] (32) to prevent
    /// file-descriptor exhaustion and RPC rate-limit bans.
    #[must_use]
    pub fn with_concurrency(mut self, max_concurrent: usize) -> Self {
        self.max_concurrent_requests = max_concurrent.min(MAX_CONCURRENT_REQUESTS_CAP);
        self
    }

    /// Configure the streaming merge budget.
    ///
    /// `max_merge_branches` caps how many leaf responses one merge wave holds
    /// (and how many planned leaf branches a splittable block range may fan out
    /// before being split); `max_merged_logs` caps the logs one splittable
    /// `LogChunk` carries. A splittable range whose buffers would exceed either
    /// budget is replaced by its two halves rather than yielded whole. A
    /// single-block range is irreducible and is yielded whole even when its
    /// node response set exceeds either budget.
    #[must_use]
    pub fn with_merge_budget(mut self, max_merge_branches: usize, max_merged_logs: usize) -> Self {
        self.max_merge_branches = max_merge_branches;
        self.max_merged_logs = max_merged_logs;
        self
    }

    /// Fetch logs across a block range with chunking.
    ///
    /// Uses concurrent requests to fetch multiple chunks in parallel,
    /// improving performance for large block ranges. Logs are sorted
    /// by `(block_number, log_index)` for deterministic ordering.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::InvalidBlockRange` if `from_block > to_block`.
    #[hotpath::measure(label = "rpc.fetch.logs")]
    pub async fn fetch_logs_chunked(
        &self,
        from_block: u64,
        to_block: u64,
        addresses: Option<Vec<String>>,
        topics: Option<Vec<Vec<String>>>,
    ) -> ProviderResult<Vec<Log>> {
        if from_block > to_block {
            return Err(ProviderError::InvalidBlockRange {
                from: from_block,
                to: to_block,
            });
        }

        if self.max_blocks_per_request == 0 {
            return Err(ProviderError::InvalidParams {
                message: "max_blocks_per_request must be greater than 0".to_string(),
            });
        }

        // Resolve the filter once and share it across chunk tasks via Arc.
        // All string→typed parsing happens here, not per-chunk.
        let base_filter = Arc::new(LogFilter::new(from_block, to_block, addresses, topics)?);
        let address_chunks: Arc<Vec<Arc<[Address]>>> =
            if base_filter.addresses.len() <= self.max_addresses_per_filter {
                Arc::new(vec![Arc::clone(&base_filter.addresses)])
            } else {
                Arc::new(
                    base_filter
                        .addresses
                        .chunks(self.max_addresses_per_filter)
                        .map(Arc::from)
                        .collect(),
                )
            };

        // Build list of chunk ranges
        let mut chunks = Vec::new();
        let mut current_block = from_block;

        while current_block <= to_block {
            let chunk_end =
                std::cmp::min(current_block + self.max_blocks_per_request - 1, to_block);
            chunks.push((current_block, chunk_end));
            current_block = chunk_end + 1;
        }

        // Spawn all tasks immediately; the semaphore gates execution inside each task
        let sem = Arc::new(tokio::sync::Semaphore::new(self.max_concurrent_requests));
        let mut join_set = tokio::task::JoinSet::new();

        for (chunk_start, chunk_end) in chunks {
            let sem = Arc::clone(&sem);
            let provider = Arc::clone(&self.provider);
            let base_filter = Arc::clone(&base_filter);
            let address_chunks = Arc::clone(&address_chunks);

            join_set.spawn(async move {
                // Acquire permit inside the task so all tasks can be spawned first
                let _permit = sem.acquire().await.map_err(|_| ProviderError::Other {
                    message: "Semaphore acquisition failed".to_string(),
                })?;

                fetch_chunk_with_split(
                    &provider,
                    &base_filter,
                    &address_chunks,
                    chunk_start,
                    chunk_end,
                )
                .await
            });
        }

        // Collect results as tasks complete; JoinSet yields in completion order
        let mut all_logs = Vec::new();
        while let Some(join_result) = join_set.join_next().await {
            let logs = join_result.map_err(|e| ProviderError::Other {
                message: format!("Task join error: {e}"),
            })??;
            all_logs.extend(logs);
        }

        sort_logs_canonically(&mut all_logs);

        Ok(all_logs)
    }

    /// Stream logs across a block range as ordered canonical [`LogChunk`]s.
    ///
    /// Each chunk is a merged canonical unit covering one contiguous block
    /// range; all address-cap and result-cap splits inside it are k-way merged
    /// by `(block_number, log_index)` before the callback sees it. Chunks are
    /// yielded strictly in ascending block order even when the bounded in-flight
    /// requests finish out of order.
    ///
    /// Memory is bounded by the configured request window
    /// (`with_concurrency`), which caps `in_flight + ready` chunk slots: a slow
    /// leading chunk keeps at most the window's completed out-of-order chunks in
    /// the ready buffer because a completed chunk does not free its slot for a
    /// new range until it is emitted. The per-merge branch/log budget
    /// (`with_merge_budget`) bounds each splittable chunk to `max_merged_logs`
    /// logs and each merge wave to `max_merge_branches` leaf responses. A block
    /// range that would exceed the merge budget is split in half and re-fetched;
    /// a single-block range is irreducible and is yielded whole, so it may carry
    /// more than `max_merged_logs` (or more leaf branches than
    /// `max_merge_branches`) when the node's own response set does.
    ///
    /// The callback returns [`ControlFlow::Break`] to stop the stream early. On
    /// early stop or a provider/header error every in-flight task is aborted and
    /// drained before returning, so no spawned request task outlives the call.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::InvalidBlockRange` if `from_block > to_block`,
    /// `ProviderError::InvalidParams` for a zero block/budget/concurrency
    /// setting, malformed filter inputs, any provider failure from a leaf or
    /// boundary read, and `ProviderError::InvalidResponse` when a boundary
    /// header is missing/malformed or a log disagrees with its chunk boundary.
    #[expect(clippy::too_many_lines)]
    pub async fn stream_logs<F>(
        &self,
        from_block: u64,
        to_block: u64,
        addresses: Option<Vec<String>>,
        topics: Option<Vec<Vec<String>>>,
        mut on_chunk: F,
    ) -> ProviderResult<()>
    where
        F: FnMut(LogChunk) -> ControlFlow<()>,
    {
        if from_block > to_block {
            return Err(ProviderError::InvalidBlockRange {
                from: from_block,
                to: to_block,
            });
        }
        if self.max_blocks_per_request == 0 {
            return Err(ProviderError::InvalidParams {
                message: "max_blocks_per_request must be greater than 0".to_string(),
            });
        }
        if self.max_concurrent_requests == 0 {
            return Err(ProviderError::InvalidParams {
                message: "max_concurrent_requests must be greater than 0".to_string(),
            });
        }
        if self.max_merge_branches == 0 {
            return Err(ProviderError::InvalidParams {
                message: "max_merge_branches must be greater than 0".to_string(),
            });
        }
        if self.max_merged_logs == 0 {
            return Err(ProviderError::InvalidParams {
                message: "max_merged_logs must be greater than 0".to_string(),
            });
        }

        let base_filter = Arc::new(LogFilter::new(from_block, to_block, addresses, topics)?);
        let address_chunks: Arc<Vec<Arc<[Address]>>> = Arc::new(
            if base_filter.addresses.len() <= self.max_addresses_per_filter {
                vec![Arc::clone(&base_filter.addresses)]
            } else {
                base_filter
                    .addresses
                    .chunks(self.max_addresses_per_filter)
                    .map(Arc::from)
                    .collect()
            },
        );

        let chain_id = self.provider.get_chain_id().await?;
        self.provider.bind_to_chain(chain_id).await?;

        let mut pending: BTreeMap<u64, u64> = BTreeMap::new();
        let mut next_unscheduled: Option<u64> = Some(from_block);
        let mut next_emit: Option<u64> = Some(from_block);
        let mut ready: BTreeMap<u64, LogChunk> = BTreeMap::new();
        let mut in_flight: tokio::task::JoinSet<(u64, u64, ProviderResult<Option<LogChunk>>)> =
            tokio::task::JoinSet::new();

        loop {
            let mut stopped = false;
            while let Some(expected) = next_emit {
                let Some(chunk) = ready.remove(&expected) else {
                    break;
                };
                let end = chunk.to_block();
                let flow = on_chunk(chunk);
                next_emit = end.checked_add(1);
                if flow.is_break() {
                    stopped = true;
                    break;
                }
            }
            if stopped {
                drain_join_set(&mut in_flight).await;
                return Ok(());
            }

            while in_flight.len() + ready.len() < self.max_concurrent_requests {
                if pending.is_empty() {
                    let Some(start) = next_unscheduled else {
                        break;
                    };
                    if start > to_block {
                        next_unscheduled = None;
                        break;
                    }
                    let end = start
                        .saturating_add(self.max_blocks_per_request - 1)
                        .min(to_block);
                    pending.insert(start, end);
                    next_unscheduled = end.checked_add(1);
                }
                let Some((start, end)) = pending.pop_first() else {
                    break;
                };
                let provider = Arc::clone(&self.provider);
                let base_filter = Arc::clone(&base_filter);
                let address_chunks = Arc::clone(&address_chunks);
                let budget = StreamMergeBudget {
                    max_branches: self.max_merge_branches,
                    max_logs: self.max_merged_logs,
                };
                in_flight.spawn(async move {
                    let result: ProviderResult<Option<LogChunk>> = async {
                        let Some(logs) = fetch_range_bounded(
                            &provider,
                            &base_filter,
                            &address_chunks,
                            start,
                            end,
                            budget,
                            start < end,
                        )
                        .await?
                        else {
                            return Ok(None);
                        };
                        let first = boundary_link(&provider, chain_id, start).await?;
                        let last = if end == start {
                            first
                        } else {
                            boundary_link(&provider, chain_id, end).await?
                        };
                        validate_boundary_logs(&logs, start, end, &first, &last)?;
                        Ok(Some(LogChunk {
                            from_block: start,
                            to_block: end,
                            logs,
                            first_block: first,
                            last_block: last,
                        }))
                    }
                    .await;
                    (start, end, result)
                });
            }

            if in_flight.is_empty() {
                if pending.is_empty() && next_unscheduled.is_none() && ready.is_empty() {
                    break;
                }
                return Err(ProviderError::Other {
                    message: "log stream stalled with buffered chunks ahead of the next range"
                        .to_string(),
                });
            }
            let Some(joined) = in_flight.join_next().await else {
                break;
            };
            match joined {
                Err(error) => {
                    drain_join_set(&mut in_flight).await;
                    return Err(ProviderError::Other {
                        message: format!("Task join error: {error}"),
                    });
                }
                Ok((_, _, Err(error))) => {
                    drain_join_set(&mut in_flight).await;
                    return Err(error);
                }
                Ok((start, end, Ok(None))) => {
                    if start < end {
                        let midpoint = start + (end - start) / 2;
                        pending.insert(start, midpoint);
                        pending.insert(midpoint + 1, end);
                    } else {
                        drain_join_set(&mut in_flight).await;
                        return Err(ProviderError::Other {
                            message: format!(
                                "merge budget rejected irreducible block range {start}..={end}"
                            ),
                        });
                    }
                }
                Ok((start, _, Ok(Some(chunk)))) => {
                    ready.insert(start, chunk);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    // ── LogFilter construction ──────────────────────────────────────────

    #[test]
    fn test_log_filter_creation() {
        let filter = LogFilter::new(
            100,
            200,
            Some(vec![
                "0x1234567890abcdef1234567890abcdef12345678".to_string()
            ]),
            Some(vec![vec![
                "0x0000000000000000000000000000000000000000000000000000000000000001".to_string(),
            ]]),
        )
        .expect("valid log filter should be created");

        assert_eq!(filter.from_block(), Some(100));
        assert_eq!(filter.to_block(), Some(200));
        assert_eq!(filter.addresses.len(), 1);
    }

    #[test]
    fn test_log_filter_invalid_range() {
        let result = LogFilter::new(200, 100, None, None);

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidBlockRange { from, to }) => {
                assert_eq!(from, 200);
                assert_eq!(to, 100);
            }
            _ => panic!("Expected InvalidBlockRange error"),
        }
    }

    #[test]
    fn test_log_filter_equal_range() {
        // from_block == to_block is valid (single-block query)
        let filter = LogFilter::new(42, 42, None, None).expect("equal range should be valid");
        assert_eq!(filter.from_block(), Some(42));
        assert_eq!(filter.to_block(), Some(42));
    }

    #[test]
    fn test_log_filter_defaults() {
        let filter = LogFilter::new(0, 100, None, None).expect("valid");
        assert!(filter.addresses.is_empty());
        assert!(filter.topics.is_empty());
    }

    #[test]
    fn test_log_filter_invalid_address_eager() {
        // Invalid addresses are now caught at construction time
        let result = LogFilter::new(100, 200, Some(vec!["not_an_address".to_string()]), None);
        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidAddress { address, .. }) => {
                assert_eq!(address, "not_an_address");
            }
            other => panic!("Expected InvalidAddress error, got {other:?}"),
        }
    }

    #[test]
    fn test_log_filter_invalid_topic_eager() {
        // Invalid topics are now caught at construction time
        let result = LogFilter::new(100, 200, None, Some(vec![vec!["not_a_topic".to_string()]]));
        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidTopic { topic, .. }) => {
                assert_eq!(topic, "not_a_topic");
            }
            other => panic!("Expected InvalidTopic error, got {other:?}"),
        }
    }

    // ── LogFilter → Alloy Filter conversion ─────────────────────────────

    #[test]
    fn test_to_alloy_filter_maps_topic_positions() {
        let topic0_val = "0x0000000000000000000000000000000000000000000000000000000000000001";
        let topic1_val = "0x0000000000000000000000000000000000000000000000000000000000000002";
        let topic2_val = "0x0000000000000000000000000000000000000000000000000000000000000003";

        let filter = LogFilter::new(
            100,
            200,
            None,
            Some(vec![
                vec![topic0_val.to_string()],
                vec![topic1_val.to_string()],
                vec![topic2_val.to_string()],
            ]),
        )
        .expect("valid filter");

        let alloy_filter = filter.to_alloy_filter();
        let topics = &alloy_filter.topics;

        assert_eq!(
            topics[0].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic0_val).unwrap()]
        );
        assert_eq!(
            topics[1].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic1_val).unwrap()]
        );
        assert_eq!(
            topics[2].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic2_val).unwrap()]
        );
    }

    #[test]
    fn test_to_alloy_filter_rejects_topic_position_out_of_range() {
        let result = LogFilter::new(
            100,
            200,
            None,
            Some(vec![
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000001"
                        .to_string(),
                ],
                vec![],
                vec![],
                vec![],
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000002"
                        .to_string(),
                ],
            ]),
        );

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidTopic { reason, .. }) => {
                assert!(reason.contains("out of range"));
            }
            _ => panic!("Expected InvalidTopic error"),
        }
    }

    #[test]
    fn test_to_alloy_filter_skips_empty_topic_slots() {
        let topic0_val = "0x0000000000000000000000000000000000000000000000000000000000000001";
        let topic2_val = "0x0000000000000000000000000000000000000000000000000000000000000003";
        let filter = LogFilter::new(
            100,
            200,
            None,
            Some(vec![
                vec![topic0_val.to_string()],
                vec![], // empty slot stays skipped
                vec![topic2_val.to_string()],
            ]),
        )
        .expect("valid filter");

        let alloy_filter = filter.to_alloy_filter();
        let topics = &alloy_filter.topics;
        assert_eq!(
            topics[0].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic0_val).unwrap()],
            "topic position 0 is preserved"
        );
        assert!(
            topics[1].clone().into_iter().next().is_none(),
            "the empty position 1 slot is skipped, not shifted"
        );
        assert_eq!(
            topics[2].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic2_val).unwrap()],
            "topic position 2 keeps its own position after the empty slot"
        );
    }
    // ── Chunk planning through the real fetch_logs_chunked entry ──────

    /// The range planner lives in `LogFetcher::fetch_logs_chunked`; the test
    /// calls that entry and observes the `eth_getLogs` ranges it actually
    /// dispatches instead of reimplementing the arithmetic.
    #[tokio::test]
    async fn fetch_logs_chunked_plans_the_expected_ranges() {
        for (from, to, chunk_size, expected) in [
            (0u64, 99u64, 100u64, vec![(0u64, 99u64)]),
            (0, 249, 100, vec![(0, 99), (100, 199), (200, 249)]),
            (42, 42, 100, vec![(42, 42)]),
            (500, 799, 100, vec![(500, 599), (600, 699), (700, 799)]),
        ] {
            let (provider, requests) = ScriptedLogsStub::provider(|_, _, _| Ok(Vec::new()));
            let fetcher = LogFetcher::new(Arc::new(provider), chunk_size).with_concurrency(1);
            fetcher
                .fetch_logs_chunked(from, to, None, None)
                .await
                .expect("an empty scripted log response succeeds");
            let mut recorded: Vec<(u64, u64)> = requests
                .lock()
                .unwrap()
                .iter()
                .map(|&(start, end, _)| (start, end))
                .collect();
            recorded.sort_unstable();
            assert_eq!(
                recorded, expected,
                "ranges for {from}..={to} at {chunk_size}/chunk"
            );
        }
    }

    #[tokio::test]
    async fn test_fetch_logs_chunked_zero_chunk_size_rejected() {
        let (provider, requests) = ScriptedLogsStub::provider(|_, _, _| Ok(Vec::new()));
        let fetcher = LogFetcher::new(Arc::new(provider), 0);
        let err = fetcher
            .fetch_logs_chunked(0, 10, None, None)
            .await
            .expect_err("a zero chunk size is refused before dispatch");
        match err {
            ProviderError::InvalidParams { message } => {
                assert!(message.contains("greater than 0"));
            }
            other => panic!("Expected InvalidParams, got {other:?}"),
        }
        assert!(
            requests.lock().unwrap().is_empty(),
            "validation refuses before any eth_getLogs request is dispatched"
        );
    }

    #[tokio::test]
    async fn test_fetch_logs_chunked_invalid_range_rejected() {
        let (provider, requests) = ScriptedLogsStub::provider(|_, _, _| Ok(Vec::new()));
        let fetcher = LogFetcher::new(Arc::new(provider), 10);
        let err = fetcher
            .fetch_logs_chunked(200, 100, None, None)
            .await
            .expect_err("an inverted block range is refused before dispatch");
        match err {
            ProviderError::InvalidBlockRange { from, to } => {
                assert_eq!(from, 200);
                assert_eq!(to, 100);
            }
            other => panic!("Expected InvalidBlockRange, got {other:?}"),
        }
        assert!(
            requests.lock().unwrap().is_empty(),
            "validation refuses before any eth_getLogs request is dispatched"
        );
    }
    // ── LogFetcher concurrency cap ─────────────────────────────────────

    #[test]
    fn test_concurrency_cap() {
        // Values above the cap should be clamped
        let requested = 1000usize;
        let clamped = requested.min(MAX_CONCURRENT_REQUESTS_CAP);
        assert_eq!(clamped, MAX_CONCURRENT_REQUESTS_CAP);
    }

    #[test]
    fn test_concurrency_within_cap() {
        // Values within the cap should pass through
        let requested = 8usize;
        let clamped = requested.min(MAX_CONCURRENT_REQUESTS_CAP);
        assert_eq!(clamped, 8);
    }

    // ── Log sorting ────────────────────────────────────────────────────

    #[test]
    fn test_log_sort_order() {
        // Verify logs sort by (block_number, log_index) even when provided out of order.
        let logs: Vec<Log> = vec![
            Log {
                block_number: Some(100),
                log_index: Some(2),
                ..Default::default()
            },
            Log {
                block_number: Some(99),
                log_index: Some(0),
                ..Default::default()
            },
            Log {
                block_number: Some(100),
                log_index: Some(0),
                ..Default::default()
            },
            Log {
                block_number: None,
                log_index: None,
                ..Default::default()
            },
        ];

        let mut sorted = logs;
        sorted.sort_by(|a, b| {
            let a_block = a.block_number.unwrap_or(0);
            let b_block = b.block_number.unwrap_or(0);
            a_block
                .cmp(&b_block)
                .then_with(|| a.log_index.unwrap_or(0).cmp(&b.log_index.unwrap_or(0)))
        });

        // Expected order: block_number=None(0,0), 99(99,0), 100(100,0), 100(100,2)
        assert_eq!(sorted[0].log_index, None); // pending log comes first (0,0)
        assert_eq!(sorted[1].block_number, Some(99));
        assert_eq!(sorted[2].block_number, Some(100));
        assert_eq!(sorted[2].log_index, Some(0));
        assert_eq!(sorted[3].block_number, Some(100));
        assert_eq!(sorted[3].log_index, Some(2));
    }

    // ── Result-cap adaptive splitting ─────────────────────────────────

    use std::collections::VecDeque;
    use std::task::{Context, Poll};

    use std::sync::Mutex;

    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder, RootProvider};
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{
        ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
    };
    use alloy::transports::{TransportError, TransportFut};
    use serde_json::Value;

    type LogScript = dyn Fn(u64, u64, usize) -> Result<Vec<Log>, (i64, String)> + Send + Sync;
    type RecordedRanges = Arc<Mutex<VecDeque<(u64, u64, usize)>>>;

    /// A scripted JSON-RPC transport for `eth_getLogs`: records each requested
    /// `(from_block, to_block)` and answers from a range-keyed script.
    #[derive(Clone)]
    struct ScriptedLogsStub {
        script: Arc<LogScript>,
        requests: Arc<Mutex<VecDeque<(u64, u64, usize)>>>,
    }

    impl ScriptedLogsStub {
        fn provider(
            script: impl Fn(u64, u64, usize) -> Result<Vec<Log>, (i64, String)> + Send + Sync + 'static,
        ) -> (AlloyProvider, RecordedRanges) {
            let requests = Arc::new(Mutex::new(VecDeque::new()));
            let stub = Self {
                script: Arc::new(script),
                requests: Arc::clone(&requests),
            };
            let client = ClientBuilder::default().transport(stub, true);
            let root: RootProvider = RootProvider::new(client);
            (AlloyProvider::from_provider(Arc::new(root)), requests)
        }

        /// The same scripted node behind alloy's default cache layer, so a
        /// regression test can prove a reorgable log query is never answered
        /// from a pre-reorg cache entry.
        fn cached_provider(
            script: impl Fn(u64, u64, usize) -> Result<Vec<Log>, (i64, String)> + Send + Sync + 'static,
        ) -> (AlloyProvider, RecordedRanges) {
            let requests = Arc::new(Mutex::new(VecDeque::new()));
            let stub = Self {
                script: Arc::new(script),
                requests: Arc::clone(&requests),
            };
            let client = ClientBuilder::default().transport(stub, true);
            let inner = ProviderBuilder::default()
                .with_default_caching()
                .connect_client(client)
                .erased();
            (
                AlloyProvider::from_provider(Arc::new(inner) as Arc<dyn Provider<Ethereum>>),
                requests,
            )
        }

        fn requested_range(req: &SerializedRequest) -> (u64, u64, usize) {
            let raw = req.params().expect("eth_getLogs params");
            let params: Value = serde_json::from_str(raw.get()).expect("params json");
            let filter = params.get(0).expect("filter object");
            let parse = |field: &str| -> u64 {
                let text = filter
                    .get(field)
                    .and_then(Value::as_str)
                    .expect("block quantity string");
                let digits = text.strip_prefix("0x").expect("0x-prefixed block quantity");
                u64::from_str_radix(digits, 16).expect("hex block quantity")
            };
            let address_count = match filter.get("address") {
                Some(Value::String(_)) => 1,
                Some(Value::Array(addresses)) => addresses.len(),
                _ => 0,
            };
            (parse("fromBlock"), parse("toBlock"), address_count)
        }

        fn respond(&self, req: &SerializedRequest) -> Response {
            let (from_block, to_block, address_count) = Self::requested_range(req);
            self.requests
                .lock()
                .unwrap()
                .push_back((from_block, to_block, address_count));
            let payload = match (self.script)(from_block, to_block, address_count) {
                Ok(logs) => ResponsePayload::Success(
                    serde_json::value::to_raw_value(&logs).expect("logs encode"),
                ),
                Err((code, message)) => ResponsePayload::Failure(ErrorPayload {
                    code,
                    message: message.into(),
                    data: None,
                }),
            };
            Response {
                id: req.id().clone(),
                payload,
            }
        }
    }

    impl tower::Service<RequestPacket> for ScriptedLogsStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                match req {
                    RequestPacket::Single(one) => Ok(ResponsePacket::Single(stub.respond(&one))),
                    RequestPacket::Batch(many) => Ok(ResponsePacket::Batch(
                        many.iter().map(|one| stub.respond(one)).collect(),
                    )),
                }
            })
        }
    }

    fn log_at(block: u64, log_index: u64) -> Log {
        Log {
            block_number: Some(block),
            log_index: Some(log_index),
            ..Default::default()
        }
    }

    /// A numeric `eth_getLogs` range is reorgable: a post-reorg repeat of the
    /// same filter must ask the node again rather than replay the pre-reorg
    /// log set from alloy's request-keyed cache.
    #[tokio::test]
    async fn get_logs_never_replays_a_pre_reorg_numeric_cache_entry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let script_calls = Arc::clone(&calls);
        let (provider, requests) = ScriptedLogsStub::cached_provider(move |from, _to, _| {
            let n = script_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![log_at(from, u64::try_from(n + 1).unwrap())])
        });
        let filter = LogFilter::new(100, 100, None, None).expect("valid filter");

        let first = provider.get_logs(&filter).await.expect("first read");
        assert_eq!(
            first.iter().map(|log| log.log_index).collect::<Vec<_>>(),
            vec![Some(1)],
            "the first read is the pre-reorg header"
        );

        let second = provider.get_logs(&filter).await.expect("second read");
        assert_eq!(
            second.iter().map(|log| log.log_index).collect::<Vec<_>>(),
            vec![Some(2)],
            "a repeated numeric getLogs must re-read the node after a reorg"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            2,
            "both reads reached the node; the post-reorg read was not served from cache"
        );
    }

    #[test]
    fn result_cap_markers_match_node_cap_messages_only() {
        for message in [
            "query exceeds max results 20000, retry with the range 100-1499",
            "too many results for this query",
            "query returned more than 10000 results",
            "response size exceeds limit",
            "block range is too large",
        ] {
            let error = ProviderError::RpcError {
                code: -32602,
                message: message.to_string(),
            };
            assert!(is_log_result_cap_error(&error), "cap marker: {message}");
        }
        for message in [
            "missing trie node deadbeef",
            "method not found",
            "execution reverted",
            "block range not available",
        ] {
            let error = ProviderError::RpcError {
                code: -32000,
                message: message.to_string(),
            };
            assert!(!is_log_result_cap_error(&error), "not cap: {message}");
        }
    }

    #[test]
    fn address_cap_markers_match_node_cap_messages_only() {
        for message in [
            "query exceeds max addresses 1000",
            "too many addresses for this filter",
            "address limit exceeded",
            "maximum number of addresses is 1000",
            "A maximum of 10 addresses is allowed. No limit on a dedicated node: https://www.allnodes.com/publicnode",
        ] {
            let error = ProviderError::RpcError {
                code: -32602,
                message: message.to_string(),
            };
            assert!(is_log_address_cap_error(&error), "address cap: {message}");
            assert!(
                !is_log_result_cap_error(&error),
                "not a result cap: {message}"
            );
        }
        for message in [
            "query exceeds max results 20000",
            "method not found",
            "missing trie node deadbeef",
        ] {
            let error = ProviderError::RpcError {
                code: -32602,
                message: message.to_string(),
            };
            assert!(
                !is_log_address_cap_error(&error),
                "not address cap: {message}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_logs_chunked_splits_result_cap_children_and_sorts() {
        let (provider, requests) = ScriptedLogsStub::provider(|from, to, _addresses| {
            if from == 100 && to == 2_099 {
                return Err((
                    -32_602,
                    "query exceeds max results 20000, retry with the range 100-1499".to_string(),
                ));
            }
            Ok(vec![log_at(to, 0), log_at(from, 1), log_at(from, 2)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 2_000).with_concurrency(1);

        let logs = fetcher
            .fetch_logs_chunked(100, 2_099, None, None)
            .await
            .expect("the split children supply every log");

        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![(100, 2_099, 0), (100, 1_099, 0), (1_100, 2_099, 0)],
            "the parent cap error splits into both halves once"
        );
        let pairs: Vec<(u64, u64)> = logs
            .iter()
            .map(|log| (log.block_number.unwrap(), log.log_index.unwrap()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (100, 1),
                (100, 2),
                (1_099, 0),
                (1_100, 1),
                (1_100, 2),
                (2_099, 0),
            ],
            "split child logs are sorted deterministically by (block, log_index)"
        );
    }

    #[tokio::test]
    async fn fetch_logs_chunked_recursively_splits_nested_cap_errors() {
        let (provider, requests) = ScriptedLogsStub::provider(|from, to, _addresses| {
            if to - from + 1 > 2 {
                return Err((-32_602, "query exceeds max results 20000".to_string()));
            }
            Ok(vec![log_at(to, 0), log_at(from, 0)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 8).with_concurrency(1);

        let logs = fetcher
            .fetch_logs_chunked(0, 7, None, None)
            .await
            .expect("nested splits reach two-block leaves");

        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![
                (0, 7, 0),
                (0, 3, 0),
                (0, 1, 0),
                (2, 3, 0),
                (4, 7, 0),
                (4, 5, 0),
                (6, 7, 0),
            ],
            "each cap error splits its own range until children succeed"
        );
        let blocks: Vec<u64> = logs.iter().map(|log| log.block_number.unwrap()).collect();
        assert_eq!(blocks, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    }

    #[tokio::test]
    async fn fetch_logs_chunked_single_block_cap_error_propagates_once() {
        let (provider, requests) = ScriptedLogsStub::provider(|_from, _to, _addresses| {
            Err((-32_602, "query exceeds max results 20000".to_string()))
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 2_000).with_concurrency(1);

        let error = fetcher
            .fetch_logs_chunked(100, 101, None, None)
            .await
            .expect_err("a single-block cap failure is not silently dropped");

        match error {
            ProviderError::RpcError { code, message } => {
                assert_eq!(code, -32_602);
                assert!(message.contains("query exceeds max results 20000"));
            }
            other => panic!("expected unchanged RpcError, got {other:?}"),
        }
        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![(100, 101, 0), (100, 100, 0)],
            "the failing single-block range is requested exactly once"
        );
    }

    #[tokio::test]
    async fn fetch_logs_chunked_does_not_split_non_cap_errors() {
        let (provider, requests) = ScriptedLogsStub::provider(|_from, _to, _addresses| {
            Err((-32_601, "method not found".to_string()))
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 2_000).with_concurrency(1);

        let error = fetcher
            .fetch_logs_chunked(100, 299, None, None)
            .await
            .expect_err("non-cap RPC errors keep their existing behavior");

        assert!(matches!(
            error,
            ProviderError::RpcError { code: -32_601, .. }
        ));
        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![(100, 299, 0)],
            "a non-cap error is not narrowed or retried as a split"
        );
    }

    fn addresses(count: usize) -> Vec<String> {
        (0_u64..count as u64)
            .map(|i| {
                let mut bytes = [0_u8; 20];
                bytes[12..].copy_from_slice(&i.to_be_bytes());
                Address::from_slice(&bytes).to_checksum(None)
            })
            .collect()
    }

    #[tokio::test]
    async fn fetch_logs_chunked_chunks_addresses_at_the_default_cap() {
        let (provider, requests) = ScriptedLogsStub::provider(|_from, _to, address_count| {
            assert!(
                address_count <= DEFAULT_MAX_ADDRESSES_PER_FILTER,
                "a chunk over the default cap was sent: {address_count}"
            );
            Ok(vec![log_at(1, address_count as u64)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 2_000).with_concurrency(1);

        let logs = fetcher
            .fetch_logs_chunked(1, 1, Some(addresses(1_001)), None)
            .await
            .expect("proactive address chunks avoid the node cap");

        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![(1, 1, 1_000), (1, 1, 1)],
            "addresses over 1000 are split before the first request"
        );
        let indices: Vec<u64> = logs
            .iter()
            .map(|log| log.log_index.expect("log index"))
            .collect();
        assert_eq!(indices, vec![1, 1_000], "chunk logs sort deterministically");
    }

    #[tokio::test]
    async fn fetch_logs_chunked_splits_address_cap_children() {
        let (provider, requests) = ScriptedLogsStub::provider(|_from, _to, address_count| {
            if address_count > 1 {
                return Err((-32_602, "query exceeds max addresses 1".to_string()));
            }
            Ok(vec![log_at(100, address_count as u64)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 2_000).with_concurrency(1);

        let logs = fetcher
            .fetch_logs_chunked(100, 100, Some(addresses(4)), None)
            .await
            .expect("the address-cap error splits down to singletons");

        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![
                (100, 100, 4),
                (100, 100, 2),
                (100, 100, 1),
                (100, 100, 1),
                (100, 100, 2),
                (100, 100, 1),
                (100, 100, 1),
            ],
            "each address-cap refusal splits the address set in half"
        );
        assert_eq!(logs.len(), 4, "every leaf supplies its log");
    }

    #[tokio::test]
    async fn fetch_logs_chunked_splits_publicnode_address_cap_refusal() {
        let (provider, requests) = ScriptedLogsStub::provider(|_from, _to, address_count| {
            if address_count > 2 {
                return Err((
                    -32_602,
                    "A maximum of 2 addresses is allowed. No limit on a dedicated node: https://www.allnodes.com/publicnode"
                        .to_string(),
                ));
            }
            Ok(vec![log_at(100, address_count as u64)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 2_000).with_concurrency(1);

        let logs = fetcher
            .fetch_logs_chunked(100, 100, Some(addresses(4)), None)
            .await
            .expect("the PublicNode address-cap refusal splits the address set");

        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![(100, 100, 4), (100, 100, 2), (100, 100, 2)],
            "the PublicNode cap wording is recognized as an address-cap refusal"
        );
        assert_eq!(logs.len(), 2, "every leaf supplies its log");
    }

    #[tokio::test]
    async fn fetch_logs_chunked_single_address_cap_error_propagates_once() {
        let (provider, requests) = ScriptedLogsStub::provider(|_from, _to, _addresses| {
            Err((-32_602, "query exceeds max addresses 0".to_string()))
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 2_000).with_concurrency(1);

        let error = fetcher
            .fetch_logs_chunked(100, 100, Some(addresses(1)), None)
            .await
            .expect_err("a singleton address cap failure is not dropped");

        assert!(matches!(
            error,
            ProviderError::RpcError { code: -32_602, .. }
        ));
        let recorded: Vec<(u64, u64, usize)> = requests.lock().unwrap().iter().copied().collect();
        assert_eq!(
            recorded,
            vec![(100, 100, 1)],
            "the singleton request is tried exactly once"
        );
    }

    // ── Streaming API test support ─────────────────────────────────────

    use std::ops::ControlFlow;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    type StreamLogsScript = dyn Fn(u64, u64, usize) -> StreamLogsReply + Send + Sync;
    type StreamHeaderScript = dyn Fn(u64) -> Option<(B256, B256)> + Send + Sync;

    #[derive(Clone)]
    struct StreamLogsReply {
        result: Result<Vec<Log>, (i64, String)>,
        delay_ms: u64,
        hang: bool,
    }

    impl StreamLogsReply {
        fn logs(logs: Vec<Log>) -> Self {
            Self {
                result: Ok(logs),
                delay_ms: 0,
                hang: false,
            }
        }

        fn error(code: i64, message: &str) -> Self {
            Self {
                result: Err((code, message.to_string())),
                delay_ms: 0,
                hang: false,
            }
        }

        fn delayed(mut self, delay_ms: u64) -> Self {
            self.delay_ms = delay_ms;
            self
        }

        fn hanging() -> Self {
            Self {
                result: Ok(Vec::new()),
                delay_ms: 0,
                hang: true,
            }
        }
    }

    fn stream_hash(block: u64) -> B256 {
        let mut bytes = [0_u8; 32];
        bytes[0] = 0xa5;
        bytes[24..].copy_from_slice(&block.to_be_bytes());
        B256::from(bytes)
    }

    fn stream_parent_hash(block: u64) -> B256 {
        if block == 0 {
            B256::ZERO
        } else {
            stream_hash(block - 1)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum StreamRequest {
        Logs(u64, u64, usize),
        Block(u64),
        ChainId,
    }

    struct ActiveGuard {
        active: Arc<AtomicUsize>,
    }

    impl ActiveGuard {
        fn enter(active: Arc<AtomicUsize>, max_active: &AtomicUsize) -> Self {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            Self { active }
        }
    }

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[derive(Clone)]
    struct StreamingStub {
        logs_script: Arc<StreamLogsScript>,
        header_script: Arc<StreamHeaderScript>,
        requests: Arc<Mutex<Vec<StreamRequest>>>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    impl StreamingStub {
        fn provider(
            logs_script: impl Fn(u64, u64, usize) -> StreamLogsReply + Send + Sync + 'static,
            header_script: impl Fn(u64) -> Option<(B256, B256)> + Send + Sync + 'static,
        ) -> (AlloyProvider, Self) {
            let stub = Self {
                logs_script: Arc::new(logs_script),
                header_script: Arc::new(header_script),
                requests: Arc::new(Mutex::new(Vec::new())),
                active: Arc::new(AtomicUsize::new(0)),
                max_active: Arc::new(AtomicUsize::new(0)),
            };
            let client = ClientBuilder::default().transport(stub.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            (AlloyProvider::from_provider(Arc::new(root)), stub)
        }

        fn with_block_chain(
            logs_script: impl Fn(u64, u64, usize) -> StreamLogsReply + Send + Sync + 'static,
        ) -> (AlloyProvider, Self) {
            Self::provider(logs_script, |number| {
                Some((stream_hash(number), stream_parent_hash(number)))
            })
        }

        fn log_requests(&self) -> Vec<(u64, u64, usize)> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter_map(|request| match request {
                    StreamRequest::Logs(from, to, addresses) => Some((*from, *to, *addresses)),
                    _ => None,
                })
                .collect()
        }

        fn block_requests(&self) -> Vec<u64> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter_map(|request| match request {
                    StreamRequest::Block(number) => Some(*number),
                    _ => None,
                })
                .collect()
        }

        fn max_active(&self) -> usize {
            self.max_active.load(Ordering::SeqCst)
        }

        fn active(&self) -> usize {
            self.active.load(Ordering::SeqCst)
        }
    }

    fn stream_request_range(req: &SerializedRequest) -> (u64, u64, usize) {
        let raw = req.params().expect("eth_getLogs params");
        let params: Value = serde_json::from_str(raw.get()).expect("params json");
        let filter = params.get(0).expect("filter object");
        let parse = |field: &str| -> u64 {
            let text = filter
                .get(field)
                .and_then(Value::as_str)
                .expect("block quantity string");
            let digits = text.strip_prefix("0x").expect("0x-prefixed block quantity");
            u64::from_str_radix(digits, 16).expect("hex block quantity")
        };
        let address_count = match filter.get("address") {
            Some(Value::String(_)) => 1,
            Some(Value::Array(addresses)) => addresses.len(),
            _ => 0,
        };
        (parse("fromBlock"), parse("toBlock"), address_count)
    }

    fn stream_request_block(req: &SerializedRequest) -> u64 {
        let raw = req.params().expect("eth_getBlockByNumber params");
        let params: Value = serde_json::from_str(raw.get()).expect("params json");
        let text = params
            .get(0)
            .and_then(Value::as_str)
            .expect("block tag string");
        let digits = text.strip_prefix("0x").expect("0x-prefixed block tag");
        u64::from_str_radix(digits, 16).expect("hex block tag")
    }

    async fn stream_respond(req: SerializedRequest, stub: StreamingStub) -> Response {
        let method = req.method().to_string();
        let payload = match method.as_str() {
            "eth_chainId" => {
                stub.requests.lock().unwrap().push(StreamRequest::ChainId);
                ResponsePayload::Success(
                    serde_json::value::to_raw_value(&serde_json::json!("0x1"))
                        .expect("chain id encode"),
                )
            }
            "eth_getLogs" => {
                let (from_block, to_block, address_count) = stream_request_range(&req);
                stub.requests.lock().unwrap().push(StreamRequest::Logs(
                    from_block,
                    to_block,
                    address_count,
                ));
                let reply = (stub.logs_script)(from_block, to_block, address_count);
                if reply.delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(reply.delay_ms)).await;
                }
                if reply.hang {
                    std::future::pending::<()>().await;
                }
                match reply.result {
                    Ok(logs) => ResponsePayload::Success(
                        serde_json::value::to_raw_value(&logs).expect("logs encode"),
                    ),
                    Err((code, message)) => ResponsePayload::Failure(ErrorPayload {
                        code,
                        message: message.into(),
                        data: None,
                    }),
                }
            }
            "eth_getBlockByNumber" => {
                let number = stream_request_block(&req);
                stub.requests
                    .lock()
                    .unwrap()
                    .push(StreamRequest::Block(number));
                match (stub.header_script)(number) {
                    Some((hash, parent)) => ResponsePayload::Success(
                        serde_json::value::to_raw_value(&serde_json::json!({
                            "number": format!("0x{number:x}"),
                            "hash": hash,
                            "parentHash": parent,
                        }))
                        .expect("header encode"),
                    ),
                    None => ResponsePayload::Success(
                        serde_json::value::to_raw_value(&Value::Null).expect("null encode"),
                    ),
                }
            }
            other => panic!("unexpected streaming stub method: {other}"),
        };
        Response {
            id: req.id().clone(),
            payload,
        }
    }

    impl tower::Service<RequestPacket> for StreamingStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let guard = ActiveGuard::enter(Arc::clone(&stub.active), &stub.max_active);
                let response = match req {
                    RequestPacket::Single(one) => {
                        ResponsePacket::Single(stream_respond(one, stub.clone()).await)
                    }
                    RequestPacket::Batch(many) => {
                        let mut responses = Vec::with_capacity(many.len());
                        for one in many {
                            responses.push(stream_respond(one, stub.clone()).await);
                        }
                        ResponsePacket::Batch(responses)
                    }
                };
                drop(guard);
                Ok(response)
            })
        }
    }

    #[tokio::test]
    async fn stream_logs_orders_chunks_despite_out_of_order_completion() {
        let (provider, stub) = StreamingStub::with_block_chain(|from, to, _addresses| {
            let reply =
                StreamLogsReply::logs(vec![log_at(to, 1), log_at(from, 0), log_at(from, 2)]);
            if from == 100 {
                reply.delayed(30)
            } else {
                reply
            }
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 10).with_concurrency(2);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 119, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("the scripted provider answers every chunk");

        assert_eq!(chunks.len(), 2, "two bounded block chunks are yielded");
        assert_eq!((chunks[0].from_block(), chunks[0].to_block()), (100, 109));
        assert_eq!((chunks[1].from_block(), chunks[1].to_block()), (110, 119));
        let first_logs: Vec<(u64, u64)> = chunks[0]
            .logs()
            .iter()
            .map(|log| (log.block_number.unwrap(), log.log_index.unwrap()))
            .collect();
        assert_eq!(
            first_logs,
            vec![(100, 0), (100, 2), (109, 1)],
            "the chunk is canonical-sorted even when the provider returned it out of order"
        );
        assert_eq!(
            chunks[0].last_block().block_hash(),
            stream_hash(109),
            "the envelope closes at the last block's canonical hash"
        );
        assert_eq!(
            chunks[1].first_block().parent_hash(),
            stream_hash(109),
            "the next chunk's first block links to the previous chunk's last block"
        );
        assert!(
            chunks[1].continues_from(&chunks[0]).is_ok(),
            "contiguous chunks form one canonical ancestry"
        );
        let mut requested = stub.log_requests();
        requested.sort_unstable();
        assert_eq!(requested, vec![(100, 109, 0), (110, 119, 0)]);
        assert_eq!(
            chunks[0].first_block().parent_hash(),
            stream_hash(99),
            "the first chunk's first block names its own parent"
        );
    }

    #[tokio::test]
    async fn stream_logs_merges_result_cap_split_children_in_canonical_order() {
        let (provider, stub) = StreamingStub::with_block_chain(|from, to, _addresses| {
            if from == 100 && to == 109 {
                return StreamLogsReply::error(
                    -32_602,
                    "query exceeds max results 20000, retry with the range 100-104",
                );
            }
            if from == 100 {
                StreamLogsReply::logs(vec![log_at(104, 2), log_at(100, 4), log_at(100, 1)])
            } else {
                StreamLogsReply::logs(vec![log_at(105, 0), log_at(104, 1)])
            }
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 10).with_concurrency(1);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 109, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("the split children supply every log");

        assert_eq!(chunks.len(), 1, "the top-level range stays one envelope");
        let pairs: Vec<(u64, u64)> = chunks[0]
            .logs()
            .iter()
            .map(|log| (log.block_number.unwrap(), log.log_index.unwrap()))
            .collect();
        assert_eq!(
            pairs,
            vec![(100, 1), (100, 4), (104, 1), (104, 2), (105, 0)]
        );
        assert_eq!(
            stub.log_requests(),
            vec![(100, 109, 0), (100, 104, 0), (105, 109, 0)],
            "the parent cap error splits into both halves once"
        );
        assert_eq!(chunks[0].first_block().block_hash(), stream_hash(100));
        assert_eq!(chunks[0].last_block().block_hash(), stream_hash(109));
    }

    #[tokio::test]
    async fn stream_logs_address_cap_interleaves_over_1000_addresses() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (provider, stub) = StreamingStub::with_block_chain(move |_from, _to, address_count| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            match (call, address_count) {
                (0, 1_000) => StreamLogsReply::logs(vec![log_at(100, 10)]),
                (1, 1_000) => StreamLogsReply::logs(vec![log_at(100, 5)]),
                (2, 1) => StreamLogsReply::logs(vec![]),
                other => panic!("unexpected address chunk: {other:?}"),
            }
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 10).with_concurrency(1);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 100, Some(addresses(2_001)), None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("the proactive address chunks merge into one chunk");

        assert_eq!(
            stub.log_requests(),
            vec![(100, 100, 1_000), (100, 100, 1_000), (100, 100, 1)],
            "addresses over 1000 are split before the first request"
        );
        assert_eq!(chunks.len(), 1);
        let indices: Vec<u64> = chunks[0]
            .logs()
            .iter()
            .map(|log| log.log_index.unwrap())
            .collect();
        assert_eq!(
            indices,
            vec![5, 10],
            "the second address chunk's lower log_index merges before the first chunk's"
        );
    }

    #[tokio::test]
    async fn stream_logs_splits_address_cap_children() {
        let (provider, stub) = StreamingStub::with_block_chain(|_from, _to, address_count| {
            if address_count > 1 {
                return StreamLogsReply::error(-32_602, "query exceeds max addresses 1");
            }
            StreamLogsReply::logs(vec![log_at(100, address_count as u64)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 10).with_concurrency(1);

        let mut logs = Vec::new();
        fetcher
            .stream_logs(100, 100, Some(addresses(4)), None, |chunk| {
                logs.extend(chunk.into_logs());
                ControlFlow::Continue(())
            })
            .await
            .expect("the address-cap error splits down to singletons");

        assert_eq!(
            stub.log_requests(),
            vec![
                (100, 100, 4),
                (100, 100, 2),
                (100, 100, 1),
                (100, 100, 1),
                (100, 100, 2),
                (100, 100, 1),
                (100, 100, 1),
            ],
            "each address-cap refusal splits the address set in half"
        );
        assert_eq!(logs.len(), 4, "every leaf supplies its log");
    }

    #[tokio::test]
    async fn stream_logs_splits_block_range_when_branch_fanout_exceeds_budget() {
        let (provider, _stub) = StreamingStub::with_block_chain(|from, to, _addresses| {
            if from < to {
                return StreamLogsReply::error(-32_602, "query exceeds max results 20000");
            }
            StreamLogsReply::logs(vec![log_at(from, 0)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 4)
            .with_concurrency(1)
            .with_merge_budget(2, 100);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 103, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("the oversized fan-out range splits into two fitting units");

        let spans: Vec<(u64, u64)> = chunks
            .iter()
            .map(|chunk| (chunk.from_block(), chunk.to_block()))
            .collect();
        assert_eq!(
            spans,
            vec![(100, 101), (102, 103)],
            "the block range is split proactively when its fan-out exceeds the branch budget"
        );
        assert!(chunks[1].continues_from(&chunks[0]).is_ok());
    }

    #[tokio::test]
    async fn stream_logs_bounds_in_flight_window_and_merged_logs_budget() {
        let (provider, stub) = StreamingStub::with_block_chain(|from, to, _addresses| {
            let mut logs = Vec::new();
            for block in from..=to {
                for index in 0..3 {
                    logs.push(log_at(block, index));
                }
            }
            StreamLogsReply::logs(logs).delayed(10)
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 4)
            .with_concurrency(2)
            .with_merge_budget(8, 4);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 107, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("the budget splits oversized ranges down to single blocks");

        assert_eq!(
            chunks.len(),
            8,
            "every single-block unit fits the log budget"
        );
        for (offset, chunk) in chunks.iter().enumerate() {
            let expected = 100 + offset as u64;
            assert_eq!((chunk.from_block(), chunk.to_block()), (expected, expected));
            assert_eq!(chunk.logs().len(), 3);
            assert!(chunk.logs().len() <= 4, "no chunk exceeds max_merged_logs");
            if offset > 0 {
                assert!(chunk.continues_from(&chunks[offset - 1]).is_ok());
            }
        }
        assert_eq!(
            stub.max_active(),
            2,
            "the in-flight window never exceeds the configured concurrency and uses both slots"
        );
    }

    #[tokio::test]
    async fn stream_logs_early_stop_aborts_in_flight_work() {
        let (provider, stub) = StreamingStub::with_block_chain(|from, _to, _addresses| {
            if from == 100 {
                StreamLogsReply::logs(vec![log_at(100, 0)])
            } else {
                StreamLogsReply::hanging()
            }
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 1).with_concurrency(2);

        let mut seen = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            fetcher.stream_logs(100, 102, None, None, |chunk| {
                seen.push(chunk.from_block());
                ControlFlow::Break(())
            }),
        )
        .await
        .expect("early stop returns promptly");
        result.expect("early stop is an Ok return");

        assert_eq!(seen, vec![100]);
        assert_eq!(
            stub.active(),
            0,
            "the aborted in-flight request released its slot before return"
        );
        assert!(
            !stub.log_requests().iter().any(|(from, _, _)| *from == 102),
            "no new range is spawned after the callback stops the stream"
        );
    }

    #[tokio::test]
    async fn stream_logs_propagates_provider_error_and_stops_other_work() {
        let (provider, stub) = StreamingStub::with_block_chain(|from, _to, _addresses| {
            if from == 100 {
                StreamLogsReply::error(-32_601, "method not found")
            } else {
                StreamLogsReply::hanging()
            }
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 1).with_concurrency(2);

        let error = tokio::time::timeout(
            Duration::from_secs(2),
            fetcher.stream_logs(100, 101, None, None, |_chunk| ControlFlow::Continue(())),
        )
        .await
        .expect("the provider error returns promptly")
        .expect_err("a non-cap provider error propagates");

        match error {
            ProviderError::RpcError { code, message } => {
                assert_eq!(code, -32_601);
                assert!(message.contains("method not found"));
            }
            other => panic!("expected the unchanged RpcError, got {other:?}"),
        }
        assert_eq!(stub.active(), 0, "the sibling in-flight request is aborted");
    }

    #[tokio::test]
    async fn stream_logs_empty_chunks_carry_canonical_lineage_continuity() {
        let (provider, stub) =
            StreamingStub::with_block_chain(|_from, _to, _addresses| StreamLogsReply::logs(vec![]));
        let fetcher = LogFetcher::new(Arc::new(provider), 10).with_concurrency(1);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 119, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("empty ranges still produce lineage-bearing envelopes");

        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|chunk| chunk.logs().is_empty()));
        assert_eq!(chunks[0].first_block().block_hash(), stream_hash(100));
        assert_eq!(chunks[0].last_block().block_hash(), stream_hash(109));
        assert_eq!(chunks[1].first_block().block_hash(), stream_hash(110));
        assert_eq!(
            chunks[1].first_block().parent_hash(),
            stream_hash(109),
            "the empty second chunk links to the first chunk's last block"
        );
        assert!(chunks[1].continues_from(&chunks[0]).is_ok());
        let mut boundaries = stub.block_requests();
        boundaries.sort_unstable();
        assert_eq!(boundaries, vec![100, 109, 110, 119]);
    }

    #[tokio::test]
    async fn stream_logs_changed_boundary_is_observable_by_continuity_check() {
        let (provider, _stub) = StreamingStub::provider(
            |_from, _to, _addresses| StreamLogsReply::logs(vec![]),
            |number| {
                let parent = if number == 110 {
                    stream_hash(108)
                } else {
                    stream_parent_hash(number)
                };
                Some((stream_hash(number), parent))
            },
        );
        let fetcher = LogFetcher::new(Arc::new(provider), 10).with_concurrency(1);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 119, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("the envelopes are emitted with the changed boundary evidence");

        let error = chunks[1]
            .continues_from(&chunks[0])
            .expect_err("the changed parent hash breaks the chunk ancestry");
        assert!(matches!(
            error,
            AnchorLinkError::ParentHashMismatch { expected, actual }
                if expected == stream_hash(109) && actual == stream_hash(108)
        ));
    }

    #[tokio::test]
    async fn stream_logs_missing_boundary_header_is_an_error() {
        let (provider, _stub) = StreamingStub::provider(
            |_from, _to, _addresses| StreamLogsReply::logs(vec![]),
            |number| {
                if number == 109 {
                    None
                } else {
                    Some((stream_hash(number), stream_parent_hash(number)))
                }
            },
        );
        let fetcher = LogFetcher::new(Arc::new(provider), 10).with_concurrency(1);

        let error = fetcher
            .stream_logs(100, 109, None, None, |_chunk| ControlFlow::Continue(()))
            .await
            .expect_err("an unanchored boundary is refused");

        assert!(matches!(
            error,
            ProviderError::InvalidResponse { message }
                if message.contains("block 109")
        ));
    }

    #[tokio::test]
    async fn stream_logs_anchors_genesis_block_zero() {
        let (provider, _stub) =
            StreamingStub::with_block_chain(|_from, _to, _addresses| StreamLogsReply::logs(vec![]));
        let fetcher = LogFetcher::new(Arc::new(provider), 1).with_concurrency(1);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(0, 1, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("block 0's zero parent hash is a valid genesis boundary");

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].first_block().block_number(), 0);
        assert_eq!(chunks[0].first_block().block_hash(), stream_hash(0));
        assert_eq!(chunks[0].first_block().parent_hash(), B256::ZERO);
        assert_eq!(chunks[1].first_block().parent_hash(), stream_hash(0));
        assert!(chunks[1].continues_from(&chunks[0]).is_ok());
    }

    #[tokio::test]
    async fn stream_logs_bounds_ready_buffer_while_leading_chunk_is_slow() {
        let (provider, stub) = StreamingStub::with_block_chain(|from, _to, _addresses| {
            let reply = StreamLogsReply::logs(vec![log_at(from, 0)]);
            if from == 100 {
                reply.delayed(40)
            } else {
                reply
            }
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 1).with_concurrency(2);

        let mut chunks = Vec::new();
        let mut emitted = 0usize;
        let mut peak_outstanding = 0usize;
        fetcher
            .stream_logs(100, 109, None, None, |chunk| {
                chunks.push(chunk);
                emitted += 1;
                let issued = stub.log_requests().len();
                peak_outstanding = peak_outstanding.max(issued.saturating_sub(emitted));
                ControlFlow::Continue(())
            })
            .await
            .expect("the slow leading chunk still streams the whole range in order");

        assert_eq!(chunks.len(), 10);
        let spans: Vec<u64> = chunks.iter().map(LogChunk::from_block).collect();
        assert_eq!(spans, (100..=109).collect::<Vec<_>>());
        assert!(
            peak_outstanding <= 2,
            "completed-but-unemitted chunks stay within the configured window, peak={peak_outstanding}"
        );
    }

    #[tokio::test]
    async fn stream_logs_irreducible_single_block_may_exceed_merge_budget() {
        let (provider, _stub) = StreamingStub::with_block_chain(|_from, _to, _addresses| {
            StreamLogsReply::logs(vec![log_at(100, 0), log_at(100, 1), log_at(100, 2)])
        });
        let fetcher = LogFetcher::new(Arc::new(provider), 10)
            .with_concurrency(1)
            .with_merge_budget(16, 1);

        let mut chunks = Vec::new();
        fetcher
            .stream_logs(100, 100, None, None, |chunk| {
                chunks.push(chunk);
                ControlFlow::Continue(())
            })
            .await
            .expect("an irreducible single-block range is yielded whole");

        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].logs().len(),
            3,
            "the documented single-block exception yields all logs despite max_merged_logs=1"
        );
    }
}
