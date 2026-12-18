//! Transaction reads and the broadcast: `eth_getTransactionByHash`,
//! `eth_getTransactionReceipt`, and `eth_sendRawTransaction` with the
//! locally-computed hash its reconciliation runs on.

use std::str::FromStr;
use std::sync::Arc;

use alloy::consensus::TxEnvelope;
use alloy::primitives::B256;
use alloy::rpc::types::eth::{Transaction, TransactionReceipt};

use degenbot_core::errors::{ProviderError, ProviderResult};

use super::AlloyProvider;
use crate::error_class::IntoProviderError;
use crate::retry_policy::send_raw_transaction_with_reconciliation;

/// Compute the transaction hash locally from a raw signed (RLP-encoded)
/// transaction payload. Broadcasting via `eth_sendRawTransaction`
/// can lose the response to a timeout / connection drop AFTER the body
/// reached the node — so reconciliation via `get_transaction_receipt` needs
/// the hash, and it must be computable without the broadcast response.
///
/// Returns the keccak256 of the RLP-encoded envelope (the on-chain tx hash).
///
/// # Errors
///
/// Returns `ProviderError::DecodingError` if `encoded_tx` is not a valid
/// RLP-encoded signed transaction envelope.
pub(super) fn compute_tx_hash_from_signed_payload(encoded_tx: &[u8]) -> ProviderResult<B256> {
    use alloy::rlp::Decodable as _;
    let envelope =
        TxEnvelope::decode(&mut &encoded_tx[..]).map_err(|e| ProviderError::DecodingError {
            message: format!(
                "Failed to decode signed transaction envelope for tx-hash computation: {e}"
            ),
        })?;
    Ok(*envelope.hash())
}

impl AlloyProvider {
    /// Get a transaction by hash.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_transaction(&self, tx_hash: &str) -> ProviderResult<Option<Transaction>> {
        let hash = B256::from_str(tx_hash).map_err(|e| ProviderError::InvalidParams {
            message: format!("Invalid transaction hash: {e}"),
        })?;

