//! The `--to-block` block-target semantics (ADR-111 D2).
//!
//! Parsing, observation, and resolution are separate so each is testable
//! offline:
//!
//! - [`ToBlockSpec`] keeps every parsed form distinct: a bare tag is its own
//!   tag (never "the chain tip"), and an explicit zero offset is still an
//!   offset;
//! - [`BlockTargetRequest`] keeps "no `--to-block` supplied" distinct from an
//!   operator-supplied value, because the default target is the
//!   finalized-bounded `min(finalized watermark, latest - reorg horizon)` while
//!   an explicit `latest:-64` is exactly latest minus 64;
//! - [`resolve_block_target`] reads the chain and returns the concrete block
//!   plus the head observation it was derived from, for the target state
//!   machine to compare a stored cursor against.
//!
//! A numeric target is exact and takes no chain read. A tag the provider cannot
//! answer keeps its identity in the error: `finalized` support failures are
//! [`CliError::FinalizedUnsupported`], and a failed `finalized` observation is
//! [`CliError::FinalizedObservationFailed`]. There is no fallback target.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use alloy::eips::BlockNumberOrTag;
use alloy::network::Ethereum;
use alloy::primitives::Address;
use alloy::providers::Provider;
use alloy::transports::{RpcError, TransportErrorKind};
use degenbot_rpc::provider::AlloyProvider;

use crate::error::{CliError, UnknownVariant};

pub const DEFAULT_CHUNK_SIZE: u64 = 10_000;

/// The operator's reorg horizon: the default target stays at or below
/// `latest - this`, so routine backfill is both behind the reorg horizon and
/// eligible for continuous startup without a rebase. It is operator policy, not
/// a protocol-finality claim (ADR-111 D2).
pub const DEFAULT_REORG_HORIZON: u64 = 64;

pub const DEFAULT_VERIFY_ALL_INTERVAL: u64 = 1_000_000;

/// The widest block range a single `eth_getLogs` request may span: the
/// per-request clamp the chunk loop builds `degenbot-rpc`'s `LogFetcher`
/// with, capping the RPC request range independently of the `--chunk` commit
/// granularity. Exposing it lets an operator point the
/// updater at a public RPC whose `eth_getLogs` range limit is tighter than the
/// default `--chunk` (e.g. dRPC's free plan) without shrinking the commit chunk.
/// The core rejects `0`.
pub const DEFAULT_MAX_BLOCK_RANGE: u64 = 10_000;

/// The RPC retry budget the console's spot reads use.
const RPC_MAX_RETRIES: u32 = 5;

/// A block tag accepted by `--to-block`. Every tag keeps its own identity: it
/// names one exact chain coordinate, never "the tip".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlockTag {
    Latest,
    Earliest,
    Pending,
    Safe,
    Finalized,
}

impl BlockTag {
    /// Every tag, in declaration order — the set an unrecognized `--to-block`
    /// tag is judged against.
    pub const ALL: [Self; 5] = [
        Self::Latest,
        Self::Earliest,
        Self::Pending,
        Self::Safe,
        Self::Finalized,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::Earliest => "earliest",
            Self::Pending => "pending",
            Self::Safe => "safe",
            Self::Finalized => "finalized",
        }
    }

    #[must_use]
    pub const fn to_alloy(self) -> BlockNumberOrTag {
        match self {
            Self::Latest => BlockNumberOrTag::Latest,
            Self::Earliest => BlockNumberOrTag::Earliest,
            Self::Pending => BlockNumberOrTag::Pending,
            Self::Safe => BlockNumberOrTag::Safe,
            Self::Finalized => BlockNumberOrTag::Finalized,
        }
    }
}

impl TryFrom<&str> for BlockTag {
    type Error = UnknownVariant;

    /// # Errors
    ///
    /// [`UnknownVariant`] for a tag outside the closed set, naming the raw
    /// input and the known tags.
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        match raw {
            "latest" => Ok(Self::Latest),
            "earliest" => Ok(Self::Earliest),
            "pending" => Ok(Self::Pending),
            "safe" => Ok(Self::Safe),
            "finalized" => Ok(Self::Finalized),
            _ => Err(UnknownVariant {
                raw: raw.to_owned(),
                known: Self::ALL.iter().map(|tag| tag.as_str()).collect(),
            }),
        }
    }
}

/// A parsed `--to-block` value, before the tag's block number is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToBlockSpec {
    /// A concrete block number: exact, and read from no tag.
    Number(u64),
    /// A bare tag: that tag's own block.
    Tag(BlockTag),
    /// A tag plus a signed offset: the tag's block number plus `offset`.
    TagOffset { tag: BlockTag, offset: i64 },
}

