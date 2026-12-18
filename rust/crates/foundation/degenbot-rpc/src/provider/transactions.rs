//! Transaction reads and the broadcast: `eth_getTransactionByHash`,
//! `eth_getTransactionReceipt`, and `eth_sendRawTransaction` with the
//! locally-computed hash its reconciliation runs on.

use std::str::FromStr;
use std::sync::Arc;

use alloy::consensus::TxEnvelope;
use alloy::primitives::{Address, B256, U64};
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
    /// Get a transaction by its sender and nonce
    /// (`eth_getTransactionBySenderAndNonce`).
    ///
    /// The request carries the typed `(Address, U64)` parameter pair Alloy's
    /// `Provider::get_transaction_by_sender_nonce` constructs — byte-identical
    /// to the raw `[sender, "0x{nonce:x}"]` call this replaces.
    ///
    /// The answer stays the raw JSON object (`Option<serde_json::Value>`)
    /// rather than Alloy's decoded `Transaction`: predecessor hydration is
    /// guarded by a strict shape decoder that refuses bodies Alloy's serde
    /// defaults would silently accept (derived hashes, zero-filled missing
    /// fields, doubled `0x` prefixes).
    ///
    /// Dispatch is a single attempt: this extension method sits outside
    /// [`Self::make_request`]'s idempotent allowlist, exactly like the raw
    /// call it replaces.
    ///
    /// # Errors
    ///
    /// Returns the [`ProviderError`](degenbot_core::errors::ProviderError) classified from the request's own failure.
    pub async fn get_transaction_by_sender_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> ProviderResult<Option<serde_json::Value>> {
        self.inner
            .client()
            .request(
                "eth_getTransactionBySenderAndNonce",
                (sender, U64::from(nonce)),
            )
            .await
            .map_err(|e| e.into_provider_error("Failed to get transaction by sender and nonce"))
    }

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
    /// The request goes to the raw client rather than through alloy's response
    /// cache: a receipt names the block it was included in, and alloy's
    /// request-keyed cache has no reorg invalidation, so a cached receipt can
    /// point at an orphaned block (or hide a re-inclusion). Confirmation
    /// callers recheck the typed receipt's block hash against the canonical
    /// chain; state snapshot reads keep the cache layer.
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
                .client()
                .request("eth_getTransactionReceipt", (hash,))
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
                    // Reconcile through the raw client as well: a cached
                    // receipt could belong to an orphaned block and suppress a
                    // rebroadcast that is actually needed.
                    let receipt: Option<TransactionReceipt> = inner
                        .client()
                        .request("eth_getTransactionReceipt", (tx_hash,))
                        .await
                        .map_err(|e| {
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

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod sender_nonce_read_tests {
    use super::*;
    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::ErrorPayload;
    use alloy::transports::mock::{Asserter, MockTransport};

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

    /// The typed wrapper emits exactly the raw call's wire params and returns
    /// the raw response body without Alloy `Transaction` defaults rewriting
    /// malformed fields.
    #[tokio::test]
    async fn sender_nonce_wrapper_matches_the_raw_call_wire_and_body() {
        let asserter = Asserter::new();
        let body = serde_json::json!({
            "hash": "0xdead",
            "nonce": "0x0x1",
            "input": "0x0x",
        });
        asserter.push_success(&body);
        asserter.push_success(&body);
        let provider = mock_provider(&asserter);
        let sender = Address::from([0x11; 20]);

        let typed = provider
            .get_transaction_by_sender_nonce(sender, 0x1f)
            .await
            .unwrap();
        let raw = provider
            .make_request(
                "eth_getTransactionBySenderAndNonce",
                serde_json::json!([sender, "0x1f"]),
            )
            .await
            .unwrap();

        let requests = asserter.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method(), "eth_getTransactionBySenderAndNonce");
        assert_eq!(
            params(&asserter, 0),
            serde_json::json!(["0x1111111111111111111111111111111111111111", "0x1f"])
        );
        assert_eq!(params(&asserter, 0), params(&asserter, 1));
        assert_eq!(typed, Some(raw));
        assert_eq!(typed.unwrap()["nonce"], serde_json::json!("0x0x1"));
    }

    /// A null answer is `None`, matching the raw `null` result.
    #[tokio::test]
    async fn sender_nonce_null_answer_is_none() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::Value::Null);
        let provider = mock_provider(&asserter);

        let typed = provider
            .get_transaction_by_sender_nonce(Address::ZERO, 0)
            .await
            .unwrap();

        assert_eq!(typed, None);
        assert_eq!(
            params(&asserter, 0),
            serde_json::json!(["0x0000000000000000000000000000000000000000", "0x0"])
        );
    }

    /// The extension method stays single-attempt on a retryable refusal,
    /// exactly like the raw `make_request` call it replaces.
    #[tokio::test]
    async fn sender_nonce_keeps_a_single_attempt_like_the_raw_call() {
        let refusal = || ErrorPayload {
            code: -32_005,
            message: "rate limit exceeded".into(),
            data: None,
        };

        let typed_asserter = Asserter::new();
        typed_asserter.push_failure(refusal());
        let typed_provider = mock_provider(&typed_asserter);
        let typed = typed_provider
            .get_transaction_by_sender_nonce(Address::ZERO, 7)
            .await;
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
            .make_request(
                "eth_getTransactionBySenderAndNonce",
                serde_json::json!([Address::ZERO, "0x7"]),
            )
            .await;
        assert!(
            matches!(raw, Err(ProviderError::RateLimited { .. })),
            "the raw call classifies identically, got {raw:?}"
        );
        assert_eq!(raw_asserter.requests().len(), 1);
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod receipt_cache_tests {
    use super::*;
    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::mock::{Asserter, MockTransport};

    fn receipt_json(tx_hash: B256, block_number: u64, block_hash: B256) -> serde_json::Value {
        serde_json::json!({
            "type": "0x2",
            "status": "0x1",
            "cumulativeGasUsed": "0x5208",
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "logs": [],
            "transactionHash": tx_hash.to_string(),
            "transactionIndex": "0x0",
            "blockHash": block_hash.to_string(),
            "blockNumber": format!("0x{block_number:x}"),
            "gasUsed": "0x5208",
            "effectiveGasPrice": "0x1",
            "from": Address::repeat_byte(0x11).to_string(),
            "to": Address::repeat_byte(0x22).to_string(),
            "contractAddress": null,
        })
    }

    fn cached_provider(asserter: &Asserter) -> AlloyProvider {
        let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
        let inner = ProviderBuilder::default()
            .with_default_caching()
            .connect_client(client)
            .erased();
        AlloyProvider::from_provider(Arc::new(inner) as Arc<dyn Provider<Ethereum>>)
    }

    /// A receipt is inclusion evidence: after a reorg moves the transaction
    /// (or orphans a block), a repeated read must ask the node rather than
    /// replay the stale cached receipt.
    #[tokio::test]
    async fn transaction_receipt_reads_are_never_served_from_a_stale_cache() {
        let tx_hash = B256::repeat_byte(0x11);
        let old_block_hash = B256::repeat_byte(0xaa);
        let new_block_hash = B256::repeat_byte(0xbb);
        let asserter = Asserter::new();
        asserter.push_success(&receipt_json(tx_hash, 100, old_block_hash));
        asserter.push_success(&receipt_json(tx_hash, 100, new_block_hash));
        let provider = cached_provider(&asserter);

        let first = provider
            .get_transaction_receipt(&tx_hash.to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.block_hash, Some(old_block_hash));

        let second = provider
            .get_transaction_receipt(&tx_hash.to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            second.block_hash,
            Some(new_block_hash),
            "a repeated receipt read must not replay an orphaned cached receipt"
        );
        assert_eq!(
            asserter.requests().len(),
            2,
            "both receipt reads reached the node; the second was not served from cache"
        );
    }
}
