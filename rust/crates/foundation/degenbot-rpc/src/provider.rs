//! Ethereum RPC provider implementation using Alloy.
//!
//! Provides high-performance HTTP/HTTPS/WS connections with connection pooling,
//! retry logic, response caching, optional transport-level rate limiting, and
//! chunked log fetching. Also supports IPC endpoints for local node connections.
//!
//! # Modules
//!
//! The handle itself lives here — its transport and the endpoint-level facts
//! every clone shares — and each read family or transport concern has its own
//! home beside it:
//!
//! - `transport` — scheme dispatch, the connect-time retry, the throttle.
//! - `retry` — the call policy and the driver that spends it.
//! - `round_trip` — the process-wide HTTP round-trip counter.
//! - `chain` — binding an endpoint to a chain, once.
//! - `blocks` — block body, identity hash, lineage.
//! - `accounts` — account and storage reads, serial and batched.
//! - `logs` — the resolved log filter and the chunked fetcher.
//! - `calls` — the EVM call family.
//! - `transactions` — transaction reads and the broadcast.
//! - `txpool` — the `txpool` namespace's per-sender content read.
//! - `access_list` — the EIP-7928 block access list acquisitions.
//! - `method_absence` — what a refusal says about the method.

use alloy::network::Ethereum;
use alloy::providers::Provider;
use degenbot_core::errors::ProviderResult;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::error_class::IntoProviderError;
pub use crate::rate_limit::is_local_rpc_url;
use crate::retry_policy::{configured_retry_budget, is_idempotent_rpc_method};

/// Default per-call timeout for `AlloyProvider`. HTTP uses alloy's
/// read timeout, but WS/IPC have no default — a half-open socket hangs the
/// retry loop indefinitely. This bounds every attempt so a stuck transport
/// retries (or fails) within a known wall-clock. 30s is generous for any
/// single RPC call; `sim_bounded()` lowers it for simulations. No public
/// constructor raises it.
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Default maximum RETRIES for provider operations (3 retries, i.e. 4 total
/// attempts: one initial plus three retries). This is the production default
/// the bot hotpath (`degenbot-bot` pump) uses; non-hotpath updaters
/// (Aave/pool-updater) pass their own `RPC_MAX_RETRIES` constant as an
/// intentional override.
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// Helper macro that wraps a simple Alloy RPC call with retry logic and
/// error classification. Reduces per-method boilerplate from 9 lines to 1.
///
/// For methods that need request construction (e.g. `eth_call`, `estimate_gas`)
/// or conditional block-id handling, write the `retry_with_backoff` call manually.
macro_rules! rpc_call {
    ($self:expr, $context:literal, $expr:expr) => {
        $self
            .retry_with_backoff(|| async {
                $expr.await.map_err(|e| e.into_provider_error($context))
            })
            .await
    };
}

/// High-performance Ethereum RPC provider.
pub struct AlloyProvider {
    inner: Arc<dyn Provider<Ethereum>>,
    rpc_url: String,
    max_attempts: u32,
    /// Per-call timeout. Each `operation()` in `retry_with_backoff`
    /// is wrapped in `tokio::time::timeout(call_timeout, ...)`; a stuck
    /// transport (especially WS/IPC mid-read) classifies as
    /// `ProviderError::Timeout` and feeds the existing `is_retryable()`.
    /// Default `DEFAULT_CALL_TIMEOUT` (30s); `sim_bounded()` lowers it for
    /// simulations. No public constructor raises it.
    call_timeout: Duration,
    /// Cumulative wall-clock budget ONE call may spend retrying, snapshotted
    /// from `nodes.retry_budget_ms` at construction
    /// ([`configured_retry_budget`]).
    ///
    /// `None` — the declared default, and therefore production's posture — is
    /// no cumulative cap: the backoff schedule alone bounds the wait, which for
    /// an 11-attempt call is 81.1s on the transient curve and more on the
    /// rate-limit one (see [`crate::retry_policy::retry_delay`]). A caller with a shorter deadline (a test
    /// lane whose budget is a pytest timeout) pins one here and the chain
    /// stops at it with [`ProviderError::RetryBudgetExhausted`](degenbot_core::errors::ProviderError::RetryBudgetExhausted) instead of
    /// running the schedule out.
    retry_budget: Option<Duration>,
    /// The chain this endpoint was BOUND to, verified once at bind time.
    /// A `OnceLock` because the verification is a fact about the endpoint, not
    /// about the handle: every clone reads the one verified value, and no
    /// hot-path call re-reads `eth_chainId`.
    verified_chain_id: Arc<OnceLock<u64>>,
    /// The endpoint's `eth_chainId` answer, cached on first read even for an
    /// unbound provider so repeated lineage reads pay no repeated round trip.
    /// Separate from `verified_chain_id`, which records a successful bind.
    chain_id_cache: Arc<OnceLock<u64>>,
    /// Whether this endpoint is already KNOWN not to serve
    /// `debug_getRawBlockAccessList` — the sticky half of the BAL transport
    /// negotiation ([`Self::get_block_access_list`]).
    /// Shared through an `Arc` because the classification is a fact about the
    /// ENDPOINT, not about the handle: every clone — and therefore every
    /// consumer sharing the session's provider, the read hub's prefetch and the
    /// canonical-head prepare alike — reads the one bit, so an eth-only node
    /// pays one refused raw request per session instead of one per block. An
    /// atomic, never a lock: no guard may be held across an RPC await.
    bal_raw_unsupported: Arc<AtomicBool>,
}

impl Clone for AlloyProvider {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            rpc_url: self.rpc_url.clone(),
            max_attempts: self.max_attempts,
            call_timeout: self.call_timeout,
            retry_budget: self.retry_budget,
            verified_chain_id: Arc::clone(&self.verified_chain_id),
            chain_id_cache: Arc::clone(&self.chain_id_cache),
            bal_raw_unsupported: Arc::clone(&self.bal_raw_unsupported),
        }
    }
}

