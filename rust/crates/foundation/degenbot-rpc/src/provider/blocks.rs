//! Block reads: one block's full body, one block's identity hash, and one
//! block's lineage (height, hash, parent hash) out of ONE header round trip.

use alloy::consensus::{Header as ConsensusHeader, TxEnvelope};
use alloy::eips::BlockNumberOrTag;
use alloy::primitives::B256;
use alloy::rpc::types::eth::{Block, Header as RpcHeader, Transaction};

use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::ProviderResult;

use super::AlloyProvider;
use crate::error_class::IntoProviderError;

/// Type alias for the full Ethereum block type returned by `get_block`.
///
/// Centralises the generic parameters so callers don't repeat
/// `Block<Transaction<TxEnvelope>, RpcHeader<ConsensusHeader>>`.
pub type EthBlock = Block<Transaction<TxEnvelope>, RpcHeader<ConsensusHeader>>;

impl AlloyProvider {
    /// Get current block number.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_block_number(&self) -> ProviderResult<u64> {
        rpc_call!(
            self,
            "Failed to get block number",
            self.inner.get_block_number()
        )
    }

    /// Get a block by number.
    ///
    /// Returns the full block data including header and transactions.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_block(&self, block_number: u64) -> ProviderResult<Option<EthBlock>> {
        self.retry_with_backoff(|| async {
            let block_num_tag = BlockNumberOrTag::Number(block_number);
            let result = self
                .inner
                .get_block_by_number(block_num_tag)
                .await
                .map_err(|e| e.into_provider_error("Failed to get block"))?;

            Ok(result)
        })
        .await
    }

    /// The hash of the canonical block at `block_number` — that block's
    /// IDENTITY, in ONE `eth_getBlockByNumber` round trip.
    ///
    /// `fullTransactions = false` plus a decode target carrying only `hash`, so
    /// a caller that needs the block's identity (the sim fan-out's read anchor,
    /// whose hash fences the per-anchor storage memo against a same-height
    /// reorg) pays one identity read rather than the block's body.
    /// `Ok(None)` means the node has no block at that number.
    ///
    /// Retry/timeout policy is the provider's own
    /// ([`Self::retry_with_backoff`]): a retryable failure re-issues the read.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::RpcError`](degenbot_core::errors::ProviderError::RpcError) if the RPC call fails.
    pub async fn get_block_hash_at(&self, block_number: u64) -> ProviderResult<Option<B256>> {
        /// The one field this read wants out of a block body.
        #[derive(Debug, serde::Deserialize)]
        struct HeaderHash {
            hash: Option<B256>,
        }

        self.retry_with_backoff(|| async {
            let header: Option<HeaderHash> = self
                .inner
                .client()
                .request(
                    "eth_getBlockByNumber",
                    (BlockNumberOrTag::Number(block_number), false),
                )
                .await
                .map_err(|e| e.into_provider_error("Failed to get block hash"))?;

            Ok(header.and_then(|header| header.hash))
        })
        .await
    }

    /// One canonical block's LINEAGE: the height, the block's own canonical
    /// hash, the parent hash its header names, and the header's optional EIP-7928
    /// `blockAccessListHash` — all out of ONE `eth_getBlockByNumber` round
    /// trip.
    ///
    /// `fullTransactions = false` plus a decode target carrying only `hash`,
    /// `parentHash`, and `blockAccessListHash`, so a caller that must state a
    /// block's exact identity AND the block it links to (the BAL delta snapshot's
    /// head lifecycle, whose carry is fenced by the parent hash) pays one header
    /// read rather than the body — and never a second read for the parent. A
    /// header that carries no `blockAccessListHash` yields an anchor whose BAL
    /// binding is absent (pre-EIP-7928 or an endpoint that omits the field).
    ///
    /// `Ok(None)` means the node has no block at that number, or served a header
    /// missing either hash, or a header stating another height: a caller that
    /// cannot state the whole lineage has no exact head, and guessing one is what
    /// this helper exists to prevent.
    ///
    /// The chain id is a fact about the ENDPOINT, not about the block: a bound
    /// provider answers from its verified binding (no extra round trip), an
    /// unbound one reads `eth_chainId` once first.
    ///
    /// Retry/timeout policy is the provider's own
    /// ([`Self::retry_with_backoff`]): a retryable failure re-issues the read.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::RpcError`](degenbot_core::errors::ProviderError::RpcError) if the RPC call fails.
    pub async fn get_block_lineage_at(
        &self,
        block_number: u64,
    ) -> ProviderResult<Option<ChainAnchor>> {
        /// The header fields this read wants out of a block body.
        #[derive(Debug, serde::Deserialize)]
        struct HeaderLineage {
            number: Option<serde_json::Value>,
            hash: Option<B256>,
            #[serde(rename = "parentHash")]
            parent_hash: Option<B256>,
            #[serde(rename = "blockAccessListHash")]
            block_access_list_hash: Option<B256>,
        }

        /// A header's own height in every quantity form a node or a recorded
        /// cassette states it: a `0x` hex quantity, a decimal string, or a JSON
        /// integer.
        fn stated_number(value: &serde_json::Value) -> Option<u64> {
            match value {
                serde_json::Value::String(text) => text.strip_prefix("0x").map_or_else(
                    || text.parse().ok(),
                    |hex| u64::from_str_radix(hex, 16).ok(),
                ),
                serde_json::Value::Number(number) => number.as_u64(),
                _ => None,
            }
        }

        let chain_id = self.get_chain_id().await?;
        self.retry_with_backoff(|| async {
            let header: Option<HeaderLineage> = self
                .inner
                .client()
                .request(
                    "eth_getBlockByNumber",
                    (BlockNumberOrTag::Number(block_number), false),
                )
                .await
                .map_err(|e| e.into_provider_error("Failed to get block lineage"))?;

            Ok(header.and_then(|header| {
                match (
                    header.number.as_ref().and_then(stated_number),
                    header.hash,
                    header.parent_hash,
                ) {
                    (Some(number), Some(hash), Some(parent_hash)) if number == block_number => {
                        // A zero hash or parent hash states no identity, exactly
                        // like a missing field: no anchor is invented from it.
                        let anchor =
                            ChainAnchor::new(chain_id, block_number, hash, parent_hash).ok()?;
                        Some(match header.block_access_list_hash {
                            Some(block_access_list_hash) => {
                                anchor.with_block_access_list_hash(block_access_list_hash)
                            }
                            None => anchor,
                        })
                    }
                    _ => None,
                }
            }))
        })
        .await
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use alloy::rpc::client::ClientBuilder;
    use std::sync::Arc;

    use alloy::providers::RootProvider;
    use alloy::rpc::json_rpc::{
        RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
    };
    use alloy::transports::{TransportError, TransportFut};
    use serde_json::value::to_raw_value;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// The header the stub serves: one canonical hash and the parent it links
    /// to.
    fn hash(tag: u8) -> B256 {
        B256::new([tag; 32])
    }

    /// What the stub serves instead of a header.
    #[derive(Debug, Clone, Copy)]
    enum Answer {
        /// One complete header.
        Header,
        /// No block at that number.
        Missing,
        /// A header carrying a hash but no parent hash.
        Parentless,
        /// A complete header stating another height than the one requested.
        OtherHeight,
        /// A complete header whose height is a decimal string (the canonical
        /// cassette form).
        DecimalNumber,
        /// A complete header carrying its EIP-7928 `blockAccessListHash`.
        WithBlockAccessListHash,
        /// A transport-level refusal.
        Down,
    }

    /// A transport answering the ONE lineage read, recording every packet it
    /// is dispatched.
    #[derive(Debug, Clone)]
    struct LineageStub {
        packets: Arc<Mutex<Vec<(String, String)>>>,
        answer: Answer,
    }

    impl LineageStub {
        fn serving(answer: Answer) -> Self {
            Self {
                packets: Arc::new(Mutex::new(Vec::new())),
                answer,
            }
        }

        fn packets(&self) -> Vec<(String, String)> {
            self.packets.lock().unwrap().clone()
        }

        /// Forget every recorded packet — the boundary between the provider
        /// setup reads (the chain-id binding) and the read under test.
        fn forget_packets(&self) {
            self.packets.lock().unwrap().clear();
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }
    }

    impl tower::Service<RequestPacket> for LineageStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let respond = |req: &SerializedRequest| -> Result<Response, TransportError> {
                    assert!(
                        matches!(req.method(), "eth_getBlockByNumber" | "eth_chainId"),
                        "the lineage setup issues no other request"
                    );
                    stub.packets.lock().unwrap().push((
                        req.method().to_string(),
                        req.params()
                            .map_or_else(String::new, |params| params.get().to_string()),
                    ));
                    if req.method() == "eth_chainId" {
                        return Ok(Response {
                            id: req.id().clone(),
                            payload: ResponsePayload::Success(
                                to_raw_value(&serde_json::json!("0x1")).unwrap(),
                            ),
                        });
                    }
                    let payload = match stub.answer {
                        Answer::Down => {
                            return Err(TransportError::local_usage_str(
                                "the lineage read is down",
                            ));
                        }
                        Answer::Missing => ResponsePayload::Success(
                            to_raw_value(&serde_json::Value::Null).unwrap(),
                        ),
                        Answer::Parentless => ResponsePayload::Success(
                            to_raw_value(&serde_json::json!({ "hash": hash(0xa1) })).unwrap(),
                        ),
                        Answer::OtherHeight => ResponsePayload::Success(
                            to_raw_value(&serde_json::json!({
                                "number": "0x63",
                                "hash": hash(0xa1),
                                "parentHash": hash(0xa0),
                            }))
                            .unwrap(),
                        ),
                        Answer::DecimalNumber => ResponsePayload::Success(
                            to_raw_value(&serde_json::json!({
                                "number": "100",
                                "hash": hash(0xa1),
                                "parentHash": hash(0xa0),
                            }))
                            .unwrap(),
                        ),
                        Answer::WithBlockAccessListHash => ResponsePayload::Success(
                            to_raw_value(&serde_json::json!({
                                "number": "0x64",
                                "hash": hash(0xa1),
                                "parentHash": hash(0xa0),
                                "blockAccessListHash": hash(0xb1),
                            }))
                            .unwrap(),
                        ),
                        Answer::Header => ResponsePayload::Success(
                            to_raw_value(&serde_json::json!({
                                "number": "0x64",
                                "hash": hash(0xa1),
                                "parentHash": hash(0xa0),
                            }))
                            .unwrap(),
                        ),
                    };
                    Ok(Response {
                        id: req.id().clone(),
                        payload,
                    })
                };
                match req {
                    RequestPacket::Single(r) => Ok(ResponsePacket::Single(respond(&r)?)),
                    RequestPacket::Batch(rs) => {
                        let mut answers = Vec::with_capacity(rs.len());
                        for r in &rs {
                            answers.push(respond(r)?);
                        }
                        Ok(ResponsePacket::Batch(answers))
                    }
                }
            })
        }
    }

    /// The lineage read is ONE packet and it answers the whole
    /// `(number, hash, parent_hash)` triple — the parent hash never costs a
    /// second read.
    #[tokio::test]
    async fn the_lineage_read_answers_height_hash_and_parent_hash_in_one_packet() {
        let stub = LineageStub::serving(Answer::Header);
        let provider = stub.provider();
        provider
            .bind_to_chain(1)
            .await
            .expect("the stub serves its chain id");
        stub.forget_packets();

        let lineage = provider
            .get_block_lineage_at(100)
            .await
            .expect("the stub answers")
            .expect("the fixture header is complete");

        assert_eq!(
            lineage,
            ChainAnchor::new(1, 100, hash(0xa1), hash(0xa0))
                .expect("the fixture lineage carries every identity field"),
            "the height the caller asked for, the canonical hash, and the header's parent, \
             on the endpoint's chain"
        );
        assert_eq!(
            lineage.block_access_list_hash(),
            None,
            "a header carrying no blockAccessListHash skips BAL binding"
        );
        let packets = stub.packets();
        assert_eq!(packets.len(), 1, "one header read, never one per hash");
        assert_eq!(packets[0].0, "eth_getBlockByNumber");
        assert!(
            !packets[0].1.contains("true"),
            "the body is never requested: fullTransactions is false"
        );
    }

    /// A number the node holds no block at has no lineage — the caller degrades
    /// rather than inventing one.
    #[tokio::test]
    async fn a_block_the_node_does_not_hold_has_no_lineage() {
        let stub = LineageStub::serving(Answer::Missing);
        assert_eq!(
            stub.provider()
                .get_block_lineage_at(100)
                .await
                .expect("a null header is not an error"),
            None
        );
    }

    /// A header without its parent hash states no lineage: a read that answered
    /// half the triple cannot fence a carry, so it answers `None`.
    #[tokio::test]
    async fn a_header_missing_its_parent_hash_states_no_lineage() {
        let stub = LineageStub::serving(Answer::Parentless);
        assert_eq!(
            stub.provider()
                .get_block_lineage_at(100)
                .await
                .expect("an incomplete header is not an error"),
            None
        );
    }

    /// A header stating another height is no lineage at this number: the
    /// height it claims is the fact that identifies it, so a served block that
    /// contradicts the request cannot stand in for it.
    #[tokio::test]
    async fn a_header_stating_another_height_has_no_lineage() {
        let stub = LineageStub::serving(Answer::OtherHeight);
        assert_eq!(
            stub.provider()
                .get_block_lineage_at(100)
                .await
                .expect("a contradictory header is not an error"),
            None
        );
    }

    /// The canonical cassette form states quantities as decimal strings, so the
    /// height check reads that form exactly as it reads a node's hex quantity.
    #[tokio::test]
    async fn a_header_stating_its_height_in_the_cassette_form_keeps_its_lineage() {
        let stub = LineageStub::serving(Answer::DecimalNumber);
        assert_eq!(
            stub.provider()
                .get_block_lineage_at(100)
                .await
                .expect("the decimal quantity decodes"),
            Some(
                ChainAnchor::new(1, 100, hash(0xa1), hash(0xa0))
                    .expect("the fixture lineage carries every identity field")
            )
        );
    }

    /// A header's EIP-7928 `blockAccessListHash` rides on the lineage anchor,
    /// still out of the same single header read.
    #[tokio::test]
    async fn a_header_block_access_list_hash_rides_on_the_lineage_anchor() {
        let stub = LineageStub::serving(Answer::WithBlockAccessListHash);
        let provider = stub.provider();
        provider
            .bind_to_chain(1)
            .await
            .expect("the stub serves its chain id");
        stub.forget_packets();

        let lineage = provider
            .get_block_lineage_at(100)
            .await
            .expect("the stub answers")
            .expect("the header is complete");

        assert_eq!(
            lineage,
            ChainAnchor::new(1, 100, hash(0xa1), hash(0xa0))
                .expect("the fixture lineage carries every identity field")
                .with_block_access_list_hash(hash(0xb1)),
            "the header's BAL hash is bound to the block identity"
        );
        assert_eq!(lineage.block_access_list_hash(), Some(hash(0xb1)));
        assert_eq!(stub.packets().len(), 1, "still one header read");
    }

    /// A failing transport is an error the caller sees, never a fabricated
    /// lineage.
    #[tokio::test]
    async fn a_failed_lineage_read_is_an_error() {
        let stub = LineageStub::serving(Answer::Down);
        assert!(
            stub.provider().get_block_lineage_at(100).await.is_err(),
            "a failed read reports a failure"
        );
    }
}
