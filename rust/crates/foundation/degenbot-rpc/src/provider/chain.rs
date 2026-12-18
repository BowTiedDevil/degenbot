//! Binding a provider handle to the chain it serves (ADR-006 D5): the
//! `eth_chainId` round trip a binding spends once, cached on the handle, so no
//! hot-path read re-verifies and a wrong-chain endpoint refuses before any pool
//! or token I/O runs.

use degenbot_core::errors::{ProviderError, ProviderResult};

use super::AlloyProvider;
use crate::error_class::IntoProviderError;

impl AlloyProvider {
    /// Verify this provider's endpoint against the chain its consumer resolved.
    ///
    /// Idempotent: an already-verified provider is not re-verified, so binding
    /// it a second time costs no round-trip. A refusal caches nothing, so a
    /// later bind re-reads the endpoint rather than trusting a failed check.
    ///
    /// # Errors
    ///
    /// [`ProviderError::ChainMismatch`] when the endpoint's `eth_chainId` is
    /// not `chain_id`, or the read's own error when the endpoint cannot be
    /// reached.
    pub async fn bind_to_chain(&self, chain_id: u64) -> ProviderResult<()> {
        if self.verified_chain_id().is_some() {
            return Ok(());
        }
        let actual = self.get_chain_id().await?;
        if actual != chain_id {
            return Err(ProviderError::ChainMismatch {
                expected: chain_id,
                actual,
                endpoint: degenbot_config::redact_uri(&self.rpc_url),
            });
        }
        let _ = self.verified_chain_id.set(actual);
        Ok(())
    }

    /// The chain this endpoint was verified to serve, or `None` when no
    /// binding has verified it (an unbound provider, an offline recording).
    #[must_use]
    pub fn verified_chain_id(&self) -> Option<u64> {
        self.verified_chain_id.get().copied()
    }

    /// Get chain ID.
    ///
    /// An endpoint bound to a chain answers from the value its binding
    /// verified; an unbound provider reads `eth_chainId` once and caches the
    /// endpoint fact, so repeated reads cost no round trip.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_chain_id(&self) -> ProviderResult<u64> {
        if let Some(verified) = self.verified_chain_id() {
            return Ok(verified);
        }
        if let Some(cached) = self.chain_id_cache.get() {
            return Ok(*cached);
        }
        let chain_id = rpc_call!(self, "Failed to get chain ID", self.inner.get_chain_id())?;
        let _ = self.chain_id_cache.set(chain_id);
        Ok(chain_id)
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::Arc;

    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::mock::{Asserter, MockTransport};

    use degenbot_core::errors::ProviderError;

    use super::AlloyProvider;

    #[tokio::test]
    async fn wrong_chain_refusal_redacts_endpoint_credentials() {
        let asserter = Asserter::new();
        asserter.push_success(&format!("0x{:x}", 8453u64));
        let client = ClientBuilder::default().transport(MockTransport::new(asserter), true);
        let inner = ProviderBuilder::new().connect_client(client).erased();
        let mut provider =
            AlloyProvider::from_provider(Arc::new(inner) as Arc<dyn Provider<Ethereum>>);
        provider.rpc_url = "https://user:secret@host.example/rpc?api_key=abc".to_string();

        let error = provider
            .bind_to_chain(1)
            .await
            .expect_err("an endpoint serving another chain refuses the binding");

        let ProviderError::ChainMismatch { endpoint, .. } = &error else {
            panic!("a wrong-chain endpoint is a chain refusal: {error:?}");
        };
        assert_eq!(endpoint, "https://host.example/rpc?api_key=REDACTED");
        let message = error.to_string();
        assert!(!message.contains("secret"), "{message}");
        assert!(!message.contains("abc"), "{message}");
    }
}