impl AlloyProvider {
    /// Get the RPC URL.
    #[must_use]
    pub fn rpc_url(&self) -> &str {
        &self.rpc_url
    }

    /// Get a reference-counted clone of the inner Alloy provider.
    ///
    /// Used by the subscription module to spawn pump tasks that
    /// need access to the provider for subscription calls.
    #[must_use]
    pub fn provider_arc(&self) -> Arc<dyn Provider<Ethereum>> {
        Arc::clone(&self.inner)
    }

    /// Make a raw JSON-RPC request.
    ///
    /// This method allows calling arbitrary RPC methods that don't have
    /// typed wrappers, such as debug methods, trace methods, or node-specific APIs.
    ///
    /// # Arguments
    /// * `method` - The RPC method name
    /// * `params` - The parameters as a JSON value (typically an array)
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn make_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> ProviderResult<serde_json::Value> {
        let method = method.to_string();
        let params = Arc::new(params);

        // `make_request` is a raw escape hatch that can issue ANY
        // method. Retrying non-idempotent methods (debug_*, trace_*, state-
        // mutating) is unsafe — a partial timeout re-sends the payload. Retry
        // ONLY the idempotent allowlist (`is_idempotent_rpc_method`); all other
        // methods get a single attempt. Callers who need retry for a custom
        // idempotent method should route through the typed methods instead.
        if is_idempotent_rpc_method(&method) {
            self.retry_with_backoff(|| {
                let client = self.inner.client();
                let method = method.clone();
                let params = Arc::clone(&params);
                async move {
                    let result: serde_json::Value = client
                        .request(method, (*params).clone())
                        .await
                        .map_err(|e| e.into_provider_error("RPC request failed"))?;
                    Ok(result)
                }
            })
            .await
        } else {
            // Non-idempotent method: single attempt, no retry.
            let client = self.inner.client();
            let result: serde_json::Value = client
                .request(method, (*params).clone())
                .await
                .map_err(|e| e.into_provider_error("RPC request failed"))?;
            Ok(result)
        }
    }
}

impl AlloyProvider {
    /// Wraps a pre-built provider (e.g. a custom transport such as the
    /// `OfflineProvider`, or a mock transport). Used both at runtime (the
    /// offline provider wraps an in-memory transport via this constructor) and
    /// by tests that drive `run_with_stream` from a deterministic synthetic
    /// `WsEvent` stream without a live RPC.
    #[must_use]
    pub fn from_provider(inner: Arc<dyn Provider<Ethereum>>) -> Self {
        Self {
            inner,
            rpc_url: String::from("test"),
            max_attempts: DEFAULT_MAX_RETRIES,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            retry_budget: configured_retry_budget(),
            verified_chain_id: Arc::new(OnceLock::new()),
            chain_id_cache: Arc::new(OnceLock::new()),
            bal_raw_unsupported: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Wraps a pre-built provider over a transport whose chain identity is
    /// already recorded (an offline recording or replay cassette), pinning
    /// that chain as the provider's verified binding.
    #[must_use]
    pub(crate) fn from_provider_pinned_chain(
        inner: Arc<dyn Provider<Ethereum>>,
        chain_id: u64,
    ) -> Self {
        let provider = Self::from_provider(inner);
        let _ = provider.verified_chain_id.set(chain_id);
        let _ = provider.chain_id_cache.set(chain_id);
        provider
    }
}

mod access_list;
mod accounts;
mod blocks;
mod calls;
mod chain;
mod logs;
mod method_absence;
mod retry;
mod round_trip;
mod transactions;
mod transport;
mod txpool;

pub use access_list::BlockAccessListResponse;
pub use accounts::AccountRead;
pub use blocks::EthBlock;
pub use logs::{LogChunk, LogChunkBlockLink, LogFetcher, LogFilter};
pub use method_absence::{classify_method_absence, is_unsupported_method, MethodAbsence};
pub use retry::{SIM_CALL_TIMEOUT, SIM_MAX_ATTEMPTS};
pub use round_trip::rpc_round_trips;
pub use transport::{is_ipc_path, SUBSCRIPTION_CHANNEL_SIZE};
