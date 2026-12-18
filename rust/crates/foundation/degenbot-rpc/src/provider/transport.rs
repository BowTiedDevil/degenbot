//! How an `AlloyProvider` handle is BUILT: scheme dispatch (HTTP / WS / IPC)
//! over alloy's transports, the connect-time retry, the run-time throttle, and
//! the pubsub channel size a subscription relies on.

use std::num::NonZeroU32;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use alloy::network::Ethereum;
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::client::ClientBuilder;
use alloy::transports::ipc::IpcConnect;
use alloy::transports::layers::ThrottleLayer;
use alloy::transports::ws::{WebSocketConfig, WsConnect};

use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_core::op_warn;

use super::round_trip::RoundTripCountLayer;
use super::{AlloyProvider, DEFAULT_CALL_TIMEOUT};
use crate::error_class::is_unresolvable_host;
use crate::rate_limit::configured_rate_limit;
use crate::retry_policy::{configured_retry_budget, rpc_retry_policy};

/// Per-subscription WS channel size (alloy `PubSubFrontend::set_channel_size`).
/// Alloy's default is 16, and `tokio::sync::broadcast` DROPS the OLDEST
/// messages for a lagging receiver — so a 16-slot buffer overflows during the
/// blocking snapshot→WS backfill (which does not drain the live stream) and
/// silently loses the freshly-mined live logs. This value effectively
/// unbounds the receiver: it far exceeds any realistic backlog accumulated
/// while the pump is not draining the stream, so a slow consumer can never lag
/// the node's log stream out of existence.
pub const SUBSCRIPTION_CHANNEL_SIZE: usize = 1_000_000;
/// Detect an IPC path explicitly: starts with `ipc://`, is an absolute Unix
/// path (`/`), or is a Windows named pipe (`\\`). A bare `host:port` is not an
/// IPC path; it falls through to the unsupported-scheme error.
#[must_use]
pub fn is_ipc_path(rpc_url: &str) -> bool {
    rpc_url.starts_with("ipc://") || rpc_url.starts_with('/') || rpc_url.starts_with("\\\\")
}

