//! Log reads: the pre-resolved `LogFilter`, the retry-aware `get_logs`, and
//! `LogFetcher`'s concurrent chunked range fetch.

use std::str::FromStr;
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use alloy::rpc::json_rpc::ErrorPayload;
use alloy::rpc::types::{Filter, Log};
use alloy::transports::{RpcError, TransportErrorKind};

use degenbot_core::errors::{ProviderError, ProviderResult};

use super::AlloyProvider;
use crate::error_class::{is_json_rpc_rate_limit_response, IntoProviderError};

/// Maximum allowed concurrent requests in `LogFetcher`.
///
/// Prevents file-descriptor exhaustion and RPC rate-limit bans from
/// spawning thousands of simultaneous connections.
const MAX_CONCURRENT_REQUESTS_CAP: usize = 32;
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

/// Outcome of one [`AlloyProvider::get_logs_once`] attempt.
///
/// The replay scanner owns the retry/tiling policy; this outcome only
/// classifies the single attempt's result. `RpcFault` preserves the server's
/// numeric JSON-RPC code and message verbatim — including PublicNode's
/// `retry with the range a-b` hint text and range-cap (`-32701`) messages —
/// so the scanner can parse the hint from the message and branch on the code.
/// `RateLimited` covers HTTP 429 and JSON-RPC rate-limit responses.
/// `Transient` covers HTTP 5xx/408, timeouts, and every other transport or
/// decoding failure. No variant carries an endpoint URL or transport error
/// text: classification reads structured fields only, never `Display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogRangeOutcome {
    /// The range answered; logs in node-returned order.
    Logs(Vec<Log>),
    /// The node returned a JSON-RPC error (or a non-retryable HTTP status
    /// whose body carried one). `code` is the numeric JSON-RPC code (for a
    /// bare HTTP status, the HTTP status code) and `message` the server's
    /// message text.
    RpcFault {
        /// The JSON-RPC error code, or the HTTP status when no JSON-RPC
        /// error body was present.
        code: i64,
        /// The server's error message (retry-hint text included).
        message: String,
    },
    /// Rate limited: HTTP 429 or a JSON-RPC rate-limit response.
    RateLimited,
    /// A transient failure (5xx, timeout, transport, undecodable body):
    /// the same range may succeed on a later attempt.
    Transient,
}

impl LogRangeOutcome {
    /// Estimated serialized response bytes for throughput accounting. The
    /// estimate covers the returned log array, not the JSON-RPC envelope.
    #[must_use]
    pub fn response_bytes(&self) -> u64 {
        match self {
            Self::Logs(logs) => serde_json::to_vec(logs)
                .map_or(0, |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
            Self::RpcFault { .. } | Self::RateLimited | Self::Transient => 0,
        }
    }
}

impl AlloyProvider {
    /// Fetch logs for one range in a single attempt — no internal retry.
    ///
    /// The attempt is bounded by this provider's per-call timeout, exactly as
    /// one attempt of [`Self::get_logs`] is; an elapsed timeout classifies as
    /// [`LogRangeOutcome::Transient`]. The outcome carries no endpoint URL:
    /// transport failures classify from structured fields, never from the
    /// error's `Display` text.
    pub async fn get_logs_once(&self, filter: &LogFilter) -> LogRangeOutcome {
        let alloy_filter = filter.to_alloy_filter();
        match tokio::time::timeout(self.call_timeout, self.inner.get_logs(&alloy_filter)).await {
            Ok(Ok(logs)) => LogRangeOutcome::Logs(logs),
            Ok(Err(error)) => classify_log_range_error(error),
            Err(_elapsed) => LogRangeOutcome::Transient,
        }
    }
}

/// Classify one failed `eth_getLogs` attempt into a [`LogRangeOutcome`]
/// from structured fields only — the error's `Display` is never read, so an
/// endpoint URL embedded in a transport error cannot leak into the outcome.
fn classify_log_range_error(error: RpcError<TransportErrorKind>) -> LogRangeOutcome {
    if let Some(fault) = error.as_error_resp() {
        return rpc_fault_outcome(fault.code, fault.message.clone().into_owned());
    }
    if let Some(http) = error
        .as_transport_err()
        .and_then(|kind| kind.as_http_error())
    {
        let status = http.status;
        if status == 429 {
            return LogRangeOutcome::RateLimited;
        }
        if status == 408 || (500..600).contains(&status) {
            return LogRangeOutcome::Transient;
        }
        if let Some((code, message)) = rpc_fault_from_http_body(&http.body) {
            return rpc_fault_outcome(code, message);
        }
        return LogRangeOutcome::RpcFault {
            code: i64::from(status),
            message: format!("HTTP {status}"),
        };
    }
    LogRangeOutcome::Transient
}

/// The shared JSON-RPC fault mapping: a rate-limit response is
/// [`LogRangeOutcome::RateLimited`], every other fault keeps its code and
/// message for the caller's hint/code policy.
fn rpc_fault_outcome(code: i64, message: String) -> LogRangeOutcome {
    if is_json_rpc_rate_limit_response(code, &message) {
        LogRangeOutcome::RateLimited
    } else {
        LogRangeOutcome::RpcFault { code, message }
    }
}

/// Extract a JSON-RPC fault from an HTTP error body: either a bare error
/// object or a full JSON-RPC envelope carrying one. The body is the server's
/// own error text — the same source as an HTTP-200 `ErrorResp` message — so
/// a retry hint delivered with a 4xx status survives. A non-JSON body (a
/// proxy's plain-text refusal) yields `None` and classifies by status alone.
fn rpc_fault_from_http_body(body: &str) -> Option<(i64, String)> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let fault_value = value.get("error").unwrap_or(&value);
    let fault: ErrorPayload = serde_json::from_value(fault_value.clone()).ok()?;
    Some((fault.code, fault.message.into_owned()))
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

