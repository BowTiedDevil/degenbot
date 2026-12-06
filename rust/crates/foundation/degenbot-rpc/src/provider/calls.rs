//! The EVM call family: `eth_call`, `eth_estimateGas`, the gas-price and
//! fee-history oracles, `eth_createAccessList`, and `eth_simulateV1`.

use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{Address, Bytes};
use alloy::rpc::types::eth::simulate::{SimulatePayload, SimulatedBlock};
use alloy::rpc::types::eth::{AccessListResult, FeeHistory};
use alloy::rpc::types::TransactionRequest;

use degenbot_core::errors::ProviderResult;

use super::{AlloyProvider, EthBlock};
use crate::error_class::IntoProviderError;

impl AlloyProvider {
    /// Execute an `eth_call`.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn eth_call(
        &self,
        to: &Address,
        data: Bytes,
        block_number: Option<u64>,
    ) -> ProviderResult<Bytes> {
        self.retry_with_backoff(|| async {
            let tx = TransactionRequest::default()
                .to(*to)
                .input(data.clone().into());

            // Call at specific block if provided, otherwise use latest
            let result = if let Some(block) = block_number {
                self.inner.call(tx).block(block.into()).await
            } else {
                self.inner.call(tx).await
            }
            .map_err(|e| e.into_provider_error("eth_call failed"))?;

            Ok(result)
        })
        .await
    }

    /// Get the current gas price.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_gas_price(&self) -> ProviderResult<u128> {
        rpc_call!(self, "Failed to get gas price", self.inner.get_gas_price())
    }

    /// Estimate gas for a transaction.
    ///
    /// # Arguments
    /// * `to` - Target address
    /// * `data` - Transaction data
    /// * `from` - Optional sender address
    /// * `value` - Optional value in wei
    /// * `block_number` - Optional block number to estimate at
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn estimate_gas(
        &self,
        to: &Address,
        data: Bytes,
        from: Option<&Address>,
        value: Option<u128>,
        block_number: Option<u64>,
    ) -> ProviderResult<u64> {
        self.retry_with_backoff(|| async {
            let mut tx = TransactionRequest::default()
                .to(*to)
                .input(data.clone().into());

            if let Some(addr) = from {
                tx = tx.from(*addr);
            }

            if let Some(val) = value {
                tx = tx.value(alloy::primitives::U256::from(val));
            }

            // Estimate at specific block if provided, otherwise use pending
            let result = if let Some(block) = block_number {
                self.inner.estimate_gas(tx).block(block.into()).await
            } else {
                self.inner.estimate_gas(tx).await
            }
            .map_err(|e| e.into_provider_error("Failed to estimate gas"))?;

            Ok(result)
        })
        .await
    }

    /// Execute `eth_simulateV1` — simulate a batch of calls on top of the
    /// requested state (Alloy spec: `SimulatePayload` / `BlockStateCallV1` /
    /// `StateOverride` / `AccountOverride`).
    ///
    /// This is the transport primitive; the simulate orchestration (7-call
    /// profit pattern, state override construction, revert decoding) belongs
    /// to the Simulation leaf — this fn only performs the typed RPC round-trip.
    ///
    /// `block_id` selects the base state (`BlockId::Number(Tag::Pending)` for
    /// the simulate-v1 `block_identifier="pending"` parity, `BlockId::Number(Tag::Latest)`
    /// to default to the head block, or `BlockId::Hash(..)` for a specific hash).
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn eth_simulate_v1(
        &self,
        payload: &SimulatePayload,
        block_id: BlockId,
    ) -> ProviderResult<Vec<SimulatedBlock<EthBlock>>> {
        self.retry_with_backoff(|| async {
            let result = self
                .inner
                .simulate(payload)
                .block_id(block_id)
                .await
                .map_err(|e| e.into_provider_error("eth_simulateV1 failed"))?;
            Ok(result)
        })
        .await
    }

    /// Execute `eth_feeHistory` — historical gas info for EIP-1559 fee
    /// estimation.
    ///
    /// Returns `baseFeePerGas`, `gasUsedRatio`, `reward` (per-percentile
    /// priority-fee samples), `oldestBlock`, and EIP-4844 blob fields.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn eth_fee_history(
        &self,
        block_count: u64,
        last_block: BlockNumberOrTag,
        reward_percentiles: &[f64],
    ) -> ProviderResult<FeeHistory> {
        rpc_call!(
            self,
            "eth_feeHistory failed",
            self.inner
                .get_fee_history(block_count, last_block, reward_percentiles)
        )
    }

    /// Execute `eth_createAccessList` — compute the EIP-2930 access list for a
    /// transaction.
    ///
    /// Returns `{accessList, gasUsed}` (plus an optional `error` field if the
    /// transaction would revert).
    ///
    /// `block_id` selects the base state; `BlockId::Number(Tag::Latest)` is the
    /// default-of-defaults (the previous `None` semantics).
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn eth_create_access_list(
        &self,
        request: &TransactionRequest,
        block_id: BlockId,
    ) -> ProviderResult<AccessListResult> {
        self.retry_with_backoff(|| async {
            let result = self
                .inner
                .create_access_list(request)
                .block_id(block_id)
                .await
                .map_err(|e| e.into_provider_error("eth_createAccessList failed"))?;
            Ok(result)
        })
        .await
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    // ── parity gate (`docs/architecture/parity-gate.md`): typed RPC struct JSON round-trips match web3.py ───
    //
    // The parity oracle is the web3.py JSON shape (the execution-apis spec).
    // These tests assert that the typed Rust request/response structs
    // deserialize + re-serialize to byte-identical JSON, proving the typed
    // fns' JSON↔struct transforms match web3.py exactly (no field renaming,
    // no quantity-encoding drift). Canonical fixtures from the execution-apis
    // spec + alloy's own conformance tests.

    #[test]
    fn fee_history_response_round_trips_byte_identical_to_web3() {
        // Canonical eth_feeHistory response. web3.py decodes this into its
        // FeeHistory dict; the Rust struct must re-serialize byte-identically.
        let sample = r#"{"baseFeePerGas":["0x342770c0","0x2da282a8"],"gasUsedRatio":[0.0],"baseFeePerBlobGas":["0x0","0x0"],"blobGasUsedRatio":[0.0],"oldestBlock":"0x1"}"#;
        let fh: FeeHistory = serde_json::from_str(sample).expect("decode web3 feeHistory");
        // Field-level parity (the values web3.py would surface)
        assert_eq!(fh.oldest_block, 1);
        assert_eq!(fh.base_fee_per_gas, vec![875_000_000, 765_625_000]);
        assert_eq!(fh.gas_used_ratio, vec![0.0]);
        assert_eq!(fh.reward, None);
        // Byte-identical re-serialization
        assert_eq!(serde_json::to_string(&fh).unwrap(), sample);
    }

    #[test]
    fn fee_history_with_reward_percentiles_decodes() {
        // Response including the `reward` field (priority-fee samples per
        // percentile) — the shape the bot's _compute_priority_fee consumes.
        let json = r#"{"baseFeePerBlobGas":["0xc0","0xb2"],"baseFeePerGas":["0x4cb8cf181","0x53075988e"],"blobGasUsedRatio":[0.16666666666666666,0.3333333333333333],"gasUsedRatio":[0.8288135,0.3407616666666667],"oldestBlock":"0x59f94f","reward":[["0x59682f00"],["0x59682f00"]]}"#;
        let fh: FeeHistory = serde_json::from_str(json).expect("decode feeHistory w/ reward");
        assert_eq!(fh.oldest_block, 0x59_f94f);
        assert_eq!(fh.base_fee_per_gas.len(), 2);
        let reward = fh.reward.expect("reward field present");
        assert_eq!(reward.len(), 2);
        assert_eq!(reward[0], vec![0x5968_2f00_u128]);
    }

    #[test]
    fn create_access_list_response_decodes_to_web3_shape() {
        // Canonical eth_createAccessList response: {accessList, gasUsed}.
        let json = r#"{"accessList":[{"address":"0x0000000000000000000000000000000000000101","storageKeys":["0x0000000000000000000000000000000000000000000000000000000000000000"]}],"gasUsed":"0x5208"}"#;
        let result: AccessListResult = serde_json::from_str(json).expect("decode access list");
        assert!(result.error.is_none());
        assert_eq!(result.gas_used, alloy::primitives::U256::from(0x5208));
        assert_eq!(result.access_list.0.len(), 1);
        let item = &result.access_list.0[0];
        assert_eq!(
            format!("{:?}", item.address),
            "0x0000000000000000000000000000000000000101"
        );
        assert_eq!(item.storage_keys.len(), 1);
        assert_eq!(item.storage_keys[0], alloy::primitives::B256::ZERO);
        // Re-serialize → camelCase shape matches web3.py
        let reser = serde_json::to_string(&result).unwrap();
        assert!(reser.contains("\"accessList\""));
        assert!(reser.contains("\"gasUsed\""));
    }

    #[test]
    fn create_access_list_error_response_decodes() {
        // web3.py surfaces the `error` field when the tx would revert.
        let json = r#"{"accessList":[],"gasUsed":"0x0","error":"transaction execution failed"}"#;
        let result: AccessListResult =
            serde_json::from_str(json).expect("decode errored access list");
        assert_eq!(
            result.error.as_deref(),
            Some("transaction execution failed")
        );
        assert_eq!(result.gas_used, alloy::primitives::U256::ZERO);
    }

    #[test]
    fn simulate_v1_request_round_trips_byte_identical_to_web3() {
        // Canonical eth_simulateV1 request payload (execution-apis spec):
        // blockStateCalls with state overrides + calls. web3.py builds this
        // dict; the Rust SimulatePayload must re-serialize byte-identically.
        let request_json = serde_json::json!({
            "blockStateCalls": [
                {
                    "blockOverrides": {},
                    "stateOverrides": {
                        "0xc000000000000000000000000000000000000000": {
                            "nonce": "0x5"
                        }
                    },
                    "calls": []
                },
                {
                    "blockOverrides": {},
                    "stateOverrides": {
                        "0xc000000000000000000000000000000000000000": {
                            "code": "0x600035600055"
                        }
                    },
                    "calls": [
                        {
                            "from": "0xc000000000000000000000000000000000000000",
                            "to": "0xc000000000000000000000000000000000000000",
                            "nonce": "0x0"
                        }
                    ]
                }
            ],
            "traceTransfers": false,
            "validation": true,
            "returnFullTransactions": false
        });
        let payload: SimulatePayload =
            serde_json::from_value(request_json.clone()).expect("decode simulate payload");
        assert!(payload.validation);
        assert_eq!(payload.block_state_calls.len(), 2);
        let reser = serde_json::to_value(&payload).unwrap();
        // Byte-identical round-trip (camelCase, quantity hex preserved)
        assert_eq!(reser, request_json);
    }

    #[test]
    fn simulate_v1_call_result_decodes_gas_used_return_data() {
        // The per-call result shape: {returnData, logs, gasUsed, status}.
        // This is what the simulate orchestration reads to decode swap results.
        let json = r#"{"returnData":"0x12345678","logs":[],"gasUsed":"0x5208","status":"0x1"}"#;
        let result: alloy::rpc::types::eth::simulate::SimCallResult =
            serde_json::from_str(json).expect("decode sim call result");
        assert_eq!(
            result.return_data,
            alloy::primitives::Bytes::from_static(&[0x12, 0x34, 0x56, 0x78])
        );
        assert_eq!(result.gas_used, 0x5208);
        assert!(result.status);
        assert!(result.error.is_none());
    }

    #[test]
    fn simulate_v1_revert_error_decodes_with_data() {
        // web3.py / execution-apis revert shape: error.code + message + data.
        let error_json = serde_json::json!({
            "code": -32000,
            "message": "Execution reverted",
            "data": "0xcabedea8"
        });
        let err: alloy::rpc::types::eth::simulate::SimulateError =
            serde_json::from_value(error_json).expect("decode simulate error");
        assert_eq!(err.message, "Execution reverted");
        assert_eq!(
            err.data,
            Some(alloy::primitives::Bytes::from_static(&[
                0xca, 0xbe, 0xde, 0xa8
            ]))
        );
    }
}
