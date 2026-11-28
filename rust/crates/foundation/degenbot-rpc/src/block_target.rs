//! The `--to-block` target semantics (ADR-111 D2), owned by the RPC foundation
//! so every driver -- the console and a pure-Rust Aave/pool driver alike --
//! resolves a target the same way.
//!
//! Parsing, observation, ceiling validation, and resolution are separate so each
//! is testable offline:
//!
//! - [`ToBlockSpec`] keeps every parsed form distinct: a bare tag is its own
//!   tag (never "the chain tip"), and an explicit zero offset is still an
//!   offset;
//! - [`BlockTargetRequest`] keeps "no `--to-block` supplied" distinct from an
//!   operator-supplied value, because the default target is the
//!   finalized-bounded ceiling while an explicit `latest:-64` is exactly latest
//!   minus 64;
//! - [`TargetObservations`] owns the allowed ceiling
//!   `min(finalized, latest - DEFAULT_REORG_HORIZON)` and validates a concrete
//!   target against it, so a tag-based target above finality is refused instead
//!   of silently selecting an unfinalized range;
//! - [`resolve_target`] reads the chain over an already-built provider and
//!   returns the concrete block plus the observation it was derived from.
//!
//! Tag-based and default resolution validate against the ceiling before any
//! writer is acquired: an advisory preview with no guard held. A numeric target
//! is exact and takes no chain read, so its ceiling check is the writer's
//! authoritative recheck *after* acquisition (ADR-111 D2), which
//! [`observe_target_ceiling`] supplies and [`TargetObservations::validate`]
//! decides.
//!
//! The `finalized` tag's failures stay typed: a provider that cannot answer the
//! tag is [`BlockTargetError::FinalizedUnsupported`], a failed observation is
//! [`BlockTargetError::FinalizedObservationFailed`], and there is no fallback
//! target. A null answer is not one of those failures: [`observe_head`] reports it
//! as an absent watermark, and only the ceiling's own
//! [`HeadObservation::target_observations`] refuses it.

use std::collections::BTreeMap;
use std::sync::Arc;

use alloy::eips::BlockNumberOrTag;
use alloy::network::Ethereum;
use alloy::providers::Provider;
use alloy::transports::{RpcError, TransportErrorKind};
use thiserror::Error;

/// The operator's reorg horizon: a target stays at or below `latest - this`, so
/// routine backfill is both behind the reorg horizon and eligible for continuous
/// startup without a rebase. It is operator policy, not a protocol-finality claim
/// (ADR-111 D2).
pub const DEFAULT_REORG_HORIZON: u64 = 64;

/// An unrecognized label for a closed variant set: the rejected input plus the
/// known labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownVariant {
    /// The rejected input, verbatim.
    pub raw: String,
    /// The known labels, in declaration order.
    pub known: Vec<&'static str>,
}

impl std::fmt::Display for UnknownVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown variant {:?}: expected one of {}",
            self.raw,
            self.known.join(", ")
        )
    }
}

impl std::error::Error for UnknownVariant {}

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
    /// Every tag, in declaration order -- the set an unrecognized `--to-block`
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
    /// [`UnknownVariant`] for a tag outside the closed set, naming the raw input
    /// and the known tags.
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
    /// [`BlockTargetError::InvalidBlockTag`] for a malformed tag or offset.
    pub fn parse(raw: Option<&str>) -> Result<Self, BlockTargetError> {
        match raw {
            None => Ok(Self::Default),
            Some(raw) => parse_to_block(raw).map(Self::Explicit),
        }
    }

    /// The concrete block this request resolves to without reading the chain, if
    /// it needs no read at all: a numeric target is exact by definition. Every
    /// tag-based form needs the chain, and the default form needs the head pair.
    #[must_use]
    pub const fn exact_without_chain(self) -> Option<u64> {
        match self {
            Self::Explicit(ToBlockSpec::Number(block)) => Some(block),
            Self::Default | Self::Explicit(ToBlockSpec::Tag(_) | ToBlockSpec::TagOffset { .. }) => {
                None
            }
        }
    }
}

/// The chain state a tag-based target is resolved beside: the tip and the
/// chain-reported finalized watermark, the two heights the ceiling is built
/// from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetObservations {
    pub latest: u64,
    pub finalized: u64,
}

impl TargetObservations {
    /// The highest target this chain state allows (ADR-111 D2):
    /// `min(finalized, latest - DEFAULT_REORG_HORIZON)`.
    #[must_use]
    pub fn ceiling(self) -> u64 {
        self.finalized
            .min(self.latest.saturating_sub(DEFAULT_REORG_HORIZON))
    }

