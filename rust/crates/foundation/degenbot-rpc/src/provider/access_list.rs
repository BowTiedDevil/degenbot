//! EIP-7928 block access lists: the raw RLP and official JSON acquisitions,
//! the sticky representation the endpoint's capability selects, and the typed
//! answer the BAL consumers plan and seed from. The official JSON answer is
//! decoded into the EIP-7928 `Bal` here, at the provider boundary, so a
//! malformed list is refused before any downstream planner allocates from it.

use alloy::primitives::{Bytes, B256};
use alloy_eip7928::bal::Bal;
use std::sync::atomic::Ordering;

use degenbot_core::errors::{ProviderError, ProviderResult};

use super::method_absence::is_unsupported_method;
use super::AlloyProvider;
use crate::error_class::IntoProviderError;

/// The BAL a node served, in whichever representation its endpoint supports.
/// The two official EIP-7928 JSON-RPC methods answer ONE list in different
/// shapes: `debug_getRawBlockAccessList` returns its RLP-encoded bytes (the
/// consumer decodes them with the raw codec so the header hash can be checked
/// against the served bytes), and `eth_getBlockAccessList` the official JSON
/// array of account changes — already decoded into the one semantic
/// [`Bal`] model at this provider boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum BlockAccessListResponse {
    /// The RLP-encoded list from `debug_getRawBlockAccessList`.
    Raw(Bytes),
    /// The official JSON list from `eth_getBlockAccessList`, decoded into the
    /// EIP-7928 model at the provider boundary.
    Json(Bal),
}

impl AlloyProvider {
    /// Fetch the raw EIP-7928 block access list of ONE exact block
    /// (`debug_getRawBlockAccessList`), as its RLP-encoded bytes.
    ///
    /// The request carries the caller's block HASH as its only parameter —
    /// never a `latest` or number tag — because the block access list is a fact
    /// about one canonical block: a same-height reorg changes the hash, and
    /// with it the request identity and the bytes, so anchoring on the hash is
    /// what makes the answer reorg-safe at the call site.
    ///
    /// Best-effort by contract: an unsupported method, a `null` answer (no list
    /// at that hash), or a transport failure is a classified error the caller's
    /// prefetch stage reports as a skip — it never fails a read. Dispatch is a
    /// single attempt (`debug_*` sits outside the idempotent-retry allowlist of
    /// [`Self::make_request`], which therefore does not re-issue it).
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the request's own failure (see
    /// [`Self::make_request`]), or [`ProviderError::InvalidResponse`] when the
    /// node answers `null` or bytes that are not a hex string.
    pub async fn get_raw_block_access_list(&self, block_hash: B256) -> ProviderResult<Bytes> {
        let result = self
            .make_request(
                "debug_getRawBlockAccessList",
                serde_json::json!([block_hash]),
            )
            .await?;
        match result.as_str() {
            Some(hex) => hex
                .parse::<Bytes>()
                .map_err(|error| ProviderError::InvalidResponse {
                    message: format!(
                    "debug_getRawBlockAccessList returned non-hex bytes for {block_hash}: {error}"
                ),
                }),
            None => Err(ProviderError::InvalidResponse {
                message: format!(
                    "debug_getRawBlockAccessList returned no block access list for {block_hash}"
                ),
            }),
        }
    }