impl ToBlockSpec {
    /// The tag this spec reads, if it names one.
    #[must_use]
    pub const fn tag(self) -> Option<BlockTag> {
        match self {
            Self::Number(_) => None,
            Self::Tag(tag) | Self::TagOffset { tag, .. } => Some(tag),
        }
    }

    /// The signed offset added to the tag's block (`0` for a bare tag).
    #[must_use]
    pub const fn offset(self) -> i64 {
        match self {
            Self::TagOffset { offset, .. } => offset,
            _ => 0,
        }
    }
}

/// What a run was asked to reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockTargetRequest {
    /// No `--to-block` was supplied: the finalized-bounded default target.
    Default,
    /// The operator supplied a value, which keeps its own semantics.
    Explicit(ToBlockSpec),
}

impl BlockTargetRequest {
    /// Parse the raw `--to-block` value; `None` is the default request.
    ///
    /// # Errors
    ///
    /// [`CliError::InvalidBlockTag`] for a malformed tag or offset.
    pub fn parse(raw: Option<&str>) -> Result<Self, CliError> {
        match raw {
            None => Ok(Self::Default),
            Some(raw) => parse_to_block(raw).map(Self::Explicit),
        }
    }
}

/// The chain state a tag-based target was resolved beside: the tip and the
/// chain-reported finalized watermark, the two heights the target state machine
/// compares its targets against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetObservations {
    pub latest: u64,
    pub finalized: u64,
}

/// A resolved block target: the concrete block plus the observation it was
/// derived from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTarget {
    /// The concrete block the run must reach.
    pub block: u64,
    /// The head observation taken with the target; `None` for a numeric target,
    /// which resolves exactly without a chain read.
    pub observations: Option<TargetObservations>,
}

/// Parse a `--to-block` string into a [`ToBlockSpec`].
///
/// # Errors
///
/// [`CliError::InvalidBlockTag`] for a malformed tag or offset, rendering the
/// exact `Invalid block tag: {tag}` refusal.
pub fn parse_to_block(raw: &str) -> Result<ToBlockSpec, CliError> {
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        return raw
            .parse::<u64>()
            .map(ToBlockSpec::Number)
            .map_err(|_| CliError::InvalidBlockTag(raw.to_string()));
    }
    let Some((tag_raw, offset_raw)) = raw.split_once(':') else {
        return BlockTag::try_from(raw)
            .map(ToBlockSpec::Tag)
            .map_err(|_| CliError::InvalidBlockTag(raw.to_string()));
    };
    let tag =
        BlockTag::try_from(tag_raw).map_err(|_| CliError::InvalidBlockTag(tag_raw.to_string()))?;
    let offset = offset_raw
        .trim()
        .parse::<i64>()
        .map_err(|_| CliError::InvalidBlockTag(tag.as_str().to_string()))?;
    Ok(ToBlockSpec::TagOffset { tag, offset })
}

/// Resolve a target request to the concrete block it must reach.
///
/// The default request reads the finalized watermark and the tip and returns
/// `min(finalized, latest - `[`DEFAULT_REORG_HORIZON`]`)`. An explicit spec
/// keeps its own arithmetic: a numeric target is used as-is and reads nothing, a
/// bare tag resolves to that tag's own block, and a tag offset adds to its own
/// tag's block. A tag-based target carries the head observation it was resolved
/// beside.
///
/// # Errors
///
/// [`CliError::BlockResolution`] when a non-finalized tag read fails, the tag
/// answers no block, or an offset lands outside `u64`.
/// [`CliError::FinalizedUnsupported`] when the provider cannot answer the
/// `finalized` tag (invalid params, method not found, unknown tag), and
/// [`CliError::FinalizedObservationFailed`] when that observation itself fails
/// (transport, timeout, decode, null result).
pub fn resolve_block_target(
    request: BlockTargetRequest,
    rpc_url: &str,
) -> Result<ResolvedTarget, CliError> {
    let spec = match request {
        BlockTargetRequest::Default => {
            let read = read_block_numbers(&[BlockTag::Finalized, BlockTag::Latest], rpc_url)?;
            let observations = head_observations(&read)?;
            return Ok(ResolvedTarget {
                block: default_target(observations),
                observations: Some(observations),
            });
        }
        BlockTargetRequest::Explicit(spec) => spec,
    };
    match spec {
        ToBlockSpec::Number(block) => Ok(ResolvedTarget {
            block,
            observations: None,
        }),
        ToBlockSpec::Tag(tag) => {
            let read = read_block_numbers(&resolution_tags(tag), rpc_url)?;
            Ok(ResolvedTarget {
                block: observed(&read, tag)?,
                observations: Some(head_observations(&read)?),
            })
        }
        ToBlockSpec::TagOffset { tag, offset } => {
            let read = read_block_numbers(&resolution_tags(tag), rpc_url)?;
            let base = observed(&read, tag)?;
            Ok(ResolvedTarget {
                block: apply_offset(base, tag, offset)?,
                observations: Some(head_observations(&read)?),
            })
        }
    }
}