    /// Validate a concrete target against [`Self::ceiling`].
    ///
    /// # Errors
    ///
    /// [`BlockTargetError::TargetAboveAllowedCeiling`] naming both the refused
    /// target and the ceiling it exceeded.
    pub fn validate(self, target: u64) -> Result<(), BlockTargetError> {
        let ceiling = self.ceiling();
        if target > ceiling {
            return Err(BlockTargetError::TargetAboveAllowedCeiling { target, ceiling });
        }
        Ok(())
    }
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

impl ResolvedTarget {
    /// A numeric target: exact, and carrying no observation because resolving it
    /// took no chain read.
    #[must_use]
    pub const fn numeric(block: u64) -> Self {
        Self {
            block,
            observations: None,
        }
    }
}

/// A typed block-target failure (ADR-111 D2).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BlockTargetError {
    /// A malformed block identifier, carrying the refused input verbatim.
    #[error("invalid block tag: {0}")]
    InvalidBlockTag(String),
    /// The RPC read that resolves a block identifier failed, the tag answered no
    /// block, or an offset landed outside `u64`.
    #[error("{0}")]
    BlockResolution(String),
    /// The provider cannot answer the `finalized` block tag: invalid params,
    /// method not found, or an unknown tag.
    #[error("{0}")]
    FinalizedUnsupported(String),
    /// The `finalized` watermark itself could not be observed: a transport,
    /// timeout, decode, or null-result failure.
    #[error("{0}")]
    FinalizedObservationFailed(String),
    /// The requested target is above the chain state's allowed ceiling.
    #[error("target block {target} is above the allowed finalized ceiling {ceiling}")]
    TargetAboveAllowedCeiling {
        /// The refused target.
        target: u64,
        /// The ceiling the target exceeded.
        ceiling: u64,
    },
}

/// Parse a `--to-block` string into a [`ToBlockSpec`].
///
/// # Errors
///
/// [`BlockTargetError::InvalidBlockTag`] for a malformed tag or offset.
pub fn parse_to_block(raw: &str) -> Result<ToBlockSpec, BlockTargetError> {
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        return raw
            .parse::<u64>()
            .map(ToBlockSpec::Number)
            .map_err(|_| BlockTargetError::InvalidBlockTag(raw.to_string()));
    }
    let Some((tag_raw, offset_raw)) = raw.split_once(':') else {
        return BlockTag::try_from(raw)
            .map(ToBlockSpec::Tag)
            .map_err(|_| BlockTargetError::InvalidBlockTag(raw.to_string()));
    };
    let tag = BlockTag::try_from(tag_raw)
        .map_err(|_| BlockTargetError::InvalidBlockTag(tag_raw.to_string()))?;
    let offset = offset_raw
        .trim()
        .parse::<i64>()
        .map_err(|_| BlockTargetError::InvalidBlockTag(tag.as_str().to_string()))?;
    Ok(ToBlockSpec::TagOffset { tag, offset })
}

/// Resolve a target request to the concrete block it must reach, over an
/// already-built provider.
///
/// This is the advisory preview ADR-111 D2 takes before a writer is acquired and
/// with no guard held: a writer re-observes its ceiling after acquisition
/// ([`observe_target_ceiling`]) and that fresh check wins any disagreement.
///
/// # Errors
///
/// [`BlockTargetError::BlockResolution`] when a non-finalized tag read fails or an
/// offset lands outside `u64`, [`BlockTargetError::FinalizedUnsupported`] and
/// [`BlockTargetError::FinalizedObservationFailed`] for the typed `finalized`
/// failure classes, and [`BlockTargetError::TargetAboveAllowedCeiling`] when a
/// tag-based target is above the observed ceiling.
pub async fn resolve_target(
    provider: &Arc<dyn Provider<Ethereum>>,
    request: BlockTargetRequest,
) -> Result<ResolvedTarget, BlockTargetError> {
    if let Some(block) = request.exact_without_chain() {
        return Ok(ResolvedTarget::numeric(block));
    }
    let spec = match request {
        BlockTargetRequest::Default => {
            let observations = read_head(provider).await?;
            return Ok(ResolvedTarget {
                block: observations.ceiling(),
                observations: Some(observations),
            });
        }
        BlockTargetRequest::Explicit(spec) => spec,
    };
    match spec {
        ToBlockSpec::Number(block) => Ok(ResolvedTarget::numeric(block)),
        ToBlockSpec::Tag(tag) => {
            let (base, observations) = observe_beside(provider, tag).await?;
            observations.validate(base)?;
            Ok(ResolvedTarget {
                block: base,
                observations: Some(observations),
            })
        }
        ToBlockSpec::TagOffset { tag, offset } => {
            let (base, observations) = observe_beside(provider, tag).await?;
            let block = apply_offset(base, tag, offset)?;
            observations.validate(block)?;
            Ok(ResolvedTarget {
                block,
                observations: Some(observations),
            })
        }
    }
}

/// The head one observation reports: the tip, and the finalized watermark when
/// the endpoint answers one.
///
/// A null `finalized` result is an ANSWER — an endpoint that will not certify a
/// watermark — so it stays [`None`] here. A reader may proceed without a
/// watermark (the injected observation provider mints the facts and
/// `degenbot-db`'s own `MissingFinalized` refusal owns the consequence), while a
/// target ceiling cannot: it is bounded by the actual watermark, so
/// [`Self::target_observations`] refuses the absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadObservation {
    /// The latest block the endpoint served.
    pub latest: u64,
    /// The actual finalized watermark, when the endpoint served one.
    pub finalized: Option<u64>,
}

impl HeadObservation {
    /// The latest/finalized pair a target is judged against.
    ///
    /// # Errors
    ///
    /// [`BlockTargetError::FinalizedObservationFailed`] when the endpoint served
    /// no finalized block: without the actual watermark there is no ceiling to
    /// build, and no fallback target to stand in for it.
    pub fn target_observations(self) -> Result<TargetObservations, BlockTargetError> {
        let Some(finalized) = self.finalized else {
            return Err(missing_block(BlockTag::Finalized));
        };
        Ok(TargetObservations {
            latest: self.latest,
            finalized,
        })
    }
}