        // Return alloy's typed `Transaction` (consistent with
        // `EthBlock`'s `Transaction<TxEnvelope>`). The PyO3 wrapper serializes
        // to JSON at the FFI boundary when a Python caller needs it.
        self.retry_with_backoff(|| async {
            self.inner
                .get_transaction_by_hash(hash)
                .await
                .map_err(|e| e.into_provider_error("Failed to get transaction"))
        })
        .await
    }

    /// Get a transaction receipt by hash.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_transaction_receipt(
        &self,
        tx_hash: &str,
    ) -> ProviderResult<Option<TransactionReceipt>> {
        let hash = B256::from_str(tx_hash).map_err(|e| ProviderError::InvalidParams {
            message: format!("Invalid transaction hash: {e}"),
        })?;

        self.retry_with_backoff(|| async {
            self.inner
                .get_transaction_receipt(hash)
                .await
                .map_err(|e| e.into_provider_error("Failed to get transaction receipt"))
        })
        .await
    }

    /// Execute `eth_sendRawTransaction` — broadcast a raw signed transaction.
    ///
    /// This is the broadcast that `degenbot-submission`'s `TxSigner` produces
    /// the bytes for; this fn returns the resulting `TxHash` (the transport
    /// primitive — receipt monitoring is owned upstream).
    ///
    /// # Broadcast-aware reconciliation
    ///
    /// Broadcast is NOT idempotent: a timeout / connection drop after the body
    /// was sent may have delivered the tx to the mempool, so blindly retrying
    /// via `retry_with_backoff` risks double-inclusion on rebroadcast. This fn
    /// uses [`send_raw_transaction_with_reconciliation`] instead: on ambiguous
    /// outcomes (`Timeout` / `ConnectionFailed`) it reconciles via
    /// [`get_transaction_receipt`](Self::get_transaction_receipt) before
    /// rebroadcasting; on `RateLimited` it rebroadcasts (the request never
    /// reached the node); on `RpcError` ("already known" / "nonce too low" /
    /// "replacement underpriced") it surfaces immediately — the tx was seen and
    /// rejected, retrying won't help. The tx hash is computed locally from the
    /// signed payload so reconciliation works even when the broadcast response
    /// was lost.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails or the tx is
    /// rejected.
    pub async fn eth_send_raw_transaction(&self, encoded_tx: &[u8]) -> ProviderResult<B256> {
        // Compute the hash locally so reconciliation can proceed even when the
        // broadcast response was lost to a timeout / connection drop.
        let tx_hash = compute_tx_hash_from_signed_payload(encoded_tx)?;
        let max_attempts = self.max_attempts;
        let inner = Arc::clone(&self.inner);
        let inner_for_reconcile = Arc::clone(&self.inner);

        send_raw_transaction_with_reconciliation(
            tx_hash,
            move || {
                let inner = Arc::clone(&inner);
                async move {
                    let pending = inner
                        .send_raw_transaction(encoded_tx)
                        .await
                        .map_err(|e| e.into_provider_error("eth_sendRawTransaction failed"))?;
                    Ok(*pending.tx_hash())
                }
            },
            move || {
                let inner = Arc::clone(&inner_for_reconcile);
                async move {
                    let receipt = inner.get_transaction_receipt(tx_hash).await.map_err(|e| {
                        e.into_provider_error("reconcile get_transaction_receipt failed")
                    })?;
                    Ok(receipt.is_some())
                }
            },
            max_attempts,
            self.retry_budget,
        )
        .await
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test assertions and fixtures fail loudly"
)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    #[tokio::test]
    async fn eth_send_raw_transaction_broadcasts_the_signed_tx_hex() {
        use alloy::network::Ethereum;
        use alloy::providers::{Provider, ProviderBuilder};
        use alloy::rpc::client::ClientBuilder;
        use alloy::transports::mock::{Asserter, MockTransport};

        let asserter = Asserter::new();
        asserter.push_success(&J3RIFU_EXPECTED_TX_HASH);
        let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
        let inner = ProviderBuilder::new().connect_client(client).erased();
        let provider = AlloyProvider::from_provider(Arc::new(inner) as Arc<dyn Provider<Ethereum>>);

        let signed_bytes = alloy::hex::decode(J3RIFU_SIGNED_TX_HEX).unwrap();
        let hash = provider
            .eth_send_raw_transaction(&signed_bytes)
            .await
            .expect("the mock node accepts the broadcast");
        assert_eq!(hash, B256::from_str(J3RIFU_EXPECTED_TX_HASH).unwrap());

        let requests = asserter.requests();
        let request = requests
            .iter()
            .find(|request| request.method() == "eth_sendRawTransaction")
            .expect("the broadcast reached the node");
        let params: serde_json::Value =
            serde_json::from_str(request.params().expect("params present").get())
                .expect("params are JSON");
        assert_eq!(params, serde_json::json!([J3RIFU_SIGNED_TX_HEX]));
    }

    // ── local tx-hash computation + broadcast-aware reconciliation ─

    /// A real signed type-2 transaction broadcast by anvil key 0 (cast send
    /// of 1 wei to the zero address), and its on-chain hash as returned by the
    /// node. Used to prove `compute_tx_hash_from_signed_payload` derives the
    /// SAME hash the node assigned — the foundation of broadcast
    /// reconciliation (if the locally-computed hash didn't match the node's,
    /// receipt reconciliation would look up the wrong hash).
    ///
    /// Captured via `anvil` + `cast rpc debug_getRawTransaction` (chainId 31337).
    const J3RIFU_SIGNED_TX_HEX: &str =
        "0x02f868827a698001843b9aca008252089400000000000000000000000000000000000000000180c080a06dabac39e44552d8164c7e95c996ea7d8dee13ecdf3c34bf74a32a70616f8bc2a07d2cacb344c39f8a9b5f1739803f6373ccf0aa25808998032e735351c6200b28";
    const J3RIFU_EXPECTED_TX_HASH: &str =
        "0xdf7c749bc5e7a46561d43676ba826807352aa32ee7573f815337970e97c3ffc5";

    #[test]
    fn compute_tx_hash_from_signed_payload_matches_node_assigned_hash() {
        let signed_bytes = alloy::hex::decode(J3RIFU_SIGNED_TX_HEX).unwrap();
        let computed = compute_tx_hash_from_signed_payload(&signed_bytes).unwrap();
        let expected = B256::from_str(J3RIFU_EXPECTED_TX_HASH).unwrap();
        assert_eq!(
            computed, expected,
            "locally-computed tx hash must match the node-assigned hash so receipt reconciliation looks up the right tx"
        );
    }

    #[test]
    fn compute_tx_hash_from_signed_payload_rejects_invalid_rlp() {
        // Not a valid RLP-encoded envelope → DecodingError, not a panic.
        let garbage: &[u8] = &[0x00, 0xff, 0x42];
        let result = compute_tx_hash_from_signed_payload(garbage);
        assert!(
            matches!(result, Err(ProviderError::DecodingError { .. })),
            "invalid envelope must surface DecodingError, got {result:?}"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_reconciliation_success_on_first_try_no_rebroadcast() {
        // Broadcast succeeds on the first attempt → returns the hash, no
        // reconcile probe, no rebroadcast.
        let tx_hash = B256::from_str(J3RIFU_EXPECTED_TX_HASH).unwrap();
        let broadcast_count = Arc::new(AtomicU32::new(0));
        let reconcile_count = Arc::new(AtomicU32::new(0));
        let bc = broadcast_count.clone();
        let rc = reconcile_count.clone();

        let result = send_raw_transaction_with_reconciliation(
            tx_hash,
            move || {
                let bc = bc.clone();
                async move {
                    bc.fetch_add(1, Ordering::SeqCst);
                    Ok(tx_hash)
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    // Should NOT be called on success.
                    Ok(false)
                }
            },
            5,
            None,
        )
        .await;

        assert_eq!(result.unwrap(), tx_hash);
        assert_eq!(
            broadcast_count.load(Ordering::SeqCst),
            1,
            "success on first try must broadcast exactly once"
        );
        assert_eq!(
            reconcile_count.load(Ordering::SeqCst),
            0,
            "reconcile must NOT be called on a successful broadcast"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_reconciliation_rate_limited_retries_then_succeeds() {
        // RateLimited on attempt 1 → rebroadcast (the request never reached
        // the node) → success on attempt 2.
        let tx_hash = B256::from_str(J3RIFU_EXPECTED_TX_HASH).unwrap();
        let broadcast_count = Arc::new(AtomicU32::new(0));
        let reconcile_count = Arc::new(AtomicU32::new(0));
        let bc = broadcast_count.clone();
        let rc = reconcile_count.clone();

        let result = send_raw_transaction_with_reconciliation(
            tx_hash,
            move || {
                let bc = bc.clone();
                async move {
                    let n = bc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Err(ProviderError::RateLimited {
                            message: "rate limited".to_string(),
                        })
                    } else {
                        Ok(tx_hash)
                    }
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    Ok(false)
                }
            },
            5,
            None,
        )
        .await;

        assert_eq!(result.unwrap(), tx_hash);
        assert_eq!(
            broadcast_count.load(Ordering::SeqCst),
            2,
            "rate-limited then success = exactly 2 broadcasts"
        );
        assert_eq!(
            reconcile_count.load(Ordering::SeqCst),
            0,
            "reconcile must NOT be called for RateLimited (request never reached the node)"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_reconciliation_timeout_receipt_present_returns_without_rebroadcast(
    ) {
        // Timeout on the broadcast (ambiguous: body may have reached the node)
        // → reconcile; receipt present → return tx_hash WITHOUT rebroadcast.
        let tx_hash = B256::from_str(J3RIFU_EXPECTED_TX_HASH).unwrap();
        let broadcast_count = Arc::new(AtomicU32::new(0));
        let reconcile_count = Arc::new(AtomicU32::new(0));
        let bc = broadcast_count.clone();
        let rc = reconcile_count.clone();

        let result = send_raw_transaction_with_reconciliation(
            tx_hash,
            move || {
                let bc = bc.clone();
                async move {
                    bc.fetch_add(1, Ordering::SeqCst);
                    Err(ProviderError::Timeout {
                        message: "broadcast timed out".to_string(),
                    })
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    // Receipt IS present → the tx was already broadcast.
                    Ok(true)
                }
            },
            5,
            None,
        )
        .await;

        // Returns the locally-computed hash (NOT a rebroadcast).
        assert_eq!(result.unwrap(), tx_hash);
        assert_eq!(
            broadcast_count.load(Ordering::SeqCst),
            1,
            "must NOT rebroadcast when the receipt is present"
        );
        assert_eq!(
            reconcile_count.load(Ordering::SeqCst),
            1,
            "reconcile must be called exactly once on a Timeout"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_reconciliation_timeout_receipt_absent_rebroadcasts() {
        // Timeout → reconcile; receipt absent → rebroadcast → success.
        let tx_hash = B256::from_str(J3RIFU_EXPECTED_TX_HASH).unwrap();
        let broadcast_count = Arc::new(AtomicU32::new(0));
        let reconcile_count = Arc::new(AtomicU32::new(0));
        let bc = broadcast_count.clone();
        let rc = reconcile_count.clone();

        let result = send_raw_transaction_with_reconciliation(
            tx_hash,
            move || {
                let bc = bc.clone();
                async move {
                    let n = bc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Err(ProviderError::Timeout {
                            message: "broadcast timed out".to_string(),
                        })
                    } else {
                        Ok(tx_hash)
                    }
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    Ok(false)
                }
            },
            5,
            None,
        )
        .await;

        assert_eq!(result.unwrap(), tx_hash);
        assert_eq!(
            broadcast_count.load(Ordering::SeqCst),
            2,
            "timeout then receipt-absent then success = exactly 2 broadcasts"
        );
        assert_eq!(
            reconcile_count.load(Ordering::SeqCst),
            1,
            "reconcile called once after the first timeout"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_reconciliation_rpc_error_surfaces_immediately_no_retry() {
        // RpcError "already known" (-32000) → the tx was seen and rejected;
        // surfacing immediately, no retry, no reconcile.
        let tx_hash = B256::from_str(J3RIFU_EXPECTED_TX_HASH).unwrap();
        let broadcast_count = Arc::new(AtomicU32::new(0));
        let reconcile_count = Arc::new(AtomicU32::new(0));
        let bc = broadcast_count.clone();
        let rc = reconcile_count.clone();

        let result = send_raw_transaction_with_reconciliation(
            tx_hash,
            move || {
                let bc = bc.clone();
                async move {
                    bc.fetch_add(1, Ordering::SeqCst);
                    Err(ProviderError::RpcError {
                        code: -32000,
                        message: "already known".to_string(),
                    })
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    Ok(false)
                }
            },
            5,
            None,
        )
        .await;

        assert!(
            matches!(result, Err(ProviderError::RpcError { code: -32000, .. })),
            "RpcError \"already known\" must surface immediately, got {result:?}"
        );
        assert_eq!(
            broadcast_count.load(Ordering::SeqCst),
            1,
            "RpcError must NOT retry the identical payload"
        );
        assert_eq!(
            reconcile_count.load(Ordering::SeqCst),
            0,
            "reconcile must NOT be called for a definitive RpcError rejection"
        );
    }
}