/// The finalized-bounded default (ADR-111 D2): the lower of the actual finalized
/// watermark and the reorg-horizon-bounded tip.
fn default_target(observed: TargetObservations) -> u64 {
    observed
        .finalized
        .min(observed.latest.saturating_sub(DEFAULT_REORG_HORIZON))
}

/// The tags one tag-based resolution reads, the requested tag FIRST: a transport
/// failure is then charged to the tag the operator asked for, so a `finalized`
/// request is never reported as a generic tag failure.
fn resolution_tags(tag: BlockTag) -> Vec<BlockTag> {
    match tag {
        BlockTag::Latest => vec![BlockTag::Latest, BlockTag::Finalized],
        BlockTag::Finalized => vec![BlockTag::Finalized, BlockTag::Latest],
        other => vec![other, BlockTag::Latest, BlockTag::Finalized],
    }
}

fn head_observations(read: &BTreeMap<BlockTag, u64>) -> Result<TargetObservations, CliError> {
    Ok(TargetObservations {
        latest: observed(read, BlockTag::Latest)?,
        finalized: observed(read, BlockTag::Finalized)?,
    })
}

fn observed(read: &BTreeMap<BlockTag, u64>, tag: BlockTag) -> Result<u64, CliError> {
    read.get(&tag).copied().ok_or_else(|| {
        CliError::BlockResolution(format!("the {} block was not observed", tag.as_str()))
    })
}

fn apply_offset(base: u64, tag: BlockTag, offset: i64) -> Result<u64, CliError> {
    let signed = i128::from(base) + i128::from(offset);
    u64::try_from(signed).map_err(|_| {
        CliError::BlockResolution(format!(
            "block tag {}:{offset} resolved out of range (tag block {base})",
            tag.as_str()
        ))
    })
}

/// Read every tag in `tags` over ONE provider build, on ONE runtime.
///
/// The provider build and its reads must share that runtime, on purpose: a
/// WebSocket transport spawns a persistent connection task bound to the runtime
/// that constructed it, so constructing the provider on one ad-hoc runtime and
/// issuing the reads on another kills that task mid-flight and the request fails
/// with alloy's `TransportErrorKind::BackendGone`.
///
/// # Errors
///
/// [`CliError::BlockResolution`] when the transport cannot be built, and the
/// per-tag failures [`read_tag_number`] maps.
fn read_block_numbers(
    tags: &[BlockTag],
    rpc_url: &str,
) -> Result<BTreeMap<BlockTag, u64>, CliError> {
    block_on(async move {
        let provider = build_provider(rpc_url).await?;
        let mut read = BTreeMap::new();
        for tag in tags {
            read.insert(*tag, read_tag_number(&provider, *tag).await?);
        }
        Ok::<_, CliError>(read)
    })?
}

async fn build_provider(rpc_url: &str) -> Result<Arc<dyn Provider<Ethereum>>, CliError> {
    let provider = AlloyProvider::new(rpc_url, RPC_MAX_RETRIES)
        .await
        .map_err(|err| CliError::BlockResolution(err.to_string()))?;
    Ok(provider.provider_arc())
}

async fn read_tag_number(
    provider: &Arc<dyn Provider<Ethereum>>,
    tag: BlockTag,
) -> Result<u64, CliError> {
    let block = provider
        .get_block_by_number(tag.to_alloy())
        .await
        .map_err(|err| tag_read_failure(tag, &err))?;
    block
        .map(|block| block.header.number)
        .ok_or_else(|| missing_block(tag))
}

fn tag_read_failure(tag: BlockTag, err: &RpcError<TransportErrorKind>) -> CliError {
    if tag == BlockTag::Finalized {
        return finalized_read_failure(err);
    }
    CliError::BlockResolution(err.to_string())
}

/// The finalized tag's two typed failure classes (ADR-111 D2): a provider that
/// cannot answer the tag at all is `FinalizedUnsupported`; every other failure
/// is `FinalizedObservationFailed`. Neither has a fallback target.
fn finalized_read_failure(err: &RpcError<TransportErrorKind>) -> CliError {
    if finalized_unsupported(err) {
        CliError::FinalizedUnsupported(err.to_string())
    } else {
        CliError::FinalizedObservationFailed(err.to_string())
    }
}