/// Observe the head over an already-built provider: the tip, and the finalized
/// watermark the endpoint can actually certify.
///
/// This is the RPC foundation's one head read. [`observe_target_ceiling`] is its
/// finalized-requiring form for the target machinery, and a reader that may
/// proceed without a watermark takes the pair exactly as reported.
///
/// # Errors
///
/// [`BlockTargetError::FinalizedUnsupported`] and
/// [`BlockTargetError::FinalizedObservationFailed`] for the typed `finalized`
/// failure classes, and [`BlockTargetError::BlockResolution`] when the tip read
/// fails or answers no block.
pub async fn observe_head(
    provider: &Arc<dyn Provider<Ethereum>>,
) -> Result<HeadObservation, BlockTargetError> {
    // Finality is read first, as the target machinery always has: a transport
    // failure is then charged to the watermark a ceiling depends on.
    let finalized = read_tag_number_option(provider, BlockTag::Finalized).await?;
    let latest = read_tag_number_option(provider, BlockTag::Latest)
        .await?
        .ok_or_else(|| missing_block(BlockTag::Latest))?;
    Ok(HeadObservation { latest, finalized })
}

/// Observe the latest/finalized pair a writer rechecks its target against after
/// acquiring its writer: ADR-111 D2's authoritative fresh ceiling check, which
/// wins any disagreement with the advisory resolution-time preview.
///
/// # Errors
///
/// [`BlockTargetError::FinalizedUnsupported`] and
/// [`BlockTargetError::FinalizedObservationFailed`] for the typed `finalized`
/// failure classes — including a null answer, which leaves a ceiling with no
/// watermark to be bounded by — and [`BlockTargetError::BlockResolution`] when
/// the tip read fails.
pub async fn observe_target_ceiling(
    provider: &Arc<dyn Provider<Ethereum>>,
) -> Result<TargetObservations, BlockTargetError> {
    read_head(provider).await
}

fn apply_offset(base: u64, tag: BlockTag, offset: i64) -> Result<u64, BlockTargetError> {
    let signed = i128::from(base) + i128::from(offset);
    u64::try_from(signed).map_err(|_| {
        BlockTargetError::BlockResolution(format!(
            "block tag {}:{offset} resolved out of range (tag block {base})",
            tag.as_str()
        ))
    })
}

/// The tags one tag-based resolution reads, the requested tag FIRST: a transport
/// failure is then charged to the tag the caller asked for, so a `finalized`
/// request is never reported as a generic tag failure.
fn resolution_tags(tag: BlockTag) -> Vec<BlockTag> {
    match tag {
        BlockTag::Latest => vec![BlockTag::Latest, BlockTag::Finalized],
        BlockTag::Finalized => vec![BlockTag::Finalized, BlockTag::Latest],
        other => vec![other, BlockTag::Latest, BlockTag::Finalized],
    }
}

/// The latest/finalized pair a target is judged against, read in the order the
/// default target reads it (ADR-111 D2).
async fn read_head(
    provider: &Arc<dyn Provider<Ethereum>>,
) -> Result<TargetObservations, BlockTargetError> {
    observe_head(provider).await?.target_observations()
}

async fn observe_beside(
    provider: &Arc<dyn Provider<Ethereum>>,
    tag: BlockTag,
) -> Result<(u64, TargetObservations), BlockTargetError> {
    let read = read_block_numbers(provider, &resolution_tags(tag)).await?;
    Ok((observed(&read, tag)?, head_observations(&read)?))
}

fn head_observations(
    read: &BTreeMap<BlockTag, u64>,
) -> Result<TargetObservations, BlockTargetError> {
    Ok(TargetObservations {
        latest: observed(read, BlockTag::Latest)?,
        finalized: observed(read, BlockTag::Finalized)?,
    })
}

fn observed(read: &BTreeMap<BlockTag, u64>, tag: BlockTag) -> Result<u64, BlockTargetError> {
    read.get(&tag).copied().ok_or_else(|| {
        BlockTargetError::BlockResolution(format!("the {} block was not observed", tag.as_str()))
    })
}

async fn read_block_numbers(
    provider: &Arc<dyn Provider<Ethereum>>,
    tags: &[BlockTag],
) -> Result<BTreeMap<BlockTag, u64>, BlockTargetError> {
    let mut read = BTreeMap::new();
    for tag in tags {
        read.insert(*tag, read_tag_number(provider, *tag).await?);
    }
    Ok(read)
}

async fn read_tag_number(
    provider: &Arc<dyn Provider<Ethereum>>,
    tag: BlockTag,
) -> Result<u64, BlockTargetError> {
    read_tag_number_option(provider, tag)
        .await?
        .ok_or_else(|| missing_block(tag))
}

/// The tag's block number, or [`None`] when the endpoint answered no block for
/// it. A refusal keeps its typed class: only a null result is an answer.
async fn read_tag_number_option(
    provider: &Arc<dyn Provider<Ethereum>>,
    tag: BlockTag,
) -> Result<Option<u64>, BlockTargetError> {
    let block = provider
        .get_block_by_number(tag.to_alloy())
        .await
        .map_err(|err| tag_read_failure(tag, &err))?;
    Ok(block.map(|block| block.header.number))
}

