//! The `txpool` namespace: per-sender pool content reads.

use alloy::primitives::Address;
use alloy::rpc::types::txpool::TxpoolContentFrom;

use degenbot_core::errors::ProviderResult;

use super::AlloyProvider;
use crate::error_class::IntoProviderError;

impl AlloyProvider {
    /// Fetch the transaction-pool content for one sender
    /// (`txpool_contentFrom`).
    ///
    /// The request carries a single-element typed parameter tuple for the
    /// sender address, serialized as the `[sender]` wire array.
    /// The answer decodes through [`TxpoolContentFrom<serde_json::Value>`]
    /// so transaction bodies stay unvalidated JSON: the probe checks presence
    /// only, and a strict `Transaction` decode would reject pool bodies the
    /// presence check reads.
    ///
    /// Dispatch is a single attempt: `txpool_contentFrom` sits outside
    /// [`Self::make_request`]'s idempotent allowlist.
    ///
    /// # Errors
    ///
    /// Returns the [`ProviderError`](degenbot_core::errors::ProviderError) classified from the request's own failure.
    pub async fn txpool_content_from(
        &self,
        sender: Address,
    ) -> ProviderResult<TxpoolContentFrom<serde_json::Value>> {
        self.inner
            .client()
            .request("txpool_contentFrom", (sender,))
            .await
            .map_err(|e| e.into_provider_error("Failed to get txpool content from sender"))
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod txpool_content_tests {
    use super::*;
    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::ErrorPayload;
    use alloy::transports::mock::{Asserter, MockTransport};
    use degenbot_core::errors::ProviderError;
    use std::sync::Arc;

    fn mock_provider(asserter: &Asserter) -> AlloyProvider {
        let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
        let inner = ProviderBuilder::new().connect_client(client).erased();
        AlloyProvider::from_provider(Arc::new(inner) as Arc<dyn Provider<Ethereum>>)
    }

    fn params(asserter: &Asserter, index: usize) -> serde_json::Value {
        let request = &asserter.requests()[index];
        serde_json::from_str(request.params().expect("params present").get())
            .expect("params are JSON")
    }

    /// The typed wrapper emits the raw call's exact `[sender]` params and
    /// preserves malformed transaction bodies as JSON values.
    #[tokio::test]
    async fn txpool_content_from_wrapper_matches_the_raw_call_wire_and_body() {
        let asserter = Asserter::new();
        let body = serde_json::json!({
            "pending": {"0x1": {"hash": "0xdead", "nonce": "not-a-tx"}},
            "queued": {},
        });
        asserter.push_success(&body);
        asserter.push_success(&body);
        let provider = mock_provider(&asserter);
        let sender = Address::from([0x11; 20]);

        let typed = provider.txpool_content_from(sender).await.unwrap();
        let raw = provider
            .make_request("txpool_contentFrom", serde_json::json!([sender]))
            .await
            .unwrap();

        let requests = asserter.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method(), "txpool_contentFrom");
        assert_eq!(
            params(&asserter, 0),
            serde_json::json!(["0x1111111111111111111111111111111111111111"])
        );
        assert_eq!(params(&asserter, 0), params(&asserter, 1));
        assert_eq!(typed.pending.len(), 1);
        assert!(typed.queued.is_empty());
        assert_eq!(serde_json::to_value(&typed).unwrap(), raw);
    }

    /// An empty pool answers empty maps, so the probe sees no presence.
    #[tokio::test]
    async fn txpool_content_from_empty_pool_answers_empty_maps() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!({"pending": {}, "queued": {}}));
        let provider = mock_provider(&asserter);

        let content = provider.txpool_content_from(Address::ZERO).await.unwrap();

        assert!(content.pending.is_empty());
        assert!(content.queued.is_empty());
    }

    /// The extension method stays single-attempt on a retryable refusal,
    /// exactly like the raw `make_request` call it replaces.
    #[tokio::test]
    async fn txpool_content_from_keeps_a_single_attempt_like_the_raw_call() {
        let refusal = || ErrorPayload {
            code: -32_005,
            message: "rate limit exceeded".into(),
            data: None,
        };

        let typed_asserter = Asserter::new();
        typed_asserter.push_failure(refusal());
        let typed_provider = mock_provider(&typed_asserter);
        let typed = typed_provider.txpool_content_from(Address::ZERO).await;
        assert!(
            matches!(typed, Err(ProviderError::RateLimited { .. })),
            "a retryable refusal still classifies as RateLimited, got {typed:?}"
        );
        assert_eq!(
            typed_asserter.requests().len(),
            1,
            "the extension method is outside the idempotent allowlist: one attempt"
        );

        let raw_asserter = Asserter::new();
        raw_asserter.push_failure(refusal());
        let raw_provider = mock_provider(&raw_asserter);
        let raw = raw_provider
            .make_request("txpool_contentFrom", serde_json::json!([Address::ZERO]))
            .await;
        assert!(
            matches!(raw, Err(ProviderError::RateLimited { .. })),
            "the raw call classifies identically, got {raw:?}"
        );
        assert_eq!(raw_asserter.requests().len(), 1);
    }
}
