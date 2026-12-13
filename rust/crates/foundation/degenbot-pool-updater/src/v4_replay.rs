//! Production V4 `ModifyLiquidity` archive delta-replay scanner (CJVB5O lane C).
//!
//! Why the shape is what it is:
//!
//! - **The queue is the sidecar's own gap set.** Every claim is rebuilt from the
//!   uncovered intervals, so a resumed run never re-claims a committed range and
//!   ranges may finish (and commit) out of order.
//! - **A claim is never merged.** The pilot's dense-spike request loop came from
//!   success-driven width growth re-forming exactly the ranges the server had
//!   just rejected by hint. Growth here only ever shapes *future* tiles, and a
//!   hint's remainder is chunked at the hint's own width.
//! - **One connection, one writer.** Workers only fetch and hand back the raw
//!   attempt outcome; the orchestrator validates, aggregates, and commits each
//!   range in one sidecar transaction (`V4ReplaySidecar::commit_range`).
//! - **A hole stays a hole, loudly.** Retries are budgeted; when the budget or a
//!   non-retryable fault ends a range, the run stops with a typed error and the
//!   sidecar simply has no checkpoint for that interval, so the next run
//!   re-claims it.
//!
//! Transport is a narrow trait ([`ReplayLogTransport`]) so scripted tests never
//! touch a network; [`ProviderLogTransport`] is the thin production adapter to
//! Lane A's [`LogRangeOutcome`] single-attempt door.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, B256, I256};
use alloy::rpc::types::Log;
use degenbot_db::v4_replay_sidecar::{
    BlockRange, Coverage, RangeCheckpoint, RangeCommit, ReplayIdentity, ReplayMeta, ReplayStatus,
    V4ReplayDelta, V4ReplayError, V4ReplaySidecar,
};
use degenbot_decoders::v4_modify_liquidity_decoder::{
    decode_v4_modify_liquidity_log, V4_MODIFY_LIQUIDITY_TOPIC,
};
use degenbot_rpc::provider::{AlloyProvider, LogFilter, LogRangeOutcome};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Smallest tile the scanner will ever claim: below this a dense era would spend
/// its whole budget on request overhead.
pub const MIN_TILE_BLOCKS: u64 = 50;

/// Largest tile the scanner will ever claim (the server's block-range cap).
pub const MAX_TILE_BLOCKS: u64 = 50_000;

/// Default first tile; the adaptive loop re-sizes from the first answer.
pub const DEFAULT_INITIAL_TILE_BLOCKS: u64 = 2_000;

/// Default worker count.
pub const DEFAULT_WORKERS: usize = 4;

/// Hard worker ceiling: the result channel, the pacing budget, and the
/// per-worker body bound are all sized from it.
pub const MAX_WORKERS: usize = 8;

/// The global request-rate ceiling the production posture must not exceed.
pub const MAX_REQUESTS_PER_SECOND: u32 = 5;

/// The bounded result channel holds this many outcomes per worker, so a slow
/// writer applies back-pressure to fetching instead of growing memory.
pub const RESULT_QUEUE_FACTOR: usize = 2;

/// JSON-RPC fault code for "block range exceeded" (`PublicNode` / reth).
pub const RANGE_CAP_CODE: i64 = -32_701;

/// JSON-RPC invalid-params code, used for a filter this scanner cannot repair.
pub const INVALID_FILTER_CODE: i64 = -32_602;

/// Fault text a bounded scan transport answers once its request limit is
/// spent. The scanner keeps it an ordinary
/// [`RefusalCause::RpcFault`] carrying exactly this text with
/// [`INVALID_FILTER_CODE`], so a caller can tell a limit stop apart from a
/// genuine fault by that pair alone and prefer the genuine error.
pub const SCAN_LIMIT_MESSAGE: &str = "v4 replay scan limit reached";

/// Whether `error` is exactly the bounded scan transport's limit stop: a
/// refusal carrying precisely ([`INVALID_FILTER_CODE`], [`SCAN_LIMIT_MESSAGE`]).
/// This pair alone distinguishes the limit stop from a genuine fault, so a
/// caller can report the limit only when no genuine error exists.
pub fn is_scan_limit_refusal(error: &V4ReplayScanError) -> bool {
    matches!(
        error,
        V4ReplayScanError::RangeRefused {
            cause: RefusalCause::RpcFault {
                code: INVALID_FILTER_CODE,
                message,
            },
            ..
        } if message == SCAN_LIMIT_MESSAGE
    )
}

/// The server's result-count cap.
const RESULT_CAP: u64 = 20_000;

/// The log count at which a tile is considered too wide and shrinks: the
/// pilot's steering point just below the cap.
const RESULT_SHRINK_AT: u64 = RESULT_CAP - 2_000;

/// The log count below which a tile is sparse enough to grow: an answer under a
/// tenth of the cap buys more blocks.
const RESULT_GROW_BELOW: u64 = RESULT_CAP / 10;

/// Narrow `eth_getLogs` transport: one attempt, one range.
///
/// Implementations must never embed an endpoint URL or credential in a returned
/// value: the outcome type carries structured fields only (Lane A's
/// [`LogRangeOutcome`] contract).
pub trait ReplayLogTransport: Send + Sync {
    /// One single-attempt fetch of the manager's `ModifyLiquidity` logs in
    /// `range` (inclusive). Retry, tiling, and pacing policy live in the
    /// scanner, never here.
    fn fetch_modify_liquidity_logs(&self, range: BlockRange) -> ReplayLogFuture<'_>;
}

/// The boxed future a [`ReplayLogTransport`] returns (object-safe form).
pub type ReplayLogFuture<'a> = Pin<Box<dyn Future<Output = LogRangeOutcome> + Send + 'a>>;

/// Production adapter: Lane A's single-attempt door behind the scanner trait.
///
/// Holds no endpoint text of its own — the provider does — and returns only
/// [`LogRangeOutcome`], which Lane A guarantees carries no URL.
pub struct ProviderLogTransport {
    provider: AlloyProvider,
    manager: Address,
    topic0: B256,
}

impl fmt::Debug for ProviderLogTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderLogTransport")
            .field("manager", &self.manager)
            .field("topic0", &self.topic0)
            .finish_non_exhaustive()
    }
}

impl ProviderLogTransport {
    /// Bind the adapter to one manager/topic pair on `provider`.
    #[must_use]
    pub fn new(provider: AlloyProvider, manager: Address, topic0: B256) -> Self {
        Self {
            provider,
            manager,
            topic0,
        }
    }
}

impl ReplayLogTransport for ProviderLogTransport {
    fn fetch_modify_liquidity_logs(&self, range: BlockRange) -> ReplayLogFuture<'_> {
        Box::pin(async move {
            // The address/topic strings parse once per request and cannot fail
            // for a typed `Address`/`B256`; the only fallible input is the block
            // order, which `BlockRange` construction already sorted.
            let Ok(filter) = LogFilter::new(
                range.start,
                range.end,
                Some(vec![self.manager.to_string()]),
                Some(vec![vec![self.topic0.to_string()]]),
            ) else {
                return LogRangeOutcome::RpcFault {
                    code: INVALID_FILTER_CODE,
                    message: "eth_getLogs filter could not be built for a typed replay range"
                        .to_owned(),
                };
            };
            self.provider.get_logs_once(&filter).await
        })
    }
}

/// Bounded exponential backoff policy for one range's attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Attempts allowed for one claimed range before it is left uncovered.
    pub max_attempts: u32,
    /// Delay for the first retry; doubles per attempt up to [`Self::max_delay`].
    pub base_delay: Duration,
    /// Ceiling for one backoff (and for the whole delay including jitter).
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 8,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// A policy with no waiting at all: scripted tests and offline replays.
    #[must_use]
    pub const fn immediate(max_attempts: u32) -> Self {
        Self {
            max_attempts,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }
    }

    /// The backoff for attempt `attempt` (1-based) plus caller-supplied jitter.
    #[must_use]
    pub fn delay_for(&self, attempt: u32, jitter: Duration) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        let doubled = self.base_delay.saturating_mul(1_u32 << shift);
        doubled
            .min(self.max_delay)
            .saturating_add(jitter)
            .min(self.max_delay)
    }

    /// The jitter ceiling; half the base delay keeps decorrelation bounded.
    #[must_use]
    pub fn jitter_ceiling(&self) -> Duration {
        self.base_delay / 2
    }
}

/// Monotonic request scheduler: the global `<= max_per_second` bound.
///
/// Pure state so the bound is testable against a fake clock: [`Self::reserve`]
/// hands back the wait the caller owes before issuing that request.
#[derive(Debug, Clone)]
pub struct RatePacer {
    interval_nanos: u64,
    next_slot_nanos: u64,
}

impl RatePacer {
    /// A pacer that admits at most `max_per_second` requests per second,
    /// clamped to [`MAX_REQUESTS_PER_SECOND`].
    #[must_use]
    pub fn enforced(max_per_second: u32) -> Self {
        let admitted = max_per_second.clamp(1, MAX_REQUESTS_PER_SECOND);
        Self {
            interval_nanos: 1_000_000_000 / u64::from(admitted),
            next_slot_nanos: 0,
        }
    }

    /// A pacer with no bound: scripted tests and offline replays only.
    #[must_use]
    pub fn unpaced() -> Self {
        Self {
            interval_nanos: 0,
            next_slot_nanos: 0,
        }
    }

    /// The enforced inter-request interval (zero when unpaced).
    #[must_use]
    pub fn interval(&self) -> Duration {
        Duration::from_nanos(self.interval_nanos)
    }

    /// How long the caller must still wait before the next request may issue.
    #[must_use]
    pub fn wait_needed(&self, now_nanos: u64) -> u64 {
        self.next_slot_nanos.saturating_sub(now_nanos)
    }

    /// Claim the next request slot at `now_nanos`, returning the wait owed.
    pub fn reserve(&mut self, now_nanos: u64) -> u64 {
        let slot = self.next_slot_nanos.max(now_nanos);
        self.next_slot_nanos = slot.saturating_add(self.interval_nanos);
        slot.saturating_sub(now_nanos)
    }
}

/// Adaptive tile width: the scanner's learned claim size.
///
/// Growth shapes only future tiles and never re-forms a claim the server has
/// already rejected by hint — that is the pilot's no-merge rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdaptiveTile {
    width: u64,
}

impl AdaptiveTile {
    /// Start from `initial` clamped into `[MIN_TILE_BLOCKS, MAX_TILE_BLOCKS]`.
    #[must_use]
    pub fn new(initial: u64) -> Self {
        Self {
            width: clamp_tile(initial),
        }
    }

    /// The current claim width in blocks.
    #[must_use]
    pub fn width(&self) -> u64 {
        self.width
    }

    /// Learn from one answered range.
    pub fn observe(&mut self, requested_width: u64, returned_logs: u64) {
        if returned_logs >= RESULT_SHRINK_AT {
            // Steer just under the server's result cap.
            let scaled =
                requested_width.saturating_mul(RESULT_SHRINK_AT - 900) / returned_logs.max(1);
            self.width = clamp_tile(scaled.min(self.width));
        } else if returned_logs < RESULT_GROW_BELOW && requested_width * 10 >= self.width * 9 {
            let grown = self.width.saturating_mul(3) / 2;
            self.width = clamp_tile(grown.max(self.width.saturating_add(1)));
        }
    }

    /// Learn from a hint: the server's named range is the new claim width.
    pub fn from_hint(&mut self, hint: BlockRange) {
        self.width = clamp_tile(hint.end.saturating_sub(hint.start).saturating_add(1));
    }

    /// Learn from a range-cap bisection: never claim wider than half again.
    pub fn shrink(&mut self, requested_width: u64) {
        let halved = requested_width.max(1) / 2;
        self.width = clamp_tile(halved.min(self.width));
    }
}

fn clamp_tile(width: u64) -> u64 {
    width.clamp(MIN_TILE_BLOCKS, MAX_TILE_BLOCKS)
}

fn width_of(range: BlockRange) -> u64 {
    range.end.saturating_sub(range.start).saturating_add(1)
}

/// Split `range` into consecutive tiles of at most `width` blocks (never merged).
fn tile_range(range: BlockRange, width: u64) -> Vec<BlockRange> {
    let step = clamp_tile(width);
    let mut tiles = Vec::new();
    let mut cursor = range.start;
    loop {
        let end = cursor.saturating_add(step - 1).min(range.end);
        tiles.push(BlockRange { start: cursor, end });
        if end >= range.end {
            break;
        }
        cursor = end.saturating_add(1);
    }
    tiles
}

/// Why a claim had to be halved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectCause {
    /// The server refused the width (block-range cap).
    RangeCap,
    /// The server answered at its result-count cap, so the answer may be
    /// truncated and must not be committed; the range is refetched in halves
    /// until an answer is strictly under the cap.
    ResultCap,
    /// The hint lies outside the requested range.
    HintOutsideRequest,
    /// The hint does not start at the requested start.
    HintNotAtRequestStart,
    /// The hint covers the whole request, so honouring it makes no progress.
    HintCoversRequest,
}

impl fmt::Display for BisectCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RangeCap => write!(f, "server block-range cap"),
            Self::ResultCap => write!(f, "server result-count cap"),
            Self::HintOutsideRequest => write!(f, "retry hint outside the requested range"),
            Self::HintNotAtRequestStart => {
                write!(f, "retry hint does not start at the requested start")
            }
            Self::HintCoversRequest => write!(f, "retry hint covers the whole requested range"),
        }
    }
}

/// Why an attempt is being retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientCause {
    /// HTTP 429 or a JSON-RPC rate-limit response.
    RateLimited,
    /// 5xx, timeout, transport, or undecodable body.
    Transport,
}

impl fmt::Display for TransientCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited => write!(f, "rate limited"),
            Self::Transport => write!(f, "transient transport failure"),
        }
    }
}

