//! The console's synchronous `--to-block` entry point (ADR-111 D2).
//!
//! The target semantics -- parsing, the latest/finalized ceiling, and
//! provider-based resolution -- live in [`degenbot_rpc::block_target`] so a
//! pure-Rust driver resolves a target the same way. This module owns only the
//! console's half: the provider build, the runtime its reads ride, the chunk and
//! verify defaults, the chain selector, and the error mapping onto [`CliError`].
//! A numeric target resolves without either: it needs no transport and no read,
//! so an unusable endpoint is reported by the run, not by target resolution.

use std::future::Future;
use std::sync::Arc;

use alloy::network::Ethereum;
use alloy::providers::Provider;
use degenbot_rpc::provider::AlloyProvider;

pub use degenbot_rpc::block_target::{
    parse_to_block, BlockTag, BlockTargetError, BlockTargetRequest, ResolvedTarget,
    TargetObservations, ToBlockSpec, DEFAULT_REORG_HORIZON,
};

use crate::error::CliError;

/// The evidence policy an `aave sync` run is bounded by when the operator states
/// none: the core's prototype hypotheses, stated once in the database crate so the
/// console and a pure-Rust driver configure the same run.
pub use degenbot_db::sync::{DEFAULT_MAX_EVIDENCE_BYTES, DEFAULT_MAX_UNFINALIZED_BLOCKS};

pub const DEFAULT_CHUNK_SIZE: u64 = 10_000;

pub const DEFAULT_VERIFY_ALL_INTERVAL: u64 = 1_000_000;

/// The block cadence an `aave sync` run captures a checkpoint at: every 32
/// blocks, counted on the chain's own heights. The core rejects `0`.
pub const DEFAULT_CHECKPOINT_CADENCE: u64 = 32;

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

/// Resolve a target request to the concrete block it must reach.
///
/// The provider build and its reads must share one runtime, on purpose: a
/// WebSocket transport spawns a persistent connection task bound to the runtime
/// that constructed it, so constructing the provider on one ad-hoc runtime and
/// issuing the reads on another kills that task mid-flight and the request fails
/// with alloy's `TransportErrorKind::BackendGone`. Resolution itself is
/// [`degenbot_rpc::block_target::resolve_target`]; this wrapper only supplies
/// the provider and the runtime.
///
/// A numeric target is exact by definition, so it resolves without building a
/// transport at all: an unusable endpoint then surfaces from the run itself,
/// with its endpoint/chain/range context, rather than as a resolution failure.
///
/// # Errors
///
/// [`CliError::BlockResolution`] when the transport cannot be built; every
/// resolution failure maps through [`CliError::from`]:
/// [`CliError::InvalidBlockTag`], [`CliError::BlockResolution`],
/// [`CliError::FinalizedUnsupported`], and
/// [`CliError::FinalizedObservationFailed`].
#[expect(clippy::result_large_err)]
pub fn resolve_block_target(
    request: BlockTargetRequest,
    rpc_url: &str,
) -> Result<ResolvedTarget, CliError> {
    if let Some(block) = request.exact_without_chain() {
        return Ok(ResolvedTarget::numeric(block));
    }
    block_on(async move {
        let provider = build_provider(rpc_url).await?;
        let target = degenbot_rpc::block_target::resolve_target(&provider, request).await?;
        Ok::<_, CliError>(target)
    })?
}

#[expect(clippy::result_large_err)]
async fn build_provider(rpc_url: &str) -> Result<Arc<dyn Provider<Ethereum>>, CliError> {
    let provider = AlloyProvider::new(rpc_url, RPC_MAX_RETRIES)
        .await
        .map_err(|err| CliError::BlockResolution(err.to_string()))?;
    Ok(provider.provider_arc())
}

/// Drive `fut` on a self-built runtime -- the updater cores own their runtime
/// and must not nest, so the arms hold the same constraint.
///
/// # Errors
///
/// [`CliError::RuntimeNested`] when called from inside an existing runtime, or
/// [`CliError::BlockResolution`] when the runtime cannot be built.
#[expect(clippy::result_large_err)]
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
#[expect(clippy::result_large_err)]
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
pub fn checksum(address: alloy::primitives::Address) -> String {
    address.to_checksum(None)
}