            join_set.spawn(async move {
                // Acquire permit inside the task so all tasks can be spawned first
                let _permit = sem.acquire().await.map_err(|_| ProviderError::Other {
                    message: "Semaphore acquisition failed".to_string(),
                })?;

                // Build chunk-specific filter from the pre-resolved base
                let chunk_filter = LogFilter {
                    from_block: Some(chunk_start),
                    to_block: Some(chunk_end),
                    addresses: Arc::clone(&base_filter.addresses),
                    topics: Arc::clone(&base_filter.topics),
                };
                provider.get_logs(&chunk_filter).await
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

    // ── get_logs_once: single-attempt outcome classification ─────────
    //
    // A scripted tower transport (the accounts.rs stub shape) behind a real
    // AlloyProvider. Every test also asserts the request count: one outcome
    // must cost exactly one dispatched request, whatever the answer.
    use alloy::providers::RootProvider;
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{
        ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
    };
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use serde_json::value::to_raw_value;
    use std::sync::Mutex;
    use std::task::{Context, Poll};
    use std::time::Duration;

    #[derive(Debug, Clone)]
    enum LogStubAnswer {
        Logs(Vec<Log>),
        RpcError { code: i64, message: String },
        Http { status: u16, body: String },
        TransportDown,
        NonLogResult,
        Hang,
    }

    #[derive(Debug, Clone)]
    struct LogStub {
        answer: LogStubAnswer,
        requests: Arc<Mutex<usize>>,
    }

    impl LogStub {
        fn new(answer: LogStubAnswer) -> Self {
            Self {
                answer,
                requests: Arc::new(Mutex::new(0)),
            }
        }

        fn request_count(&self) -> usize {
            *self.requests.lock().expect("stub request count lock")
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }

        fn respond(&self, req: &SerializedRequest) -> Result<Response, TransportError> {
            match &self.answer {
                LogStubAnswer::Logs(logs) => Ok(Response {
                    id: req.id().clone(),
                    payload: ResponsePayload::Success(to_raw_value(logs).expect("logs encode")),
                }),
                LogStubAnswer::RpcError { code, message } => Ok(Response {
                    id: req.id().clone(),
                    payload: ResponsePayload::Failure(ErrorPayload {
                        code: *code,
                        message: message.clone().into(),
                        data: None,
                    }),
                }),
                LogStubAnswer::Http { status, body } => {
                    Err(TransportErrorKind::http_error(*status, body.clone()))
                }
                LogStubAnswer::TransportDown => Err(TransportErrorKind::custom_str(
                    "dial failed: https://node.example.invalid/rpc?token=secret-token",
                )),
                LogStubAnswer::NonLogResult => Ok(Response {
                    id: req.id().clone(),
                    payload: ResponsePayload::Success(
                        to_raw_value("not-a-log-list").expect("string encodes"),
                    ),
                }),
                LogStubAnswer::Hang => Err(TransportErrorKind::custom_str("hang stub")),
            }
        }
    }

    impl tower::Service<RequestPacket> for LogStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                *stub.requests.lock().expect("stub request count lock") += 1;
                if matches!(stub.answer, LogStubAnswer::Hang) {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                match &req {
                    RequestPacket::Single(one) => Ok(ResponsePacket::Single(stub.respond(one)?)),
                    RequestPacket::Batch(many) => Ok(ResponsePacket::Batch(
                        many.iter()
                            .map(|one| stub.respond(one))
                            .collect::<Result<_, _>>()?,
                    )),
                }
            })
        }
    }

    fn sample_log(block: u64, log_index: u64) -> Log {
        Log {
            block_number: Some(block),
            log_index: Some(log_index),
            ..Default::default()
        }
    }

    fn sample_filter() -> LogFilter {
        LogFilter::new(100, 200, None, None).expect("valid filter")
    }

    #[tokio::test]
    async fn get_logs_once_success_is_one_attempt_with_the_logs() {
        let stub = LogStub::new(LogStubAnswer::Logs(vec![
            sample_log(100, 0),
            sample_log(101, 3),
        ]));
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        match &outcome {
            LogRangeOutcome::Logs(logs) => {
                assert_eq!(logs.len(), 2);
                assert_eq!(logs[0].block_number, Some(100));
                assert_eq!(logs[1].block_number, Some(101));
                assert_eq!(logs[1].log_index, Some(3));
            }
            other => panic!("expected Logs, got {other:?}"),
        }
        assert!(outcome.response_bytes() > 0);
        assert_eq!(stub.request_count(), 1, "one outcome, one attempt");
    }

    #[tokio::test]
    async fn get_logs_once_preserves_retry_hint_code_and_message() {
        let message =
            "query returned more than 20000 results; retry with the range 100-129".to_string();
        let stub = LogStub::new(LogStubAnswer::RpcError {
            code: -32602,
            message: message.clone(),
        });
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(
            outcome,
            LogRangeOutcome::RpcFault {
                code: -32602,
                message,
            },
            "the scanner parses the hint range from the preserved message"
        );
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_preserves_range_cap_fault() {
        let stub = LogStub::new(LogStubAnswer::RpcError {
            code: -32701,
            message: "exceed maximum block range".to_string(),
        });
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(
            outcome,
            LogRangeOutcome::RpcFault {
                code: -32701,
                message: "exceed maximum block range".to_string(),
            }
        );
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_http_429_is_rate_limited() {
        let stub = LogStub::new(LogStubAnswer::Http {
            status: 429,
            body: "too many requests".to_string(),
        });
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(outcome, LogRangeOutcome::RateLimited);
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_http_5xx_is_transient() {
        let stub = LogStub::new(LogStubAnswer::Http {
            status: 503,
            body: "service unavailable".to_string(),
        });
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(outcome, LogRangeOutcome::Transient);
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_http_error_body_hint_survives_a_4xx_status() {
        let stub = LogStub::new(LogStubAnswer::Http {
            status: 400,
            body: r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"retry with the range 100-129"}}"#
                .to_string(),
        });
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(
            outcome,
            LogRangeOutcome::RpcFault {
                code: -32602,
                message: "retry with the range 100-129".to_string(),
            }
        );
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_json_rpc_rate_limit_is_rate_limited() {
        let stub = LogStub::new(LogStubAnswer::RpcError {
            code: -32005,
            message: "your app has exceeded its compute unit capacity".to_string(),
        });
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(outcome, LogRangeOutcome::RateLimited);
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_transport_failure_is_transient_and_leaks_no_url() {
        let stub = LogStub::new(LogStubAnswer::TransportDown);
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(outcome, LogRangeOutcome::Transient);
        let rendered = format!("{outcome:?}");
        assert!(
            !rendered.contains("secret-token") && !rendered.contains("node.example.invalid"),
            "transport text must never reach the outcome: {rendered}"
        );
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_non_json_result_is_transient() {
        let stub = LogStub::new(LogStubAnswer::NonLogResult);
        let outcome = stub.provider().get_logs_once(&sample_filter()).await;
        assert_eq!(outcome, LogRangeOutcome::Transient);
        assert_eq!(stub.request_count(), 1);
    }

    #[tokio::test]
    async fn get_logs_once_timeout_is_transient_after_one_attempt() {
        let stub = LogStub::new(LogStubAnswer::Hang);
        let mut provider = stub.provider();
        provider.call_timeout = Duration::from_millis(25);
        let outcome = provider.get_logs_once(&sample_filter()).await;
        assert_eq!(outcome, LogRangeOutcome::Transient);
        assert_eq!(
            stub.request_count(),
            1,
            "a timeout spends no second attempt"
        );
    }

    #[tokio::test]
    async fn get_logs_behavior_is_unchanged_by_get_logs_once() {
        let stub = LogStub::new(LogStubAnswer::Logs(vec![sample_log(100, 0)]));
        let logs = stub
            .provider()
            .get_logs(&sample_filter())
            .await
            .expect("get_logs still returns logs on success");
        assert_eq!(logs.len(), 1);
        assert_eq!(stub.request_count(), 1);

        let stub = LogStub::new(LogStubAnswer::RpcError {
            code: -32602,
            message: "retry with the range 100-129".to_string(),
        });
        let err = stub
            .provider()
            .get_logs(&sample_filter())
            .await
            .expect_err("get_logs still surfaces the typed fault");
        assert!(
            matches!(err, ProviderError::RpcError { code: -32602, .. }),
            "expected typed RpcError -32602, got {err:?}"
        );
        assert_eq!(
            stub.request_count(),
            1,
            "non-retryable fault: no extra attempts"
        );
    }
}