fn finalized_unsupported(err: &RpcError<TransportErrorKind>) -> bool {
    match err {
        RpcError::ErrorResp(payload) => {
            matches!(payload.code, -32601 | -32602) || names_unsupported_tag(&payload.message)
        }
        RpcError::UnsupportedFeature(_) => true,
        _ => false,
    }
}

/// The "this tag is not supported" wording a node uses when it answers with a
/// generic server-error code instead of JSON-RPC's invalid-params.
fn names_unsupported_tag(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    [
        "unknown block tag",
        "unknown tag",
        "unsupported block tag",
        "unsupported tag",
        "tag not supported",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
}

fn missing_block(tag: BlockTag) -> CliError {
    let detail = format!("eth_getBlockByNumber({}) returned no block", tag.as_str());
    if tag == BlockTag::Finalized {
        CliError::FinalizedObservationFailed(detail)
    } else {
        CliError::BlockResolution(detail)
    }
}

/// Drive `fut` on a self-built runtime — the updater cores own their runtime
/// and must not nest, so the arms hold the same constraint.
///
/// # Errors
///
/// [`CliError::RuntimeNested`] when called from inside an existing runtime, or
/// [`CliError::BlockResolution`] when the runtime cannot be built.
pub(crate) fn block_on<F: Future>(fut: F) -> Result<F::Output, CliError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(CliError::RuntimeNested);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| CliError::BlockResolution(err.to_string()))?;
    Ok(runtime.block_on(fut))
}

/// Parse a chain selector (`base`, `ethereum`, `arbitrum`, or a numeric id).
///
/// # Errors
///
/// [`CliError::UnknownChain`] when the selector names no known chain slug and
/// is not a number.
pub fn resolve_chain_selector(selector: &str) -> Result<u64, CliError> {
    let lower = selector.trim().to_ascii_lowercase();
    if !lower.is_empty() {
        if let Ok(chain_id) = lower.parse::<u64>() {
            return Ok(chain_id);
        }
    }
    match lower.as_str() {
        "base" => Ok(8453),
        "ethereum" | "eth" | "mainnet" => Ok(1),
        "arbitrum" | "arb" | "arb1" => Ok(42_161),
        _ => Err(CliError::UnknownChain {
            chain: selector.to_string(),
        }),
    }
}

/// EIP-55-checksum an address for a DB key / RPC target.
#[must_use]
pub fn checksum(address: Address) -> String {
    address.to_checksum(None)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn block_tag_try_from_round_trips_every_tag() {
        for tag in BlockTag::ALL {
            assert_eq!(BlockTag::try_from(tag.as_str()), Ok(tag));
        }
    }

    #[test]
    fn block_tag_try_from_unknown_names_the_raw_value_and_known_set() {
        let err = BlockTag::try_from("noon").unwrap_err();
        assert_eq!(err.raw, "noon");
        let message = err.to_string();
        assert!(
            message.contains("noon"),
            "raw value missing from: {message}"
        );
        assert!(
            message.contains("latest") && message.contains("finalized"),
            "known set missing from: {message}"
        );
    }

    #[test]
    fn the_default_target_never_exceeds_the_reorg_horizon_bound_tip() {
        let head = TargetObservations {
            latest: 1_000,
            finalized: 990,
        };
        assert_eq!(default_target(head), 1_000 - DEFAULT_REORG_HORIZON);
        assert_eq!(
            default_target(TargetObservations {
                latest: 1_000,
                finalized: 900,
            }),
            900
        );
        assert_eq!(
            default_target(TargetObservations {
                latest: 10,
                finalized: 10,
            }),
            0,
            "a chain shorter than the horizon bounds at genesis"
        );
    }

    #[test]
    fn an_offset_outside_the_u64_range_is_refused() {
        assert_eq!(apply_offset(100, BlockTag::Latest, -100).unwrap(), 0);
        assert!(apply_offset(100, BlockTag::Latest, -101).is_err());
        assert!(apply_offset(u64::MAX, BlockTag::Latest, 1).is_err());
        assert_eq!(apply_offset(100, BlockTag::Safe, 128).unwrap(), 228);
    }

    #[test]
    fn only_tag_support_wording_counts_as_unsupported() {
        assert!(names_unsupported_tag("unknown block tag: finalized"));
        assert!(names_unsupported_tag("UNKNOWN TAG"));
        assert!(names_unsupported_tag("tag not supported by this node"));
        assert!(!names_unsupported_tag("rate limit exceeded"));
        assert!(!names_unsupported_tag(
            "backend connection task has stopped"
        ));
    }
}