    /// Acquire ONE exact block's EIP-7928 block access list, preferring the
    /// compact raw RLP response and falling back to the official JSON one.
    ///
    /// # Raw first, eth only when the raw method is missing
    ///
    /// `debug_getRawBlockAccessList` is the cheaper representation — RLP bytes,
    /// no JSON tree — so it is tried first and its success issues NO
    /// `eth_getBlockAccessList` request. The JSON representation is tried only
    /// when the raw refusal is classified as the node not serving the method
    /// ([`is_unsupported_method`], whose verdict comes from
    /// `classify_method_absence`): a `-32601` method-not-found code, a
    /// `-32004` method-not-supported code when the endpoint answers it as a plain
    /// JSON-RPC error, or — only on a code EIP-1474 leaves to the
    /// implementation, never on a `-32602`/`-32603`/`-32600`/`-32700`
    /// request disposition — a message that names the method itself as absent
    /// (never one about the block, slot, or state).
    ///
    /// That classification is STICKY on the provider: once an endpoint is known
    /// not to serve the raw method, every later acquisition on this provider —
    /// or on any clone sharing it, which is how one session's prefetch and
    /// head-prepare consumers share the answer — goes straight to
    /// `eth_getBlockAccessList`, so an eth-only node pays exactly one refused raw
    /// request per session instead of one per block. The bit is an
    /// `AtomicBool`, never a lock: no guard is held across an RPC await, and
    /// two concurrent first acquisitions may each pay the one refusal.
    ///
    /// # Every other failure stays closed
    ///
    /// A raw transport failure, a rate limit, a `null` answer, or a payload that
    /// is not a hex byte string is the ACQUISITION's failure: it is returned
    /// as-is and NO second request is made, so a real outage can never be masked
    /// by — nor doubled into — a fallback. The same holds once the JSON
    /// representation is selected: `null` or a non-array answer is that
    /// request's own error. A node serving neither representation therefore
    /// yields an error, never an empty list.
    ///
    /// Both requests carry the caller's block HASH as their only parameter —
    /// never a `latest` or number tag — for the reorg-safety reason
    /// [`Self::get_raw_block_access_list`] documents.
    ///
    /// Dispatch is a single attempt per representation: neither method is on
    /// [`Self::make_request`]'s idempotent allowlist.
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the failing request (see
    /// [`Self::make_request`]); the JSON request additionally reports
    /// [`ProviderError::InvalidResponse`] for a `null` answer and
    /// [`ProviderError::DecodingError`] for a body that is not one EIP-7928
    /// list.
    pub async fn get_block_access_list(
        &self,
        block_hash: B256,
    ) -> ProviderResult<BlockAccessListResponse> {
        if !self.bal_raw_unsupported.load(Ordering::Relaxed) {
            match self.get_raw_block_access_list(block_hash).await {
                Ok(raw) => return Ok(BlockAccessListResponse::Raw(raw)),
                Err(error) if is_unsupported_method(&error) => {
                    self.bal_raw_unsupported.store(true, Ordering::Relaxed);
                }
                Err(error) => return Err(error),
            }
        }
        self.get_block_access_list_json(block_hash)
            .await
            .map(BlockAccessListResponse::Json)
    }

    /// Fetch ONE exact block's EIP-7928 block access list as the OFFICIAL JSON
    /// array (`eth_getBlockAccessList`).
    ///
    /// The explicit-representation accessor: it issues this method's request
    /// whether or not the endpoint also serves the raw one, and it does not
    /// touch the sticky negotiation [`Self::get_block_access_list`] owns. Its
    /// caller is one that pins a representation deliberately — a parity check
    /// fetching raw and JSON independently, say.
    ///
    /// Best-effort by contract at the BAL consumers' level: a refusal, a `null`
    /// answer (no list at that hash), or a transport failure is a classified
    /// error the caller reports as a skip. The body is deserialized directly
    /// into the EIP-7928 [`Bal`] here, so an ill-typed or malformed JSON list
    /// never reaches a downstream planner as a generic JSON tree.
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the request's own failure (see
    /// [`Self::make_request`]), [`ProviderError::InvalidResponse`] when the
    /// node answers `null`, or [`ProviderError::DecodingError`] when the body
    /// is not one EIP-7928 block access list.
    pub async fn get_block_access_list_json(&self, block_hash: B256) -> ProviderResult<Bal> {
        let result: Option<Bal> = self
            .inner
            .client()
            .request("eth_getBlockAccessList", (block_hash,))
            .await
            .map_err(|error| {
                if error.is_deser_error() {
                    ProviderError::DecodingError {
                        message: format!(
                            "eth_getBlockAccessList returned a malformed block access list for {block_hash}, expected a JSON array of account changes: {error}"
                        ),
                    }
                } else {
                    error.into_provider_error("Failed to get block access list")
                }
            })?;
        result.ok_or_else(|| ProviderError::InvalidResponse {
            message: format!(
                "eth_getBlockAccessList returned no block access list for {block_hash}"
            ),
        })
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{ErrorPayload, Response, ResponsePayload, SerializedRequest};
    use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use serde_json::json;
    use serde_json::value::to_raw_value;
    use std::borrow::Cow;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// One dispatched request, recorded as its `(method, params)` pair.
    type Packet = (String, String);

    /// The raw block access list bytes the stub serves.
    const BAL: &[u8] = &[0xc8, 0x01, 0xc6, 0xc2, 0x80, 0x07, 0xc2, 0x02, 0x2a];

    /// The raw RLP method's name.
    const RAW: &str = "debug_getRawBlockAccessList";

    /// The official JSON method's name.
    const JSON: &str = "eth_getBlockAccessList";

    /// The exact-hash fetch's one block identity.
    fn block_hash() -> B256 {
        B256::new([0xaa; 32])
    }

    /// The official JSON list the stub serves: one account with one written
    /// slot, in the field names `eth_getBlockAccessList` answers with.
    fn served_json() -> serde_json::Value {
        json!([{
            "address": "0x1111111111111111111111111111111111111111",
            "storageChanges": [{
                "key": "0x1",
                "changes": [{"index": "0x0", "value": "0x2a"}],
            }],
            "storageReads": [],
            "balanceChanges": [],
            "nonceChanges": [],
            "codeChanges": [],
        }])
    }

    /// The typed answer the provider decodes that official JSON list into.
    fn served_bal() -> Bal {
        serde_json::from_value(served_json()).unwrap()
    }

    /// What ONE representation answers.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Served {
        /// The list itself.
        List,
        /// A JSON-RPC method-not-found refusal: the node does not serve it.
        Unsupported,
        /// `-32004`, the code `QuickNode` answers a rate limit with: this
        /// endpoint classification turns it into `RateLimited`, never a
        /// missing method.
        RateLimitCode,
        /// The same fact tunneled through the generic server-error code, which
        /// some nodes answer an unknown method with.
        UnsupportedTunneled,
        /// A message naming a missing method under an EIP-1474 code that
        /// assigns the refusal to the REQUEST: the code is the node's whole
        /// disposition, so the method is served and this answer is the failure.
        MethodNotFoundUnderInvalidParams,
        /// A generic server error about the BLOCK, never about the method.
        MissingBlock,
        /// A real per-block failure that names a method PARAMETER and a block
        /// that is not there: the block is missing, never the method.
        MissingBlockUnderMethodParameter,
        /// A real per-block failure that tunnels an unknown BLOCK through a
        /// method handler: also the block, never the method.
        UnknownBlockUnderMethodHandler,
        /// A `null` result.
        Null,
        /// A payload that is not this representation's list shape.
        NotAList,
        /// A JSON array whose account entries are malformed (missing the
        /// official fields): the provider boundary must refuse it.
        MalformedList,
    }

    /// A node serving one answer per representation and recording every request
    /// it is dispatched.
    #[derive(Debug, Clone)]
    struct BalStub {
        packets: Arc<Mutex<Vec<Packet>>>,
        raw: Served,
        json: Served,
        /// Fail the transport instead of answering, for both representations.
        down: bool,
    }

    impl BalStub {
        fn serving(raw: Served, json: Served) -> Self {
            Self {
                packets: Arc::new(Mutex::new(Vec::new())),
                raw,
                json,
                down: false,
            }
        }

        /// A node serving both representations.
        fn both() -> Self {
            Self::serving(Served::List, Served::List)
        }

        /// A node serving only the raw RLP method.
        fn raw_only() -> Self {
            Self::serving(Served::List, Served::Unsupported)
        }

        /// A node serving only the official JSON method.
        fn eth_only() -> Self {
            Self::serving(Served::Unsupported, Served::List)
        }

        /// A node serving neither method.
        fn neither() -> Self {
            Self::serving(Served::Unsupported, Served::Unsupported)
        }

        fn with_raw(self, raw: Served) -> Self {
            Self { raw, ..self }
        }

        fn with_json(self, json: Served) -> Self {
            Self { json, ..self }
        }

        fn downed(self) -> Self {
            Self { down: true, ..self }
        }

        fn packets(&self) -> Vec<Packet> {
            self.packets.lock().unwrap().clone()
        }

        /// The methods dispatched, in order — what the negotiation chose.
        fn methods(&self) -> Vec<String> {
            self.packets()
                .into_iter()
                .map(|(method, _)| method)
                .collect()
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }

        fn answer(&self, req: &SerializedRequest) -> Response {
            let served = match req.method() {
                RAW => self.raw,
                JSON => self.json,
                other => panic!("the BAL acquisition issues only its two methods, got {other}"),
            };
            let payload = match served {
                Served::List => {
                    let result = if req.method() == RAW {
                        json!(Bytes::copy_from_slice(BAL))
                    } else {
                        served_json()
                    };
                    ResponsePayload::Success(to_raw_value(&result).unwrap())
                }
                Served::Unsupported => ResponsePayload::Failure(ErrorPayload {
                    code: -32_601,
                    message: Cow::Owned(format!("the method {} does not exist", req.method())),
                    data: None,
                }),
                Served::RateLimitCode => ResponsePayload::Failure(ErrorPayload {
                    code: -32_004,
                    message: Cow::Borrowed("rate limit exceeded"),
                    data: None,
                }),
                Served::UnsupportedTunneled => ResponsePayload::Failure(ErrorPayload {
                    code: -32_000,
                    message: Cow::Owned(format!("method {} not found", req.method())),
                    data: None,
                }),
                Served::MethodNotFoundUnderInvalidParams => {
                    ResponsePayload::Failure(ErrorPayload {
                        code: -32_602,
                        message: Cow::Owned(format!(
                            "invalid params: method {} not found",
                            req.method()
                        )),
                        data: None,
                    })
                }
                Served::MissingBlock => ResponsePayload::Failure(ErrorPayload {
                    code: -32_000,
                    message: Cow::Borrowed("block not found"),
                    data: None,
                }),
                Served::MissingBlockUnderMethodParameter => {
                    ResponsePayload::Failure(ErrorPayload {
                        code: -32_000,
                        message: Cow::Borrowed("invalid method parameter: block not found"),
                        data: None,
                    })
                }
                Served::UnknownBlockUnderMethodHandler => ResponsePayload::Failure(ErrorPayload {
                    code: -32_000,
                    message: Cow::Borrowed("method handler failed: unknown block"),
                    data: None,
                }),
                Served::Null => {
                    ResponsePayload::Success(to_raw_value(&serde_json::Value::Null).unwrap())
                }
                Served::NotAList => {
                    let result = if req.method() == RAW {
                        json!("0xnothex")
                    } else {
                        json!({"not": "a list"})
                    };
                    ResponsePayload::Success(to_raw_value(&result).unwrap())
                }
                Served::MalformedList => {
                    let result = if req.method() == RAW {
                        json!("0xnothex")
                    } else {
                        json!([{"address": "0x1111111111111111111111111111111111111111"}])
                    };
                    ResponsePayload::Success(to_raw_value(&result).unwrap())
                }
            };
            Response {
                id: req.id().clone(),
                payload,
            }
        }
    }

    impl tower::Service<RequestPacket> for BalStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let recorded = match &req {
                    RequestPacket::Single(one) => (
                        one.method().to_string(),
                        one.params()
                            .map_or_else(String::new, |p| p.get().to_string()),
                    ),
                    RequestPacket::Batch(_) => panic!("the BAL acquisition is never a batch"),
                };
                stub.packets.lock().unwrap().push(recorded);
                if stub.down {
                    return Err(TransportErrorKind::custom_str("stub transport down"));
                }
                match req {
                    RequestPacket::Single(one) => Ok(ResponsePacket::Single(stub.answer(&one))),
                    RequestPacket::Batch(_) => unreachable!(),
                }
            })
        }
    }

    /// The raw fetch pins the EXACT block hash as its only parameter: no
    /// `latest`, no number tag, no second parameter.
    #[tokio::test]
    async fn get_raw_block_access_list_requests_the_exact_hash_never_a_tag() {
        let stub = BalStub::raw_only();
        let provider = stub.provider();
        let raw = provider
            .get_raw_block_access_list(block_hash())
            .await
            .unwrap();
        assert_eq!(raw.as_ref(), BAL);
        let packets = stub.packets();
        assert_eq!(packets.len(), 1, "one request: {packets:?}");
        let (method, params) = &packets[0];
        assert_eq!(method, RAW);
        assert_eq!(
            params,
            &format!("[\"{:#x}\"]", block_hash()),
            "the parameter is the hash itself: {params}"
        );
        assert!(!params.contains("latest"), "never a mutable tag: {params}");
    }

    /// A served raw list answers with the exact bytes.
    #[tokio::test]
    async fn get_raw_block_access_list_returns_the_served_bytes() {
        let stub = BalStub::raw_only();
        let provider = stub.provider();
        let raw = provider
            .get_raw_block_access_list(block_hash())
            .await
            .unwrap();
        assert_eq!(raw, Bytes::copy_from_slice(BAL));
    }

    /// A node answer of `null` (no block access list at that hash) is an
    /// invalid response, not silently empty bytes.
    #[tokio::test]
    async fn get_raw_block_access_list_reports_a_missing_list_as_invalid_response() {
        let stub = BalStub::raw_only().with_raw(Served::Null);
        let provider = stub.provider();
        let result = provider.get_raw_block_access_list(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse { .. })),
            "a missing list is an invalid response, got {result:?}"
        );
    }

    /// A method-not-found refusal classifies like any JSON-RPC refusal.
    #[tokio::test]
    async fn get_raw_block_access_list_classifies_an_unsupported_method() {
        let stub = BalStub::neither();
        let provider = stub.provider();
        let result = provider.get_raw_block_access_list(block_hash()).await;
        match result {
            Err(ProviderError::RpcError { code, message }) => {
                assert_eq!(code, -32_601, "{message}");
            }
            other => panic!("the refusal must classify as RpcError, got {other:?}"),
        }
    }

    /// A transport failure surfaces as the provider's own classification, so
    /// the assist layer above sees a skip rather than bytes.
    #[tokio::test]
    async fn get_raw_block_access_list_surfaces_a_transport_failure() {
        let stub = BalStub::both().downed();
        let provider = stub.provider();
        let result = provider.get_raw_block_access_list(block_hash()).await;
        match result {
            Err(ProviderError::RpcError { code, message }) => {
                assert_eq!(code, -1, "a custom transport error: {message}");
            }
            other => panic!("the transport failure classifies as RpcError, got {other:?}"),
        }
    }

    /// RAW FIRST: a node serving both representations pays the compact RLP
    /// request alone, every time.
    #[tokio::test]
    async fn a_node_serving_both_representations_never_issues_the_json_request() {
        let stub = BalStub::both();
        let provider = stub.provider();
        for _ in 0..2 {
            let acquired = provider.get_block_access_list(block_hash()).await.unwrap();
            assert_eq!(
                acquired,
                BlockAccessListResponse::Raw(Bytes::copy_from_slice(BAL)),
                "the raw bytes are the answer"
            );
        }
        assert_eq!(
            stub.methods(),
            vec![RAW.to_string(), RAW.to_string()],
            "no eth BAL request is ever issued"
        );
    }

    /// An eth-only node: the raw method's refusal falls through to the official
    /// JSON request, by the same exact hash, and its answer is decoded into the
    /// EIP-7928 model at the provider boundary.
    #[tokio::test]
    async fn an_eth_only_node_answers_through_the_official_json_method() {
        let stub = BalStub::eth_only();
        let provider = stub.provider();
        let acquired = provider.get_block_access_list(block_hash()).await.unwrap();
        assert_eq!(acquired, BlockAccessListResponse::Json(served_bal()));
        assert_eq!(
            stub.methods(),
            vec![RAW.to_string(), JSON.to_string()],
            "raw first, then the official JSON request"
        );
        let packets = stub.packets();
        assert_eq!(
            packets[1].1,
            format!("[\"{:#x}\"]", block_hash()),
            "the JSON request is exact-hash anchored too: {:?}",
            packets[1]
        );
        assert!(
            !packets[1].1.contains("latest"),
            "never a mutable tag: {:?}",
            packets[1]
        );
    }

    /// The classification is STICKY: once this endpoint is known not to serve
    /// the raw method, every later acquisition — a clone sharing the provider
    /// included — goes straight to the official JSON request.
    #[tokio::test]
    async fn an_unsupported_raw_method_is_classified_once_per_provider_session() {
        let stub = BalStub::eth_only();
        let provider = stub.provider();
        assert!(matches!(
            provider.get_block_access_list(block_hash()).await.unwrap(),
            BlockAccessListResponse::Json(_)
        ));
        let shared = provider.clone();
        for _ in 0..2 {
            assert!(matches!(
                shared.get_block_access_list(block_hash()).await.unwrap(),
                BlockAccessListResponse::Json(_)
            ));
        }
        assert_eq!(
            stub.methods(),
            vec![
                RAW.to_string(),
                JSON.to_string(),
                JSON.to_string(),
                JSON.to_string()
            ],
            "the refused raw request is paid exactly once"
        );
    }

    /// A method-not-found tunneled through the generic server-error code is the
    /// same classification.
    #[tokio::test]
    async fn a_tunneled_method_refusal_is_recognised_as_unsupported() {
        let stub = BalStub::serving(Served::UnsupportedTunneled, Served::List);
        let provider = stub.provider();
        assert!(matches!(
            provider.get_block_access_list(block_hash()).await.unwrap(),
            BlockAccessListResponse::Json(_)
        ));
        assert_eq!(stub.methods(), vec![RAW.to_string(), JSON.to_string()]);
    }

    /// A `-32004` rate-limit refusal is not a missing method: it stays closed,
    /// so a throttled node never doubles its BAL traffic.
    #[tokio::test]
    async fn a_rate_limit_refusal_is_not_a_missing_method() {
        let stub = BalStub::both().with_raw(Served::RateLimitCode);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::RateLimited { .. })),
            "a throttled endpoint classifies as rate limited, got {result:?}"
        );
        assert_eq!(stub.methods(), vec![RAW.to_string()], "one request only");
    }
    /// A real per-block refusal that mentions a method PARAMETER is the answer's
    /// own failure: NO eth request follows it, and it never becomes the sticky
    /// eth-only mode — the next acquisition still asks the raw method first.
    #[tokio::test]
    async fn a_missing_block_named_under_a_method_parameter_is_not_a_missing_method() {
        let stub = BalStub::both().with_raw(Served::MissingBlockUnderMethodParameter);
        let provider = stub.provider();
        for _ in 0..2 {
            match provider.get_block_access_list(block_hash()).await {
                Err(ProviderError::RpcError { code, .. }) => assert_eq!(code, -32_000),
                other => panic!("the per-block refusal classifies as RpcError, got {other:?}"),
            }
        }
        assert_eq!(
            stub.methods(),
            vec![RAW.to_string(), RAW.to_string()],
            "each acquisition fails on its own raw answer, never on a missing method"
        );
    }

    /// The same for a block refusal tunneled through a method handler: the
    /// unknown BLOCK is the failure, so no eth request and no sticky bit.
    #[tokio::test]
    async fn an_unknown_block_under_a_method_handler_is_not_a_missing_method() {
        let stub = BalStub::both().with_raw(Served::UnknownBlockUnderMethodHandler);
        let provider = stub.provider();
        for _ in 0..2 {
            match provider.get_block_access_list(block_hash()).await {
                Err(ProviderError::RpcError { code, .. }) => assert_eq!(code, -32_000),
                other => panic!("the per-block refusal classifies as RpcError, got {other:?}"),
            }
        }
        assert_eq!(
            stub.methods(),
            vec![RAW.to_string(), RAW.to_string()],
            "each acquisition fails on its own raw answer, never on a missing method"
        );
    }

    /// A missing method NAMED in a `-32602` message is still the answer's own
    /// failure: the code says the request was malformed, so no eth request
    /// follows and the provider never turns sticky eth-only.
    #[tokio::test]
    async fn a_missing_method_named_under_an_invalid_params_code_is_not_a_fallback() {
        let stub = BalStub::both().with_raw(Served::MethodNotFoundUnderInvalidParams);
        let provider = stub.provider();
        for _ in 0..2 {
            match provider.get_block_access_list(block_hash()).await {
                Err(ProviderError::RpcError { code, .. }) => assert_eq!(code, -32_602),
                other => panic!("the request refusal classifies as RpcError, got {other:?}"),
            }
        }
        assert_eq!(
            stub.methods(),
            vec![RAW.to_string(), RAW.to_string()],
            "each acquisition fails on its own raw answer, never on a missing method"
        );
    }

    /// A generic server error about the BLOCK is a per-answer failure, never a
    /// missing method: no JSON request follows it.
    #[tokio::test]
    async fn a_missing_block_is_not_a_missing_method() {
        let stub = BalStub::both().with_raw(Served::MissingBlock);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        match result {
            Err(ProviderError::RpcError { code, .. }) => assert_eq!(code, -32_000),
            other => panic!("the refusal classifies as RpcError, got {other:?}"),
        }
        assert_eq!(stub.methods(), vec![RAW.to_string()], "one request only");
    }

    /// A raw `null` answer (no list at that hash) stays closed: never a silent
    /// second representation.
    #[tokio::test]
    async fn a_null_raw_answer_is_not_a_fallback() {
        let stub = BalStub::both().with_raw(Served::Null);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse { .. })),
            "a missing list is an invalid response, got {result:?}"
        );
        assert_eq!(stub.methods(), vec![RAW.to_string()], "one request only");
    }

    /// Raw bytes that are not a hex string stay closed too.
    #[tokio::test]
    async fn a_malformed_raw_payload_is_not_a_fallback() {
        let stub = BalStub::both().with_raw(Served::NotAList);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse { .. })),
            "a non-hex payload is an invalid response, got {result:?}"
        );
        assert_eq!(stub.methods(), vec![RAW.to_string()], "one request only");
    }

    /// A raw transport failure stays closed: a real outage must never be masked
    /// by a fallback request.
    #[tokio::test]
    async fn a_raw_transport_failure_is_not_a_fallback() {
        let stub = BalStub::both().downed();
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        assert!(
            matches!(
                result,
                Err(ProviderError::RpcError { code: -1, .. }
                    | ProviderError::ConnectionFailed { .. }
                    | ProviderError::Timeout { .. })
            ),
            "the transport failure classifies, got {result:?}"
        );
        assert_eq!(stub.methods(), vec![RAW.to_string()], "one request only");
    }

    /// Once the JSON representation is selected, its own failures stay closed.
    #[tokio::test]
    async fn a_null_json_answer_is_an_invalid_response() {
        let stub = BalStub::eth_only().with_json(Served::Null);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse { .. })),
            "a null list is an invalid response, got {result:?}"
        );
    }

    /// An answer that is not a JSON array is refused at the provider boundary
    /// as a decoding error: the official method lists accounts.
    #[tokio::test]
    async fn a_non_array_json_answer_is_rejected_at_the_provider_boundary() {
        let stub = BalStub::eth_only().with_json(Served::NotAList);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::DecodingError { .. })),
            "a non-array answer is a decoding error, got {result:?}"
        );
    }

    /// A JSON array whose entries do not decode as EIP-7928 account changes is
    /// rejected at the provider boundary, before any downstream planner sees
    /// it.
    #[tokio::test]
    async fn a_malformed_json_list_is_rejected_at_the_provider_boundary() {
        let stub = BalStub::eth_only().with_json(Served::MalformedList);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        match result {
            Err(ProviderError::DecodingError { message }) => {
                assert!(
                    message.contains("malformed block access list"),
                    "the boundary names the malformed list: {message}"
                );
            }
            other => panic!("a malformed JSON list is a decoding error, got {other:?}"),
        }
        let result = provider.get_block_access_list_json(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::DecodingError { .. })),
            "the explicit JSON accessor refuses it too, got {result:?}"
        );
    }

    /// A node serving neither representation is an error, never an empty list.
    #[tokio::test]
    async fn neither_representation_served_is_an_error() {
        let stub = BalStub::neither();
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        match result {
            Err(ProviderError::RpcError { code, .. }) => assert_eq!(code, -32_601),
            other => panic!("both refusals classify as RpcError, got {other:?}"),
        }
        assert_eq!(stub.methods(), vec![RAW.to_string(), JSON.to_string()]);
    }

    /// The JSON accessor issues its own exact-hash request, so a caller can pin
    /// one representation deliberately (the live raw-vs-JSON parity check).
    #[tokio::test]
    async fn get_block_access_list_json_requests_the_exact_hash() {
        let stub = BalStub::eth_only();
        let provider = stub.provider();
        let json = provider
            .get_block_access_list_json(block_hash())
            .await
            .unwrap();
        assert_eq!(json, served_bal());
        let packets = stub.packets();
        assert_eq!(packets.len(), 1, "one request: {packets:?}");
        assert_eq!(packets[0].0, JSON);
        assert_eq!(packets[0].1, format!("[\"{:#x}\"]", block_hash()));
    }
}