/// A fault the scanner will not retry: the range stays uncovered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalCause {
    /// A JSON-RPC fault outside the retry/tiling policy. Carries the server's
    /// own code and message text (never an endpoint).
    RpcFault {
        /// The numeric JSON-RPC (or bare HTTP) code.
        code: i64,
        /// The server's message text.
        message: String,
    },
}

impl fmt::Display for RefusalCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RpcFault { code, message } => write!(f, "JSON-RPC fault {code}: {message}"),
        }
    }
}

/// What one attempt tells the scan to do with its claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptDecision {
    /// The range answered.
    Complete,
    /// The hint names the exact sub-range to claim verbatim.
    Hint(BlockRange),
    /// Halve the claim.
    Bisect(BisectCause),
    /// Retry the same claim after a backoff.
    Retry(TransientCause),
    /// Refuse: leave the claim uncovered and stop the run.
    Refuse(RefusalCause),
}

/// Parse the server's `retry with the range a-b` hint.
///
/// Returns `None` for a missing marker, a malformed pair, or an inverted pair —
/// an unparsable hint falls through to the range-cap/refusal policy.
#[must_use]
pub fn parse_retry_hint(message: &str) -> Option<BlockRange> {
    const MARKER: &str = "retry with the range ";
    let tail = message.get(message.find(MARKER)? + MARKER.len()..)?;
    let (start, tail) = parse_leading_u64(tail)?;
    let tail = tail.strip_prefix('-')?;
    let (end, _) = parse_leading_u64(tail)?;
    if start > end {
        return None;
    }
    Some(BlockRange { start, end })
}

fn parse_leading_u64(text: &str) -> Option<(u64, &str)> {
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if digits == 0 {
        return None;
    }
    let value = text.get(..digits)?.parse::<u64>().ok()?;
    Some((value, text.get(digits..)?))
}

fn looks_rate_limited(code: i64, message: &str) -> bool {
    if code == -32_005 || code == -32_603 {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    ["rate", "throttl", "too many", "temporarily", "try again"]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Classify one attempt's outcome for one claim.
///
/// The hint is honoured verbatim only when it starts at the requested start and
/// ends before the requested end; every other hint shape is a bisection, because
/// a claim that does not shrink would loop.
#[must_use]
pub fn classify_attempt(outcome: &LogRangeOutcome, request: BlockRange) -> AttemptDecision {
    match outcome {
        // An answer at the server's result cap may be a truncated prefix:
        // committing it would silently lose the tail. Any such answer is a
        // bisection, never a commit, however wide the request still is.
        LogRangeOutcome::Logs(logs) => {
            if u64::try_from(logs.len()).unwrap_or(u64::MAX) >= RESULT_CAP {
                AttemptDecision::Bisect(BisectCause::ResultCap)
            } else {
                AttemptDecision::Complete
            }
        }
        LogRangeOutcome::RateLimited => AttemptDecision::Retry(TransientCause::RateLimited),
        LogRangeOutcome::Transient => AttemptDecision::Retry(TransientCause::Transport),
        LogRangeOutcome::RpcFault { code, message } => {
            if let Some(hint) = parse_retry_hint(message) {
                if hint.end < request.start || hint.start > request.end {
                    return AttemptDecision::Bisect(BisectCause::HintOutsideRequest);
                }
                if hint.start != request.start {
                    return AttemptDecision::Bisect(BisectCause::HintNotAtRequestStart);
                }
                if hint.end >= request.end {
                    return AttemptDecision::Bisect(BisectCause::HintCoversRequest);
                }
                return AttemptDecision::Hint(hint);
            }
            if *code == RANGE_CAP_CODE
                || message
                    .to_ascii_lowercase()
                    .contains("exceed maximum block range")
            {
                return AttemptDecision::Bisect(BisectCause::RangeCap);
            }
            if looks_rate_limited(*code, message) {
                return AttemptDecision::Retry(TransientCause::RateLimited);
            }
            AttemptDecision::Refuse(RefusalCause::RpcFault {
                code: *code,
                message: message.clone(),
            })
        }
    }
}

/// One validated `ModifyLiquidity` evidence record, in canonical order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayLogEvidence {
    /// Block number the log was emitted in.
    pub block_number: u64,
    /// Log index within that block.
    pub log_index: u64,
    /// Canonical block hash the log belongs to.
    pub block_hash: B256,
    /// Transaction hash.
    pub transaction_hash: B256,
    /// The V4 pool id.
    pub pool_id: B256,
    /// Lower tick of the modified position.
    pub tick_lower: i32,
    /// Upper tick of the modified position.
    pub tick_upper: i32,
    /// Signed liquidity delta (positive mints, negative burns).
    pub liquidity_delta: I256,
}

/// Why a range's log evidence was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayEvidenceFault {
    /// The node reported the log as removed by a reorg.
    Removed,
    /// A required log field was absent.
    MissingField {
        /// The ABI/JSON-RPC field name that was missing.
        field: &'static str,
    },
    /// The log was emitted by another contract.
    WrongManager {
        /// The address the log carried.
        address: Address,
    },
    /// The log is not a `ModifyLiquidity` event.
    WrongTopic {
        /// The topic0 the log carried.
        topic0: B256,
    },
    /// The log does not decode as a V4 `ModifyLiquidity` event.
    Undecodable,
    /// The log's block lies outside the claimed range.
    OutOfRange {
        /// The log's block number.
        block: u64,
        /// The claimed range start (inclusive).
        request_start: u64,
        /// The claimed range end (inclusive).
        request_end: u64,
    },
    /// The log does not follow the previous one in `(block, log index)` order.
    OutOfOrder {
        /// The log's block number.
        block: u64,
        /// The log's index.
        log_index: u64,
        /// The previous log's block number.
        previous_block: u64,
        /// The previous log's index.
        previous_log_index: u64,
    },
    /// The same `(transaction hash, log index)` appeared twice in one range.
    Duplicate {
        /// The repeated transaction hash.
        transaction_hash: B256,
        /// The repeated log index.
        log_index: u64,
    },
    /// The position's tick range is inverted.
    InvertedTicks {
        /// The decoded lower tick.
        tick_lower: i32,
        /// The decoded upper tick.
        tick_upper: i32,
    },
    /// Signed I256 accumulation overflowed for one `(pool, tick)`.
    AccumulationOverflow {
        /// The pool whose accumulation overflowed.
        pool_id: B256,
        /// The tick whose accumulation overflowed.
        tick: i32,
    },
}

impl fmt::Display for ReplayEvidenceFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Removed => write!(f, "log was removed from the canonical chain"),
            Self::MissingField { field } => write!(f, "log is missing {field}"),
            Self::WrongManager { address } => {
                write!(f, "log address {address} is not the replayed PoolManager")
            }
            Self::WrongTopic { topic0 } => {
                write!(f, "log topic0 {topic0} is not the ModifyLiquidity topic")
            }
            Self::Undecodable => write!(f, "log does not decode as a ModifyLiquidity event"),
            Self::OutOfRange {
                block,
                request_start,
                request_end,
            } => write!(
                f,
                "log block {block} lies outside the claimed range {request_start}-{request_end}"
            ),
            Self::OutOfOrder {
                block,
                log_index,
                previous_block,
                previous_log_index,
            } => write!(
                f,
                "log (block {block}, index {log_index}) does not follow (block {previous_block}, index {previous_log_index})"
            ),
            Self::Duplicate {
                transaction_hash,
                log_index,
            } => write!(
                f,
                "duplicate (transaction {transaction_hash}, log index {log_index}) in one range"
            ),
            Self::InvertedTicks {
                tick_lower,
                tick_upper,
            } => write!(f, "tick range [{tick_lower}, {tick_upper}] is inverted"),
            Self::AccumulationOverflow { pool_id, tick } => write!(
                f,
                "signed accumulation overflowed for pool {pool_id} tick {tick}"
            ),
        }
    }
}

/// One range's validated evidence: the commit payload plus the digest over the
/// canonical evidence order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeReplay {
    /// The claimed range.
    pub range: BlockRange,
    /// Logs validated in this range.
    pub logs: u64,
    /// SHA-256 over the canonical evidence lines, in node order.
    pub digest: B256,
    /// Per-`(pool, tick)` aggregates, sorted by `(pool_id, tick)`.
    pub deltas: Vec<V4ReplayDelta>,
}

/// The canonical evidence digest line for one log:
/// `block|transaction_hash|log_index|pool_id|tick_lower|tick_upper|delta`.
fn digest_line(evidence: &ReplayLogEvidence) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}\n",
        evidence.block_number,
        evidence.transaction_hash,
        evidence.log_index,
        evidence.pool_id,
        evidence.tick_lower,
        evidence.tick_upper,
        evidence.liquidity_delta
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TickAggregate {
    net: I256,
    gross: I256,
}

const ZERO_AGGREGATE: TickAggregate = TickAggregate {
    net: I256::ZERO,
    gross: I256::ZERO,
};

fn overflow(pool_id: B256, tick: i32) -> ReplayEvidenceFault {
    ReplayEvidenceFault::AccumulationOverflow { pool_id, tick }
}

/// Validate one log against the claim and the replayed manager/topic.
fn validate_log(
    manager: Address,
    range: BlockRange,
    log: &Log,
) -> Result<ReplayLogEvidence, ReplayEvidenceFault> {
    if log.removed {
        return Err(ReplayEvidenceFault::Removed);
    }
    if log.inner.address != manager {
        return Err(ReplayEvidenceFault::WrongManager {
            address: log.inner.address,
        });
    }
    let Some(topic0) = log.inner.topics().first().copied() else {
        return Err(ReplayEvidenceFault::MissingField { field: "topic0" });
    };
    if topic0 != V4_MODIFY_LIQUIDITY_TOPIC {
        return Err(ReplayEvidenceFault::WrongTopic { topic0 });
    }
    let Some(block_number) = log.block_number else {
        return Err(ReplayEvidenceFault::MissingField {
            field: "blockNumber",
        });
    };
    let Some(block_hash) = log.block_hash else {
        return Err(ReplayEvidenceFault::MissingField { field: "blockHash" });
    };
    let Some(transaction_hash) = log.transaction_hash else {
        return Err(ReplayEvidenceFault::MissingField {
            field: "transactionHash",
        });
    };
    let Some(log_index) = log.log_index else {
        return Err(ReplayEvidenceFault::MissingField { field: "logIndex" });
    };
    if block_number < range.start || block_number > range.end {
        return Err(ReplayEvidenceFault::OutOfRange {
            block: block_number,
            request_start: range.start,
            request_end: range.end,
        });
    }
    let Some(event) = decode_v4_modify_liquidity_log(log) else {
        return Err(ReplayEvidenceFault::Undecodable);
    };
    if event.tick_lower >= event.tick_upper {
        return Err(ReplayEvidenceFault::InvertedTicks {
            tick_lower: event.tick_lower,
            tick_upper: event.tick_upper,
        });
    }
    Ok(ReplayLogEvidence {
        block_number,
        log_index,
        block_hash,
        transaction_hash,
        pool_id: B256::from(event.pool_id),
        tick_lower: event.tick_lower,
        tick_upper: event.tick_upper,
        liquidity_delta: event.liquidity_delta,
    })
}

/// Validate, digest, and aggregate one range's node-ordered logs.
///
/// Accounting per event is the pilot's signed model: `net[lower] += d`,
/// `net[upper] -= d`, `gross[lower] += d`, `gross[upper] += d` — so a range's
/// gross may legitimately be negative and only the cross-range sum is a
/// non-negative liquidity.
///
/// # Errors
///
/// [`ReplayEvidenceFault`] for any evidence refusal; nothing is aggregated in
/// that case and the caller leaves the range uncovered.
pub fn aggregate_range_logs(
    manager: Address,
    range: BlockRange,
    logs: &[Log],
) -> Result<RangeReplay, ReplayEvidenceFault> {
    let mut aggregate: HashMap<(B256, i32), TickAggregate> = HashMap::new();
    let mut seen: HashSet<(B256, u64)> = HashSet::new();
    let mut previous: Option<(u64, u64)> = None;
    let mut hasher = Sha256::new();
    for log in logs {
        let evidence = validate_log(manager, range, log)?;
        if !seen.insert((evidence.transaction_hash, evidence.log_index)) {
            return Err(ReplayEvidenceFault::Duplicate {
                transaction_hash: evidence.transaction_hash,
                log_index: evidence.log_index,
            });
        }
        let position = (evidence.block_number, evidence.log_index);
        if let Some((previous_block, previous_log_index)) = previous {
            if position <= (previous_block, previous_log_index) {
                return Err(ReplayEvidenceFault::OutOfOrder {
                    block: evidence.block_number,
                    log_index: evidence.log_index,
                    previous_block,
                    previous_log_index,
                });
            }
        }
        previous = Some(position);
        hasher.update(digest_line(&evidence).as_bytes());

        let lower = aggregate
            .entry((evidence.pool_id, evidence.tick_lower))
            .or_insert(ZERO_AGGREGATE);
        lower.net = lower
            .net
            .checked_add(evidence.liquidity_delta)
            .ok_or_else(|| overflow(evidence.pool_id, evidence.tick_lower))?;
        lower.gross = lower
            .gross
            .checked_add(evidence.liquidity_delta)
            .ok_or_else(|| overflow(evidence.pool_id, evidence.tick_lower))?;

        let upper = aggregate
            .entry((evidence.pool_id, evidence.tick_upper))
            .or_insert(ZERO_AGGREGATE);
        upper.net = upper
            .net
            .checked_sub(evidence.liquidity_delta)
            .ok_or_else(|| overflow(evidence.pool_id, evidence.tick_upper))?;
        upper.gross = upper
            .gross
            .checked_add(evidence.liquidity_delta)
            .ok_or_else(|| overflow(evidence.pool_id, evidence.tick_upper))?;
    }

    let mut deltas: Vec<V4ReplayDelta> = aggregate
        .into_iter()
        .map(|((pool_id, tick), aggregate)| V4ReplayDelta {
            manager,
            pool_id,
            tick,
            net: aggregate.net,
            gross: aggregate.gross,
        })
        .collect();
    deltas.sort_by(|a, b| a.pool_id.cmp(&b.pool_id).then_with(|| a.tick.cmp(&b.tick)));
    Ok(RangeReplay {
        range,
        logs: u64::try_from(logs.len()).unwrap_or(u64::MAX),
        digest: B256::from_slice(&hasher.finalize()),
        deltas,
    })
}

