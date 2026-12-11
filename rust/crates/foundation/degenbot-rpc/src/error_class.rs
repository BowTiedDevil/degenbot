//! Error classification: how a transport/JSON-RPC failure becomes a typed
//! [`ProviderError`], and which provider responses mean "rate limited".
//!
//! Three decisions live here, each one a predicate the rest of the crate calls
//! instead of re-deriving: a DNS verdict that backoff cannot heal, a JSON-RPC
//! code/message pair that marks quota exhaustion over HTTP 200, and the
//! `RpcError` -> `ProviderError` mapping itself.

use alloy::transports::{RpcError, TransportErrorKind};
use degenbot_core::errors::ProviderError;

/// The resolver's verdict at boot is final: a lookup failure will not heal
/// after backoff, so the retry budget must not be spent on it — fail fast and
/// name the endpoint instead.
pub(crate) fn is_unresolvable_host<E: std::fmt::Display>(error: &E) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("failed to lookup address information")
        || text.contains("name or service not known")
        || text.contains("no such host")
        || text.contains("nodename nor servname")
}
/// JSON-RPC error codes that providers use to signal request-rate / quota
/// exhaustion over HTTP 200 (the transport did NOT fail at the HTTP layer,
/// so the 429-based classification in [`IntoProviderError`] does not fire).
///
/// Conservative set:
/// - `-32005` — `Alchemy` "your app has exceeded its compute unit capacity".
/// - `-32004` — `QuickNode` "rate limit exceeded".
///
/// Infura reuses the generic `-32001` code for quota errors but disambiguates
/// via the *message*; that case is caught by [`JSON_RPC_RATE_LIMIT_MESSAGE_MARKERS`],
/// not by this code table, so a `-32001` without a rate-limit message stays
/// `RpcError` (pinned by `non_revert_error_stays_rpc_error`).
///
/// Adding a provider code is one line here — not a match-arm edit.
const JSON_RPC_RATE_LIMIT_CODES: &[i64] = &[-32_005, -32_004];

/// Case-insensitive message substrings that mark a JSON-RPC error response as
/// a rate-limit / quota error regardless of code. Catches providers that reuse
/// a generic code (e.g. Infura's `-32001`) for quota exhaustion. The check is
/// exact substring match on the lowercased message, so a non-rate-limit
/// `-32001` (e.g. "requested block not available") stays `RpcError`.
///
/// Adding a provider's marker phrasing is one line here — not a match-arm edit.
const JSON_RPC_RATE_LIMIT_MESSAGE_MARKERS: &[&str] = &[
    "rate limit",
    "too many requests",
    "compute units exceeded",
    "exceeded its rate",
    "request limit reached",
];

/// Whether a JSON-RPC `ErrorResp` (code, message) represents a provider
/// rate-limit / quota response. Data-driven via
/// [`JSON_RPC_RATE_LIMIT_CODES`] (code match) and
/// [`JSON_RPC_RATE_LIMIT_MESSAGE_MARKERS`] (case-insensitive message
/// substring). Used by [`IntoProviderError::into_provider_error`] so such
/// responses map to [`ProviderError::RateLimited`] and feed the retry loop.
///
/// (`is_retryable()` already returns true for `RateLimited`, so no
/// predicate change is needed.)
pub(crate) fn is_json_rpc_rate_limit_response(code: i64, message: &str) -> bool {
    if JSON_RPC_RATE_LIMIT_CODES.contains(&code) {
        return true;
    }
    let lower = message.to_lowercase();
    JSON_RPC_RATE_LIMIT_MESSAGE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}
/// Extension trait that converts an Alloy `RpcError` into a `ProviderError`.
///
/// Consumes the error (no double-borrow) and classifies it by Alloy's
/// type-based error variants instead of string scraping:
/// - `RpcError::Transport(TransportErrorKind::HttpError)` with 429 → `RateLimited`
/// - `RpcError::Transport(TransportErrorKind::HttpError)` with 5xx → `ConnectionFailed`
/// - `RpcError::Transport` with retryable transport errors → `Timeout`
/// - `RpcError::ErrorResp` → `RpcError` with the JSON-RPC error code
/// - `RpcError::LocalUsageError` → `Other`
/// - Other → `RpcError` with code -1
pub(crate) trait IntoProviderError {
    fn into_provider_error(self, context: &str) -> ProviderError;
}