/// Retry a WS connect at construction with the existing backoff.
/// Previously `connect_ws(ws_connect).await?` was eagerly fatal — a transient
/// outage at build time failed the provider permanently while HTTP was lazy.
/// Now construction retries the connect a bounded number of times, matching
/// HTTP's lazy-retry behavior at the transport-establishment boundary.
async fn connect_ws_with_retries(
    ws_connect: WsConnect,
    max_retries: u32,
) -> ProviderResult<Arc<dyn Provider<Ethereum>>> {
    let policy = rpc_retry_policy(max_retries);
    let mut attempt = 0;
    loop {
        match ProviderBuilder::default()
            .with_default_caching()
            .connect_ws(ws_connect.clone())
            .await
        {
            Ok(provider) => return Ok(Arc::new(provider.erased())),
            Err(e) => {
                if is_unresolvable_host(&e) {
                    return Err(ProviderError::ConnectionFailed {
                        message: format!(
                            "WebSocket endpoint host does not resolve (name resolution is deterministic; no retries spent): {e}"
                        ),
                    });
                }
                attempt += 1;
                if attempt >= max_retries {
                    return Err(ProviderError::ConnectionFailed {
                        message: format!(
                            "Failed to connect to WebSocket endpoint after {attempt} attempts: {e}"
                        ),
                    });
                }
                let delay = policy.capped_backoff(attempt);
                let delay_ms = delay.as_millis();
                op_warn!(domain = rpc, attempt,
                    max_retries,
                    delay_ms,
                    %e,
                    "WS connect retry"
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Retry an IPC connect at construction with the existing backoff.
/// Same rationale as `connect_ws_with_retries` — IPC connect was eagerly
/// fatal; now it retries a bounded number of times.
async fn connect_ipc_with_retries(
    ipc_connect: IpcConnect<String>,
    max_retries: u32,
) -> ProviderResult<Arc<dyn Provider<Ethereum>>> {
    let policy = rpc_retry_policy(max_retries);
    let mut attempt = 0;
    loop {
        match ProviderBuilder::default()
            .with_default_caching()
            .connect_ipc(ipc_connect.clone())
            .await
        {
            Ok(provider) => return Ok(Arc::new(provider.erased())),
            Err(e) => {
                attempt += 1;
                if attempt >= max_retries {
                    return Err(ProviderError::ConnectionFailed {
                        message: format!(
                            "Failed to connect to IPC endpoint after {attempt} attempts: {e}"
                        ),
                    });
                }
                let delay = policy.capped_backoff(attempt);
                let delay_ms = delay.as_millis();
                op_warn!(domain = rpc, attempt,
                    max_retries,
                    delay_ms,
                    %e,
                    "IPC connect retry"
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

impl AlloyProvider {
    /// Create a new provider with the given RPC URL.
    ///
    /// Automatically detects the connection type based on the URL:
    /// - HTTP/HTTPS URLs use HTTP transport with connection pooling
    /// - WS/WSS URLs use WebSocket transport
    /// - File paths (starting with / or \\) use IPC transport
    ///
    /// All connections use `ProviderBuilder::default()` (no fillers) with
    /// response caching enabled (100 entries). An HTTP connection applies an
    /// explicit rate limit when given, otherwise the typed config's
    /// `nodes.rate_limit_*` for the endpoint.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::ConnectionFailed` if the HTTP client cannot be created
    /// or IPC/WS connection fails.
    pub async fn new(rpc_url: &str, max_retries: u32) -> ProviderResult<Self> {
        Self::build_provider(rpc_url, max_retries, None).await
    }

    /// Create a new provider with transport-level rate limiting.
    ///
    /// # Arguments
    ///
    /// * `rpc_url` - The RPC endpoint URL
    /// * `max_retries` - Maximum retry attempts
    /// * `requests_per_second` - Rate limit for HTTP connections (ignored for WS/IPC)
    /// * `burst` - Burst size for rate limiting
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::ConnectionFailed` if the connection cannot be established.
    pub async fn with_rate_limit(
        rpc_url: &str,
        max_retries: u32,
        requests_per_second: u32,
        burst: NonZeroU32,
    ) -> ProviderResult<Self> {
        Self::build_provider(rpc_url, max_retries, Some((requests_per_second, burst))).await
    }

    /// Create a provider over an endpoint BOUND to `chain_id`.
    ///
    /// The transport is constructed exactly as [`Self::new`] constructs it
    /// (HTTP/WS/IPC by scheme), then the binding is verified: one
    /// `eth_chainId` round-trip, refused with
    /// [`ProviderError::ChainMismatch`] when the endpoint serves another
    /// chain, before any pool or token I/O runs. The verified id is cached on
    /// the provider, so [`Self::get_chain_id`] and every later consumer read
    /// it without another round-trip.
    ///
    /// # Errors
    ///
    /// [`ProviderError::ConnectionFailed`] when the endpoint cannot be
    /// reached, or [`ProviderError::ChainMismatch`] when it answers with a
    /// different chain.
    pub async fn for_chain(rpc_url: &str, chain_id: u64, max_retries: u32) -> ProviderResult<Self> {
        let provider = Self::new(rpc_url, max_retries).await?;
        provider.bind_to_chain(chain_id).await?;
        Ok(provider)
    }

    /// [`Self::for_chain`] over a rate-limited HTTP transport.
    ///
    /// # Errors
    ///
    /// [`ProviderError::ConnectionFailed`] when the endpoint cannot be
    /// reached, or [`ProviderError::ChainMismatch`] when it answers with a
    /// different chain.
    pub async fn for_chain_with_rate_limit(
        rpc_url: &str,
        chain_id: u64,
        max_retries: u32,
        requests_per_second: u32,
        burst: NonZeroU32,
    ) -> ProviderResult<Self> {
        let provider =
            Self::with_rate_limit(rpc_url, max_retries, requests_per_second, burst).await?;
        provider.bind_to_chain(chain_id).await?;
        Ok(provider)
    }
}

impl AlloyProvider {
    /// Internal constructor shared by `new` and `with_rate_limit`.
    ///
    /// If `rate_limit` is `Some((rps, burst))`, the HTTP transport gets a
    /// `ThrottleLayer`. Otherwise the client is built without throttling.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::ConnectionFailed`] if the RPC URL is invalid or the
    /// transport cannot be constructed.
    pub async fn build_provider(
        rpc_url: &str,
        max_retries: u32,
        rate_limit: Option<(u32, NonZeroU32)>,
    ) -> ProviderResult<Self> {
        Self::build_provider_with_policy(
            rpc_url,
            max_retries,
            rate_limit,
            configured_retry_budget(),
        )
        .await
    }

    /// Build one provider carrying an explicit retry-budget snapshot. The
    /// public constructors pass `configured_retry_budget()`; tests drive this
    /// seam with their own value instead of mutating the process-global config
    /// holder.
    pub(crate) async fn build_provider_with_policy(
        rpc_url: &str,
        max_retries: u32,
        rate_limit: Option<(u32, NonZeroU32)>,
        retry_budget: Option<Duration>,
    ) -> ProviderResult<Self> {
        // A caller-declared limit wins; otherwise the typed config's
        // `nodes.rate_limit_*` applies.
        let rate_limit = rate_limit.or_else(|| configured_rate_limit(rpc_url));
        let provider: Arc<dyn Provider<Ethereum>> =
            if rpc_url.starts_with("http://") || rpc_url.starts_with("https://") {
                let url = rpc_url
                    .parse()
                    .map_err(|e| ProviderError::ConnectionFailed {
                        message: format!("Invalid RPC URL: {e}"),
                    })?;

                // The round-trip counter rides OUTERMOST (layers added first
                // are called with the request first), so every dispatched
                // packet counts exactly once regardless of the throttle arm.
                let client = if let Some((rps, burst)) = rate_limit {
                    let throttle = ThrottleLayer::new_with_burst(rps, burst);
                    ClientBuilder::default()
                        .layer(RoundTripCountLayer::default())
                        .layer(throttle)
                        .http(url)
                } else {
                    ClientBuilder::default()
                        .layer(RoundTripCountLayer::default())
                        .http(url)
                };

                let provider = ProviderBuilder::default()
                    .with_default_caching()
                    .connect_client(client)
                    .erased();
                Arc::new(provider)
            } else if rpc_url.starts_with("ws://") || rpc_url.starts_with("wss://") {
                // Raise tungstenite's default message/frame size caps (`64 MiB`
                // / `16 MiB`) to `None` (unlimited). A single WS connection is
                // used for BOTH subscriptions (`newHeads`/logs — tiny messages)
                // AND batch `eth_getLogs` (the snapshot→WS backfill issues a
                // 6-topic OR filter over up to 2000 blocks → ~100k logs, ~90 MB
                // well over both default caps). The endpoint is the operator's
                // own node, so the transport applies no body cap (ADR-123).
                let ws_connect = WsConnect::new(rpc_url.to_string()).with_config(
                    WebSocketConfig::default()
                        .max_message_size(None)
                        .max_frame_size(None),
                );
                let provider = connect_ws_with_retries(ws_connect, max_retries).await?;
                provider
            } else if is_ipc_path(rpc_url) {
                // Explicit IPC path detection — require `ipc://`, an absolute
                // Unix path (`/`), or a Windows named pipe (`\\`). A bare
                // `localhost:8545` is not an IPC path; it falls through to the
                // unsupported-scheme error below.
                let ipc_path = rpc_url.strip_prefix("ipc://").unwrap_or(rpc_url);
                let ipc_connect: IpcConnect<String> = IpcConnect::new(ipc_path.to_string());
                // WS/IPC connect is no longer eagerly fatal. HTTP
                // is lazy (connects on first call, retried via
                // retry_with_backoff); WS/IPC `.await?`'d at construction, so a
                // transient outage at build time failed the provider
                // permanently. Now construction retries the connect a bounded
                // number of times (max_retries) with the existing backoff.
                let provider = connect_ipc_with_retries(ipc_connect, max_retries).await?;
                provider
            } else {
                // `rpc_url` contains an unrecognised scheme.
                // Extract the scheme portion for the error message.
                let scheme = rpc_url.split("://").next().unwrap_or(rpc_url);
                return Err(ProviderError::ConnectionFailed {
                    message: format!("Unsupported transport scheme: {scheme}"),
                });
            };

        // Effectively unbounded the pubsub receiver: see
        // `SUBSCRIPTION_CHANNEL_SIZE`. Must be set BEFORE any subscription is
        // created (the channel size is read at subscription dispatch time);
        // `new` runs before the pump's `subscribe_blocks`/`subscribe_logs`.
        if let Some(frontend) = provider.client().pubsub_frontend() {
            frontend.set_channel_size(SUBSCRIPTION_CHANNEL_SIZE);
        }

        Ok(Self {
            inner: provider,
            rpc_url: rpc_url.to_string(),
            max_attempts: max_retries.saturating_add(1),
            call_timeout: DEFAULT_CALL_TIMEOUT,
            retry_budget,
            verified_chain_id: Arc::new(OnceLock::new()),
            chain_id_cache: Arc::new(OnceLock::new()),
            bal_raw_unsupported: Arc::new(AtomicBool::new(false)),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_ipc_path_detects_unix_and_windows_and_scheme() {
        assert!(is_ipc_path("/tmp/anvil.ipc"));
        assert!(is_ipc_path("/var/run/geth.ipc"));
        assert!(is_ipc_path("\\\\.\\pipe\\geth.ipc"));
        assert!(is_ipc_path("ipc:///tmp/anvil.ipc"));
    }

    #[test]
    fn test_is_ipc_path_rejects_bare_hostport_typo() {
        assert!(!is_ipc_path("localhost:8545"));
        assert!(!is_ipc_path("127.0.0.1:8545"));
        assert!(!is_ipc_path("example.com:8545"));
        assert!(!is_ipc_path("ftp://something"));
        assert!(!is_ipc_path("ldap://something"));
    }

    #[tokio::test]
    async fn unsupported_scheme_is_refused_by_the_builder() {
        let error = AlloyProvider::build_provider_with_policy("ftp://example.com", 1, None, None)
            .await
            .err();
        assert!(
            matches!(
                &error,
                Some(ProviderError::ConnectionFailed { message })
                    if message.contains("Unsupported transport scheme: ftp")
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn bare_host_port_is_refused_as_unsupported_scheme_not_ipc() {
        let error = AlloyProvider::build_provider_with_policy("localhost:8545", 1, None, None)
            .await
            .err();
        assert!(
            matches!(
                &error,
                Some(ProviderError::ConnectionFailed { message })
                    if message.contains("Unsupported transport scheme: localhost:8545")
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn invalid_http_url_is_dispatched_to_the_http_arm() {
        let error = AlloyProvider::build_provider_with_policy("http://[", 1, None, None)
            .await
            .err();
        assert!(
            matches!(
                &error,
                Some(ProviderError::ConnectionFailed { message })
                    if message.contains("Invalid RPC URL")
            ),
            "unexpected error: {error:?}"
        );
    }
}