fn tag_read_failure(tag: BlockTag, err: &RpcError<TransportErrorKind>) -> BlockTargetError {
    if tag == BlockTag::Finalized {
        return finalized_read_failure(err);
    }
    BlockTargetError::BlockResolution(err.to_string())
}

/// The finalized tag's two typed failure classes (ADR-111 D2): a provider that
/// cannot answer the tag at all is `FinalizedUnsupported`; every other failure
/// is `FinalizedObservationFailed`. Neither has a fallback target.
fn finalized_read_failure(err: &RpcError<TransportErrorKind>) -> BlockTargetError {
    if finalized_unsupported(err) {
        BlockTargetError::FinalizedUnsupported(err.to_string())
    } else {
        BlockTargetError::FinalizedObservationFailed(err.to_string())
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
/// generic server-error code instead of JSON-RPC's invalid params.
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

fn missing_block(tag: BlockTag) -> BlockTargetError {
    let detail = format!("eth_getBlockByNumber({}) returned no block", tag.as_str());
    if tag == BlockTag::Finalized {
        BlockTargetError::FinalizedObservationFailed(detail)
    } else {
        BlockTargetError::BlockResolution(detail)
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;
    use alloy::providers::ProviderBuilder;
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::ErrorPayload;
    use alloy::transports::mock::{Asserter, MockTransport};

    const LATEST: u64 = 20_000_000;
    /// Finality nearer the tip than the horizon: the horizon-bounded tip wins.
    const DEEP_FINALIZED: u64 = LATEST - 10;
    /// Finality behind the horizon: the finalized watermark wins.
    const SHALLOW_FINALIZED: u64 = LATEST - 100;
    const SAFE: u64 = LATEST - 10;

    fn mock_provider(asserter: &Asserter) -> Arc<dyn Provider<Ethereum>> {
        let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
        let provider = ProviderBuilder::new().connect_client(client).erased();
        Arc::new(provider)
    }

    /// A full block body: alloy's RPC header deserialization requires these
    /// fields present.
    fn block(number: u64) -> serde_json::Value {
        serde_json::json!({
            "number": format!("0x{number:x}"),
            "hash": format!("0x{}", "ab".repeat(32)),
            "parentHash": format!("0x{}", "cd".repeat(32)),
            "sha3Uncles": format!("0x{}", "11".repeat(32)),
            "miner": format!("0x{}", "ee".repeat(20)),
            "stateRoot": format!("0x{}", "22".repeat(32)),
            "transactionsRoot": format!("0x{}", "33".repeat(32)),
            "receiptsRoot": format!("0x{}", "44".repeat(32)),
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "difficulty": "0x0",
            "gasLimit": "0x1c9c380",
            "gasUsed": "0x0",
            "timestamp": "0x64",
            "extraData": "0x",
            "mixHash": format!("0x{}", "55".repeat(32)),
            "nonce": "0x0000000000000000",
            "totalDifficulty": "0x1",
            "size": "0x20a",
        })
    }

    fn push_block(asserter: &Asserter, number: u64) {
        asserter.push_success(&block(number));
    }

    /// The tag of each recorded `eth_getBlockByNumber` request, in wire
    /// order.
    fn requested_tags(asserter: &Asserter) -> Vec<String> {
        asserter
            .requests()
            .iter()
            .map(|request| {
                let params = request
                    .params()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).ok())
                    .unwrap_or(serde_json::Value::Null);
                params
                    .get(0)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    fn tag(name: &str) -> BlockTargetRequest {
        BlockTargetRequest::parse(Some(name)).expect("the tag parses")
    }

    #[test]
    fn block_tag_try_from_round_trips_every_tag() {
        for tag in BlockTag::ALL {
            assert_eq!(BlockTag::try_from(tag.as_str()), Ok(tag));
        }
    }

    #[test]
    fn block_tag_try_from_unknown_names_the_raw_value_and_known_set() {
        let err = BlockTag::try_from("noon").expect_err("an unknown tag is refused");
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
    fn every_bare_tag_keeps_its_own_parsed_identity() {
        assert_eq!(
            parse_to_block("latest").expect("parses"),
            ToBlockSpec::Tag(BlockTag::Latest)
        );
        assert_eq!(
            parse_to_block("safe").expect("parses"),
            ToBlockSpec::Tag(BlockTag::Safe)
        );
        assert_eq!(
            parse_to_block("finalized").expect("parses"),
            ToBlockSpec::Tag(BlockTag::Finalized)
        );
        assert_eq!(
            parse_to_block("pending").expect("parses"),
            ToBlockSpec::Tag(BlockTag::Pending)
        );
        assert_eq!(
            parse_to_block("earliest").expect("parses"),
            ToBlockSpec::Tag(BlockTag::Earliest)
        );
        assert_eq!(
            parse_to_block("100").expect("parses"),
            ToBlockSpec::Number(100)
        );
        assert_eq!(
            parse_to_block("latest:-64").expect("parses"),
            ToBlockSpec::TagOffset {
                tag: BlockTag::Latest,
                offset: -64
            }
        );
        assert_eq!(
            parse_to_block("safe:128").expect("parses"),
            ToBlockSpec::TagOffset {
                tag: BlockTag::Safe,
                offset: 128
            }
        );
        assert_eq!(
            parse_to_block("latest: 5 ").expect("parses"),
            ToBlockSpec::TagOffset {
                tag: BlockTag::Latest,
                offset: 5
            }
        );
    }

    #[test]
    fn an_explicit_zero_offset_is_not_the_bare_tag() {
        assert_eq!(
            parse_to_block("latest:0").expect("parses"),
            ToBlockSpec::TagOffset {
                tag: BlockTag::Latest,
                offset: 0
            }
        );
        assert_ne!(
            parse_to_block("latest:0").expect("parses"),
            parse_to_block("latest").expect("parses")
        );
        assert_ne!(
            parse_to_block("finalized:0").expect("parses"),
            parse_to_block("finalized").expect("parses")
        );
    }

    #[test]
    fn malformed_identifiers_are_refused() {
        for raw in ["foo", "foo:1", "latest:x", "0x10", "-5", ":5"] {
            let err = parse_to_block(raw).expect_err("{raw} must be refused");
            assert!(
                matches!(err, BlockTargetError::InvalidBlockTag(_)),
                "{raw} must be refused, got {err:?}"
            );
        }
        assert_eq!(
            parse_to_block("foo").expect_err("refused").to_string(),
            "invalid block tag: foo"
        );
        assert_eq!(
            parse_to_block("foo:1").expect_err("refused"),
            BlockTargetError::InvalidBlockTag("foo".to_string())
        );
        assert_eq!(
            parse_to_block("latest:x").expect_err("refused"),
            BlockTargetError::InvalidBlockTag("latest".to_string())
        );
    }

    #[test]
    fn an_absent_to_block_is_its_own_request() {
        assert_eq!(
            BlockTargetRequest::parse(None).expect("parses"),
            BlockTargetRequest::Default
        );
        assert_eq!(
            BlockTargetRequest::parse(Some("latest")).expect("parses"),
            BlockTargetRequest::Explicit(ToBlockSpec::Tag(BlockTag::Latest))
        );
        assert_ne!(
            BlockTargetRequest::parse(None).expect("parses"),
            BlockTargetRequest::parse(Some("latest")).expect("parses"),
            "the default target is not the bare latest tag"
        );
    }

    #[test]
    fn the_ceiling_is_the_lower_of_the_finalized_watermark_and_the_horizon_bound_tip() {
        assert_eq!(
            TargetObservations {
                latest: LATEST,
                finalized: SHALLOW_FINALIZED,
            }
            .ceiling(),
            SHALLOW_FINALIZED,
            "the finalized watermark wins when it is behind the horizon"
        );
        assert_eq!(
            TargetObservations {
                latest: LATEST,
                finalized: DEEP_FINALIZED,
            }
            .ceiling(),
            LATEST - DEFAULT_REORG_HORIZON,
            "the horizon-bounded tip wins when finality is nearer the tip"
        );
        assert_eq!(
            TargetObservations {
                latest: 10,
                finalized: 10,
            }
            .ceiling(),
            0,
            "a chain shorter than the horizon bounds at genesis"
        );
    }

    #[test]
    fn a_target_above_the_ceiling_is_refused_with_both_heights() {
        let shallow = TargetObservations {
            latest: LATEST,
            finalized: SHALLOW_FINALIZED,
        };
        assert_eq!(shallow.validate(SHALLOW_FINALIZED), Ok(()));
        assert_eq!(shallow.validate(0), Ok(()));
        assert_eq!(
            shallow.validate(SHALLOW_FINALIZED + 1),
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: SHALLOW_FINALIZED + 1,
                ceiling: SHALLOW_FINALIZED,
            })
        );
        assert!(
            shallow.validate(LATEST).is_err(),
            "bare latest is above finality"
        );
        assert!(
            shallow.validate(LATEST - DEFAULT_REORG_HORIZON).is_err(),
            "an offset inside the horizon but above finality is still above the ceiling"
        );
        let deep = TargetObservations {
            latest: LATEST,
            finalized: DEEP_FINALIZED,
        };
        assert_eq!(deep.validate(LATEST - DEFAULT_REORG_HORIZON), Ok(()));
        assert_eq!(
            deep.validate(DEEP_FINALIZED),
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: DEEP_FINALIZED,
                ceiling: LATEST - DEFAULT_REORG_HORIZON,
            }),
            "finality inside the horizon is itself above the horizon-bounded tip"
        );
    }

    #[test]
    fn an_offset_outside_the_u64_range_is_refused() {
        assert_eq!(
            apply_offset(100, BlockTag::Latest, -100).expect("in range"),
            0
        );
        assert!(apply_offset(100, BlockTag::Latest, -101).is_err());
        assert!(apply_offset(u64::MAX, BlockTag::Latest, 1).is_err());
        assert_eq!(
            apply_offset(100, BlockTag::Safe, 128).expect("in range"),
            228
        );
    }

    #[tokio::test]
    async fn a_numeric_target_is_exact_and_takes_no_chain_read() {
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let resolved = resolve_target(&provider, tag("123"))
            .await
            .expect("a numeric target resolves without a read");
        assert_eq!(resolved.block, 123);
        assert_eq!(
            resolved.observations, None,
            "a numeric target needs no chain observation"
        );
        assert!(
            asserter.requests().is_empty(),
            "a numeric target must not reach the node, got {:?}",
            requested_tags(&asserter)
        );
        assert_eq!(
            BlockTargetRequest::Explicit(ToBlockSpec::Number(77)).exact_without_chain(),
            Some(77)
        );
        assert_eq!(BlockTargetRequest::Default.exact_without_chain(), None);
        assert_eq!(
            BlockTargetRequest::Explicit(ToBlockSpec::TagOffset {
                tag: BlockTag::Latest,
                offset: 0,
            })
            .exact_without_chain(),
            None,
            "an explicit zero offset still reads the chain"
        );
    }

    #[tokio::test]
    async fn a_numeric_target_defers_the_ceiling_check_to_the_writer() {
        let asserter = Asserter::new();
        let provider = mock_provider(&asserter);
        let above = LATEST + 5;
        let resolved = resolve_target(
            &provider,
            BlockTargetRequest::Explicit(ToBlockSpec::Number(above)),
        )
        .await
        .expect("a numeric target is used as-is");
        assert_eq!(resolved.block, above);
        assert_eq!(resolved.observations, None);
        assert_eq!(
            TargetObservations {
                latest: LATEST,
                finalized: SHALLOW_FINALIZED,
            }
            .validate(resolved.block),
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: above,
                ceiling: SHALLOW_FINALIZED,
            }),
            "the writer's acquisition-time recheck is the authoritative one"
        );
    }

    #[tokio::test]
    async fn the_default_target_is_the_lower_of_the_finalized_watermark_and_the_horizon_bound_tip()
    {
        let asserter = Asserter::new();
        push_block(&asserter, SHALLOW_FINALIZED);
        push_block(&asserter, LATEST);
        let provider = mock_provider(&asserter);
        let resolved = resolve_target(&provider, BlockTargetRequest::Default)
            .await
            .expect("the default target resolves");
        assert_eq!(
            resolved.block, SHALLOW_FINALIZED,
            "the finalized watermark wins"
        );
        assert_eq!(
            resolved.observations,
            Some(TargetObservations {
                latest: LATEST,
                finalized: SHALLOW_FINALIZED,
            })
        );
        assert_eq!(
            requested_tags(&asserter),
            vec!["finalized".to_string(), "latest".to_string()],
            "the default target observes the finalized watermark and then the tip"
        );

        let deep = Asserter::new();
        push_block(&deep, DEEP_FINALIZED);
        push_block(&deep, LATEST);
        let provider = mock_provider(&deep);
        let resolved = resolve_target(&provider, BlockTargetRequest::Default)
            .await
            .expect("the default target resolves");
        assert_eq!(
            resolved.block,
            LATEST - DEFAULT_REORG_HORIZON,
            "the horizon-bounded tip wins when finality is nearer the tip"
        );
    }

    #[tokio::test]
    async fn bare_finalized_is_the_watermark_and_may_be_refused_inside_the_horizon() {
        let asserter = Asserter::new();
        push_block(&asserter, SHALLOW_FINALIZED);
        push_block(&asserter, LATEST);
        let provider = mock_provider(&asserter);
        let resolved = resolve_target(&provider, tag("finalized"))
            .await
            .expect("finalized is at or below its own ceiling");
        assert_eq!(resolved.block, SHALLOW_FINALIZED);
        assert_eq!(
            resolved.observations,
            Some(TargetObservations {
                latest: LATEST,
                finalized: SHALLOW_FINALIZED,
            })
        );
        assert_eq!(
            requested_tags(&asserter),
            vec!["finalized".to_string(), "latest".to_string()],
            "the requested tag is observed first, then the tip"
        );

        let deep = Asserter::new();
        push_block(&deep, DEEP_FINALIZED);
        push_block(&deep, LATEST);
        let provider = mock_provider(&deep);
        assert_eq!(
            resolve_target(&provider, tag("finalized")).await,
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: DEEP_FINALIZED,
                ceiling: LATEST - DEFAULT_REORG_HORIZON,
            }),
            "finality inside the horizon is not itself an eligible target"
        );
    }

    #[tokio::test]
    async fn bare_latest_is_refused_and_bare_earliest_is_allowed() {
        let above = Asserter::new();
        push_block(&above, LATEST);
        push_block(&above, SHALLOW_FINALIZED);
        let provider = mock_provider(&above);
        assert_eq!(
            resolve_target(&provider, tag("latest")).await,
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: LATEST,
                ceiling: SHALLOW_FINALIZED,
            }),
            "bare latest cannot silently select an unfinalized range"
        );

        let allowed = Asserter::new();
        push_block(&allowed, 1);
        push_block(&allowed, LATEST);
        push_block(&allowed, SHALLOW_FINALIZED);
        let provider = mock_provider(&allowed);
        let resolved = resolve_target(&provider, tag("earliest"))
            .await
            .expect("earliest is below every ceiling");
        assert_eq!(resolved.block, 1);
        assert_eq!(
            requested_tags(&allowed),
            vec![
                "earliest".to_string(),
                "latest".to_string(),
                "finalized".to_string()
            ],
            "a non-head tag is observed beside the head pair"
        );
    }

    #[tokio::test]
    async fn an_allowed_offset_keeps_its_own_arithmetic() {
        let asserter = Asserter::new();
        push_block(&asserter, LATEST);
        push_block(&asserter, LATEST);
        let provider = mock_provider(&asserter);
        let resolved = resolve_target(&provider, tag("latest:-64"))
            .await
            .expect("latest:-64 is exactly the horizon-bounded ceiling");
        assert_eq!(resolved.block, LATEST - DEFAULT_REORG_HORIZON);
        assert_eq!(
            resolved.observations,
            Some(TargetObservations {
                latest: LATEST,
                finalized: LATEST,
            })
        );

        let earliest = Asserter::new();
        push_block(&earliest, 1);
        push_block(&earliest, LATEST);
        push_block(&earliest, LATEST);
        let provider = mock_provider(&earliest);
        let resolved = resolve_target(&provider, tag("earliest:5"))
            .await
            .expect("an offset against earliest stays below the ceiling");
        assert_eq!(resolved.block, 6);
    }

    #[tokio::test]
    async fn offsets_above_finality_are_refused() {
        let forward = Asserter::new();
        push_block(&forward, SHALLOW_FINALIZED);
        push_block(&forward, LATEST);
        let provider = mock_provider(&forward);
        assert_eq!(
            resolve_target(&provider, tag("finalized:1")).await,
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: SHALLOW_FINALIZED + 1,
                ceiling: SHALLOW_FINALIZED,
            }),
            "an explicit offset above finality is refused"
        );

        let horizon = Asserter::new();
        push_block(&horizon, LATEST);
        push_block(&horizon, SHALLOW_FINALIZED);
        let provider = mock_provider(&horizon);
        assert_eq!(
            resolve_target(&provider, tag("latest:-64")).await,
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: LATEST - DEFAULT_REORG_HORIZON,
                ceiling: SHALLOW_FINALIZED,
            }),
            "latest:-64 is above a finality watermark deeper than the horizon"
        );

        let safe = Asserter::new();
        push_block(&safe, SAFE);
        push_block(&safe, LATEST);
        push_block(&safe, SHALLOW_FINALIZED);
        let provider = mock_provider(&safe);
        assert_eq!(
            resolve_target(&provider, tag("safe:128")).await,
            Err(BlockTargetError::TargetAboveAllowedCeiling {
                target: SAFE + 128,
                ceiling: SHALLOW_FINALIZED,
            }),
            "an offset against a non-head tag is checked too"
        );
    }

    #[tokio::test]
    async fn out_of_range_tag_offsets_are_refused() {
        let asserter = Asserter::new();
        for _ in 0..2 {
            push_block(&asserter, LATEST);
            push_block(&asserter, SHALLOW_FINALIZED);
        }
        let provider = mock_provider(&asserter);
        let err = resolve_target(&provider, tag("latest:-999999999"))
            .await
            .expect_err("an offset below zero is refused");
        assert!(
            matches!(err, BlockTargetError::BlockResolution(_)),
            "out-of-range offsets are a resolution failure, got {err:?}"
        );
        assert!(err.to_string().contains("out of range"), "{err}");
    }

    #[tokio::test]
    async fn the_ceiling_observation_helper_reads_the_pair_the_writer_rechecks() {
        let asserter = Asserter::new();
        push_block(&asserter, SHALLOW_FINALIZED);
        push_block(&asserter, LATEST);
        let provider = mock_provider(&asserter);
        let observed = observe_target_ceiling(&provider)
            .await
            .expect("the ceiling observation succeeds");
        assert_eq!(
            observed,
            TargetObservations {
                latest: LATEST,
                finalized: SHALLOW_FINALIZED,
            }
        );
        assert_eq!(observed.ceiling(), SHALLOW_FINALIZED);
        assert_eq!(
            requested_tags(&asserter),
            vec!["finalized".to_string(), "latest".to_string()]
        );
    }

    #[tokio::test]
    async fn the_head_observation_reports_a_missing_watermark_as_absent() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::Value::Null);
        push_block(&asserter, LATEST);
        let provider = mock_provider(&asserter);
        let head = observe_head(&provider)
            .await
            .expect("the tip alone is an observable head");
        assert_eq!(
            head,
            HeadObservation {
                latest: LATEST,
                finalized: None,
            },
            "a null finalized answer is an absent watermark, not a failure"
        );
        assert_eq!(
            requested_tags(&asserter),
            vec!["finalized".to_string(), "latest".to_string()],
            "an absent watermark still observes the tip"
        );
        assert!(
            matches!(
                head.target_observations(),
                Err(BlockTargetError::FinalizedObservationFailed(_))
            ),
            "a ceiling has no form without the actual watermark"
        );
    }

    #[tokio::test]
    async fn the_ceiling_observation_still_refuses_a_missing_watermark() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::Value::Null);
        push_block(&asserter, LATEST);
        let provider = mock_provider(&asserter);
        let err = observe_target_ceiling(&provider)
            .await
            .expect_err("a null finalized answer leaves no ceiling");
        assert!(
            matches!(err, BlockTargetError::FinalizedObservationFailed(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn the_head_observation_keeps_the_typed_finalized_failures() {
        let unsupported = Asserter::new();
        unsupported.push_failure(ErrorPayload {
            code: -32602,
            message: "invalid params: unknown block tag: finalized".into(),
            data: None,
        });
        let provider = mock_provider(&unsupported);
        let err = observe_head(&provider)
            .await
            .expect_err("an unanswerable tag is a failure");
        assert!(
            matches!(err, BlockTargetError::FinalizedUnsupported(_)),
            "got {err:?}"
        );

        let unavailable = Asserter::new();
        unavailable.push_failure(ErrorPayload {
            code: -32000,
            message: "upstream unavailable".into(),
            data: None,
        });
        let provider = mock_provider(&unavailable);
        let err = observe_head(&provider)
            .await
            .expect_err("a failed read is a failure");
        assert!(
            matches!(err, BlockTargetError::FinalizedObservationFailed(_)),
            "got {err:?}"
        );
    }

    fn finalized_unsupported(error: ErrorPayload) -> BlockTargetError {
        let asserter = Asserter::new();
        asserter.push_failure(error);
        let provider = mock_provider(&asserter);
        let err = futures_lite_block_on(resolve_target(&provider, tag("finalized")))
            .expect_err("the finalized tag is refused");
        err
    }

    /// A tiny single-thread runtime for the synchronous wrappers' one call.
    fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    #[test]
    fn finalized_support_failures_are_typed_unsupported() {
        for payload in [
            ErrorPayload {
                code: -32602,
                message: "invalid params: unknown block tag: finalized".into(),
                data: None,
            },
            ErrorPayload {
                code: -32601,
                message: "the method eth_getBlockByNumber does not exist/is not available".into(),
                data: None,
            },
            ErrorPayload {
                code: -32000,
                message: "unknown block tag: finalized".into(),
                data: None,
            },
        ] {
            let err = finalized_unsupported(payload.clone());
            assert!(
                matches!(err, BlockTargetError::FinalizedUnsupported(_)),
                "{payload:?} must be an unsupported-finalized refusal, got {err:?}"
            );
        }
    }

    #[test]
    fn finalized_observation_failures_are_typed() {
        let null = Asserter::new();
        null.push_success(&serde_json::Value::Null);
        let provider = mock_provider(&null);
        let err = futures_lite_block_on(resolve_target(&provider, tag("finalized")))
            .expect_err("a null finalized answer is a failed observation");
        assert!(
            matches!(err, BlockTargetError::FinalizedObservationFailed(_)),
            "a null block is an observation failure, got {err:?}"
        );

        let unavailable = Asserter::new();
        unavailable.push_failure(ErrorPayload {
            code: -32000,
            message: "upstream unavailable".into(),
            data: None,
        });
        let provider = mock_provider(&unavailable);
        let err = futures_lite_block_on(resolve_target(&provider, tag("finalized")))
            .expect_err("a generic server error is a failed observation");
        assert!(
            matches!(err, BlockTargetError::FinalizedObservationFailed(_)),
            "a generic server error is an observation failure, got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_non_finalized_read_failure_is_a_generic_block_resolution() {
        let asserter = Asserter::new();
        asserter.push_failure(ErrorPayload {
            code: -32000,
            message: "upstream unavailable".into(),
            data: None,
        });
        let provider = mock_provider(&asserter);
        let err = resolve_target(&provider, tag("safe:-1"))
            .await
            .expect_err("the safe read fails");
        assert!(
            matches!(err, BlockTargetError::BlockResolution(_)),
            "a non-finalized tag failure is a generic resolution failure, got {err:?}"
        );
    }

    #[tokio::test]
    async fn an_explicit_latest_target_is_refused_when_finalized_is_unsupported() {
        let asserter = Asserter::new();
        push_block(&asserter, LATEST);
        asserter.push_failure(ErrorPayload {
            code: -32602,
            message: "invalid params: unknown block tag: finalized".into(),
            data: None,
        });
        let provider = mock_provider(&asserter);
        let err = resolve_target(&provider, tag("latest:-64"))
            .await
            .expect_err("the ceiling cannot be observed");
        assert!(
            matches!(err, BlockTargetError::FinalizedUnsupported(_)),
            "got {err:?}"
        );
        assert_eq!(
            requested_tags(&asserter),
            vec!["latest".to_string(), "finalized".to_string()],
            "the tip was observed, then finality refused it"
        );
    }

    #[tokio::test]
    async fn the_default_target_never_falls_back_when_finalized_is_unavailable() {
        let unsupported = Asserter::new();
        unsupported.push_failure(ErrorPayload {
            code: -32601,
            message: "method not found".into(),
            data: None,
        });
        let provider = mock_provider(&unsupported);
        let err = resolve_target(&provider, BlockTargetRequest::Default)
            .await
            .expect_err("the default target needs the finalized watermark");
        assert!(
            matches!(err, BlockTargetError::FinalizedUnsupported(_)),
            "got {err:?}"
        );

        let unobserved = Asserter::new();
        unobserved.push_success(&serde_json::Value::Null);
        push_block(&unobserved, LATEST);
        let provider = mock_provider(&unobserved);
        let err = resolve_target(&provider, BlockTargetRequest::Default)
            .await
            .expect_err("a null finalized answer has no fallback");
        assert!(
            matches!(err, BlockTargetError::FinalizedObservationFailed(_)),
            "got {err:?}"
        );
    }
}