/// The scan's own parameters: identity plus policy knobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4ReplaySpec {
    /// The sidecar identity this scan writes under (must match the open handle).
    pub identity: ReplayIdentity,
    /// Requested worker count; clamped to `1..=MAX_WORKERS`, zero means default.
    pub workers: usize,
    /// Global requests-per-second ceiling; `None` is unpaced (scripted/offline).
    pub max_requests_per_second: Option<u32>,
    /// Retry budget for a single claim.
    pub retry: RetryPolicy,
    /// First tile width, clamped into `[MIN_TILE_BLOCKS, MAX_TILE_BLOCKS]`.
    pub initial_tile_blocks: u64,
}

impl V4ReplaySpec {
    /// The production posture: default workers, paced at
    /// [`MAX_REQUESTS_PER_SECOND`], default retry budget, default first tile.
    #[must_use]
    pub fn new(identity: ReplayIdentity) -> Self {
        Self {
            identity,
            workers: DEFAULT_WORKERS,
            max_requests_per_second: Some(MAX_REQUESTS_PER_SECOND),
            retry: RetryPolicy::default(),
            initial_tile_blocks: DEFAULT_INITIAL_TILE_BLOCKS,
        }
    }
}

/// Per-claim accounting, kept across the claim's retries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RangeTally {
    attempts: u32,
    retries: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    workers: usize,
    max_requests_per_second: Option<u32>,
    retry: RetryPolicy,
    initial_tile_blocks: u64,
    manager: Address,
}

impl Plan {
    fn new(spec: &V4ReplaySpec) -> Result<Self, V4ReplayScanError> {
        if spec.identity.topic0 != V4_MODIFY_LIQUIDITY_TOPIC {
            return Err(V4ReplayScanError::InvalidSpec(format!(
                "identity topic0 {} is not the ModifyLiquidity topic {}",
                spec.identity.topic0, V4_MODIFY_LIQUIDITY_TOPIC
            )));
        }
        if spec.retry.max_attempts == 0 {
            return Err(V4ReplayScanError::InvalidSpec(
                "retry budget must allow at least one attempt".to_owned(),
            ));
        }
        let workers = if spec.workers == 0 {
            DEFAULT_WORKERS
        } else {
            spec.workers
        };
        Ok(Self {
            workers: workers.min(MAX_WORKERS),
            max_requests_per_second: spec.max_requests_per_second,
            retry: spec.retry,
            initial_tile_blocks: spec.initial_tile_blocks,
            manager: spec.identity.manager,
        })
    }

    fn pacer(&self) -> RatePacer {
        match self.max_requests_per_second {
            Some(rate) => RatePacer::enforced(rate),
            None => RatePacer::unpaced(),
        }
    }
}

/// The scan's progress and outcome, shaped for a CLI to render or log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4ReplayReport {
    /// Window first block (inclusive).
    pub from_block: u64,
    /// Window last block (inclusive).
    pub pin_block: u64,
    /// Ranges already committed before this run (the resume set).
    pub ranges_resumed: u64,
    /// Uncovered intervals found at the start of this run.
    pub gaps_at_start: u64,
    /// Ranges this run committed.
    pub ranges_committed: u64,
    /// Logs validated by this run.
    pub logs: u64,
    /// Attempts issued by this run.
    pub requests: u64,
    /// Retries consumed by this run.
    pub retries: u64,
    /// Hints honoured verbatim.
    pub hints_honoured: u64,
    /// Range-cap / hint-driven bisections.
    pub bisections: u64,
    /// The learned tile width when the queue drained.
    pub final_tile_blocks: u64,
    /// The sidecar meta after the run (`complete` when gapless).
    pub meta: ReplayMeta,
    /// Final coverage: committed ranges plus any residual gaps.
    pub coverage: Coverage,
    /// Checkpoints committed by this run, in commit order.
    pub checkpoints: Vec<RangeCheckpoint>,
    /// The cooperative cancel flag rose before the window completed: no new
    /// ranges were claimed after it, in-flight ranges committed, and the
    /// sidecar stays `scanning` with its gaps durable for resume.
    pub cancelled: bool,
}

/// Non-invasive progress sink for a replay scan: the scanner reports each
/// committed range (and one finished summary) without any return-path or
/// control-flow effect. Implementations run on the scanner's single writing
/// loop, so they must be cheap and non-blocking (a counter increment or a
/// `try_send`); a sink that blocks there slows commits but can never change
/// what is committed. Cancellation does not suppress reports: ranges that
/// were in flight when the cancel flag rose still commit during the drain
/// and are reported like any other commit.
pub trait V4ReplayProgressSink: Send + Sync {
    /// One range was committed to the sidecar, in commit order.
    fn range_committed(&self, _checkpoint: &RangeCheckpoint) {}

    /// The scan reached its end (completed or cancelled) with this report.
    fn scan_finished(&self, _report: &V4ReplayReport) {}
}

/// The no-op sink the plain entry points delegate to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NoopV4ReplayProgressSink;

impl V4ReplayProgressSink for NoopV4ReplayProgressSink {}

/// A scan that stopped loudly. Every variant leaves the offending range
/// uncovered, so a later run re-claims exactly that interval.
#[derive(Debug, thiserror::Error)]
pub enum V4ReplayScanError {
    /// The spec contradicts the sidecar or the decode leaf.
    #[error("invalid replay spec: {0}")]
    InvalidSpec(String),
    /// The open sidecar is bound to a different identity.
    #[error("replay sidecar identity does not match the scan spec")]
    IdentityMismatch,
    /// The sidecar refused a read or a commit.
    #[error(transparent)]
    Sidecar(#[from] V4ReplayError),
    /// The retry budget ran out for one claim.
    #[error("range {range_start}-{range_end} left uncovered after {attempts} attempts ({cause})")]
    RangeExhausted {
        /// Claimed range start (inclusive).
        range_start: u64,
        /// Claimed range end (inclusive).
        range_end: u64,
        /// Attempts spent.
        attempts: u32,
        /// Why the last attempt failed.
        cause: TransientCause,
    },
    /// The claim is already one block wide and the server still refuses it.
    #[error("range {range_start}-{range_end} cannot be bisected below one block ({cause})")]
    RangeCapAtUnitWidth {
        /// Claimed range start (inclusive).
        range_start: u64,
        /// Claimed range end (inclusive).
        range_end: u64,
        /// Why the bisection was asked for.
        cause: BisectCause,
    },
    /// A non-retryable fault ended the run for one claim.
    #[error("range {range_start}-{range_end} left uncovered: {cause}")]
    RangeRefused {
        /// Claimed range start (inclusive).
        range_start: u64,
        /// Claimed range end (inclusive).
        range_end: u64,
        /// The refusal.
        cause: RefusalCause,
    },
    /// The range's log evidence was refused.
    #[error("range {range_start}-{range_end} evidence refusal: {fault}")]
    Evidence {
        /// Claimed range start (inclusive).
        range_start: u64,
        /// Claimed range end (inclusive).
        range_end: u64,
        /// The refusal.
        fault: ReplayEvidenceFault,
    },
    /// The worker result channel closed while claims were still in flight.
    #[error("replay worker channel closed with claims in flight")]
    WorkerChannelClosed,
}

enum WorkerMsg {
    Fetch(BlockRange),
    Stop,
}

struct WorkerOutcome {
    worker: usize,
    range: BlockRange,
    outcome: LogRangeOutcome,
}

/// Decorrelates jitter between workers so retries never line up.
static JITTER_NONCE: AtomicU64 = AtomicU64::new(0);

fn jitter_for(range: BlockRange, attempt: u32, ceiling: Duration) -> Duration {
    if ceiling.is_zero() {
        return Duration::ZERO;
    }
    let mut mixed = range.start
        ^ range.end.rotate_left(17)
        ^ u64::from(attempt).rotate_left(41)
        ^ JITTER_NONCE.fetch_add(1, Ordering::Relaxed);
    mixed = mixed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^= mixed >> 31;
    let fraction = u128::from(mixed % 1_000);
    let scaled = ceiling.as_nanos() * fraction / 1_000;
    Duration::from_nanos(u64::try_from(scaled).unwrap_or(u64::MAX))
}
/// Undo the attempt booked for a claim that never reached a worker.
fn return_claim(state: &mut ScanState<'_>, range: BlockRange) {
    if let Some(tally) = state.tallies.get_mut(&range_key(range)) {
        tally.attempts = tally.attempts.saturating_sub(1);
    }
    state.report.requests = state.report.requests.saturating_sub(1);
    state.ready.push_front(range);
}

fn range_key(range: BlockRange) -> (u64, u64) {
    (range.start, range.end)
}

fn elapsed_nanos(epoch: Instant, now: Instant) -> u64 {
    u64::try_from((now - epoch).as_nanos()).unwrap_or(u64::MAX)
}

/// Orchestrator-side state: the queue, the learned tile, and the per-claim
/// tallies. Only the writing loop holds it, which is what makes the sidecar
/// single-writer.
struct ScanState<'a> {
    sidecar: &'a mut V4ReplaySidecar,
    tile: AdaptiveTile,
    ready: VecDeque<BlockRange>,
    delayed: Vec<(Instant, BlockRange)>,
    tallies: HashMap<(u64, u64), RangeTally>,
    report: &'a mut V4ReplayReport,
    retry: RetryPolicy,
    manager: Address,
    progress: Arc<dyn V4ReplayProgressSink>,
}

impl ScanState<'_> {
    /// Tile the sidecar's uncovered gaps into the first claims.
    fn seed(&mut self, gaps: &[BlockRange]) {
        for gap in gaps {
            for claim in tile_range(*gap, self.tile.width()) {
                self.ready.push_back(claim);
            }
        }
    }

    /// Carry a split parent's tally onto its first child only, so the
    /// ancestor probes are counted exactly once in the checkpoint/meta
    /// totals and never duplicated across siblings (the rest start at zero).
    fn carry_tally(&mut self, first_child: BlockRange, tally: RangeTally) {
        if tally.attempts == 0 && tally.retries == 0 {
            return;
        }
        let carried = self.tallies.entry(range_key(first_child)).or_default();
        carried.attempts = carried.attempts.saturating_add(tally.attempts);
        carried.retries = carried.retries.saturating_add(tally.retries);
    }

    /// Put `claims` at the front of the queue, in the order given.
    fn push_front(&mut self, claims: Vec<BlockRange>) {
        for claim in claims.into_iter().rev() {
            self.ready.push_front(claim);
        }
    }

    fn promote_due(&mut self, now: Instant) {
        let mut index = 0;
        while index < self.delayed.len() {
            if self.delayed[index].0 <= now {
                let (_, range) = self.delayed.remove(index);
                self.ready.push_back(range);
            } else {
                index += 1;
            }
        }
    }

    fn has_work(&self) -> bool {
        !self.ready.is_empty() || !self.delayed.is_empty()
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.delayed.iter().map(|(due, _)| *due).min()
    }

    /// Pop the next ready claim and charge one attempt against it.
    fn claim(&mut self) -> Option<BlockRange> {
        let range = self.ready.pop_front()?;
        self.tallies.entry(range_key(range)).or_default().attempts += 1;
        self.report.requests += 1;
        Some(range)
    }

    /// Apply one attempt's outcome: commit, re-claim by hint, bisect, retry,
    /// or stop loudly leaving the claim uncovered.
    fn apply(
        &mut self,
        range: BlockRange,
        outcome: LogRangeOutcome,
    ) -> Result<(), V4ReplayScanError> {
        let tally = self.tallies.remove(&range_key(range)).unwrap_or_default();
        let decision = classify_attempt(&outcome, range);
        let response_bytes = outcome.response_bytes();
        let width = width_of(range);
        match decision {
            AttemptDecision::Complete => {
                let LogRangeOutcome::Logs(logs) = outcome else {
                    return Err(V4ReplayScanError::WorkerChannelClosed);
                };
                self.commit(range, tally, &logs, response_bytes)
            }
            AttemptDecision::Hint(hint) => {
                self.report.hints_honoured += 1;
                self.tile.from_hint(hint);
                // The hint is claimed verbatim and the remainder is chunked at
                // the hint's width: no claim is ever merged with a neighbour.
                let mut claims = vec![hint];
                if hint.end < range.end {
                    let remainder = BlockRange {
                        start: hint.end.saturating_add(1),
                        end: range.end,
                    };
                    claims.extend(tile_range(remainder, self.tile.width()));
                }
                if let Some(first) = claims.first().copied() {
                    self.carry_tally(first, tally);
                }
                self.push_front(claims);
                Ok(())
            }
            AttemptDecision::Bisect(cause) => {
                self.report.bisections += 1;
                if width <= 1 {
                    return Err(V4ReplayScanError::RangeCapAtUnitWidth {
                        range_start: range.start,
                        range_end: range.end,
                        cause,
                    });
                }
                self.tile.shrink(width);
                let split = range.start.saturating_add(width / 2);
                self.carry_tally(
                    BlockRange {
                        start: range.start,
                        end: split.saturating_sub(1),
                    },
                    tally,
                );
                self.push_front(vec![
                    BlockRange {
                        start: range.start,
                        end: split.saturating_sub(1),
                    },
                    BlockRange {
                        start: split,
                        end: range.end,
                    },
                ]);
                Ok(())
            }
            AttemptDecision::Retry(cause) => {
                let attempts = tally.attempts;
                if attempts >= self.retry.max_attempts {
                    return Err(V4ReplayScanError::RangeExhausted {
                        range_start: range.start,
                        range_end: range.end,
                        attempts,
                        cause,
                    });
                }
                let mut tally = tally;
                tally.retries += 1;
                self.tallies.insert(range_key(range), tally);
                self.report.retries += 1;
                let jitter = jitter_for(range, attempts, self.retry.jitter_ceiling());
                let delay = self.retry.delay_for(attempts, jitter);
                if delay.is_zero() {
                    self.ready.push_back(range);
                } else {
                    self.delayed.push((Instant::now() + delay, range));
                }
                Ok(())
            }
            AttemptDecision::Refuse(cause) => Err(V4ReplayScanError::RangeRefused {
                range_start: range.start,
                range_end: range.end,
                cause,
            }),
        }
    }

    /// Validate the answered range's evidence and commit it in one sidecar
    /// transaction.
    fn commit(
        &mut self,
        range: BlockRange,
        tally: RangeTally,
        logs: &[Log],
        response_bytes: u64,
    ) -> Result<(), V4ReplayScanError> {
        let replay = aggregate_range_logs(self.manager, range, logs).map_err(|fault| {
            V4ReplayScanError::Evidence {
                range_start: range.start,
                range_end: range.end,
                fault,
            }
        })?;
        self.tile.observe(width_of(range), replay.logs);
        let commit = RangeCommit {
            range_start: range.start,
            range_end: range.end,
            logs: replay.logs,
            digest: replay.digest,
            bytes: response_bytes,
            requests: u64::from(tally.attempts),
            retries: u64::from(tally.retries),
            deltas: replay.deltas,
        };
        let checkpoint = self.sidecar.commit_range(commit)?;
        self.progress.range_committed(&checkpoint);
        self.report.ranges_committed += 1;
        self.report.logs += checkpoint.logs;
        self.report.checkpoints.push(checkpoint);
        Ok(())
    }
}