impl IntoProviderError for RpcError<TransportErrorKind> {
    fn into_provider_error(self, context: &str) -> ProviderError {
        let message = format!("{context}: {self}");

        // Check for transport-level errors
        if let Some(transport_err) = self.as_transport_err() {
            // HTTP 429 = rate limited
            if let Some(http_err) = transport_err.as_http_error() {
                let status = http_err.status;
                if status == 429 {
                    return ProviderError::RateLimited { message };
                }
                // 5xx server errors are retryable as connection failures
                if (500..600).contains(&status) {
                    return ProviderError::ConnectionFailed { message };
                }
            }

            // Backend gone or pubsub unavailable = connection failed
            if transport_err.is_backend_gone() || transport_err.is_pubsub_unavailable() {
                return ProviderError::ConnectionFailed { message };
            }

            // Use Alloy's built-in retry heuristic for other transport errors
            if transport_err.is_retry_err() {
                return ProviderError::Timeout { message };
            }

            // Other transport errors → RPC error
            return ProviderError::RpcError { code: -1, message };
        }

        // Server returned an error response (JSON-RPC error)
        if let Some(error_resp) = self.as_error_resp() {
            // JSON-RPC-level rate-limit responses. Providers signal
            // quota exhaustion over HTTP 200 (the transport did NOT fail at
            // the HTTP layer, so the 429 transport branch above does not fire).
            // Detect by (a) a known provider quota code, or (b) a rate-limit
            // message marker on any code (Infura reuses -32001 for quota
            // errors). Map to `RateLimited` so the retry loop's
            // `is_retryable()` picks them up. Both tables are data-driven so
            // adding a provider code/marker later is one line, not a match-arm
            // edit.
            if is_json_rpc_rate_limit_response(error_resp.code, &error_resp.message) {
                return ProviderError::RateLimited { message };
            }

            // Detect EVM execution reverts structurally (alloy's
            // `as_revert_data()` checks `message.contains("revert")` + spelunks
            // `data` for the 0x08c379a0/0x4e487b71 selector). The classification
            // here is by message content (case-insensitive marker substring),
            // mirroring the Python `alloy_errors.is_alloy_revert` markers; the
            // FFI layer (degenbot-python) raises the degenbot-owned
            // `ContractLogicError` from this variant.
            let is_revert = error_resp.message.to_lowercase().contains("revert")
                || error_resp.as_revert_data().is_some();
            if is_revert {
                return ProviderError::ExecutionReverted {
                    code: error_resp.code,
                    message,
                };
            }
            return ProviderError::RpcError {
                code: error_resp.code,
                message,
            };
        }

        // Local usage errors (signer errors, pre-processing failures)
        if self.is_local_usage_error() {
            return ProviderError::Other { message };
        }

        // Serialization/deserialization errors
        if self.is_ser_error() || self.is_deser_error() {
            return ProviderError::SerializationError { message };
        }

        // Fallback
        ProviderError::RpcError { code: -1, message }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    // ── Unresolvable-host classification (WS connect fail-fast) ────────

    /// Every name-lookup failure text is terminal for the WS connect loop:
    /// the resolver's verdict is final, so no retry budget may be spent on
    /// it. Covers glibc's spellings (`EAI_NONAME` and `EAI_AGAIN` both arrive
    /// prefixed "failed to lookup address information") and the
    /// macOS/Windows wordings.
    #[test]
    fn lookup_failure_texts_classify_as_unresolvable_hosts() {
        for text in [
            "failed to lookup address information: Name or service not known",
            "failed to lookup address information: Temporary failure in name resolution",
            "Name or service not known",
            "no such host is known",
            "nodename nor servname provided, or not known",
        ] {
            assert!(is_unresolvable_host(&text), "expected terminal: {text}");
        }
    }

    /// A name that RESOLVED but refused or hung is a connection failure —
    /// retryable by design — so it must not classify as unresolvable.
    #[test]
    fn connection_failure_texts_stay_retryable() {
        for text in [
            "IO error: Connection refused (os error 111)",
            "connection timed out",
            "tcp connect error: Network is unreachable (os error 101)",
        ] {
            assert!(!is_unresolvable_host(&text), "expected retryable: {text}");
        }
    }

    // ── Revert classification ───────────────────────────────────────────

    /// An EVM execution revert ("execution reverted" message, code -32000)
    /// classifies as `ProviderError::ExecutionReverted`, not `RpcError`.
    #[test]
    fn execution_revert_classified_as_execution_reverted() {
        let json = r#"{"code":-32000,"message":"execution reverted"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_call failed");
        assert!(
            matches!(
                provider_err,
                ProviderError::ExecutionReverted { code: -32000, .. }
            ),
            "expected ExecutionReverted, got {provider_err:?}"
        );
        assert!(!provider_err.is_retryable());
    }

    /// An Anvil-style revert ("error code 3: execution reverted") also
    /// classifies as `ExecutionReverted` (case-insensitive marker match).
    #[test]
    fn anvil_revert_classified_as_execution_reverted() {
        let json = r#"{"code":3,"message":"error code 3: execution reverted"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_call failed");
        assert!(
            matches!(
                provider_err,
                ProviderError::ExecutionReverted { code: 3, .. }
            ),
            "expected ExecutionReverted, got {provider_err:?}"
        );
    }

    /// A non-revert JSON-RPC error stays `RpcError`.
    #[test]
    fn non_revert_error_stays_rpc_error() {
        let json = r#"{"code":-32001,"message":"requested block not available"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_call failed");
        assert!(
            matches!(provider_err, ProviderError::RpcError { code: -32001, .. }),
            "expected RpcError, got {provider_err:?}"
        );
    }

    // ── JSON-RPC-level rate-limit error responses ───────────────
    //
    // HTTP 200 + a JSON-RPC error body is how providers (Alchemy, QuickNode,
    // Infura) signal quota exhaustion over a transport that did NOT fail at
    // the HTTP layer. `into_provider_error` must recognise these and map them
    // to `ProviderError::RateLimited` so the retry loop's `is_retryable()`
    // picks them up (instead of failing fast as `RpcError { code }`).

    /// Alchemy/QuickNode `-32005` (request rate exceeded) maps to
    /// `RateLimited` (retryable), not `RpcError`.
    #[test]
    fn json_rpc_rate_limit_code_32005_classified_as_rate_limited() {
        let json = r#"{"code":-32005,"message":"your app has exceeded its compute unit capacity"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_getLogs failed");
        assert!(
            matches!(provider_err, ProviderError::RateLimited { .. }),
            "-32005 should map to RateLimited, got {provider_err:?}"
        );
        assert!(
            provider_err.is_retryable(),
            "RateLimited must be retryable, got {provider_err:?}"
        );
        // The per-call context label is preserved in the message.
        let ProviderError::RateLimited { message } = &provider_err else {
            unreachable!()
        };
        assert!(
            message.contains("eth_getLogs failed"),
            "context label lost: {message}"
        );
    }

    /// `QuickNode` `-32004` (rate limit) also maps to `RateLimited`.
    #[test]
    fn json_rpc_rate_limit_code_32004_classified_as_rate_limited() {
        let json = r#"{"code":-32004,"message":"rate limit exceeded"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_call failed");
        assert!(
            matches!(provider_err, ProviderError::RateLimited { .. }),
            "-32004 should map to RateLimited, got {provider_err:?}"
        );
        assert!(provider_err.is_retryable());
    }

    /// Base's public endpoint (`mainnet.base.org`) answers quota exhaustion
    /// with `-32011` "request limit reached" (captured on the wire). The
    /// marker phrase — not the generic server-error code — must map it to
    /// `RateLimited` so the retry loop backs off instead of failing the
    /// caller fast on the first throttle.
    #[test]
    fn json_rpc_rate_limit_message_request_limit_reached_classified_as_rate_limited() {
        let json = r#"{"code":-32011,"message":"request limit reached"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_getLogs failed");
        assert!(
            matches!(provider_err, ProviderError::RateLimited { .. }),
            "-32011 'request limit reached' should map to RateLimited, got {provider_err:?}"
        );
        assert!(provider_err.is_retryable());
    }

    /// `-32011` WITHOUT a quota message stays `RpcError`: the code is the
    /// generic server-error band, so classification rides the marker alone.
    #[test]
    fn request_limit_code_without_quota_message_stays_rpc_error() {
        let json = r#"{"code":-32011,"message":"header not found"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_getLogs failed");
        assert!(
            matches!(provider_err, ProviderError::RpcError { code: -32011, .. }),
            "-32011 without a quota message should stay RpcError, got {provider_err:?}"
        );
        assert!(!provider_err.is_retryable());
    }

    /// `Infura`-style `-32001` carrying a rate-limit *message* maps to
    /// `RateLimited` (the message-marker fallback catches providers that reuse
    /// a generic code for quota errors). The companion test
    /// `non_revert_error_stays_rpc_error` pins that `-32001` WITHOUT a
    /// rate-limit message stays `RpcError` — so the message-marker check is
    /// exact, not a blanket code match.
    #[test]
    fn json_rpc_rate_limit_message_classified_as_rate_limited() {
        let json = r#"{"code":-32001,"message":"rate limit exceeded, try again later"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_call failed");
        assert!(
            matches!(provider_err, ProviderError::RateLimited { .. }),
            "-32001 with a rate-limit message should map to RateLimited, got {provider_err:?}"
        );
        assert!(provider_err.is_retryable());
    }

    /// `-32601` (method not found) is NOT a rate-limit code and must
    /// stay `RpcError` (not retried). Guards against an over-broad code set.
    #[test]
    fn json_rpc_method_not_found_stays_rpc_error() {
        let json = r#"{"code":-32601,"message":"the method eth_getLogs does not exist"}"#;
        let payload: alloy::rpc::json_rpc::ErrorPayload = serde_json::from_str(json).unwrap();
        let rpc_err: RpcError<TransportErrorKind> = RpcError::ErrorResp(payload);
        let provider_err = rpc_err.into_provider_error("eth_getLogs failed");
        assert!(
            matches!(provider_err, ProviderError::RpcError { code: -32601, .. }),
            "-32601 should stay RpcError, got {provider_err:?}"
        );
        assert!(!provider_err.is_retryable());
    }
}
