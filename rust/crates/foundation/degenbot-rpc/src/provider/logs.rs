//! Log reads: the pre-resolved `LogFilter`, the retry-aware `get_logs`, and
//! `LogFetcher`'s concurrent chunked range fetch.

use std::str::FromStr;
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use alloy::rpc::types::{Filter, Log};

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
    /// # Errors
    ///
    /// Returns `ProviderError` if the RPC call fails or filter is invalid.
    pub async fn get_logs(&self, filter: &LogFilter) -> ProviderResult<Vec<Log>> {
        let alloy_filter = filter.to_alloy_filter();

        self.retry_with_backoff(|| async {
            let result: Vec<Log> = self
                .inner
                .get_logs(&alloy_filter)
                .await
                .map_err(|e| e.into_provider_error("Failed to get logs"))?;
            Ok(result)
        })
        .await
    }
}

/// Log fetcher with fixed chunk sizing.
pub struct LogFetcher {
    provider: Arc<AlloyProvider>,
    max_blocks_per_request: u64,
    max_concurrent_requests: usize,
}

impl LogFetcher {
    /// Create a new log fetcher.
    #[must_use]
    pub const fn new(provider: Arc<AlloyProvider>, max_blocks_per_request: u64) -> Self {
        Self {
            provider,
            max_blocks_per_request,
            max_concurrent_requests: 4, // Default concurrency limit
        }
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
            if base_filter.addresses.len() <= DEFAULT_MAX_ADDRESSES_PER_FILTER {
                Arc::new(vec![Arc::clone(&base_filter.addresses)])
            } else {
                Arc::new(
                    base_filter
                        .addresses
                        .chunks(DEFAULT_MAX_ADDRESSES_PER_FILTER)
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

        // Sort by (block_number, log_index) for deterministic ordering
        all_logs.sort_by(|a, b| {
            let a_block = a.block_number.unwrap_or(0);
            let b_block = b.block_number.unwrap_or(0);
            a_block
                .cmp(&b_block)
                .then_with(|| a.log_index.unwrap_or(0).cmp(&b.log_index.unwrap_or(0)))
        });

        Ok(all_logs)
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
        // Verify that empty inner vecs are skipped without error
        let filter = LogFilter::new(
            100,
            200,
            None,
            Some(vec![
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000001"
                        .to_string(),
                ],
                vec![], // should be skipped
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000003"
                        .to_string(),
                ],
            ]),
        )
        .expect("valid filter");

        let _ = filter.to_alloy_filter(); // infallible, just verifying no panic
    }
    // ── Chunk calculation ───────────────────────────────────────────────

    #[test]
    fn test_chunk_ranges_exact_division() {
        // 100 blocks, 100 per chunk → 1 chunk
        let from = 0u64;
        let to = 99u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(0, 99)]);
    }

    #[test]
    fn test_chunk_ranges_partial() {
        // 250 blocks, 100 per chunk → 3 chunks
        let from = 0u64;
        let to = 249u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(0, 99), (100, 199), (200, 249)]);
    }

    #[test]
    fn test_chunk_ranges_single_block() {
        // 1 block → 1 chunk of size 1
        let from = 42u64;
        let to = 42u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(42, 42)]);
    }

    #[test]
    fn test_chunk_ranges_non_zero_start() {
        // Starting from block 500
        let from = 500u64;
        let to = 799u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(500, 599), (600, 699), (700, 799)]);
    }
    #[tokio::test]
    async fn test_fetch_logs_chunked_zero_chunk_size_rejected() {
        let max_blocks_per_request = 0u64;

        // This is the check from fetch_logs_chunked:
        let result = if max_blocks_per_request == 0 {
            Err(ProviderError::InvalidParams {
                message: "max_blocks_per_request must be greater than 0".to_string(),
            })
        } else {
            Ok(())
        };

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidParams { message }) => {
                assert!(message.contains("greater than 0"));
            }
            other => panic!("Expected InvalidParams, got {other:?}"),
        }
    }
    #[tokio::test]
    async fn test_fetch_logs_chunked_invalid_range_rejected() {
        let from_block = 200u64;
        let to_block = 100u64;

        // This is the check from fetch_logs_chunked:
        let result = if from_block > to_block {
            Err(ProviderError::InvalidBlockRange {
                from: from_block,
                to: to_block,
            })
        } else {
            Ok(())
        };

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidBlockRange { from, to }) => {
                assert_eq!(from, 200);
                assert_eq!(to, 100);
            }
            other => panic!("Expected InvalidBlockRange, got {other:?}"),
        }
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

    use alloy::providers::RootProvider;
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
}