/// One worker: fetch one claim at a time and hand the raw outcome back. It
/// never decodes, never commits, and never decides — that keeps the sidecar
/// single-writer.
async fn scan_worker(
    index: usize,
    mut inbox: mpsc::Receiver<WorkerMsg>,
    transport: Arc<dyn ReplayLogTransport>,
    results: mpsc::Sender<WorkerOutcome>,
) {
    while let Some(message) = inbox.recv().await {
        match message {
            WorkerMsg::Stop => break,
            WorkerMsg::Fetch(range) => {
                let outcome = transport.fetch_modify_liquidity_logs(range).await;
                if results
                    .send(WorkerOutcome {
                        worker: index,
                        range,
                        outcome,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

/// Errors remembered while a stop drains the fetches already in flight.
/// The first scan-limit refusal is kept; the first genuine error seen after
/// it is preferred over it, so a limit stop never masks a real failure that
/// was concurrently in flight.
#[derive(Default)]
struct DrainErrors {
    limit: Option<V4ReplayScanError>,
    genuine: Option<V4ReplayScanError>,
}

impl DrainErrors {
    fn preferred(&mut self) -> Option<V4ReplayScanError> {
        self.genuine.take().or_else(|| self.limit.take())
    }

    fn channel_closed(&mut self) -> V4ReplayScanError {
        self.genuine
            .take()
            .unwrap_or(V4ReplayScanError::WorkerChannelClosed)
    }
}

/// Apply one outcome during a scan. A scan-limit refusal stops scheduling
/// (via `draining`) but is only remembered: in-flight outcomes keep draining
/// through `apply` so their commits land, and a genuine error among them is
/// remembered in `errors` to win over the limit. Without a pending limit a
/// genuine error still stops the scan immediately, as before.
fn apply_outcome(
    state: &mut ScanState<'_>,
    outcome: WorkerOutcome,
    draining: &mut bool,
    errors: &mut DrainErrors,
) -> Result<(), V4ReplayScanError> {
    match state.apply(outcome.range, outcome.outcome) {
        Ok(()) => Ok(()),
        Err(error) if is_scan_limit_refusal(&error) => {
            if errors.limit.is_none() {
                errors.limit = Some(error);
            }
            *draining = true;
            Ok(())
        }
        Err(error) if errors.limit.is_some() => {
            if errors.genuine.is_none() {
                errors.genuine = Some(error);
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn scan_loop(
    sidecar: &mut V4ReplaySidecar,
    plan: &Plan,
    results: &mut mpsc::Receiver<WorkerOutcome>,
    senders: &[mpsc::Sender<WorkerMsg>],
    report: &mut V4ReplayReport,
    cancel: &AtomicBool,
    progress: &Arc<dyn V4ReplayProgressSink>,
) -> Result<(), V4ReplayScanError> {
    let gaps = report.coverage.gaps.clone();
    let mut state = ScanState {
        sidecar,
        tile: AdaptiveTile::new(plan.initial_tile_blocks),
        ready: VecDeque::new(),
        delayed: Vec::new(),
        tallies: HashMap::new(),
        report,
        retry: plan.retry,
        manager: plan.manager,
        progress: Arc::clone(progress),
    };
    state.seed(&gaps);

    let mut pacer = plan.pacer();
    let epoch = Instant::now();
    let mut in_flight = 0_usize;
    let mut idle: VecDeque<usize> = (0..senders.len()).collect();
    // Cooperative cancel (one SIGINT is enough): once the flag rises no new
    // claim is scheduled - queued and delayed claims are dropped - while
    // already in-flight fetches drain through `apply` so their commits land.
    // A scan-limit refusal drains the same way (see `apply_outcome`) but is
    // remembered in `drain_errors` and returned once the drain completes.
    let mut draining = false;
    let mut drain_errors = DrainErrors::default();

    loop {
        if !draining && cancel.load(Ordering::Acquire) {
            draining = true;
            state.ready.clear();
            state.delayed.clear();
        }
        let now = Instant::now();
        state.promote_due(now);
        if !state.has_work() && in_flight == 0 {
            break;
        }

        // No claim can go out right now: wait for a result, or for the next
        // delayed retry to come due.
        if in_flight == senders.len() || state.ready.is_empty() {
            let Some(deadline) = state.next_deadline() else {
                let Some(outcome) = results.recv().await else {
                    return Err(drain_errors.channel_closed());
                };
                in_flight -= 1;
                idle.push_back(outcome.worker);
                apply_outcome(&mut state, outcome, &mut draining, &mut drain_errors)?;
                if draining {
                    state.ready.clear();
                    state.delayed.clear();
                }
                continue;
            };
            if in_flight == 0 {
                tokio::time::sleep_until(deadline).await;
                continue;
            }
            let received = tokio::select! {
                received = results.recv() => received,
                () = tokio::time::sleep_until(deadline) => continue,
            };
            let Some(outcome) = received else {
                return Err(drain_errors.channel_closed());
            };
            in_flight -= 1;
            idle.push_back(outcome.worker);
            apply_outcome(&mut state, outcome, &mut draining, &mut drain_errors)?;
            if draining {
                state.ready.clear();
                state.delayed.clear();
            }
            continue;
        }

        // A worker and a claim are both available: honour the global pacing
        // bound before issuing.
        let wait = pacer.wait_needed(elapsed_nanos(epoch, now));
        if wait > 0 {
            let wake = now + Duration::from_nanos(wait);
            if in_flight > 0 {
                let received = tokio::select! {
                    received = results.recv() => received,
                    () = tokio::time::sleep_until(wake) => continue,
                };
                let Some(outcome) = received else {
                    return Err(drain_errors.channel_closed());
                };
                in_flight -= 1;
                idle.push_back(outcome.worker);
                apply_outcome(&mut state, outcome, &mut draining, &mut drain_errors)?;
                if draining {
                    state.ready.clear();
                    state.delayed.clear();
                }
            } else {
                tokio::time::sleep_until(wake).await;
            }
            continue;
        }

        let Some(range) = state.claim() else {
            continue;
        };
        let Some(worker) = idle.pop_front() else {
            state.ready.push_front(range);
            return Err(V4ReplayScanError::WorkerChannelClosed);
        };
        let _ = pacer.reserve(elapsed_nanos(epoch, now));
        match senders[worker].try_send(WorkerMsg::Fetch(range)) {
            Ok(()) => in_flight += 1,
            Err(mpsc::error::TrySendError::Full(_)) => {
                // An idle worker's inbox is empty by construction, so a backlog
                // is transient; requeue the claim rather than lose it.
                idle.push_back(worker);
                return_claim(&mut state, range);
            }
            // A closed inbox means the worker task is gone. Requeueing would
            // spin on the same dead worker forever, so stop loudly instead.
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(V4ReplayScanError::WorkerChannelClosed);
            }
        }
    }

    if let Some(error) = drain_errors.preferred() {
        return Err(error);
    }
    let final_tile_blocks = state.tile.width();
    drop(state);
    report.final_tile_blocks = final_tile_blocks;
    report.cancelled = draining;
    report.meta = if draining {
        sidecar.meta()?
    } else {
        sidecar.mark_complete()?
    };
    report.coverage = sidecar.coverage()?;
    Ok(())
}

async fn drive_scan(
    sidecar: &mut V4ReplaySidecar,
    plan: &Plan,
    transport: Arc<dyn ReplayLogTransport>,
    report: &mut V4ReplayReport,
    cancel: &AtomicBool,
    progress: &Arc<dyn V4ReplayProgressSink>,
) -> Result<(), V4ReplayScanError> {
    let capacity = plan.workers.saturating_mul(RESULT_QUEUE_FACTOR).max(1);
    let (result_tx, mut result_rx) = mpsc::channel::<WorkerOutcome>(capacity);
    let mut senders = Vec::with_capacity(plan.workers);
    let mut handles = Vec::with_capacity(plan.workers);
    for index in 0..plan.workers {
        let (inbox_tx, inbox_rx) = mpsc::channel::<WorkerMsg>(1);
        senders.push(inbox_tx);
        handles.push(tokio::spawn(scan_worker(
            index,
            inbox_rx,
            Arc::clone(&transport),
            result_tx.clone(),
        )));
    }
    drop(result_tx);

    let outcome = scan_loop(
        sidecar,
        plan,
        &mut result_rx,
        &senders,
        report,
        cancel,
        progress,
    )
    .await;

    drop(result_rx);
    for inbox in senders {
        let _ = inbox.send(WorkerMsg::Stop).await;
    }
    let mut worker_lost = false;
    for handle in handles {
        if handle.await.is_err() {
            worker_lost = true;
        }
    }
    match outcome {
        Ok(()) if worker_lost => Err(V4ReplayScanError::WorkerChannelClosed),
        other => other,
    }
}

/// Run (or resume) the replay scan against `sidecar`, committing every
/// completed range through it.
///
/// The sidecar handle stays with the caller on both success and failure, so a
/// loud stop leaves its gap set visible for the next run. The window is marked
/// complete only when the coverage is gapless, which
/// [`V4ReplaySidecar::mark_complete`] itself enforces.
///
/// # Errors
///
/// [`V4ReplayScanError`]: spec/identity mismatch, a sidecar refusal, an
/// exhausted retry budget, a non-retryable fault, refused log evidence (all of
/// which leave the offending range uncovered), or a lost worker channel.
pub async fn run_v4_replay_scan(
    sidecar: &mut V4ReplaySidecar,
    transport: Arc<dyn ReplayLogTransport>,
    spec: &V4ReplaySpec,
) -> Result<V4ReplayReport, V4ReplayScanError> {
    run_v4_replay_scan_with_cancel(sidecar, transport, spec, &AtomicBool::new(false)).await
}

/// Run (or resume) the replay scan, honoring `cancel` cooperatively at
/// range boundaries: when the flag rises, no new range is claimed, fetches
/// already in flight drain and commit, and the returned report carries
/// `cancelled = true` with the sidecar left `scanning` and its gaps
/// durable - a single interruption stops scheduling without a second one.
///
/// # Errors
///
/// As [`run_v4_replay_scan`]; a cancelled scan is not an error.
pub async fn run_v4_replay_scan_with_cancel(
    sidecar: &mut V4ReplaySidecar,
    transport: Arc<dyn ReplayLogTransport>,
    spec: &V4ReplaySpec,
    cancel: &AtomicBool,
) -> Result<V4ReplayReport, V4ReplayScanError> {
    run_v4_replay_scan_with_cancel_and_progress(
        sidecar,
        transport,
        spec,
        cancel,
        Arc::new(NoopV4ReplayProgressSink),
    )
    .await
}

/// As [`run_v4_replay_scan_with_cancel`], additionally reporting every
/// committed range (in commit order) and one finished summary to
/// `progress`. The sink never influences scanning: commits, tiling, and
/// the cancellation drain are identical with or without it, and the
/// pre-existing entry points are this function with a no-op sink.
pub async fn run_v4_replay_scan_with_cancel_and_progress(
    sidecar: &mut V4ReplaySidecar,
    transport: Arc<dyn ReplayLogTransport>,
    spec: &V4ReplaySpec,
    cancel: &AtomicBool,
    progress: Arc<dyn V4ReplayProgressSink>,
) -> Result<V4ReplayReport, V4ReplayScanError> {
    let plan = Plan::new(spec)?;
    if sidecar.identity() != &spec.identity {
        return Err(V4ReplayScanError::IdentityMismatch);
    }
    let meta = sidecar.meta()?;
    if meta.status == ReplayStatus::Failed {
        return Err(V4ReplayError::InvalidStatus {
            status: meta.status.as_str().to_owned(),
            operation: "run_v4_replay_scan",
        }
        .into());
    }
    let coverage = sidecar.coverage()?;
    let mut report = V4ReplayReport {
        from_block: coverage.from_block,
        pin_block: coverage.pin_block,
        ranges_resumed: u64::try_from(coverage.ranges.len()).unwrap_or(u64::MAX),
        gaps_at_start: u64::try_from(coverage.gaps.len()).unwrap_or(u64::MAX),
        ranges_committed: 0,
        logs: 0,
        requests: 0,
        retries: 0,
        hints_honoured: 0,
        bisections: 0,
        final_tile_blocks: plan.initial_tile_blocks,
        meta: meta.clone(),
        coverage,
        checkpoints: Vec::new(),
        cancelled: false,
    };
    drive_scan(sidecar, &plan, transport, &mut report, cancel, &progress).await?;
    progress.scan_finished(&report);
    Ok(report)
}

/// What [`verify_range_digests`] checked: every sampled range, in sample
/// order, with the checkpoint its digest was compared against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4ReplayDigestReport {
    /// Checkpoints verified, in caller-sample order.
    pub checkpoints: Vec<RangeCheckpoint>,
    /// Ranges verified (equals `checkpoints.len()`).
    pub ranges_verified: u64,
    /// Logs re-validated across the sample.
    pub logs_verified: u64,
}

/// Why [`verify_range_digests`] refused a sample range. Every variant is a
/// loud refusal: no sample is reported verified past the failing range.
#[derive(Debug, thiserror::Error)]
pub enum V4ReplayDigestError {
    /// The sidecar refused a read.
    #[error(transparent)]
    Sidecar(#[from] V4ReplayError),
    /// No checkpoint exists for the sampled range; there is no stored
    /// digest to audit against.
    #[error("no committed checkpoint for sampled range {range_start}-{range_end}")]
    MissingCheckpoint {
        /// Sampled range start (inclusive).
        range_start: u64,
        /// Sampled range end (inclusive).
        range_end: u64,
    },
    /// The refetched logs do not reproduce the stored digest.
    #[error(
        "digest mismatch for range {range_start}-{range_end}: stored {stored}, recomputed {recomputed}"
    )]
    DigestMismatch {
        /// Sampled range start (inclusive).
        range_start: u64,
        /// Sampled range end (inclusive).
        range_end: u64,
        /// Digest stored at commit time.
        stored: B256,
        /// Digest recomputed from the refetched logs.
        recomputed: B256,
    },
    /// The refetched log count differs from the stored count.
    #[error(
        "log count mismatch for range {range_start}-{range_end}: stored {stored}, refetched {refetched}"
    )]
    LogCountMismatch {
        /// Sampled range start (inclusive).
        range_start: u64,
        /// Sampled range end (inclusive).
        range_end: u64,
        /// Logs stored at commit time.
        stored: u64,
        /// Logs in the refetched answer.
        refetched: u64,
    },
    /// The refetch did not answer cleanly under the result cap (rate
    /// limited, transient, bisected at the cap, or refused); its decision
    /// is carried verbatim so a cap answer is never audited as evidence.
    #[error("range {range_start}-{range_end} refetch did not complete: {decision:?}")]
    FetchFailed {
        /// Sampled range start (inclusive).
        range_start: u64,
        /// Sampled range end (inclusive).
        range_end: u64,
        /// The scanner classification of the refetch attempt.
        decision: AttemptDecision,
    },
    /// The refetched logs were refused as evidence.
    #[error("range {range_start}-{range_end} evidence refusal: {fault}")]
    Evidence {
        /// Sampled range start (inclusive).
        range_start: u64,
        /// Sampled range end (inclusive).
        range_end: u64,
        /// The refusal.
        fault: ReplayEvidenceFault,
    },
}

/// Audit a caller-selected sample of committed ranges against their stored
/// digests: for each sampled [`BlockRange`], in order, the sidecar must hold
/// an exact checkpoint, the range is refetched once through `transport`,
/// and [`aggregate_range_logs`] must reproduce the stored digest and log
/// count. Any missing checkpoint, non-complete or at-cap refetch, evidence
/// refusal, or mismatch is a typed refusal and stops the audit there.
///
/// # Errors
///
/// [`V4ReplayDigestError`]; ranges before the failing one are not reported,
/// so a returned report means the whole sample verified.
pub async fn verify_range_digests(
    sidecar: &V4ReplaySidecar,
    transport: Arc<dyn ReplayLogTransport>,
    sample: &[BlockRange],
) -> Result<V4ReplayDigestReport, V4ReplayDigestError> {
    let manager = sidecar.identity().manager;
    let mut report = V4ReplayDigestReport {
        checkpoints: Vec::new(),
        ranges_verified: 0,
        logs_verified: 0,
    };
    for range in sample {
        let checkpoint = sidecar.range_checkpoint(range.start, range.end)?.ok_or(
            V4ReplayDigestError::MissingCheckpoint {
                range_start: range.start,
                range_end: range.end,
            },
        )?;
        let outcome = transport.fetch_modify_liquidity_logs(*range).await;
        let decision = classify_attempt(&outcome, *range);
        let LogRangeOutcome::Logs(logs) = outcome else {
            return Err(V4ReplayDigestError::FetchFailed {
                range_start: range.start,
                range_end: range.end,
                decision,
            });
        };
        if !matches!(decision, AttemptDecision::Complete) {
            return Err(V4ReplayDigestError::FetchFailed {
                range_start: range.start,
                range_end: range.end,
                decision,
            });
        }
        let replay = aggregate_range_logs(manager, *range, &logs).map_err(|fault| {
            V4ReplayDigestError::Evidence {
                range_start: range.start,
                range_end: range.end,
                fault,
            }
        })?;
        if replay.logs != checkpoint.logs {
            return Err(V4ReplayDigestError::LogCountMismatch {
                range_start: range.start,
                range_end: range.end,
                stored: checkpoint.logs,
                refetched: replay.logs,
            });
        }
        if replay.digest != checkpoint.digest {
            return Err(V4ReplayDigestError::DigestMismatch {
                range_start: range.start,
                range_end: range.end,
                stored: checkpoint.digest,
                recomputed: replay.digest,
            });
        }
        report.logs_verified += checkpoint.logs;
        report.ranges_verified += 1;
        report.checkpoints.push(checkpoint);
    }
    Ok(report)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use alloy::primitives::Bytes;

    const MANAGER: Address = Address::new([0x49; 20]);

    fn range(start: u64, end: u64) -> BlockRange {
        BlockRange { start, end }
    }

    fn identity(from_block: u64, pin_block: u64) -> ReplayIdentity {
        ReplayIdentity::new(
            8453,
            MANAGER,
            V4_MODIFY_LIQUIDITY_TOPIC,
            from_block,
            from_block,
            pin_block,
            B256::repeat_byte(0x77),
        )
        .unwrap()
    }

    fn sidecar(from_block: u64, pin_block: u64) -> V4ReplaySidecar {
        V4ReplaySidecar::open_in_memory(identity(from_block, pin_block), 1 << 30).unwrap()
    }

    /// Unpaced and single-worker: these tests assert request and commit order,
    /// so the queue must drain deterministically.
    fn scan_spec(from_block: u64, pin_block: u64) -> V4ReplaySpec {
        let mut spec = V4ReplaySpec::new(identity(from_block, pin_block));
        spec.workers = 1;
        spec.max_requests_per_second = None;
        spec.retry = RetryPolicy::immediate(4);
        spec.initial_tile_blocks = MIN_TILE_BLOCKS;
        spec
    }

    fn tick_word(tick: i32) -> [u8; 32] {
        I256::try_from(i128::from(tick))
            .unwrap()
            .to_be_bytes::<32>()
    }

    fn delta_word(delta: i64) -> [u8; 32] {
        I256::try_from(i128::from(delta))
            .unwrap()
            .to_be_bytes::<32>()
    }

    fn tx_hash(block: u64, log_index: u64) -> B256 {
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(&block.to_be_bytes());
        bytes[8..16].copy_from_slice(&log_index.to_be_bytes());
        B256::from(bytes)
    }

    fn modify_liquidity_log(
        block: u64,
        log_index: u64,
        pool: B256,
        tick_lower: i32,
        tick_upper: i32,
        delta: i64,
    ) -> Log {
        let mut data = Vec::with_capacity(128);
        data.extend_from_slice(&tick_word(tick_lower));
        data.extend_from_slice(&tick_word(tick_upper));
        data.extend_from_slice(&delta_word(delta));
        data.extend_from_slice(B256::ZERO.as_slice());
        let inner = alloy::primitives::Log::new_unchecked(
            MANAGER,
            vec![
                V4_MODIFY_LIQUIDITY_TOPIC,
                pool,
                Address::from([0x11_u8; 20]).into_word(),
            ],
            Bytes::from(data),
        );
        Log {
            inner,
            block_hash: Some(B256::repeat_byte(0xbb)),
            block_number: Some(block),
            block_timestamp: None,
            transaction_hash: Some(tx_hash(block, log_index)),
            transaction_index: Some(0),
            log_index: Some(log_index),
            removed: false,
        }
    }

    #[derive(Clone)]
    enum Step {
        Logs(Vec<Log>),
        Fault { code: i64, message: String },
        RateLimited,
        Transient,
    }

    /// Scripted transport: no network, exact per-range answer sequences. A
    /// range's last scripted step repeats, so "always transient" is one step.
    struct ScriptedTransport {
        script: Mutex<HashMap<(u64, u64), VecDeque<Step>>>,
        fallback: Mutex<Step>,
        requests: Mutex<Vec<(u64, u64)>>,
    }

    impl ScriptedTransport {
        fn new() -> Self {
            Self {
                script: Mutex::new(HashMap::new()),
                fallback: Mutex::new(Step::Logs(Vec::new())),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn answering(&self, start: u64, end: u64, steps: Vec<Step>) {
            self.script
                .lock()
                .unwrap()
                .insert((start, end), steps.into());
        }

        fn always(&self, step: Step) {
            *self.fallback.lock().unwrap() = step;
        }

        fn requests(&self) -> Vec<(u64, u64)> {
            self.requests.lock().unwrap().clone()
        }

        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    impl ReplayLogTransport for ScriptedTransport {
        fn fetch_modify_liquidity_logs(&self, range: BlockRange) -> ReplayLogFuture<'_> {
            self.requests.lock().unwrap().push((range.start, range.end));
            let step = {
                let mut script = self.script.lock().unwrap();
                match script.get_mut(&(range.start, range.end)) {
                    Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
                    Some(queue) => match queue.front() {
                        Some(step) => step.clone(),
                        None => Step::Logs(Vec::new()),
                    },
                    None => self.fallback.lock().unwrap().clone(),
                }
            };
            Box::pin(async move {
                match step {
                    Step::Logs(logs) => LogRangeOutcome::Logs(logs),
                    Step::Fault { code, message } => LogRangeOutcome::RpcFault { code, message },
                    Step::RateLimited => LogRangeOutcome::RateLimited,
                    Step::Transient => LogRangeOutcome::Transient,
                }
            })
        }
    }

    fn committed(report: &V4ReplayReport) -> Vec<(u64, u64)> {
        report
            .checkpoints
            .iter()
            .map(|checkpoint| (checkpoint.range_start, checkpoint.range_end))
            .collect()
    }

    /// The sidecar's per-range rows for one pool, in the order the sidecar
    /// streams them: `(tick, range_start, range_end, net, gross)`.
    fn pool_rows(sidecar: &V4ReplaySidecar, pool: B256) -> Vec<(i32, u64, u64, I256, I256)> {
        let mut rows = Vec::new();
        sidecar
            .visit_deltas_for_pool(MANAGER, pool, &mut |record| {
                rows.push((
                    record.tick,
                    record.range_start,
                    record.range_end,
                    record.net,
                    record.gross,
                ));
                Ok(())
            })
            .unwrap();
        rows
    }

    /// The cross-range merge a verifier performs: `(tick) -> (sum net, sum gross)`.
    fn merged_totals(rows: &[(i32, u64, u64, I256, I256)]) -> Vec<(i32, I256, I256)> {
        let mut merged: HashMap<i32, (I256, I256)> = HashMap::new();
        for (tick, _, _, net, gross) in rows {
            let entry = merged.entry(*tick).or_insert((I256::ZERO, I256::ZERO));
            *entry = (entry.0.saturating_add(*net), entry.1.saturating_add(*gross));
        }
        let mut totals: Vec<(i32, I256, I256)> = merged
            .into_iter()
            .map(|(tick, (net, gross))| (tick, net, gross))
            .collect();
        totals.sort_by_key(|(tick, _, _)| *tick);
        totals
    }

    fn net_delta(amount: i64) -> I256 {
        I256::try_from(i128::from(amount)).unwrap()
    }

    /// Scripted transport that raises the cooperative cancel flag during
    /// its first fetch (while armed) and answers one mint per range.
    struct CancelAfterFirstTransport {
        requests: Mutex<Vec<(u64, u64)>>,
        cancel: Arc<AtomicBool>,
        armed: AtomicBool,
    }

    impl CancelAfterFirstTransport {
        fn requests(&self) -> Vec<(u64, u64)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl ReplayLogTransport for CancelAfterFirstTransport {
        fn fetch_modify_liquidity_logs(&self, range: BlockRange) -> ReplayLogFuture<'_> {
            let first = {
                let mut requests = self.requests.lock().unwrap();
                requests.push((range.start, range.end));
                requests.len() == 1
            };
            if first && self.armed.load(Ordering::SeqCst) {
                self.cancel.store(true, Ordering::SeqCst);
            }
            let log = modify_liquidity_log(range.start, 0, B256::repeat_byte(0x01), -60, 60, 100);
            Box::pin(async move { LogRangeOutcome::Logs(vec![log]) })
        }
    }

    /// One SIGINT (the flag rising mid-fetch) stops scheduling: the
    /// in-flight range commits, no further range is claimed, the sidecar
    /// stays `scanning` with its gap durable, and a resume commits exactly
    /// the missing ranges with no duplicate deltas.
    #[tokio::test]
    async fn cancel_stops_claiming_and_resume_commits_without_duplicates() {
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.initial_tile_blocks = 300;
        let pool = B256::repeat_byte(0x01);
        let cancel = Arc::new(AtomicBool::new(false));
        let transport = Arc::new(CancelAfterFirstTransport {
            requests: Mutex::new(Vec::new()),
            cancel: Arc::clone(&cancel),
            armed: AtomicBool::new(true),
        });

        let report =
            run_v4_replay_scan_with_cancel(&mut sidecar, transport.clone(), &spec, &cancel)
                .await
                .unwrap();

        assert!(report.cancelled, "the scan reports its cooperative stop");
        assert_eq!(report.meta.status, ReplayStatus::Scanning);
        assert_eq!(
            committed(&report),
            vec![(0, 299)],
            "the in-flight range commits"
        );
        assert_eq!(
            transport.requests(),
            vec![(0, 299)],
            "no new range is claimed after the cancel rose"
        );
        assert_eq!(
            sidecar.coverage().unwrap().gaps,
            vec![BlockRange {
                start: 300,
                end: 999
            }]
        );
        assert_eq!(
            pool_rows(&sidecar, pool).len(),
            2,
            "one mint, two tick rows"
        );

        transport.armed.store(false, Ordering::SeqCst);
        let fresh = Arc::new(AtomicBool::new(false));
        let resumed =
            run_v4_replay_scan_with_cancel(&mut sidecar, transport.clone(), &spec, &fresh)
                .await
                .unwrap();

        assert!(!resumed.cancelled);
        assert_eq!(resumed.meta.status, ReplayStatus::Complete);
        assert_eq!(
            committed(&resumed),
            vec![(300, 599), (600, 899), (900, 999)],
            "resume commits only the gap"
        );
        assert_eq!(transport.requests().len(), 4, "no range is ever re-fetched");
        assert_eq!(sidecar.ranges().unwrap().len(), 4);
        let rows = pool_rows(&sidecar, pool);
        assert_eq!(rows.len(), 8, "four ranges, no duplicate deltas");
        assert_eq!(
            merged_totals(&rows),
            vec![
                (-60, net_delta(400), net_delta(400)),
                (60, net_delta(-400), net_delta(400))
            ]
        );
    }

    #[tokio::test]
    async fn a_gapless_scan_commits_each_tile_and_marks_the_window_complete() {
        let mut sidecar = sidecar(100, 999);
        let mut spec = scan_spec(100, 999);
        spec.initial_tile_blocks = 300;
        let pool = B256::repeat_byte(0x01);
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(
            100,
            399,
            vec![Step::Logs(vec![modify_liquidity_log(
                120, 0, pool, -60, 120, 1_000,
            )])],
        );
        transport.answering(400, 699, vec![Step::Logs(Vec::new())]);
        transport.answering(
            700,
            999,
            vec![Step::Logs(vec![
                modify_liquidity_log(750, 3, pool, -60, 120, -400),
                modify_liquidity_log(800, 1, pool, 0, 60, 25),
            ])],
        );

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(committed(&report), vec![(100, 399), (400, 699), (700, 999)]);
        assert_eq!(report.ranges_resumed, 0);
        assert_eq!(report.gaps_at_start, 1);
        assert_eq!(report.ranges_committed, 3);
        assert_eq!(report.logs, 3);
        assert_eq!(report.requests, 3);
        assert_eq!(report.retries, 0);
        assert_eq!(transport.request_count(), 3);
        assert_eq!(report.meta.status, ReplayStatus::Complete);
        assert!(report.coverage.is_gapless());
        assert!(report
            .checkpoints
            .iter()
            .all(|checkpoint| checkpoint.digest != B256::ZERO));

        // The sidecar stores per-range rows (a verifier merges them), and a
        // range's gross is signed: the burn makes range 700-999 gross negative.
        let rows = pool_rows(&sidecar, pool);
        assert_eq!(
            rows,
            vec![
                (-60, 100, 399, net_delta(1_000), net_delta(1_000)),
                (-60, 700, 999, net_delta(-400), net_delta(-400)),
                (0, 700, 999, net_delta(25), net_delta(25)),
                (60, 700, 999, net_delta(-25), net_delta(25)),
                (120, 100, 399, net_delta(-1_000), net_delta(1_000)),
                (120, 700, 999, net_delta(400), net_delta(-400)),
            ]
        );
        assert_eq!(
            merged_totals(&rows),
            vec![
                (-60, net_delta(600), net_delta(600)),
                (0, net_delta(25), net_delta(25)),
                (60, net_delta(-25), net_delta(25)),
                (120, net_delta(-600), net_delta(600)),
            ]
        );
    }

    #[tokio::test]
    async fn an_exact_hint_is_claimed_verbatim_and_its_remainder_is_chunked_at_the_hint_width() {
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.initial_tile_blocks = 1_000;
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Logs(Vec::new()));
        transport.answering(
            0,
            999,
            vec![Step::Fault {
                code: -32_000,
                message: "query returned more than 20000 results, retry with the range 0-399"
                    .to_owned(),
            }],
        );

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.hints_honoured, 1);
        assert_eq!(committed(&report), vec![(0, 399), (400, 799), (800, 999)]);
        assert_eq!(
            transport.requests(),
            vec![(0, 999), (0, 399), (400, 799), (800, 999)]
        );
        assert!(report.coverage.is_gapless());
    }

    #[tokio::test]
    async fn a_hint_that_does_not_start_at_the_request_start_bisects() {
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.initial_tile_blocks = 1_000;
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Logs(Vec::new()));
        transport.answering(
            0,
            999,
            vec![Step::Fault {
                code: -32_000,
                message: "too many results, retry with the range 200-999".to_owned(),
            }],
        );

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.hints_honoured, 0);
        assert_eq!(report.bisections, 1);
        assert_eq!(committed(&report), vec![(0, 499), (500, 999)]);
        assert!(report.coverage.is_gapless());
    }

    #[tokio::test]
    async fn a_range_cap_fault_bisects_until_the_tiles_fit() {
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.initial_tile_blocks = 1_000;
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Fault {
            code: RANGE_CAP_CODE,
            message: "exceed maximum block range: 5000".to_owned(),
        });
        transport.answering(0, 499, vec![Step::Logs(Vec::new())]);
        transport.answering(500, 999, vec![Step::Logs(Vec::new())]);

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.bisections, 1);
        assert_eq!(committed(&report), vec![(0, 499), (500, 999)]);
        assert!(report.coverage.is_gapless());
    }

    #[tokio::test]
    async fn a_dense_hint_never_merges_its_remainder_back_up() {
        // The pilot's regression: success-driven growth re-forming the ranges a
        // hint had just rejected looped ~900x per worker. The remainder must
        // stay at the hint width, and no claim may ever be wider afterwards.
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.initial_tile_blocks = 1_000;
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Logs(Vec::new()));
        transport.answering(
            0,
            999,
            vec![Step::Fault {
                code: -32_000,
                message: "retry with the range 0-49".to_owned(),
            }],
        );

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.hints_honoured, 1);
        assert_eq!(report.ranges_committed, 20);
        assert!(report.coverage.is_gapless());

        let requests = transport.requests();
        assert_eq!(requests.first().copied(), Some((0, 999)));
        assert_eq!(
            requests.len(),
            21,
            "one probe plus twenty claims, no repeats"
        );
        for (start, end) in requests.iter().skip(1) {
            assert!(
                end - start < 50,
                "claim {start}-{end} was merged above the hint width"
            );
        }
        assert!(report
            .checkpoints
            .iter()
            .all(|checkpoint| checkpoint.range_end - checkpoint.range_start < 50));
    }

    #[tokio::test]
    async fn a_transient_attempt_is_retried_then_committed() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        let pool = B256::repeat_byte(0x03);
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(
            0,
            99,
            vec![
                Step::Transient,
                Step::RateLimited,
                Step::Logs(vec![modify_liquidity_log(10, 0, pool, -60, 120, 42)]),
            ],
        );

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.requests, 3);
        assert_eq!(report.retries, 2);
        assert_eq!(committed(&report), vec![(0, 99)]);
        assert_eq!(report.logs, 1);
        assert!(report.coverage.is_gapless());
        let checkpoint = report.checkpoints.first().unwrap();
        assert_eq!(checkpoint.requests, 3);
        assert_eq!(checkpoint.retries, 2);
    }

    #[tokio::test]
    async fn an_exhausted_retry_budget_leaves_the_range_uncovered() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        spec.retry = RetryPolicy::immediate(2);
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Transient);

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            V4ReplayScanError::RangeExhausted {
                range_start: 0,
                range_end: 99,
                attempts: 2,
                cause: TransientCause::Transport,
            }
        ));
        assert_eq!(sidecar.gaps().unwrap(), vec![range(0, 99)]);
        assert_eq!(sidecar.ranges().unwrap().len(), 0);
        assert_eq!(sidecar.meta().unwrap().status, ReplayStatus::Scanning);
    }

    #[tokio::test]
    async fn a_resume_run_commits_only_the_gap_and_never_duplicates_a_delta() {
        let mut sidecar = sidecar(0, 999);
        let pool = B256::repeat_byte(0x04);

        // Pre-commit the first range exactly as an earlier run would have.
        let pre = aggregate_range_logs(
            MANAGER,
            range(0, 499),
            &[modify_liquidity_log(10, 0, pool, -60, 120, 500)],
        )
        .unwrap();
        sidecar
            .commit_range(RangeCommit {
                range_start: 0,
                range_end: 499,
                logs: pre.logs,
                digest: pre.digest,
                bytes: 0,
                requests: 1,
                retries: 0,
                deltas: pre.deltas,
            })
            .unwrap();

        let mut spec = scan_spec(0, 999);
        spec.initial_tile_blocks = 1_000;
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(
            500,
            999,
            vec![Step::Logs(vec![modify_liquidity_log(
                600, 0, pool, -60, 120, 300,
            )])],
        );

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.ranges_resumed, 1);
        assert_eq!(report.gaps_at_start, 1);
        assert_eq!(report.ranges_committed, 1);
        assert_eq!(report.requests, 1);
        assert_eq!(transport.requests(), vec![(500, 999)]);
        assert!(report.coverage.is_gapless());

        let rows_for_pool = pool_rows(&sidecar, pool);
        assert_eq!(
            rows_for_pool.len(),
            4,
            "two ticks across two ranges, one row each"
        );
        assert_eq!(
            merged_totals(&rows_for_pool)
                .iter()
                .map(|(tick, net, _)| (*tick, *net))
                .collect::<Vec<_>>(),
            vec![(-60, net_delta(800)), (120, net_delta(-800))],
            "the resumed range is added exactly once"
        );

        let mut rows = 0_usize;
        let mut net_sum = I256::ZERO;
        sidecar
            .visit_deltas(&mut |record| {
                rows += 1;
                net_sum = net_sum.saturating_add(record.net);
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, 4, "two ticks across two ranges, no duplicate rows");
        assert_eq!(
            net_sum,
            I256::ZERO,
            "a mint nets out against its upper tick"
        );

        // A second run over the now-complete window claims nothing and
        // duplicates nothing.
        let rerun = Arc::new(ScriptedTransport::new());
        let second = run_v4_replay_scan(&mut sidecar, rerun.clone(), &spec)
            .await
            .unwrap();
        assert_eq!(second.ranges_committed, 0);
        assert_eq!(second.gaps_at_start, 0);
        assert_eq!(rerun.request_count(), 0);
        assert_eq!(sidecar.ranges().unwrap().len(), 2);
        assert_eq!(second.meta.status, ReplayStatus::Complete);
    }

    #[tokio::test]
    async fn a_unit_width_range_cap_stops_the_run_loudly() {
        let mut sidecar = sidecar(7, 7);
        let mut spec = scan_spec(7, 7);
        spec.initial_tile_blocks = MIN_TILE_BLOCKS;
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Fault {
            code: RANGE_CAP_CODE,
            message: "exceed maximum block range".to_owned(),
        });

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            V4ReplayScanError::RangeCapAtUnitWidth {
                range_start: 7,
                range_end: 7,
                cause: BisectCause::RangeCap,
            }
        ));
        assert_eq!(sidecar.gaps().unwrap(), vec![range(7, 7)]);
    }

    #[tokio::test]
    async fn a_removed_log_stops_the_run_and_leaves_the_gap() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        let transport = Arc::new(ScriptedTransport::new());
        let reorged = Log {
            removed: true,
            ..modify_liquidity_log(5, 0, B256::repeat_byte(0x05), -60, 120, 10)
        };
        transport.answering(0, 99, vec![Step::Logs(vec![reorged])]);

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            V4ReplayScanError::Evidence {
                range_start: 0,
                range_end: 99,
                fault: ReplayEvidenceFault::Removed,
            }
        ));
        assert_eq!(sidecar.gaps().unwrap(), vec![range(0, 99)]);
    }

    #[tokio::test]
    async fn a_refused_rpc_fault_stops_the_run_and_leaves_the_gap() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Fault {
            code: -32_600,
            message: "invalid argument 0: cannot specify both blockHash and fromBlock".to_owned(),
        });

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            V4ReplayScanError::RangeRefused {
                range_start: 0,
                range_end: 99,
                cause: RefusalCause::RpcFault { code: -32_600, .. },
            }
        ));
        assert_eq!(sidecar.gaps().unwrap(), vec![range(0, 99)]);
    }

    #[tokio::test]
    async fn a_foreign_identity_refuses_before_claiming() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.identity = identity(10, 99);
        let transport = Arc::new(ScriptedTransport::new());

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(matches!(error, V4ReplayScanError::IdentityMismatch));
        assert_eq!(transport.request_count(), 0);
    }

    #[tokio::test]
    async fn four_workers_cover_a_multi_tile_window_without_losing_a_claim() {
        let mut sidecar = sidecar(0, 4_999);
        let mut spec = scan_spec(0, 4_999);
        spec.workers = 4;
        spec.initial_tile_blocks = 500;
        let transport = Arc::new(ScriptedTransport::new());
        transport.always(Step::Logs(Vec::new()));

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.ranges_committed, 10);
        assert_eq!(transport.request_count(), 10);
        assert!(report.coverage.is_gapless());
        assert_eq!(report.meta.status, ReplayStatus::Complete);
    }

    #[test]
    fn the_pacer_holds_the_global_rate_ceiling_against_a_fake_clock() {
        let mut pacer = RatePacer::enforced(MAX_REQUESTS_PER_SECOND);
        assert_eq!(pacer.interval(), Duration::from_millis(200));

        let mut now = 0_u64;
        let mut issued = Vec::new();
        for _ in 0..7 {
            let wait = pacer.reserve(now);
            now = now.saturating_add(wait);
            issued.push(now);
        }
        assert_eq!(
            issued,
            vec![
                0,
                200_000_000,
                400_000_000,
                600_000_000,
                800_000_000,
                1_000_000_000,
                1_200_000_000,
            ]
        );
        // No one-second window may hold more than the ceiling.
        let in_first_second = issued.iter().filter(|at| **at < 1_000_000_000).count();
        assert_eq!(in_first_second, MAX_REQUESTS_PER_SECOND as usize);

        // An idle stretch does not bank credit: the next reservation may issue
        // immediately, but the one after it still owes the interval.
        let mut idle = RatePacer::enforced(MAX_REQUESTS_PER_SECOND);
        assert_eq!(idle.reserve(0), 0);
        assert_eq!(idle.reserve(5_000_000_000), 0);
        assert_eq!(idle.reserve(5_000_000_000), 200_000_000);

        // The ceiling is clamped, and `unpaced` never waits.
        assert_eq!(
            RatePacer::enforced(1_000).interval(),
            Duration::from_millis(200)
        );
        let mut unpaced = RatePacer::unpaced();
        assert_eq!(unpaced.reserve(0), 0);
        assert_eq!(unpaced.reserve(0), 0);
        assert_eq!(unpaced.wait_needed(0), 0);
    }

    #[test]
    fn the_tile_learner_shrinks_on_density_and_grows_on_sparseness() {
        assert_eq!(AdaptiveTile::new(1).width(), MIN_TILE_BLOCKS);
        assert_eq!(AdaptiveTile::new(u64::MAX).width(), MAX_TILE_BLOCKS);

        let mut tile = AdaptiveTile::new(MAX_TILE_BLOCKS);
        tile.observe(MAX_TILE_BLOCKS, 19_500);
        let dense = tile.width();
        assert!(
            dense < MAX_TILE_BLOCKS,
            "a capped answer must shrink the tile"
        );
        assert!(dense >= MIN_TILE_BLOCKS);

        tile.observe(dense, 10);
        assert!(tile.width() > dense, "a sparse answer must grow the tile");

        tile.from_hint(range(1_000, 1_049));
        assert_eq!(tile.width(), MIN_TILE_BLOCKS);

        tile.shrink(10_000);
        assert_eq!(tile.width(), MIN_TILE_BLOCKS);
    }

    #[test]
    fn the_retry_policy_doubles_to_its_ceiling_and_keeps_jitter_bounded() {
        let policy = RetryPolicy {
            max_attempts: 8,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(4),
        };
        assert_eq!(
            policy.delay_for(1, Duration::ZERO),
            Duration::from_millis(500)
        );
        assert_eq!(policy.delay_for(2, Duration::ZERO), Duration::from_secs(1));
        assert_eq!(policy.delay_for(3, Duration::ZERO), Duration::from_secs(2));
        assert_eq!(policy.delay_for(4, Duration::ZERO), Duration::from_secs(4));
        assert_eq!(policy.delay_for(9, Duration::ZERO), Duration::from_secs(4));

        let jitter = jitter_for(range(0, 99), 3, policy.jitter_ceiling());
        assert!(jitter <= policy.jitter_ceiling());
        assert_eq!(
            jitter_for(range(0, 99), 3, Duration::ZERO),
            Duration::ZERO,
            "an immediate policy never waits"
        );
    }

    #[test]
    fn the_retry_hint_parser_refuses_malformed_and_inverted_pairs() {
        assert_eq!(
            parse_retry_hint("retry with the range 123-456"),
            Some(range(123, 456))
        );
        assert_eq!(
            parse_retry_hint("query returned more than 20000 results, retry with the range 10-19"),
            Some(range(10, 19))
        );
        assert_eq!(parse_retry_hint("retry with the range 456-123"), None);
        assert_eq!(parse_retry_hint("retry with the range 12x-19"), None);
        assert_eq!(parse_retry_hint("exceed maximum block range: 5000"), None);
        assert_eq!(parse_retry_hint(""), None);
    }

    #[test]
    fn only_a_shrinking_hint_at_the_request_start_is_honoured() {
        let request = range(0, 999);
        let hint = |message: &str| {
            classify_attempt(
                &LogRangeOutcome::RpcFault {
                    code: -32_000,
                    message: message.to_owned(),
                },
                request,
            )
        };
        assert_eq!(
            hint("retry with the range 0-399"),
            AttemptDecision::Hint(range(0, 399))
        );
        assert_eq!(
            hint("retry with the range 200-999"),
            AttemptDecision::Bisect(BisectCause::HintNotAtRequestStart)
        );
        assert_eq!(
            hint("retry with the range 0-999"),
            AttemptDecision::Bisect(BisectCause::HintCoversRequest)
        );
        assert_eq!(
            hint("retry with the range 2000-2999"),
            AttemptDecision::Bisect(BisectCause::HintOutsideRequest)
        );
        assert_eq!(
            classify_attempt(&LogRangeOutcome::Transient, request),
            AttemptDecision::Retry(TransientCause::Transport)
        );
        assert_eq!(
            classify_attempt(&LogRangeOutcome::RateLimited, request),
            AttemptDecision::Retry(TransientCause::RateLimited)
        );
        assert_eq!(
            classify_attempt(
                &LogRangeOutcome::RpcFault {
                    code: -32_005,
                    message: "too many requests".to_owned(),
                },
                request
            ),
            AttemptDecision::Retry(TransientCause::RateLimited)
        );
        assert_eq!(
            classify_attempt(&LogRangeOutcome::Logs(Vec::new()), request),
            AttemptDecision::Complete
        );
    }

    #[test]
    fn a_plan_clamps_workers_and_rate_and_refuses_a_foreign_topic() {
        let mut spec = scan_spec(0, 99);
        spec.workers = 100;
        spec.max_requests_per_second = Some(1_000);
        let plan = Plan::new(&spec).unwrap();
        assert_eq!(plan.workers, MAX_WORKERS);
        assert_eq!(plan.pacer().interval(), Duration::from_millis(200));

        spec.workers = 0;
        assert_eq!(Plan::new(&spec).unwrap().workers, DEFAULT_WORKERS);

        spec.retry = RetryPolicy::immediate(0);
        assert!(matches!(
            Plan::new(&spec),
            Err(V4ReplayScanError::InvalidSpec(_))
        ));

        let mut foreign = scan_spec(0, 99);
        foreign.identity.topic0 = B256::repeat_byte(0x01);
        assert!(matches!(
            Plan::new(&foreign),
            Err(V4ReplayScanError::InvalidSpec(_))
        ));
    }

    #[test]
    fn signed_mint_and_burn_accumulate_into_net_and_gross() {
        let pool = B256::repeat_byte(0x09);
        let logs = vec![
            modify_liquidity_log(10, 0, pool, -60, 120, 100),
            modify_liquidity_log(20, 0, pool, -60, 120, -40),
        ];
        let replay = aggregate_range_logs(MANAGER, range(0, 99), &logs).unwrap();
        assert_eq!(replay.logs, 2);
        let ticks: Vec<(i32, I256, I256)> = replay
            .deltas
            .iter()
            .map(|delta| (delta.tick, delta.net, delta.gross))
            .collect();
        assert_eq!(
            ticks,
            vec![
                (-60, net_delta(60), net_delta(60)),
                (120, net_delta(-60), net_delta(60)),
            ]
        );
        assert_eq!(
            replay
                .deltas
                .iter()
                .fold(I256::ZERO, |sum, delta| sum.saturating_add(delta.net)),
            I256::ZERO
        );
        assert!(replay.deltas.iter().all(|delta| delta.manager == MANAGER));
    }

    #[test]
    fn the_evidence_digest_is_canonical_over_log_order() {
        let pool = B256::repeat_byte(0x0a);
        let first = modify_liquidity_log(10, 1, pool, -60, 120, 7);
        let second = modify_liquidity_log(20, 0, pool, 0, 60, 5);
        let forward =
            aggregate_range_logs(MANAGER, range(0, 99), &[first.clone(), second.clone()]).unwrap();
        let forward_again =
            aggregate_range_logs(MANAGER, range(0, 99), &[first.clone(), second.clone()]).unwrap();
        assert_eq!(forward.digest, forward_again.digest);

        let changed = aggregate_range_logs(
            MANAGER,
            range(0, 99),
            &[first, modify_liquidity_log(20, 0, pool, 0, 60, 6)],
        )
        .unwrap();
        assert_ne!(forward.digest, changed.digest);
    }

    fn refused(logs: &[Log]) -> ReplayEvidenceFault {
        aggregate_range_logs(MANAGER, range(0, 99), logs).unwrap_err()
    }

    #[test]
    fn every_ordering_and_accounting_refusal_is_typed() {
        let pool = B256::repeat_byte(0x0b);
        let base = modify_liquidity_log(5, 0, pool, -60, 120, 10);

        assert_eq!(
            refused(&[Log {
                removed: true,
                ..base.clone()
            }]),
            ReplayEvidenceFault::Removed
        );
        assert_eq!(
            refused(&[Log {
                block_hash: None,
                ..base.clone()
            }]),
            ReplayEvidenceFault::MissingField { field: "blockHash" }
        );
        assert_eq!(
            refused(&[Log {
                transaction_hash: None,
                ..base.clone()
            }]),
            ReplayEvidenceFault::MissingField {
                field: "transactionHash"
            }
        );
        assert_eq!(
            refused(&[modify_liquidity_log(200, 0, pool, -60, 120, 10)]),
            ReplayEvidenceFault::OutOfRange {
                block: 200,
                request_start: 0,
                request_end: 99,
            }
        );
        assert_eq!(
            refused(&[
                modify_liquidity_log(5, 9, pool, -60, 120, 10),
                modify_liquidity_log(5, 2, pool, -60, 120, 10),
            ]),
            ReplayEvidenceFault::OutOfOrder {
                block: 5,
                log_index: 2,
                previous_block: 5,
                previous_log_index: 9,
            }
        );
        assert_eq!(
            refused(&[base.clone(), base.clone()]),
            ReplayEvidenceFault::Duplicate {
                transaction_hash: tx_hash(5, 0),
                log_index: 0,
            }
        );
        assert_eq!(
            refused(&[modify_liquidity_log(5, 0, pool, 120, -60, 10)]),
            ReplayEvidenceFault::InvertedTicks {
                tick_lower: 120,
                tick_upper: -60,
            }
        );
    }

    #[test]
    fn a_foreign_or_malformed_log_is_refused_by_shape() {
        let pool = B256::repeat_byte(0x0c);
        let wrong_manager = modify_liquidity_log(5, 0, pool, -60, 120, 10);
        let wrong_manager = Log {
            inner: alloy::primitives::Log::new_unchecked(
                Address::from([0x99_u8; 20]),
                wrong_manager.inner.topics().to_vec(),
                wrong_manager.inner.data.data.clone(),
            ),
            ..wrong_manager
        };
        assert_eq!(
            refused(&[wrong_manager]),
            ReplayEvidenceFault::WrongManager {
                address: Address::from([0x99_u8; 20]),
            }
        );

        let wrong_topic = modify_liquidity_log(5, 0, pool, -60, 120, 10);
        let wrong_topic = Log {
            inner: alloy::primitives::Log::new_unchecked(
                MANAGER,
                vec![
                    B256::repeat_byte(0x11),
                    pool,
                    Address::from([0x11_u8; 20]).into_word(),
                ],
                wrong_topic.inner.data.data.clone(),
            ),
            ..wrong_topic
        };
        assert_eq!(
            refused(&[wrong_topic]),
            ReplayEvidenceFault::WrongTopic {
                topic0: B256::repeat_byte(0x11),
            }
        );

        let undecodable = modify_liquidity_log(5, 0, pool, -60, 120, 10);
        let undecodable = Log {
            inner: alloy::primitives::Log::new_unchecked(
                MANAGER,
                vec![V4_MODIFY_LIQUIDITY_TOPIC, pool],
                undecodable.inner.data.data.clone(),
            ),
            ..undecodable
        };
        assert_eq!(refused(&[undecodable]), ReplayEvidenceFault::Undecodable);
    }

    fn bulk_logs(count: u64, block: u64) -> Vec<Log> {
        let pool = B256::repeat_byte(0x0d);
        (0..count)
            .map(|index| modify_liquidity_log(block, index, pool, -60, 60, 1))
            .collect()
    }

    #[test]
    fn an_answer_at_the_result_cap_is_a_bisection_never_a_completion() {
        assert_eq!(
            classify_attempt(
                &LogRangeOutcome::Logs(bulk_logs(RESULT_CAP, 0)),
                range(0, 99)
            ),
            AttemptDecision::Bisect(BisectCause::ResultCap)
        );
        assert_eq!(
            classify_attempt(
                &LogRangeOutcome::Logs(bulk_logs(RESULT_CAP - 1, 0)),
                range(0, 99)
            ),
            AttemptDecision::Complete
        );
    }

    /// V4R-01a falsifier: a 20,000-log answer (a possibly truncated prefix)
    /// must never commit under the parent range; the scan bisects and the
    /// refetched halves, strictly under the cap, are what commit.
    #[tokio::test]
    async fn a_result_cap_answer_bisects_and_refetches_instead_of_committing() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(0, 99, vec![Step::Logs(bulk_logs(RESULT_CAP, 0))]);
        transport.answering(0, 49, vec![Step::Logs(Vec::new())]);
        transport.answering(50, 99, vec![Step::Logs(Vec::new())]);

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(
            transport.requests(),
            vec![(0, 99), (0, 49), (50, 99)],
            "the parent is refetched as halves, never committed as answered"
        );
        assert_eq!(committed(&report), vec![(0, 49), (50, 99)]);
        assert_eq!(report.bisections, 1);
        assert_eq!(report.logs, 0);
        assert!(report.coverage.is_gapless());
    }

    #[tokio::test]
    async fn an_answer_just_under_the_result_cap_commits() {
        let mut sidecar = sidecar(0, 0);
        let spec = scan_spec(0, 0);
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(0, 0, vec![Step::Logs(bulk_logs(RESULT_CAP - 1, 0))]);

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(report.ranges_committed, 1);
        assert_eq!(report.logs, RESULT_CAP - 1);
        assert_eq!(report.checkpoints[0].logs, RESULT_CAP - 1);
        assert_eq!(report.meta.status, ReplayStatus::Complete);
    }

    /// At unit width there is nothing left to bisect: the cap answer is a
    /// loud refusal and no checkpoint is written for the range.
    #[tokio::test]
    async fn a_result_cap_answer_at_unit_width_refuses_without_a_checkpoint() {
        let mut sidecar = sidecar(7, 7);
        let spec = scan_spec(7, 7);
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(7, 7, vec![Step::Logs(bulk_logs(RESULT_CAP, 7))]);

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            V4ReplayScanError::RangeCapAtUnitWidth {
                range_start: 7,
                range_end: 7,
                cause: BisectCause::ResultCap,
            }
        ));
        assert!(
            sidecar.ranges().unwrap().is_empty(),
            "no checkpoint written"
        );
        assert_eq!(sidecar.gaps().unwrap(), vec![range(7, 7)]);
    }

    /// V4R-12: ancestor probes (the parent's attempts and retries) land on
    /// the first hint child exactly once; the remainder sibling starts at
    /// zero, so checkpoint requests sum to the requests actually issued.
    #[tokio::test]
    async fn a_hint_carries_the_parent_tally_to_its_first_child_only() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        let pool = B256::repeat_byte(0x0e);
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(
            0,
            99,
            vec![
                Step::RateLimited,
                Step::Fault {
                    code: RANGE_CAP_CODE,
                    message: "exceed maximum block range: retry with the range 0-49".to_owned(),
                },
            ],
        );
        transport.answering(
            0,
            49,
            vec![Step::Logs(vec![modify_liquidity_log(
                0, 0, pool, -60, 60, 100,
            )])],
        );
        transport.answering(50, 99, vec![Step::Logs(Vec::new())]);

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(committed(&report), vec![(0, 49), (50, 99)]);
        let hint_child = &report.checkpoints[0];
        assert_eq!(
            (hint_child.requests, hint_child.retries),
            (3, 1),
            "two ancestor attempts (one retry) plus its own attempt"
        );
        let remainder = &report.checkpoints[1];
        assert_eq!((remainder.requests, remainder.retries), (1, 0));
        assert_eq!(report.requests, 4, "every issued request is accounted once");
        assert_eq!(
            report
                .checkpoints
                .iter()
                .map(|checkpoint| checkpoint.requests)
                .sum::<u64>(),
            report.requests
        );
        assert_eq!(report.retries, 1);
    }

    #[tokio::test]
    async fn a_bisection_carries_the_parent_tally_to_its_left_child_only() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(
            0,
            99,
            vec![Step::Fault {
                code: RANGE_CAP_CODE,
                message: "exceed maximum block range".to_owned(),
            }],
        );
        transport.answering(0, 49, vec![Step::Logs(Vec::new())]);
        transport.answering(50, 99, vec![Step::Logs(Vec::new())]);

        let report = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();

        assert_eq!(
            (
                report.checkpoints[0].requests,
                report.checkpoints[1].requests
            ),
            (2, 1),
            "the parent probe lands on the left child only"
        );
        assert_eq!(report.requests, 3);
        assert_eq!(report.bisections, 1);
    }

    #[derive(Default)]
    struct RecordingSink {
        committed: Mutex<Vec<RangeCheckpoint>>,
        finished: Mutex<Vec<(u64, bool)>>,
    }

    impl V4ReplayProgressSink for RecordingSink {
        fn range_committed(&self, checkpoint: &RangeCheckpoint) {
            self.committed.lock().unwrap().push(checkpoint.clone());
        }

        fn scan_finished(&self, report: &V4ReplayReport) {
            self.finished
                .lock()
                .unwrap()
                .push((report.ranges_committed, report.cancelled));
        }
    }

    /// V4R-11: the progress sink observes every commit in order plus one
    /// finished summary, without altering what the scan commits.
    #[tokio::test]
    async fn the_progress_sink_reports_commits_and_the_finished_summary() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 100;
        let transport = Arc::new(ScriptedTransport::new());
        let sink = Arc::new(RecordingSink::default());

        let report = run_v4_replay_scan_with_cancel_and_progress(
            &mut sidecar,
            transport.clone(),
            &spec,
            &AtomicBool::new(false),
            sink.clone(),
        )
        .await
        .unwrap();

        assert_eq!(*sink.committed.lock().unwrap(), report.checkpoints);
        assert_eq!(*sink.finished.lock().unwrap(), vec![(1, false)]);
    }

    /// Progress survives cancellation: the in-flight range that commits
    /// during the drain is reported, and the summary carries `cancelled`.
    #[tokio::test]
    async fn the_progress_sink_reports_the_commit_that_lands_during_cancel_drain() {
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.initial_tile_blocks = 300;
        let cancel = Arc::new(AtomicBool::new(false));
        let transport = Arc::new(CancelAfterFirstTransport {
            requests: Mutex::new(Vec::new()),
            cancel: Arc::clone(&cancel),
            armed: AtomicBool::new(true),
        });
        let sink = Arc::new(RecordingSink::default());

        let report = run_v4_replay_scan_with_cancel_and_progress(
            &mut sidecar,
            transport.clone(),
            &spec,
            &cancel,
            sink.clone(),
        )
        .await
        .unwrap();

        assert!(report.cancelled);
        let reported = sink.committed.lock().unwrap();
        assert_eq!(reported.len(), 1);
        assert_eq!((reported[0].range_start, reported[0].range_end), (0, 299));
        assert_eq!(*sink.finished.lock().unwrap(), vec![(1, true)]);
    }

    /// V4R-10 scanner side: the scan-limit fault keeps its exact
    /// `(INVALID_FILTER_CODE, SCAN_LIMIT_MESSAGE)` shape, distinct from a
    /// genuine refusal on the same code, so a caller masking a limit stop
    /// can prefer the genuine error instead of matching on code alone.
    #[test]
    fn the_scan_limit_fault_is_typed_apart_from_genuine_refusals() {
        let request = range(0, 99);
        assert_eq!(
            classify_attempt(
                &LogRangeOutcome::RpcFault {
                    code: INVALID_FILTER_CODE,
                    message: SCAN_LIMIT_MESSAGE.to_owned(),
                },
                request,
            ),
            AttemptDecision::Refuse(RefusalCause::RpcFault {
                code: INVALID_FILTER_CODE,
                message: SCAN_LIMIT_MESSAGE.to_owned(),
            })
        );
        assert_eq!(
            classify_attempt(
                &LogRangeOutcome::RpcFault {
                    code: INVALID_FILTER_CODE,
                    message: "some other invalid-params fault".to_owned(),
                },
                request,
            ),
            AttemptDecision::Refuse(RefusalCause::RpcFault {
                code: INVALID_FILTER_CODE,
                message: "some other invalid-params fault".to_owned(),
            })
        );
    }

    /// Three-wide drain script for the limit-vs-genuine race (R2): with a
    /// 100-block tile over 0..=999 the first three claims are 0-99, 100-199
    /// and 200-299. Request #2 answers the scan-limit fault immediately;
    /// #1 and #3 stay in flight (20ms / 60ms) so their outcomes are applied
    /// only during the drain the limit refusal must trigger. #3 answers a
    /// genuine refusal (same code, other message) or empty logs per flag.
    struct LimitDrainTransport {
        requests: Mutex<Vec<(u64, u64)>>,
        third_is_genuine: bool,
    }

    impl LimitDrainTransport {
        fn requests(&self) -> Vec<(u64, u64)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl ReplayLogTransport for LimitDrainTransport {
        fn fetch_modify_liquidity_logs(&self, range: BlockRange) -> ReplayLogFuture<'_> {
            self.requests.lock().unwrap().push((range.start, range.end));
            let third_is_genuine = self.third_is_genuine;
            Box::pin(async move {
                match (range.start, range.end) {
                    (0, 99) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        LogRangeOutcome::Logs(Vec::new())
                    }
                    (100, 199) => LogRangeOutcome::RpcFault {
                        code: INVALID_FILTER_CODE,
                        message: SCAN_LIMIT_MESSAGE.to_owned(),
                    },
                    (200, 299) => {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        if third_is_genuine {
                            LogRangeOutcome::RpcFault {
                                code: INVALID_FILTER_CODE,
                                message: "genuine fault from an in-flight fetch".to_owned(),
                            }
                        } else {
                            LogRangeOutcome::Logs(Vec::new())
                        }
                    }
                    _ => LogRangeOutcome::Logs(Vec::new()),
                }
            })
        }
    }

    /// R2: request #2 reaches the scan limit while #3 is already in flight
    /// with a genuine refusal. The limit stops scheduling, the in-flight
    /// outcomes drain (the successful #1 still commits), and the genuine
    /// refusal - not the limit - is the error returned.
    #[tokio::test]
    async fn a_genuine_fault_from_an_in_flight_fetch_wins_over_the_scan_limit() {
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.workers = 3;
        spec.initial_tile_blocks = 100;
        let transport = Arc::new(LimitDrainTransport {
            requests: Mutex::new(Vec::new()),
            third_is_genuine: true,
        });

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(
            matches!(
                &error,
                V4ReplayScanError::RangeRefused {
                    range_start: 200,
                    range_end: 299,
                    cause: RefusalCause::RpcFault {
                        code: INVALID_FILTER_CODE,
                        message,
                    },
                } if message == "genuine fault from an in-flight fetch"
            ),
            "the genuine in-flight refusal wins over the limit: {error:?}"
        );
        assert!(!is_scan_limit_refusal(&error));
        assert_eq!(
            transport.requests(),
            vec![(0, 99), (100, 199), (200, 299)],
            "no claim is scheduled after the limit refusal"
        );
        assert_eq!(
            sidecar.coverage().unwrap().gaps,
            vec![range(100, 999)],
            "the in-flight success before the limit landed; the rest stays uncovered"
        );
    }

    /// R2/R3: with no genuine error in flight, the drain commits every
    /// in-flight success and only then returns the exact limit refusal -
    /// the pair `run.rs` maps to `ScanIncomplete` downstream.
    #[tokio::test]
    async fn a_plain_scan_limit_drains_in_flight_successes_and_returns_the_limit() {
        let mut sidecar = sidecar(0, 999);
        let mut spec = scan_spec(0, 999);
        spec.workers = 3;
        spec.initial_tile_blocks = 100;
        let transport = Arc::new(LimitDrainTransport {
            requests: Mutex::new(Vec::new()),
            third_is_genuine: false,
        });

        let error = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap_err();

        assert!(
            is_scan_limit_refusal(&error),
            "a plain limit stop keeps its exact (code, message) pair: {error:?}"
        );
        assert!(matches!(
            &error,
            V4ReplayScanError::RangeRefused {
                range_start: 100,
                range_end: 199,
                cause: RefusalCause::RpcFault {
                    code: INVALID_FILTER_CODE,
                    message,
                },
            } if message == SCAN_LIMIT_MESSAGE
        ));
        assert_eq!(
            transport.requests(),
            vec![(0, 99), (100, 199), (200, 299)],
            "no claim is scheduled after the limit refusal"
        );
        assert_eq!(
            sidecar.coverage().unwrap().gaps,
            vec![range(100, 199), range(300, 999)],
            "both in-flight neighbours commit during the drain; the never-claimed tail stays uncovered"
        );
    }

    /// V4R-07: the stored per-range digest is consumed by refetching a
    /// caller-selected sample and recomputing it; matches verify, a
    /// diverged refetch and a missing checkpoint both refuse loudly.
    #[tokio::test]
    async fn verify_range_digests_matches_and_refuses_mismatch_and_missing() {
        let mut sidecar = sidecar(0, 99);
        let mut spec = scan_spec(0, 99);
        spec.initial_tile_blocks = 50;
        let pool = B256::repeat_byte(0x0f);
        let transport = Arc::new(ScriptedTransport::new());
        transport.answering(
            0,
            49,
            vec![Step::Logs(vec![modify_liquidity_log(
                0, 0, pool, -60, 60, 100,
            )])],
        );
        transport.answering(50, 99, vec![Step::Logs(Vec::new())]);
        let scanned = run_v4_replay_scan(&mut sidecar, transport.clone(), &spec)
            .await
            .unwrap();
        assert_eq!(committed(&scanned), vec![(0, 49), (50, 99)]);

        let report =
            verify_range_digests(&sidecar, transport.clone(), &[range(0, 49), range(50, 99)])
                .await
                .unwrap();
        assert_eq!(report.ranges_verified, 2);
        assert_eq!(report.logs_verified, 1);
        assert_eq!(report.checkpoints, scanned.checkpoints);

        let diverged = Arc::new(ScriptedTransport::new());
        diverged.answering(
            0,
            49,
            vec![Step::Logs(vec![modify_liquidity_log(
                0, 0, pool, -60, 60, 200,
            )])],
        );
        let error = verify_range_digests(&sidecar, diverged, &[range(0, 49)])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            V4ReplayDigestError::DigestMismatch {
                range_start: 0,
                range_end: 49,
                stored,
                recomputed,
            } if stored != recomputed
        ));

        let error = verify_range_digests(&sidecar, transport.clone(), &[range(0, 99)])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            V4ReplayDigestError::MissingCheckpoint {
                range_start: 0,
                range_end: 99,
            }
        ));
    }
}
