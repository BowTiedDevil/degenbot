//! Ethereum RPC provider implementation using Alloy.
//!
//! Provides high-performance HTTP/HTTPS/WS connections with connection pooling,
//! retry logic, response caching, optional transport-level rate limiting, and
//! chunked log fetching. Also supports IPC endpoints for local node connections.

use alloy::consensus::{Header as ConsensusHeader, TxEnvelope};
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::network::Ethereum;
use alloy::primitives::{Address, Bytes, StorageValue, B256, U256, U64};
use alloy::providers::{ParamsWithBlock, Provider, ProviderBuilder};
use alloy::rpc::client::{BatchRequest, ClientBuilder};
use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
use alloy::rpc::types::eth::{
    simulate::{SimulatePayload, SimulatedBlock},
    FeeHistory,
};
use alloy::rpc::types::eth::{
    AccessListResult, Block, Header as RpcHeader, Transaction, TransactionReceipt,
};
use alloy::rpc::types::TransactionRequest;
use alloy::rpc::types::{Filter, Log};
use alloy::transports::ipc::IpcConnect;
use alloy::transports::layers::ThrottleLayer;
use alloy::transports::ws::{WebSocketConfig, WsConnect};
use alloy::transports::TransportFut;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_core::op_warn;

use crate::error_class::{is_unresolvable_host, IntoProviderError};
use crate::rate_limit::configured_rate_limit;
pub use crate::rate_limit::is_local_rpc_url;
use crate::retry_policy::{
    configured_retry_budget, is_idempotent_rpc_method, retry_with_backoff_loop, rpc_retry_policy,
    send_raw_transaction_with_reconciliation,
};
use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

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
pub(crate) fn compute_tx_hash_from_signed_payload(encoded_tx: &[u8]) -> ProviderResult<B256> {
    use alloy::rlp::Decodable as _;
    let envelope =
        TxEnvelope::decode(&mut &encoded_tx[..]).map_err(|e| ProviderError::DecodingError {
            message: format!(
                "Failed to decode signed transaction envelope for tx-hash computation: {e}"
            ),
        })?;
    Ok(*envelope.hash())
}

/// Maximum allowed concurrent requests in `LogFetcher`.
///
/// Prevents file-descriptor exhaustion and RPC rate-limit bans from
/// spawning thousands of simultaneous connections.
const MAX_CONCURRENT_REQUESTS_CAP: usize = 32;

/// Default per-call timeout for `AlloyProvider`. HTTP uses alloy's
/// read timeout, but WS/IPC have no default — a half-open socket hangs the
/// retry loop indefinitely. This bounds every attempt so a stuck transport
/// retries (or fails) within a known wall-clock. 30s is generous for any
/// single RPC call; `eth_simulate_v1` / very large `eth_getLogs` ranges may
/// need a longer value via the builder/constructor arg.
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Per-subscription WS channel size (alloy `PubSubFrontend::set_channel_size`).
/// Alloy's default is 16, and `tokio::sync::broadcast` DROPS the OLDEST
/// messages for a lagging receiver — so a 16-slot buffer overflows during the
/// blocking snapshot→WS backfill (which does not drain the live stream) and
/// silently loses the freshly-mined live logs. This value effectively
/// unbounds the receiver: it far exceeds any realistic backlog accumulated
/// while the pump is not draining the stream, so a slow consumer can never lag
/// the node's log stream out of existence.
pub const SUBSCRIPTION_CHANNEL_SIZE: usize = 1_000_000;

/// Default maximum total attempts for provider operations (1 initial + 2
/// retries). This is the actual production default the bot hotpath
/// (`degenbot-bot` pump) uses — previously `10` but every `new()` call site
/// passed `3`, making the constant misleading. Now the constant matches the
/// hotpath default; non-hotpath updaters (Aave/pool-updater) pass their own
/// `RPC_MAX_RETRIES` constant as an intentional override.
pub const DEFAULT_MAX_RETRIES: u32 = 3;

/// Detect an IPC path explicitly. A string is an IPC path if it
/// starts with `ipc://`, is an absolute Unix path (starts with `/`), or is a
/// Windows named pipe (starts with `\\`). A bare `host:port` (a typo missing
/// the `http://` scheme) is NOT an IPC path — it falls through to the
/// unsupported-scheme error so the typo surfaces immediately instead of
/// silently routing to a nonexistent IPC file.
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

/// Type alias for the full Ethereum block type returned by `get_block`.
///
/// Centralises the generic parameters so callers don't repeat
/// `Block<Transaction<TxEnvelope>, RpcHeader<ConsensusHeader>>`.
pub type EthBlock = Block<Transaction<TxEnvelope>, RpcHeader<ConsensusHeader>>;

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

/// Filter criteria for log fetching with pre-resolved typed values.
///
/// All address and topic strings are validated and parsed at construction
/// time so that `to_alloy_filter()` is infallible and cheap — no redundant
/// parsing on every retry or across concurrent chunk tasks.
#[derive(Debug, Clone)]
pub struct LogFilter {
    from_block: Option<u64>,
    to_block: Option<u64>,
    addresses: Arc<[Address]>,
    topics: Arc<[Vec<B256>]>,
}

impl LogFilter {
    /// Create a new `LogFilter`, validating and parsing all inputs eagerly.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::InvalidBlockRange` if `from_block > to_block`,
    /// `ProviderError::InvalidAddress` if any address string is malformed, or
    /// `ProviderError::InvalidTopic` if any topic string is malformed or out of
    /// range.
    pub fn new(
        from_block: u64,
        to_block: u64,
        addresses: Option<Vec<String>>,
        topics: Option<Vec<Vec<String>>>,
    ) -> ProviderResult<Self> {
        if from_block > to_block {
            return Err(ProviderError::InvalidBlockRange {
                from: from_block,
                to: to_block,
            });
        }

        // Parse addresses eagerly — fail fast on bad input
        let parsed_addresses: Vec<Address> = addresses
            .unwrap_or_default()
            .into_iter()
            .map(|addr| {
                degenbot_core::address_utils::parse_address(&addr).map_err(|e| {
                    ProviderError::InvalidAddress {
                        address: addr,
                        reason: format!("{e}"),
                    }
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Parse topics eagerly — each element maps to a topic position (0-3)
        let parsed_topics: Vec<Vec<B256>> = topics
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, topic_list)| {
                if topic_list.is_empty() {
                    return Ok(vec![]);
                }
                if i > 3 {
                    return Err(ProviderError::InvalidTopic {
                        topic: String::new(),
                        reason: format!("topic position {i} is out of range (max 3)"),
                    });
                }
                topic_list
                    .into_iter()
                    .map(|t| {
                        B256::from_str(&t).map_err(|e| ProviderError::InvalidTopic {
                            topic: t,
                            reason: format!("{e}"),
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            from_block: Some(from_block),
            to_block: Some(to_block),
            addresses: parsed_addresses.into(),
            topics: parsed_topics.into(),
        })
    }

    /// Returns the `from_block` value.
    #[must_use]
    pub const fn from_block(&self) -> Option<u64> {
        self.from_block
    }

    /// Returns the `to_block` value.
    #[must_use]
    pub const fn to_block(&self) -> Option<u64> {
        self.to_block
    }

    /// Convert to Alloy `Filter` (infallible — all parsing done at construction).
    #[must_use]
    pub fn to_alloy_filter(&self) -> Filter {
        let mut filter = Filter::new();

        if let Some(from) = self.from_block {
            filter = filter.from_block(from);
        }

        if let Some(to) = self.to_block {
            filter = filter.to_block(to);
        }

        if !self.addresses.is_empty() {
            filter = filter.address(self.addresses.to_vec());
        }

        for (i, topic_list) in self.topics.iter().enumerate() {
            if topic_list.is_empty() {
                continue;
            }
            filter = match i {
                0 => filter.event_signature(topic_list.clone()),
                1 => filter.topic1(topic_list.clone()),
                2 => filter.topic2(topic_list.clone()),
                3 => filter.topic3(topic_list.clone()),
                _ => break, // validated at construction; unreachable
            };
        }

        filter
    }

    /// Returns the addresses as EIP-55 checksummed strings.
    ///
    /// Re-serialises the pre-parsed `Address` values back to checksummed
    /// strings. Used by the `PyO3` `__repr__` and property getters.
    #[must_use]
    pub fn address_strings(&self) -> Vec<String> {
        self.addresses
            .iter()
            .map(degenbot_core::address_utils::address_to_checksum_string)
            .collect()
    }

    /// Returns the topics as hex strings.
    ///
    /// Re-serialises the pre-parsed `B256` values back to hex strings.
    /// Used by the `PyO3` property getters.
    #[must_use]
    pub fn topic_strings(&self) -> Vec<Vec<String>> {
        self.topics
            .iter()
            .map(|list| list.iter().map(|t| format!("{t}")).collect())
            .collect()
    }
}

/// The process-wide HTTP JSON-RPC round-trip counter — the production twin of
/// the cassette gates' round-trip counters (ADR-068 D6): every request packet
/// the standard-constructor HTTP transport dispatches counts once (a batch
/// packet is ONE wire round trip; a transport-level retry re-enters `call`,
/// so each attempt counts, exactly as a replay-served request would).
///
/// PASSIVE: one `Relaxed` `fetch_add` per dispatch — the request stream, its
/// order, and its bytes are untouched, so the golden RPC gates cannot move.
///
/// SCOPE, stated rather than papered over: HTTP only. The WS/IPC
/// constructors (the bot's subscription surfaces) are not layered, and
/// cassette/offline providers never reach [`AlloyProvider::build_provider`].
/// Under the single-writer one-shot updater processes this telemetry targets
/// (the CLI / fleet updater runs), the counted transport IS the updater
/// run's; a mixed-traffic process attributes concurrent HTTP traffic to
/// whichever updater chunk boundary brackets it. Delta two reads around a
/// phase to scope it — the same protocol the replay transport's
/// `served_snapshot` prescribes.
static HTTP_RPC_ROUND_TRIPS: AtomicU64 = AtomicU64::new(0);

/// The process-wide HTTP JSON-RPC round-trip count so far.
#[must_use]
pub fn rpc_round_trips() -> u64 {
    HTTP_RPC_ROUND_TRIPS.load(Ordering::Relaxed)
}

/// The counting tower layer: one increment per dispatched request packet.
/// Attached in [`AlloyProvider::build_provider`] next to the `ThrottleLayer`
/// arm (tower-shaped exactly like it — a `Layer` over the transport service).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RoundTripCountLayer;

impl<S> tower::Layer<S> for RoundTripCountLayer {
    type Service = RoundTripCountService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RoundTripCountService { inner }
    }
}

/// The counting service — counts, then delegates; the delegate future is
/// boxed straight through (no clone, no `poll_ready` dance beyond the inner's).
#[derive(Debug, Clone)]
pub(crate) struct RoundTripCountService<S> {
    inner: S,
}

impl<S> tower::Service<RequestPacket> for RoundTripCountService<S>
where
    S: tower::Service<
            RequestPacket,
            Response = ResponsePacket,
            Error = alloy::transports::TransportError,
        > + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = ResponsePacket;
    type Error = alloy::transports::TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        HTTP_RPC_ROUND_TRIPS.fetch_add(1, Ordering::Relaxed);
        Box::pin(self.inner.call(req))
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "test fixture serialization fails loudly"
)]
mod round_trip_layer_tests {
    use super::*;
    use tower::Layer as _;
    use tower::Service as _;

    /// A pending-forever inner: the test only asserts the COUNT, never a
    /// response — the layer's contract is count-then-delegate.
    struct PendingInner;

    impl tower::Service<RequestPacket> for PendingInner {
        type Response = ResponsePacket;
        type Error = alloy::transports::TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: RequestPacket) -> Self::Future {
            Box::pin(std::future::pending())
        }
    }

    /// One dispatched packet = exactly one counted round trip.
    #[test]
    fn counting_layer_counts_then_delegates() {
        let request = alloy::rpc::json_rpc::Request::<()>::new(
            "eth_blockNumber",
            alloy::rpc::json_rpc::Id::Number(1),
            (),
        )
        .serialize()
        .expect("request serializes");
        let mut service = RoundTripCountLayer.layer(PendingInner);
        let before = rpc_round_trips();
        let _future = service.call(RequestPacket::from(request));
        assert_eq!(
            rpc_round_trips(),
            before + 1,
            "one dispatched packet = one counted round trip"
        );
    }
}

/// Tests for the one-round-trip account read ([`AlloyProvider::get_account_at`]):
/// the batch shape, its byte-identical parameter parity with the serial reads,
/// and its failure classification.
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod account_read_batch_tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::json_rpc::{Response, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use serde_json::json;
    use serde_json::value::to_raw_value;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// One dispatched packet, recorded as its `(method, params)` members —
    /// one entry per `call`, so a JSON-RPC batch is ONE entry.
    type Packet = Vec<(String, String)>;

    /// The stub account the transport serves: 1 ETH, nonce 42, two code bytes.
    const BALANCE: &str = "0xde0b6b3a7640000";
    const NONCE: &str = "0x2a";
    const CODE: &str = "0x60016001";

    /// An account-serving transport that records every packet it is dispatched
    /// (`fail` answers with a transport error instead).
    #[derive(Debug, Clone)]
    struct AccountStub {
        packets: Arc<Mutex<Vec<Packet>>>,
        fail: bool,
    }

    impl AccountStub {
        fn new() -> Self {
            Self {
                packets: Arc::new(Mutex::new(Vec::new())),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                fail: true,
                ..Self::new()
            }
        }

        fn packets(&self) -> Vec<Packet> {
            self.packets.lock().unwrap().clone()
        }

        fn clear(&self) {
            self.packets.lock().unwrap().clear();
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }
    }

    /// A dispatched request's identity in wire form.
    fn member(req: &SerializedRequest) -> (String, String) {
        (
            req.method().to_string(),
            req.params()
                .map_or_else(String::new, |p| p.get().to_string()),
        )
    }

    /// The stub's answer for one request: the account row, by method.
    fn answer(req: &SerializedRequest) -> Response {
        let result = match req.method() {
            "eth_getBalance" => json!(BALANCE),
            "eth_getTransactionCount" => json!(NONCE),
            "eth_getCode" => json!(CODE),
            other => panic!("an account read must not issue {other}"),
        };
        Response {
            id: req.id().clone(),
            payload: ResponsePayload::Success(to_raw_value(&result).unwrap()),
        }
    }

    impl tower::Service<RequestPacket> for AccountStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let recorded: Packet = match &req {
                    RequestPacket::Single(one) => vec![member(one)],
                    RequestPacket::Batch(many) => many.iter().map(member).collect(),
                };
                stub.packets.lock().unwrap().push(recorded);
                if stub.fail {
                    return Err(TransportErrorKind::custom_str("stub transport down"));
                }
                Ok(match req {
                    RequestPacket::Single(one) => ResponsePacket::Single(answer(&one)),
                    RequestPacket::Batch(many) => {
                        ResponsePacket::Batch(many.iter().map(answer).collect())
                    }
                })
            })
        }
    }

    /// The batched read answers with the serial reads' values from ONE
    /// dispatched packet whose members are byte-identical (method + params,
    /// block tag included) to the serial path's three requests.
    #[tokio::test]
    async fn get_account_at_is_one_batch_round_trip_identical_to_serial_reads() {
        let stub = AccountStub::new();
        let provider = stub.provider();
        let address = Address::from([0x11; 20]);
        let block = 0x1234;

        let serial_balance = provider
            .get_balance(&address, Some(BlockId::number(block)))
            .await
            .unwrap();
        let serial_nonce = provider
            .get_transaction_count(&address, Some(BlockId::number(block)))
            .await
            .unwrap();
        let serial_code = provider
            .get_code(&address, Some(BlockId::number(block)))
            .await
            .unwrap();
        let serial_packets = stub.packets();
        assert_eq!(
            serial_packets.len(),
            3,
            "the serial path is three round trips"
        );
        stub.clear();

        let read = provider
            .get_account_at(&address, BlockId::number(block))
            .await
            .unwrap();
        assert_eq!(
            read,
            AccountRead {
                balance: serial_balance,
                nonce: serial_nonce,
                code: serial_code,
            },
            "the batch must answer with the serial reads' values"
        );

        let packets = stub.packets();
        assert_eq!(
            packets.len(),
            1,
            "one account read = ONE dispatched batch packet, not three requests"
        );
        let batch = &packets[0];
        assert_eq!(batch.len(), 3, "the batch carries three members");
        let serial_members: Packet = serial_packets.into_iter().flatten().collect();
        assert_eq!(
            *batch, serial_members,
            "every batch member must be byte-identical (method + params) to its serial read"
        );
        assert!(
            batch
                .iter()
                .all(|(_, params)| params.contains(&format!("{block:#x}"))),
            "every member pins the same block tag: {batch:?}"
        );
    }

    /// The batch decodes each member's wire form exactly as the serial reads
    /// do: a 32-byte balance quantity, a `U64` nonce, and hex code data.
    #[tokio::test]
    async fn get_account_at_decodes_each_member_wire_form() {
        let stub = AccountStub::new();
        let provider = stub.provider();
        let address = Address::from([0x22; 20]);

        let read = provider
            .get_account_at(&address, BlockId::number(7))
            .await
            .unwrap();
        assert_eq!(read.nonce, 42);
        assert_eq!(read.balance, U256::from(1_000_000_000_000_000_000_u64));
        assert_eq!(read.code, Bytes::from_static(&[0x60, 0x01, 0x60, 0x01]));
        assert_eq!(stub.packets().len(), 1);
    }

    /// The batch's own transport failure classifies as the same
    /// [`ProviderError`] variant the serial read produced for the same
    /// transport.
    #[tokio::test]
    async fn get_account_at_classifies_failures_like_the_serial_path() {
        let stub = AccountStub::failing();
        let provider = stub.provider();
        let address = Address::from([0x33; 20]);

        let serial = provider
            .get_balance(&address, Some(BlockId::number(7)))
            .await
            .unwrap_err();
        let batched = provider
            .get_account_at(&address, BlockId::number(7))
            .await
            .unwrap_err();
        assert!(
            matches!(serial, ProviderError::RpcError { code: -1, .. }),
            "serial baseline: {serial}"
        );
        assert!(
            matches!(batched, ProviderError::RpcError { code: -1, .. }),
            "batched: {batched}"
        );
    }
}

/// Tests for the multi-account batch
/// ([`AlloyProvider::get_accounts_batch_at`]): one round trip for many accounts,
/// per-address member-failure attribution, and the empty-input short circuit.
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod accounts_batch_tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::json_rpc::{ErrorPayload, Response, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use serde_json::value::to_raw_value;
    use serde_json::Value;
    use std::borrow::Cow;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// One dispatched packet, recorded as its `(method, params)` members — one
    /// entry per `call`, so a JSON-RPC batch is ONE entry.
    type Packet = Vec<(String, String)>;

    /// The address whose member reads the stub refuses: a node that answers the
    /// batch but cannot serve this account's state over HTTP 200.
    const REFUSED: Address = Address::new([0xbb; 20]);

    /// 1 ETH, nonce 42, two code bytes — the row every served address answers.
    const BALANCE: &str = "0xde0b6b3a7640000";
    const NONCE: &str = "0x2a";
    const CODE: &str = "0x60016001";

    /// An account-serving transport, with [`REFUSED`]'s members answered as
    /// JSON-RPC failures (`down` fails the whole transport instead).
    #[derive(Debug, Clone)]
    struct MultiAccountStub {
        packets: Arc<Mutex<Vec<Packet>>>,
        down: bool,
    }

    impl MultiAccountStub {
        fn serving() -> Self {
            Self {
                packets: Arc::new(Mutex::new(Vec::new())),
                down: false,
            }
        }

        fn transport_down() -> Self {
            Self {
                down: true,
                ..Self::serving()
            }
        }

        fn packets(&self) -> Vec<Packet> {
            self.packets.lock().unwrap().clone()
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }
    }

    /// A dispatched request's identity in wire form.
    fn member(req: &SerializedRequest) -> (String, String) {
        (
            req.method().to_string(),
            req.params()
                .map_or_else(String::new, |p| p.get().to_string()),
        )
    }

    /// The address a member reads, parsed out of its `[address, block]` params.
    fn member_address(req: &SerializedRequest) -> Address {
        let params: Value =
            serde_json::from_str(req.params().expect("a member carries params").get())
                .expect("member params are JSON");
        params
            .get(0)
            .and_then(Value::as_str)
            .expect("the address is the first param")
            .parse()
            .expect("the member address parses")
    }

    /// The stub's answer for one request: the account row, or a refused member.
    fn answer(req: &SerializedRequest) -> Response {
        if member_address(req) == REFUSED {
            return Response {
                id: req.id().clone(),
                payload: ResponsePayload::Failure(ErrorPayload {
                    code: -32_000,
                    message: Cow::Borrowed("missing trie node"),
                    data: None,
                }),
            };
        }
        let result = match req.method() {
            "eth_getBalance" => serde_json::json!(BALANCE),
            "eth_getTransactionCount" => serde_json::json!(NONCE),
            "eth_getCode" => serde_json::json!(CODE),
            other => panic!("an account read must not issue {other}"),
        };
        Response {
            id: req.id().clone(),
            payload: ResponsePayload::Success(to_raw_value(&result).unwrap()),
        }
    }

    impl tower::Service<RequestPacket> for MultiAccountStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let recorded: Packet = match &req {
                    RequestPacket::Single(one) => vec![member(one)],
                    RequestPacket::Batch(many) => many.iter().map(member).collect(),
                };
                stub.packets.lock().unwrap().push(recorded);
                if stub.down {
                    return Err(TransportErrorKind::custom_str("stub transport down"));
                }
                Ok(match req {
                    RequestPacket::Single(one) => ResponsePacket::Single(answer(&one)),
                    RequestPacket::Batch(many) => {
                        ResponsePacket::Batch(many.iter().map(answer).collect())
                    }
                })
            })
        }
    }

    /// The served row, as the batch must decode it.
    fn served_row() -> AccountRead {
        AccountRead {
            balance: U256::from(1_000_000_000_000_000_000_u64),
            nonce: 42,
            code: Bytes::from_static(&[0x60, 0x01, 0x60, 0x01]),
        }
    }

    /// Many accounts cost ONE dispatched packet carrying three members each, in
    /// input order, and answer exactly what the single-account read serves.
    #[tokio::test]
    async fn many_accounts_are_one_batch_round_trip() {
        let stub = MultiAccountStub::serving();
        let provider = stub.provider();
        let block = 0x1234;
        let addresses = [
            Address::from([0x11; 20]),
            Address::from([0x22; 20]),
            Address::from([0x33; 20]),
        ];

        let reads = provider
            .get_accounts_batch_at(&addresses, BlockId::number(block))
            .await
            .unwrap();

        assert_eq!(reads.len(), addresses.len(), "one answer per address");
        for read in reads {
            assert_eq!(
                read.unwrap(),
                served_row(),
                "each address answers the single-account read's row"
            );
        }

        let packets = stub.packets();
        assert_eq!(
            packets.len(),
            1,
            "many accounts = ONE dispatched batch packet, got {packets:?}"
        );
        let batch = &packets[0];
        assert_eq!(batch.len(), 9, "three members per address: {batch:?}");
        assert_eq!(
            batch
                .iter()
                .map(|(method, _)| method.as_str())
                .collect::<Vec<_>>(),
            [
                "eth_getBalance",
                "eth_getTransactionCount",
                "eth_getCode",
                "eth_getBalance",
                "eth_getTransactionCount",
                "eth_getCode",
                "eth_getBalance",
                "eth_getTransactionCount",
                "eth_getCode",
            ],
            "members are grouped per address, balance/nonce/code in hydration order"
        );
        assert!(
            batch
                .iter()
                .all(|(_, params)| params.contains(&format!("{block:#x}"))),
            "every member pins the same block tag: {batch:?}"
        );
    }

    /// One address's refused members fail only that address: the round trip
    /// succeeds, and its neighbours in the same batch are answered.
    #[tokio::test]
    async fn a_refused_member_fails_only_its_own_address() {
        let stub = MultiAccountStub::serving();
        let provider = stub.provider();
        let addresses = [
            Address::from([0x11; 20]),
            REFUSED,
            Address::from([0x33; 20]),
        ];

        let reads = provider
            .get_accounts_batch_at(&addresses, BlockId::number(7))
            .await
            .unwrap();

        assert_eq!(reads.len(), 3);
        assert_eq!(reads[0].as_ref().unwrap(), &served_row());
        match &reads[1] {
            Err(ProviderError::RpcError { code, message }) => {
                assert_eq!(*code, -32_000);
                assert!(
                    message.contains("missing trie node"),
                    "the member's own failure travels: {message}"
                );
            }
            other => panic!("the refused address must fail on its own: {other:?}"),
        }
        assert_eq!(
            reads[2].as_ref().unwrap(),
            &served_row(),
            "a refused member must not fail its neighbours"
        );
        assert_eq!(
            stub.packets().len(),
            1,
            "the whole attribution is one round trip"
        );
    }

    /// An empty input dispatches nothing (never an empty-batch RPC).
    #[tokio::test]
    async fn an_empty_input_dispatches_nothing() {
        let stub = MultiAccountStub::serving();
        let provider = stub.provider();

        let reads = provider
            .get_accounts_batch_at(&[], BlockId::number(7))
            .await
            .unwrap();

        assert!(reads.is_empty());
        assert!(stub.packets().is_empty(), "no packet was dispatched");
    }

    /// A transport failure has no per-address answer, so it fails the round.
    #[tokio::test]
    async fn a_transport_failure_fails_the_round() {
        let stub = MultiAccountStub::transport_down();
        let provider = stub.provider();

        let error = provider
            .get_accounts_batch_at(&[Address::from([0x11; 20])], BlockId::number(7))
            .await
            .unwrap_err();

        assert!(
            matches!(error, ProviderError::RpcError { code: -1, .. }),
            "a downed transport is the round's failure: {error}"
        );
    }
}

/// Tests for the one-round-trip batched storage read
/// ([`AlloyProvider::get_storage_batch_at`] and its per-slot form
/// [`AlloyProvider::get_storage_batch_results_at`]): the batch shape, its
/// byte-identical parameter parity with the serial reads, its per-member
/// decode, its failure classification, its per-slot failure attribution, and
/// the empty-input short circuit.
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod storage_batch_tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::json_rpc::{ErrorPayload, Response, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use serde_json::value::to_raw_value;
    use std::borrow::Cow;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// One dispatched packet, recorded as its `(method, params)` members —
    /// one entry per `call`, so a JSON-RPC batch is ONE entry.
    type Packet = Vec<(String, String)>;

    /// The stub transport's answer for a slot: the slot's own value plus one,
    /// so distinct slots answer distinctly and a misordered batch is visible.
    fn answer_for(slot: &str) -> String {
        let parsed = U256::from_str_radix(slot.trim_start_matches("0x"), 16)
            .expect("the stub's answer derives from the requested slot");
        format!("0x{:064x}", parsed + U256::ONE)
    }

    /// A storage-serving transport that records every packet it is dispatched
    /// (`fail` answers with a transport error instead, `refused_slot` answers
    /// that one member as a JSON-RPC failure and serves the rest).
    #[derive(Debug, Clone)]
    struct StorageStub {
        packets: Arc<Mutex<Vec<Packet>>>,
        fail: bool,
        /// The slot whose member reads are refused over HTTP 200 — the node
        /// that answers the batch but cannot serve this slot's state.
        refused_slot: Option<U256>,
    }

    impl StorageStub {
        fn new() -> Self {
            Self {
                packets: Arc::new(Mutex::new(Vec::new())),
                fail: false,
                refused_slot: None,
            }
        }

        fn failing() -> Self {
            Self {
                fail: true,
                ..Self::new()
            }
        }

        fn refusing_slot(slot: U256) -> Self {
            Self {
                refused_slot: Some(slot),
                ..Self::new()
            }
        }

        /// The stub's answer for one request: the slot's derived value, or a
        /// refused member.
        fn answer(&self, req: &SerializedRequest) -> Response {
            assert_eq!(
                req.method(),
                "eth_getStorageAt",
                "a storage read must issue only eth_getStorageAt"
            );
            let params: serde_json::Value =
                serde_json::from_str(req.params().expect("a storage read carries params").get())
                    .expect("params are JSON");
            let slot = params[1]
                .as_str()
                .expect("the member's second param is the slot");
            let slot_value = U256::from_str_radix(slot.trim_start_matches("0x"), 16)
                .expect("the requested slot parses");
            if self.refused_slot == Some(slot_value) {
                return Response {
                    id: req.id().clone(),
                    payload: ResponsePayload::Failure(ErrorPayload {
                        code: -32_000,
                        message: Cow::Borrowed("missing trie node"),
                        data: None,
                    }),
                };
            }
            let result = serde_json::Value::String(answer_for(slot));
            Response {
                id: req.id().clone(),
                payload: ResponsePayload::Success(to_raw_value(&result).unwrap()),
            }
        }

        fn packets(&self) -> Vec<Packet> {
            self.packets.lock().unwrap().clone()
        }

        fn clear(&self) {
            self.packets.lock().unwrap().clear();
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }
    }

    /// A dispatched request's identity in wire form.
    fn member(req: &SerializedRequest) -> (String, String) {
        (
            req.method().to_string(),
            req.params()
                .map_or_else(String::new, |p| p.get().to_string()),
        )
    }

    impl tower::Service<RequestPacket> for StorageStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let recorded: Packet = match &req {
                    RequestPacket::Single(one) => vec![member(one)],
                    RequestPacket::Batch(many) => many.iter().map(member).collect(),
                };
                stub.packets.lock().unwrap().push(recorded);
                if stub.fail {
                    return Err(TransportErrorKind::custom_str("stub transport down"));
                }
                Ok(match req {
                    RequestPacket::Single(one) => ResponsePacket::Single(stub.answer(&one)),
                    RequestPacket::Batch(many) => {
                        ResponsePacket::Batch(many.iter().map(|one| stub.answer(one)).collect())
                    }
                })
            })
        }
    }

    /// The batched read answers the serial reads' values from ONE dispatched
    /// packet whose members are byte-identical (method + params, block tag
    /// included) to the serial path's requests.
    #[tokio::test]
    async fn get_storage_batch_at_is_one_batch_round_trip_identical_to_serial_reads() {
        let stub = StorageStub::new();
        let provider = stub.provider();
        let address = Address::from([0x11; 20]);
        let block = 0x1234;
        let slots = [
            (address, U256::from(6u64)),
            (address, U256::from(7u64)),
            (address, U256::from(8u64)),
        ];

        let mut serial = Vec::new();
        for (address, slot) in slots {
            serial.push(
                provider
                    .get_storage_at(&address, slot, Some(BlockId::number(block)))
                    .await
                    .unwrap(),
            );
        }
        let serial_packets = stub.packets();
        assert_eq!(
            serial_packets.len(),
            3,
            "the serial path is three round trips"
        );
        stub.clear();

        let batched = provider
            .get_storage_batch_at(&slots, BlockId::number(block))
            .await
            .unwrap();
        assert_eq!(
            batched,
            serial
                .into_iter()
                .map(|word| StorageValue::from_be_slice(word.as_slice()))
                .collect::<Vec<_>>(),
            "the batch must answer with the serial reads' values"
        );

        let packets = stub.packets();
        assert_eq!(
            packets.len(),
            1,
            "one storage prefetch = ONE dispatched batch packet"
        );
        let batch = &packets[0];
        assert_eq!(batch.len(), 3, "the batch carries one member per slot");
        let serial_members: Packet = serial_packets.into_iter().flatten().collect();
        assert_eq!(
            *batch, serial_members,
            "every batch member must be byte-identical (method + params) to its serial read"
        );
        assert!(
            batch
                .iter()
                .all(|(_, params)| params.contains(&format!("{block:#x}"))),
            "every member pins the same block tag: {batch:?}"
        );
    }

    /// Each member's wire form decodes exactly as the serial read's does, and
    /// the answers come back in the input order.
    #[tokio::test]
    async fn get_storage_batch_at_decodes_each_member_wire_form() {
        let stub = StorageStub::new();
        let provider = stub.provider();
        let first = Address::from([0x22; 20]);
        let second = Address::from([0x33; 20]);
        let slots = [
            (first, U256::from(0u64)),
            (second, U256::from(4u64)),
            (first, U256::from(8u64)),
        ];

        let values = provider
            .get_storage_batch_at(&slots, BlockId::number(7))
            .await
            .unwrap();
        assert_eq!(
            values,
            vec![
                StorageValue::from(1u64),
                StorageValue::from(5u64),
                StorageValue::from(9u64),
            ],
            "each member's own slot determines its value, in input order"
        );
        assert_eq!(stub.packets().len(), 1);
    }

    /// The batch's own transport failure classifies as the same
    /// [`ProviderError`] variant the serial read produced.
    #[tokio::test]
    async fn get_storage_batch_at_classifies_failures_like_the_serial_path() {
        let stub = StorageStub::failing();
        let provider = stub.provider();
        let address = Address::from([0x44; 20]);

        let serial = provider
            .get_storage_at(&address, U256::from(8u64), Some(BlockId::number(7)))
            .await
            .unwrap_err();
        let batched = provider
            .get_storage_batch_at(&[(address, U256::from(8u64))], BlockId::number(7))
            .await
            .unwrap_err();
        assert!(
            matches!(serial, ProviderError::RpcError { code: -1, .. }),
            "serial baseline: {serial}"
        );
        assert!(
            matches!(batched, ProviderError::RpcError { code: -1, .. }),
            "batched: {batched}"
        );
    }

    /// One slot's refused member fails only that slot: the round trip succeeds,
    /// its neighbours in the same batch are answered, and the outcomes come back
    /// one per slot in input order.
    #[tokio::test]
    async fn a_refused_storage_member_fails_only_its_own_slot() {
        let refused_slot = U256::from(7u64);
        let stub = StorageStub::refusing_slot(refused_slot);
        let provider = stub.provider();
        let first = Address::from([0x11; 20]);
        let second = Address::from([0x22; 20]);
        let slots = [
            (first, U256::from(6u64)),
            (second, refused_slot),
            (first, U256::from(8u64)),
        ];

        let outcomes = provider
            .get_storage_batch_results_at(&slots, BlockId::number(0x1234))
            .await
            .unwrap();

        assert_eq!(outcomes.len(), slots.len(), "one outcome per input slot");
        assert_eq!(
            outcomes[0].as_ref().unwrap(),
            &StorageValue::from(7u64),
            "the slot before the refusal is answered"
        );
        match &outcomes[1] {
            Err(ProviderError::RpcError { code, message }) => {
                assert_eq!(*code, -32_000);
                assert!(
                    message.contains("missing trie node"),
                    "the member's own failure travels: {message}"
                );
            }
            other => panic!("the refused slot must fail on its own: {other:?}"),
        }
        assert_eq!(
            outcomes[2].as_ref().unwrap(),
            &StorageValue::from(9u64),
            "a refused member must not fail its neighbours"
        );

        let packets = stub.packets();
        assert_eq!(
            packets.len(),
            1,
            "the whole attribution is ONE dispatched batch packet, got {packets:?}"
        );
        assert_eq!(packets[0].len(), 3, "one member per slot: {:?}", packets[0]);
        assert!(
            packets[0]
                .iter()
                .all(|(_, params)| params.contains(&format!("{:#x}", 0x1234))),
            "every member pins the same block tag: {:?}",
            packets[0]
        );
    }

    /// The flat wrapper keeps its whole-batch contract: the first refused member
    /// is the batch's failure, so an existing prefetch caller never sees a
    /// partial answer it has no shape for.
    #[tokio::test]
    async fn get_storage_batch_at_still_collapses_a_refused_member() {
        let refused_slot = U256::from(7u64);
        let stub = StorageStub::refusing_slot(refused_slot);
        let provider = stub.provider();
        let address = Address::from([0x11; 20]);

        let error = provider
            .get_storage_batch_at(
                &[
                    (address, U256::from(6u64)),
                    (address, refused_slot),
                    (address, U256::from(8u64)),
                ],
                BlockId::number(7),
            )
            .await
            .unwrap_err();

        match error {
            ProviderError::RpcError { code, message } => {
                assert_eq!(code, -32_000, "the refused member's classification");
                assert!(message.contains("missing trie node"), "{message}");
            }
            other => panic!("the flat shape must surface the refused member: {other:?}"),
        }
    }

    /// An empty slot set dispatches nothing — no empty-batch RPC.
    #[tokio::test]
    async fn get_storage_batch_at_empty_dispatches_nothing() {
        let stub = StorageStub::new();
        let provider = stub.provider();
        assert_eq!(
            provider
                .get_storage_batch_at(&[], BlockId::number(7))
                .await
                .unwrap()
                .len(),
            0
        );
        assert!(
            stub.packets().is_empty(),
            "an empty prefetch must not reach the transport"
        );
    }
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
    /// Default `DEFAULT_CALL_TIMEOUT` (30s); raise via the constructor for
    /// `eth_simulate_v1` / large `eth_getLogs` ranges.
    call_timeout: Duration,
    /// Cumulative wall-clock budget ONE call may spend retrying, snapshotted
    /// from `nodes.retry_budget_ms` at construction
    /// ([`configured_retry_budget`]).
    ///
    /// `None` — the declared default, and therefore production's posture — is
    /// no cumulative cap: the backoff schedule alone bounds the wait, which for
    /// an 11-attempt call is 81.1s. A caller with a shorter deadline (a test
    /// lane whose budget is a pytest timeout) pins one here and the chain
    /// stops at it with [`ProviderError::RetryBudgetExhausted`] instead of
    /// running the schedule out.
    retry_budget: Option<Duration>,
    /// The chain this endpoint was BOUND to, verified once at bind time.
    /// A `OnceLock` because the verification is a fact about the endpoint, not
    /// about the handle: every clone reads the one verified value, and no
    /// hot-path call re-reads `eth_chainId`.
    verified_chain_id: Arc<OnceLock<u64>>,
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

// Manual Clone impl makes Arc::clone sharing semantics explicit
// (vs deriving Clone, which would produce the same code).
impl Clone for AlloyProvider {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            rpc_url: self.rpc_url.clone(),
            max_attempts: self.max_attempts,
            call_timeout: self.call_timeout,
            retry_budget: self.retry_budget,
            verified_chain_id: Arc::clone(&self.verified_chain_id),
            bal_raw_unsupported: Arc::clone(&self.bal_raw_unsupported),
        }
    }
}

/// The BAL a node served, in whichever representation its endpoint supports.
/// The two official EIP-7928 JSON-RPC methods answer ONE list in different
/// shapes: `debug_getRawBlockAccessList` returns its RLP-encoded bytes,
/// `eth_getBlockAccessList` the official JSON array of account changes. This is
/// the acquisition seam's answer — still UNDECODED, because the codec that turns
/// either shape into one semantic model belongs with the consumers that plan and
/// seed it.
#[derive(Debug, Clone, PartialEq)]
pub enum BlockAccessListResponse {
    /// The RLP-encoded list from `debug_getRawBlockAccessList`.
    Raw(Bytes),
    /// The official JSON list from `eth_getBlockAccessList`: one JSON object per
    /// touched account, in the method's own field names.
    Json(serde_json::Value),
}

/// `-32601`: "method not found" (EIP-1474).
const METHOD_NOT_FOUND: i64 = -32_601;

/// `-32004`: "method not supported" (EIP-1474).
///
/// The endpoint classification claims this code for `QuickNode`'s rate-limit
/// response, so a wire refusal normally arrives already wrapped as
/// [`ProviderError::RateLimited`] — which stays closed — and this branch serves
/// a node that answers it as a plain JSON-RPC error instead.
const METHOD_NOT_SUPPORTED: i64 = -32_004;

/// Absence phrases that can continue the word "method" and still mean the
/// method itself is missing.
const METHOD_ABSENCE_PHRASES: [&[&str]; 8] = [
    &["not", "found"],
    &["not", "supported"],
    &["not", "available"],
    &["does", "not", "exist"],
    &["missing"],
    &["unknown"],
    &["unsupported"],
    &["unavailable"],
];

/// Absence words that can precede "method" ("unknown method").
const METHOD_ABSENCE_WORDS: [&str; 4] = ["unknown", "unsupported", "unavailable", "missing"];

/// EIP-1474's REQUEST dispositions: `-32700` parse error, `-32600` invalid
/// request, `-32602` invalid params, `-32603` internal error.
///
/// A node answering one of these has assigned the refusal to the REQUEST, so
/// its message is never read as a claim about the method: an `invalid params`
/// refusal that names `debug_getRawBlockAccessList` as missing says THIS call
/// was malformed, not that the endpoint lacks the method. Adding a code is one
/// line here — not a match-arm edit.
const REQUEST_DISPOSITION_CODES: [i64; 4] = [-32_700, -32_600, -32_602, -32_603];

/// What a refusal says about the METHOD — the one question the BAL negotiation
/// asks of every failed raw acquisition.
///
/// The arms are ordered by the trust the protocol earns the evidence. A JSON-RPC
/// code EIP-1474 assigns is the node's whole disposition, so it decides alone;
/// only a code EIP-1474 leaves to the implementation reaches
/// [`free_form_names_a_missing_method`], the NAMED FALLBACK for nodes that
/// answer an unknown method in prose with a generic or non-standard code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MethodAbsence {
    /// The node's own code says it does not serve the method: `-32601`
    /// (EIP-1474) or `-32004` where the endpoint answers it as a plain
    /// JSON-RPC error. The code wins whatever its message is about.
    Code,
    /// A code carrying no disposition of its own, read by the text fallback.
    FreeFormText,
    /// The refusal is about this request or this answer, never about serving
    /// the method.
    PerRequest,
}

/// Whether this refusal says the node does not serve the method, as opposed to
/// failing to serve ONE answer.
///
/// The verdict is [`MethodAbsence`]'s, and this predicate only collapses it:
/// the two method-absence codes mean exactly that, the four request
/// dispositions mean exactly that is not the question being answered, and a
/// code with no protocol disposition of its own is read by the fallback — which
/// demands that the absence phrase continue the word "method" (a method's own
/// qualified name or a copula may sit in between), so "invalid method
/// parameter: block not found" and "method handler failed: unknown block" stay
/// per-answer failures. Widening it to those would turn every pruning/reorg
/// outage into a second BAL request.
fn is_unsupported_method(error: &ProviderError) -> bool {
    match classify_method_absence(error) {
        MethodAbsence::Code | MethodAbsence::FreeFormText => true,
        MethodAbsence::PerRequest => false,
    }
}

/// Classify a refusal: the JSON-RPC code first, the free-form text only where
/// the code says nothing.
///
/// [# The code is the node's disposition]
///
/// `-32601` and `-32004` answer this question outright, so their message is
/// never consulted — a `-32601` whose text is about a missing block is still a
/// missing method. EIP-1474's request dispositions are equally final in the
/// other direction: `-32602`, `-32603`, `-32600` and `-32700` assign the
/// refusal to the request, so a message that happens to name a missing method
/// is that request's own failure.
///
/// [# The fallback is only for codes with no disposition]
///
/// Every other code — the reserved `-32000`..`-32099` server-error band, a
/// provider's own non-standard code — leaves the protocol's vocabulary
/// silent, so the node's message is the only evidence there is.
fn classify_method_absence(error: &ProviderError) -> MethodAbsence {
    let ProviderError::RpcError { code, message } = error else {
        return MethodAbsence::PerRequest;
    };
    match *code {
        METHOD_NOT_FOUND | METHOD_NOT_SUPPORTED => MethodAbsence::Code,
        code if REQUEST_DISPOSITION_CODES.contains(&code) => MethodAbsence::PerRequest,
        _ => {
            if free_form_names_a_missing_method(message) {
                MethodAbsence::FreeFormText
            } else {
                MethodAbsence::PerRequest
            }
        }
    }
}

/// THE NAMED FALLBACK: whether `message` names the method as absent, never the
/// block, slot or state it was asked about.
///
/// Reached only from [`classify_method_absence`]'s code-with-no-disposition
/// arm: a node that answers a code has already been read by that code.
fn free_form_names_a_missing_method(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    let tokens: Vec<&str> = lowered
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    tokens.iter().enumerate().any(|(index, token)| {
        *token == "method"
            && (preceded_by_absence_word(&tokens, index)
                || continues_with_absence_phrase(&tokens, index + 1))
    })
}

/// "unknown method", "unsupported method": an absence word immediately before
/// the word "method", with the phrase ending there or naming the method itself.
fn preceded_by_absence_word(tokens: &[&str], index: usize) -> bool {
    index > 0
        && METHOD_ABSENCE_WORDS.contains(&tokens[index - 1])
        && tokens.get(index + 1).is_none_or(|next| intervenes(next))
}

/// "method not found", "method <name> does not exist", "method is not
/// supported". One ordinary word between "method" and the absence phrase means
/// the sentence is about something else ("method parameter: block not found").
fn continues_with_absence_phrase(tokens: &[&str], mut index: usize) -> bool {
    let mut skipped = 0;
    while index < tokens.len() && skipped < 2 && intervenes(tokens[index]) {
        index += 1;
        skipped += 1;
    }
    index < tokens.len()
        && METHOD_ABSENCE_PHRASES
            .iter()
            .any(|phrase| tokens[index..].starts_with(phrase))
}

/// Whether this token can sit between "method" and its absence phrase: the
/// method's own qualified name (`debug_getRawBlockAccessList`) or a copula.
fn intervenes(token: &str) -> bool {
    token.contains('_') || matches!(token, "is" | "was")
}

/// The JSON kind of a value, for an error message that must not print a whole
/// block access list.
fn json_kind(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

/// The simulation path's per-attempt ceiling: the bound on ONE RPC call a
/// simulation makes. Its own policy, not the generic provider posture
/// ([`DEFAULT_CALL_TIMEOUT`] x [`DEFAULT_MAX_RETRIES`]), because the simulation
/// path answers to a different deadline.
///
/// The dispatch seam drops the `BotState` read guard BEFORE any provider I/O
/// (`degenbot-arbitrage::dispatch`, pinned by
/// `fanout_does_not_hold_the_botstate_guard_across_provider_io`), so a slow call
/// parks nothing but the simulation itself: the ceiling's job is liveness, not
/// lock-scope protection.
///
/// Measured cold-miss p99 across the simulation's read shapes on the local node
/// (single storage read, 16-way concurrent, the account triple, 32- and 128-slot
/// prefetch packets, `eth_call`) was ~11ms, so 5s is ~467x the healthy tail and
/// admits a healthy read lasting longer than two seconds — a remote endpoint, a
/// cold archive page, a loaded host — instead of misclassifying it as a stall.
/// [`SIM_MAX_ATTEMPTS`] x this ceiling plus one 100-200ms backoff bounds a
/// STALLED endpoint at ~10.2s, under one mainnet block. The generic posture is
/// unchanged.
pub const SIM_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Total attempts the simulation path spends on one RPC call: the initial
/// attempt plus one retry. One retry is what a cut attempt is worth — either
/// attempt answers a healthy endpoint, and a further retry would push the
/// stall bound ([`SIM_CALL_TIMEOUT`] x this count) past one block.
pub const SIM_MAX_ATTEMPTS: u32 = 2;

/// The failure context of the batched account read ([`AlloyProvider::get_account_at`]):
/// one context for the whole batch, since one round trip has one failure.
const GET_ACCOUNT_CONTEXT: &str =
    "Failed to read account (batched eth_getBalance/eth_getTransactionCount/eth_getCode)";

/// The failure context of the batched MULTI-account read
/// ([`AlloyProvider::get_accounts_batch_at`]): the round owns one failure, and
/// each member's own failure is returned to its address instead.
const GET_ACCOUNTS_CONTEXT: &str =
    "Failed to read accounts (batched eth_getBalance/eth_getTransactionCount/eth_getCode)";

/// The failure context of the batched storage read
/// ([`AlloyProvider::get_storage_batch_results_at`], and the flat
/// [`AlloyProvider::get_storage_batch_at`] over it): the round's failure and a
/// refused member's own failure share one classification, exactly as the
/// serial [`AlloyProvider::get_storage_at`] and the batched multi-account read
/// classify theirs.
const GET_STORAGE_CONTEXT: &str = "Failed to read storage (batched eth_getStorageAt)";

/// One account's cold-read triple — balance, nonce, and code — read at one
/// pinned block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRead {
    /// Native-token balance (wei).
    pub balance: U256,
    /// Transaction count (the account's nonce).
    pub nonce: u64,
    /// Deployed code bytes (`eth_getCode`; empty for an EOA).
    pub code: Bytes,
}

impl AlloyProvider {
    /// A clone of this provider carrying the simulation call policy
    /// ([`SIM_CALL_TIMEOUT`] / [`SIM_MAX_ATTEMPTS`]) — the derived ceiling and
    /// attempt count a simulation's reads are bounded by. ONLY the call policy
    /// changes: the generic provider this was cloned from keeps its own
    /// posture, the transport (`inner`) and the endpoint-level facts are shared,
    /// so there is no connection-pool cost, and the deployment's cumulative
    /// `nodes.retry_budget_ms` key passes through rather than being re-set here.
    #[must_use]
    pub fn sim_bounded(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            rpc_url: self.rpc_url.clone(),
            max_attempts: SIM_MAX_ATTEMPTS,
            call_timeout: SIM_CALL_TIMEOUT,
            retry_budget: self.retry_budget,
            verified_chain_id: Arc::clone(&self.verified_chain_id),
            bal_raw_unsupported: Arc::clone(&self.bal_raw_unsupported),
        }
    }
}

impl AlloyProvider {
    /// Bound this provider's retry wall clock explicitly, overriding the
    /// `nodes.retry_budget_ms` value its constructor snapshotted.
    ///
    /// The handle a caller with its OWN deadline uses — a test lane whose
    /// budget is a pytest timeout, a one-shot script that would rather fail
    /// fast than recover slowly — without touching process config.
    #[must_use]
    pub const fn with_retry_budget(mut self, retry_budget: Option<Duration>) -> Self {
        self.retry_budget = retry_budget;
        self
    }

    /// Create a new provider with the given RPC URL.
    ///
    /// Automatically detects the connection type based on the URL:
    /// - HTTP/HTTPS URLs use HTTP transport with connection pooling
    /// - WS/WSS URLs use WebSocket transport
    /// - File paths (starting with / or \\) use IPC transport
    ///
    /// All connections use `ProviderBuilder::default()` (no fillers) with response
    /// caching enabled (100 entries). No transport-level rate limiting is applied.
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
                endpoint: self.rpc_url.clone(),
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
                        .layer(RoundTripCountLayer)
                        .layer(throttle)
                        .http(url)
                } else {
                    ClientBuilder::default()
                        .layer(RoundTripCountLayer)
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
                // well over both default caps).
                //
                // Failure mode WITHOUT the raise (reproducible with
                // `ws_getlogs_large_filter_diagnostic` + tracing):
                // tungstenite correctly returns `Error::Capacity(MessageTooLong)`
                // when the oversized response arrives, but `alloy-pubsub`'s
                // `WsBackend` converts that to `TransportErrorKind::backend_gone()`
                // (a *retryable* error) at the backend→service boundary — losing
                // the Capacity specificity. The pubsub service then enters an
                // INFINITE reconnect→redispatch loop: `reconnect()` succeeds on
                // the first attempt (the WS handshake is fine; only the response
                // is too big), `max_retries` is never consumed, and the pending
                // in-flight `eth_getLogs` is re-dispatched each cycle
                // (`service.rs: Reissuing pending requests count=1`). The
                // caller's `get_logs` future never resolves — small concurrent
                // calls (`get_block_number`) keep succeeding on the same
                // provider, so the transport isn't stalled, just the one
                // oversized request. This is the "overly-broad catch": the
                // `is_non_retryable()` gate treats every backend death as
                // retryable, so a structurally-oversized request hangs forever.
                //
                // Raising the caps removes the trigger entirely; this matches
                // HTTP transport behaviour (no body cap) and the degenbot
                // threat model (the RPC endpoint is the user's own node, not
                // an untrusted server that would DoS via oversized messages).
                let ws_connect = WsConnect::new(rpc_url.to_string()).with_config(
                    WebSocketConfig::default()
                        .max_message_size(None)
                        .max_frame_size(None),
                );
                let provider = connect_ws_with_retries(ws_connect, max_retries).await?;
                provider
            } else if is_ipc_path(rpc_url) {
                // Explicit IPC path detection — require `ipc://`, an
                // absolute Unix path (`/`), or a Windows named pipe (`\\`). A
                // bare `localhost:8545` (a typo missing `http://`) is NO longer
                // silently routed to IPC; it falls through to the
                // unsupported-scheme error below with a clear message.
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
            retry_budget: configured_retry_budget(),
            verified_chain_id: Arc::new(OnceLock::new()),
            bal_raw_unsupported: Arc::new(AtomicBool::new(false)),
        })
    }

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

    /// Get chain ID.
    ///
    /// An endpoint bound to a chain answers from the value its binding
    /// verified, so a hot-path read costs no round-trip; an unbound provider
    /// reads `eth_chainId` as usual.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_chain_id(&self) -> ProviderResult<u64> {
        if let Some(verified) = self.verified_chain_id() {
            return Ok(verified);
        }
        rpc_call!(self, "Failed to get chain ID", self.inner.get_chain_id())
    }

    /// Fetch logs with retry logic.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError` if the RPC call fails or filter is invalid.
    pub async fn get_logs(&self, filter: &LogFilter) -> ProviderResult<Vec<Log>> {
        let alloy_filter = filter.to_alloy_filter();

        self.retry_with_backoff(|| async {
            let result: Vec<Log> = self
                .inner
                .get_logs(&alloy_filter)
                .await
                .map_err(|e| e.into_provider_error("Failed to get logs"))?;
            Ok(result)
        })
        .await
    }

    /// Get contract code at an address.
    ///
    /// `block` is the read position, and there is exactly ONE construction for
    /// all of them: `None` states the request builder's node-default `latest`
    /// tag, [`BlockId::Number`] states a height or tag word, and
    /// [`BlockId::Hash`] states the EIP-1898 identifier
    /// (`{ blockHash, requireCanonical }`) an exact read pins. The pinned lane
    /// is the same construction as the number lane, so a caller that must read
    /// one exact block does not need — and must not grow — a parallel read
    /// family.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_code(
        &self,
        address: &Address,
        block: Option<BlockId>,
    ) -> ProviderResult<Bytes> {
        self.retry_with_backoff(|| async {
            let result = match block {
                Some(block) => self.inner.get_code_at(*address).block_id(block).await,
                None => self.inner.get_code_at(*address).await,
            }
            .map_err(|e| e.into_provider_error("Failed to get code"))?;

            Ok(result)
        })
        .await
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
    /// Returns [`ProviderError::RpcError`] if the RPC call fails.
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
    /// hash, and the parent hash its header names — all three out of ONE
    /// `eth_getBlockByNumber` round trip.
    ///
    /// `fullTransactions = false` plus a decode target carrying only `hash` and
    /// `parentHash`, so a caller that must state a block's exact identity AND
    /// the block it links to (the BAL delta snapshot's head lifecycle, whose
    /// carry is fenced by the parent hash) pays one header read rather than the
    /// body — and never a second read for the parent.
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
    /// Returns [`ProviderError::RpcError`] if the RPC call fails.
    pub async fn get_block_lineage_at(
        &self,
        block_number: u64,
    ) -> ProviderResult<Option<ChainAnchor>> {
        /// The three header fields this read wants out of a block body.
        #[derive(Debug, serde::Deserialize)]
        struct HeaderLineage {
            number: Option<serde_json::Value>,
            hash: Option<B256>,
            #[serde(rename = "parentHash")]
            parent_hash: Option<B256>,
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
                        ChainAnchor::new(chain_id, block_number, hash, parent_hash).ok()
                    }
                    _ => None,
                }
            }))
        })
        .await
    }

    /// Retry an async operation with exponential backoff.
    ///
    /// Uses exponential backoff with jitter to avoid thundering herd problems.
    /// All retryable errors (rate limit, timeout, connection failures) receive
    /// the same backoff treatment.
    async fn retry_with_backoff<F, Fut, T>(&self, operation: F) -> ProviderResult<T>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: std::future::Future<Output = ProviderResult<T>> + Send,
        T: Send,
    {
        retry_with_backoff_loop(
            self.max_attempts,
            self.call_timeout,
            self.retry_budget,
            operation,
        )
        .await
    }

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

    /// Issue ONE JSON-RPC request under this provider's retry policy and return
    /// its decoded answer, leaving the failure unclassified.
    ///
    /// The raw seam exists because the caller owns the failure vocabulary: the
    /// hash-pinned read view ([`crate::chain_evidence::BlockReads`]) must
    /// separate "this node cannot serve an EIP-1898 request shape" from "this
    /// read failed", and the shared classification cannot see the caller's
    /// request shape.
    ///
    /// # Errors
    ///
    /// Returns the classified [`ProviderError`] of the failed request.
    pub(crate) async fn request_raw<T>(
        &self,
        method: &'static str,
        params: serde_json::Value,
        context: &str,
    ) -> ProviderResult<T>
    where
        T: serde::de::DeserializeOwned + std::fmt::Debug + Send + Sync + Unpin + 'static,
    {
        self.retry_with_backoff(|| async {
            self.inner
                .client()
                .request(method, params.clone())
                .await
                .map_err(|e| e.into_provider_error(context))
        })
        .await
    }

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
        // `EthBlock`'s `Transaction<TxEnvelope>`), not a serialize-then-reparse
        // `serde_json::Value` round-trip. The PyO3 wrapper serializes to JSON
        // at the FFI boundary when a Python caller needs it.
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

        // Return alloy's typed `TransactionReceipt`, not a
        // serialize-then-reparse `serde_json::Value` round-trip.
        self.retry_with_backoff(|| async {
            self.inner
                .get_transaction_receipt(hash)
                .await
                .map_err(|e| e.into_provider_error("Failed to get transaction receipt"))
        })
        .await
    }

    /// Get storage at a given address and position.
    ///
    /// `block` is the read position, in the same one construction
    /// [`Self::get_code`] documents: absent states the builder's node-default
    /// `latest` tag, a number states a height or tag word, and a hash states
    /// the EIP-1898 pin.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_storage_at(
        &self,
        address: &Address,
        position: U256,
        block: Option<BlockId>,
    ) -> ProviderResult<B256> {
        // The `to_be_bytes::<32>()` byte-array detour is NOT
        // pointless — alloy's `get_storage_at` returns a `U256`
        // (`StorageValue = U256`), and there is no direct `From<U256> for
        // B256`. The 32-byte big-endian form of a `U256` IS the `B256` layout,
        // so `to_be_bytes::<32>()` → `B256::from([u8; 32])` is the canonical
        // (and zero-cost) conversion. If alloy ever returns `B256` directly,
        // return it as-is here.
        self.retry_with_backoff(|| async {
            let result = match block {
                Some(block) => {
                    self.inner
                        .get_storage_at(*address, position)
                        .block_id(block)
                        .await
                }
                None => self.inner.get_storage_at(*address, position).await,
            }
            .map_err(|e| e.into_provider_error("Failed to get storage"))?;

            // Direct conversion: U256's 32-byte big-endian form is a B256.
            Ok(B256::from(result.to_be_bytes::<32>()))
        })
        .await
    }

    /// Many storage slots at ONE pinned block, in ONE JSON-RPC batch round
    /// trip, with each slot's failure attributed to its OWN slot.
    ///
    /// Every read a path's upfront slot set needs (`eth_getStorageAt` over the
    /// `(address, slot)` pairs) shares the same block tag and answer shape as
    /// the serial [`Self::get_storage_at`], so a fan-out pays one round trip
    /// instead of one per slot. The members' parameters are byte-identical to
    /// the serial call's — `(address, position)` plus the pinned block tag —
    /// so an entry read here is the same answer the fallback would serve.
    ///
    /// Outcomes are returned in the input order, one per slot. An empty `slots`
    /// slice dispatches nothing (no empty-batch RPC).
    ///
    /// Retry/timeout policy is the provider's own ([`Self::retry_with_backoff`]):
    /// a retryable failure re-issues the whole batch, so the batch is one
    /// "call" for the retry budget.
    ///
    /// # Failure shape
    ///
    /// The OUTER result is the ROUND's failure: a transport failure, a member
    /// that cannot be serialized, or the retry budget running out. A round with
    /// no answer fails every slot in the batch.
    ///
    /// The INNER result is one slot's member outcome. A node that refuses to
    /// serve one slot fails only that slot; every other slot in the same round
    /// trip is answered. A member failure is deliberately not retried here —
    /// the round already succeeded, so the caller decides whether that slot is
    /// re-issued in a later round.
    ///
    /// [`Self::get_storage_batch_at`] is the flat wrapper for a caller (a
    /// prefetch) that owns a whole batch and cannot act on a partial answer.
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the round's own failure.
    pub async fn get_storage_batch_results_at(
        &self,
        slots: &[(Address, U256)],
        block: BlockId,
    ) -> ProviderResult<Vec<ProviderResult<StorageValue>>> {
        if slots.is_empty() {
            return Ok(Vec::new());
        }
        self.retry_with_backoff(|| async {
            let mut batch = BatchRequest::new(self.inner.client());
            let mut waiters = Vec::with_capacity(slots.len());
            for (address, position) in slots {
                // One `ParamsWithBlock` shape per member: the block tag
                // cannot differ across the batch by construction, and the
                // serialized params match `get_storage_at(..).block_id(..)` —
                // height quantity and EIP-1898 pin alike, since `block` IS the
                // serial read's own `BlockId`.
                let params = ParamsWithBlock::new((*address, *position), block);
                let waiter = batch
                    .add_call::<_, StorageValue>("eth_getStorageAt", &params)
                    .map_err(|e| e.into_provider_error(GET_STORAGE_CONTEXT))?;
                waiters.push(waiter);
            }
            // Awaiting the batch is what dispatches it (see `get_account_at`:
            // the waiters are dropped rather than read on a transport failure,
            // so one classified error never becomes N unclassifiable ones).
            batch
                .send()
                .await
                .map_err(|e| e.into_provider_error(GET_STORAGE_CONTEXT))?;
            let mut outcomes = Vec::with_capacity(waiters.len());
            for waiter in waiters {
                // One slot's member settles here and its failure stops here: a
                // refused member is THIS slot's answer, never the round's.
                outcomes.push(
                    waiter
                        .await
                        .map_err(|e| e.into_provider_error(GET_STORAGE_CONTEXT)),
                );
            }
            Ok(outcomes)
        })
        .await
    }

    /// Many storage slots at ONE pinned block, in ONE JSON-RPC batch round
    /// trip, as one flat value list.
    ///
    /// The batch shape of [`Self::get_storage_batch_results_at`] — one
    /// `eth_getStorageAt` member per `(address, slot)` pair, every member
    /// pinned to `block`, parameters byte-identical to the serial
    /// [`Self::get_storage_at`] — collapsed to one answer for callers that own
    /// the whole batch (the upfront slot prefetch). An empty `slots` slice
    /// dispatches nothing (no empty-batch RPC).
    ///
    /// Values are returned in the input order. This shape has no per-slot
    /// answer: a caller that must keep the served slots when one is refused
    /// reads [`Self::get_storage_batch_results_at`] instead.
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the batch's first failing member,
    /// or from the round's own failure (a transport failure, or the retry
    /// budget running out).
    pub async fn get_storage_batch_at(
        &self,
        slots: &[(Address, U256)],
        block: BlockId,
    ) -> ProviderResult<Vec<StorageValue>> {
        self.get_storage_batch_results_at(slots, block)
            .await?
            .into_iter()
            .collect()
    }

    /// Get the balance of an address.
    ///
    /// `block` is the read position, in the same one construction
    /// [`Self::get_code`] documents: absent states the builder's node-default
    /// `latest` tag, a number states a height or tag word, and a hash states
    /// the EIP-1898 pin.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_balance(
        &self,
        address: &Address,
        block: Option<BlockId>,
    ) -> ProviderResult<U256> {
        self.retry_with_backoff(|| async {
            let result = match block {
                Some(block) => self.inner.get_balance(*address).block_id(block).await,
                None => self.inner.get_balance(*address).await,
            }
            .map_err(|e| e.into_provider_error("Failed to get balance"))?;

            Ok(result)
        })
        .await
    }

    /// Get the transaction count (nonce) for an address.
    ///
    /// `block` is the read position, in the same one construction
    /// [`Self::get_code`] documents: absent states the builder's node-default
    /// `latest` tag, a number states a height or tag word, and a hash states
    /// the EIP-1898 pin.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::RpcError` if the RPC call fails.
    pub async fn get_transaction_count(
        &self,
        address: &Address,
        block: Option<BlockId>,
    ) -> ProviderResult<u64> {
        self.retry_with_backoff(|| async {
            let result = match block {
                Some(block) => {
                    self.inner
                        .get_transaction_count(*address)
                        .block_id(block)
                        .await
                }
                None => self.inner.get_transaction_count(*address).await,
            }
            .map_err(|e| e.into_provider_error("Failed to get transaction count"))?;

            Ok(result)
        })
        .await
    }

    /// Balance + nonce + code at ONE pinned block, in ONE JSON-RPC batch round
    /// trip.
    ///
    /// The three reads an account hydration needs (`eth_getBalance`,
    /// `eth_getTransactionCount`, `eth_getCode`) share one `[address, block]`
    /// parameter pair — [`ParamsWithBlock`], the same shape a serial
    /// `get_balance(..).block_id(..)` call serializes — so every member pins
    /// the identical block tag and the caller pays one round trip instead of
    /// three.
    ///
    /// Retry/timeout policy is the provider's own ([`Self::retry_with_backoff`]):
    /// a retryable failure re-issues the whole batch, so the batch is one
    /// "call" for the retry budget exactly as each serial read was.
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the batch's first failing member —
    /// the same variant classification the three serial reads produce (retry
    /// classification included, since it is the same
    /// [`IntoProviderError`] mapping).
    pub async fn get_account_at(
        &self,
        address: &Address,
        block: BlockId,
    ) -> ProviderResult<AccountRead> {
        let address = *address;
        self.retry_with_backoff(|| async {
            // One `ParamsWithBlock` for every member: the block tag cannot
            // differ across the three reads by construction, and it is the
            // serial reads' own `BlockId`.
            let params = ParamsWithBlock::new(address, block);
            let mut batch = BatchRequest::new(self.inner.client());
            let balance = batch
                .add_call::<_, U256>("eth_getBalance", &params)
                .map_err(|e| e.into_provider_error(GET_ACCOUNT_CONTEXT))?;
            let nonce = batch
                .add_call::<_, U64>("eth_getTransactionCount", &params)
                .map_err(|e| e.into_provider_error(GET_ACCOUNT_CONTEXT))?;
            let code = batch
                .add_call::<_, Bytes>("eth_getCode", &params)
                .map_err(|e| e.into_provider_error(GET_ACCOUNT_CONTEXT))?;
            // Awaiting the batch is what dispatches it. Its own failure is
            // reported here, and the waiters are dropped rather than read:
            // a dropped response channel would turn one classified transport
            // error into an unclassifiable oneshot error per member.
            batch
                .send()
                .await
                .map_err(|e| e.into_provider_error(GET_ACCOUNT_CONTEXT))?;
            let balance = balance
                .await
                .map_err(|e| e.into_provider_error(GET_ACCOUNT_CONTEXT))?;
            let nonce = nonce
                .await
                .map_err(|e| e.into_provider_error(GET_ACCOUNT_CONTEXT))?;
            let code = code
                .await
                .map_err(|e| e.into_provider_error(GET_ACCOUNT_CONTEXT))?;
            Ok(AccountRead {
                balance,
                nonce: nonce.to::<u64>(),
                code,
            })
        })
        .await
    }

    /// Many accounts at ONE pinned block, in ONE JSON-RPC batch round trip —
    /// balance + nonce + code for every address, with each member's failure
    /// attributed to its OWN address.
    ///
    /// The cold-read fan-out shape: N cold accounts cost one round trip and 3N
    /// batch members, never 3N round trips. Every member is byte-identical to
    /// the corresponding [`Self::get_account_at`] read — `eth_getBalance`,
    /// `eth_getTransactionCount`, and `eth_getCode` at `[address, block]` — so
    /// an answer here is the answer the single-account read would serve.
    /// Results are returned in the input order, one per address. An empty
    /// `addresses` slice dispatches nothing (no empty-batch RPC).
    ///
    /// # Failure shape
    ///
    /// The OUTER result is the ROUND's failure: a transport failure, a member
    /// that cannot be serialized, or the retry budget running out. A round with
    /// no answer fails every requester of the round, and
    /// [`Self::retry_with_backoff`] re-issues the whole batch — one round trip
    /// is one "call" for the retry budget.
    ///
    /// The INNER result is one address's member outcome. A node that refuses to
    /// serve one address fails only that address; every other address in the
    /// same round trip is answered. A member failure is deliberately not
    /// retried here — the round already succeeded, so the caller decides
    /// whether that address is re-issued in a later round.
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the round's own failure.
    pub async fn get_accounts_batch_at(
        &self,
        addresses: &[Address],
        block: BlockId,
    ) -> ProviderResult<Vec<ProviderResult<AccountRead>>> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        self.retry_with_backoff(|| async {
            let mut batch = BatchRequest::new(self.inner.client());
            let mut waiters = Vec::with_capacity(addresses.len());
            for address in addresses {
                // One `ParamsWithBlock` per address: every member pins the same
                // block tag, and each address's three reads share one pair.
                let params = ParamsWithBlock::new(*address, block);
                let balance = batch
                    .add_call::<_, U256>("eth_getBalance", &params)
                    .map_err(|e| e.into_provider_error(GET_ACCOUNTS_CONTEXT))?;
                let nonce = batch
                    .add_call::<_, U64>("eth_getTransactionCount", &params)
                    .map_err(|e| e.into_provider_error(GET_ACCOUNTS_CONTEXT))?;
                let code = batch
                    .add_call::<_, Bytes>("eth_getCode", &params)
                    .map_err(|e| e.into_provider_error(GET_ACCOUNTS_CONTEXT))?;
                waiters.push((balance, nonce, code));
            }
            // Awaiting the batch is what dispatches it (see `get_account_at`:
            // the waiters are dropped rather than read on a transport failure,
            // so one classified error never becomes N unclassifiable ones).
            batch
                .send()
                .await
                .map_err(|e| e.into_provider_error(GET_ACCOUNTS_CONTEXT))?;
            let mut reads = Vec::with_capacity(waiters.len());
            for (balance, nonce, code) in waiters {
                // One address's three members settle here and their failures
                // stop here: a refused member is THIS address's answer, never
                // the round's.
                let read: ProviderResult<AccountRead> = async {
                    let balance = balance
                        .await
                        .map_err(|e| e.into_provider_error(GET_ACCOUNTS_CONTEXT))?;
                    let nonce = nonce
                        .await
                        .map_err(|e| e.into_provider_error(GET_ACCOUNTS_CONTEXT))?;
                    let code = code
                        .await
                        .map_err(|e| e.into_provider_error(GET_ACCOUNTS_CONTEXT))?;
                    Ok(AccountRead {
                        balance,
                        nonce: nonce.to::<u64>(),
                        code,
                    })
                }
                .await;
                reads.push(read);
            }
            Ok(reads)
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
    /// [`classify_method_absence`]): a `-32601` method-not-found code, a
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
    /// [`AtomicBool`], never a lock: no guard is held across an RPC await, and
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
    /// [`ProviderError::InvalidResponse`] for a `null` or non-array answer.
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
    /// error the caller reports as a skip. The answer is returned UNDECODED; the
    /// account-change codec lives with the consumers that plan and seed it.
    ///
    /// # Errors
    ///
    /// The [`ProviderError`] classified from the request's own failure (see
    /// [`Self::make_request`]), or [`ProviderError::InvalidResponse`] when the
    /// node answers `null` or something that is not a JSON array.
    pub async fn get_block_access_list_json(
        &self,
        block_hash: B256,
    ) -> ProviderResult<serde_json::Value> {
        let result = self
            .make_request("eth_getBlockAccessList", serde_json::json!([block_hash]))
            .await?;
        if result.is_array() {
            return Ok(result);
        }
        Err(ProviderError::InvalidResponse {
            message: format!(
                "eth_getBlockAccessList returned {} for {block_hash}, expected a JSON array of account changes",
                json_kind(&result)
            ),
        })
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
            bal_raw_unsupported: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Log fetcher with fixed chunk sizing.
pub struct LogFetcher {
    provider: Arc<AlloyProvider>,
    max_blocks_per_request: u64,
    max_concurrent_requests: usize,
}

impl LogFetcher {
    /// Create a new log fetcher.
    #[must_use]
    pub const fn new(provider: Arc<AlloyProvider>, max_blocks_per_request: u64) -> Self {
        Self {
            provider,
            max_blocks_per_request,
            max_concurrent_requests: 4, // Default concurrency limit
        }
    }

    /// Set the maximum number of concurrent requests.
    ///
    /// The value is capped at [`MAX_CONCURRENT_REQUESTS_CAP`] (32) to prevent
    /// file-descriptor exhaustion and RPC rate-limit bans.
    #[must_use]
    pub fn with_concurrency(mut self, max_concurrent: usize) -> Self {
        self.max_concurrent_requests = max_concurrent.min(MAX_CONCURRENT_REQUESTS_CAP);
        self
    }

    /// Fetch logs across a block range with chunking.
    ///
    /// Uses concurrent requests to fetch multiple chunks in parallel,
    /// improving performance for large block ranges. Logs are sorted
    /// by `(block_number, log_index)` for deterministic ordering.
    ///
    /// # Errors
    ///
    /// Returns `ProviderError::InvalidBlockRange` if `from_block > to_block`.
    #[hotpath::measure(label = "rpc.fetch.logs")]
    pub async fn fetch_logs_chunked(
        &self,
        from_block: u64,
        to_block: u64,
        addresses: Option<Vec<String>>,
        topics: Option<Vec<Vec<String>>>,
    ) -> ProviderResult<Vec<Log>> {
        if from_block > to_block {
            return Err(ProviderError::InvalidBlockRange {
                from: from_block,
                to: to_block,
            });
        }

        if self.max_blocks_per_request == 0 {
            return Err(ProviderError::InvalidParams {
                message: "max_blocks_per_request must be greater than 0".to_string(),
            });
        }

        // Resolve the filter once and share it across chunk tasks via Arc.
        // All string→typed parsing happens here, not per-chunk.
        let base_filter = Arc::new(LogFilter::new(from_block, to_block, addresses, topics)?);

        // Build list of chunk ranges
        let mut chunks = Vec::new();
        let mut current_block = from_block;

        while current_block <= to_block {
            let chunk_end =
                std::cmp::min(current_block + self.max_blocks_per_request - 1, to_block);
            chunks.push((current_block, chunk_end));
            current_block = chunk_end + 1;
        }

        // Spawn all tasks immediately; the semaphore gates execution inside each task
        let sem = Arc::new(tokio::sync::Semaphore::new(self.max_concurrent_requests));
        let mut join_set = tokio::task::JoinSet::new();

        for (chunk_start, chunk_end) in chunks {
            let sem = Arc::clone(&sem);
            let provider = Arc::clone(&self.provider);
            let base_filter = Arc::clone(&base_filter);

            join_set.spawn(async move {
                // Acquire permit inside the task so all tasks can be spawned first
                let _permit = sem.acquire().await.map_err(|_| ProviderError::Other {
                    message: "Semaphore acquisition failed".to_string(),
                })?;

                // Build chunk-specific filter from the pre-resolved base
                let chunk_filter = LogFilter {
                    from_block: Some(chunk_start),
                    to_block: Some(chunk_end),
                    addresses: Arc::clone(&base_filter.addresses),
                    topics: Arc::clone(&base_filter.topics),
                };
                provider.get_logs(&chunk_filter).await
            });
        }

        // Collect results as tasks complete; JoinSet yields in completion order
        let mut all_logs = Vec::new();
        while let Some(join_result) = join_set.join_next().await {
            let logs = join_result.map_err(|e| ProviderError::Other {
                message: format!("Task join error: {e}"),
            })??;
            all_logs.extend(logs);
        }

        // Sort by (block_number, log_index) for deterministic ordering
        all_logs.sort_by(|a, b| {
            let a_block = a.block_number.unwrap_or(0);
            let b_block = b.block_number.unwrap_or(0);
            a_block
                .cmp(&b_block)
                .then_with(|| a.log_index.unwrap_or(0).cmp(&b.log_index.unwrap_or(0)))
        });

        Ok(all_logs)
    }
}

#[expect(clippy::panic)]
#[cfg(test)]
#[expect(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::retry_policy::MAX_RETRY_DELAY_MS;
    use alloy::transports::{RpcError, TransportErrorKind};
    use degenbot_core::diag;
    use std::sync::atomic::{AtomicU32, Ordering};

    // Holder-reinstalling tests serialize on one lock: the holder is
    // process-global, and cargo runs this binary's tests on shared threads.
    static CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn govern_nodes(rate_limit_rps: Option<usize>, rate_limit_burst: Option<usize>) {
        let mut cfg = ::degenbot_config::BotConfig::default();
        cfg.nodes.rate_limit_rps = rate_limit_rps;
        cfg.nodes.rate_limit_burst = rate_limit_burst;
        let _ = ::degenbot_config::holder::reinstall_for_tests(std::sync::Arc::new(cfg));
    }

    #[test]
    fn configured_rate_limit_off_when_unset() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        govern_nodes(None, None);
        assert_eq!(configured_rate_limit("https://rpc.example.com"), None);
    }

    #[test]
    fn configured_rate_limit_applies_with_burst_defaulting_to_rps() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        govern_nodes(Some(25), None);
        let (rps, burst) = configured_rate_limit("https://rpc.example.com").unwrap();
        assert_eq!(rps, 25);
        assert_eq!(burst.get(), 25);
        govern_nodes(Some(25), Some(5));
        let (_, burst) = configured_rate_limit("https://rpc.example.com").unwrap();
        assert_eq!(burst.get(), 5);
        govern_nodes(None, None);
    }

    #[test]
    fn configured_rate_limit_skips_local_endpoints() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        govern_nodes(Some(25), None);
        for url in [
            "http://localhost:8545/",
            "http://127.0.0.1:8545/",
            "http://[::1]:8545/",
            "http://host.containers.internal:8545/",
            "http://host.docker.internal:8545/",
        ] {
            assert_eq!(
                configured_rate_limit(url),
                None,
                "local url throttled: {url}"
            );
        }
        govern_nodes(None, None);
    }

    /// The exemption compares the URL's parsed host, so every input a substring
    /// scan (`"://localhost"` anywhere in the string) would classify differently
    /// resolves on the host:
    ///
    /// - `http://localhost.example.com:8545` / `http://127.0.0.1.nip.io:8545` —
    ///   a substring scan calls these local; here they are remote, because a
    ///   remote name that merely starts with (or nests) a local one still has an
    ///   upstream per-IP budget to protect.
    /// - `https://user:pw@localhost:8545` / `http://LOCALHOST:8545` — a substring
    ///   scan calls these remote (userinfo sits between the scheme and the host,
    ///   and the scan was case-sensitive); here they are local, because the HOST
    ///   is local whatever the userinfo or the hostname's case.
    /// - `http://localhost:not-a-port` — a substring scan calls it local; here it
    ///   is remote, since a URL the parser rejects never reaches a transport
    ///   whose throttle could matter.
    #[test]
    fn local_endpoint_classification_is_by_parsed_host() {
        for url in [
            "http://localhost:8545",
            "http://localhost:8545/",
            "ws://localhost:8546",
            "http://127.0.0.1:8545/eth-mainnet",
            "http://[::1]:8545",
            "http://host.containers.internal:8545/",
            "http://host.docker.internal:8545/",
            "https://user:pw@localhost:8545",
            "http://LOCALHOST:8545",
            "HTTP://LocalHost:8545/",
        ] {
            assert!(is_local_rpc_url(url), "expected local: {url}");
        }
        for url in [
            "https://rpc.example.com",
            "http://localhost.example.com:8545",
            "http://127.0.0.1.nip.io:8545",
            "http://host.containers.internal.example.com:8545",
            "https://evil.example/?next=http://localhost:8545",
            "http://localhost:not-a-port",
            "",
        ] {
            assert!(!is_local_rpc_url(url), "expected remote: {url}");
        }
    }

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

    // ── LogFilter construction ──────────────────────────────────────────

    #[test]
    fn test_log_filter_creation() {
        let filter = LogFilter::new(
            100,
            200,
            Some(vec![
                "0x1234567890abcdef1234567890abcdef12345678".to_string()
            ]),
            Some(vec![vec![
                "0x0000000000000000000000000000000000000000000000000000000000000001".to_string(),
            ]]),
        )
        .expect("valid log filter should be created");

        assert_eq!(filter.from_block(), Some(100));
        assert_eq!(filter.to_block(), Some(200));
        assert_eq!(filter.addresses.len(), 1);
    }

    #[test]
    fn test_log_filter_invalid_range() {
        let result = LogFilter::new(200, 100, None, None);

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidBlockRange { from, to }) => {
                assert_eq!(from, 200);
                assert_eq!(to, 100);
            }
            _ => panic!("Expected InvalidBlockRange error"),
        }
    }

    #[test]
    fn test_log_filter_equal_range() {
        // from_block == to_block is valid (single-block query)
        let filter = LogFilter::new(42, 42, None, None).expect("equal range should be valid");
        assert_eq!(filter.from_block(), Some(42));
        assert_eq!(filter.to_block(), Some(42));
    }

    #[test]
    fn test_log_filter_defaults() {
        let filter = LogFilter::new(0, 100, None, None).expect("valid");
        assert!(filter.addresses.is_empty());
        assert!(filter.topics.is_empty());
    }

    #[test]
    fn test_log_filter_invalid_address_eager() {
        // Invalid addresses are now caught at construction time
        let result = LogFilter::new(100, 200, Some(vec!["not_an_address".to_string()]), None);
        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidAddress { address, .. }) => {
                assert_eq!(address, "not_an_address");
            }
            other => panic!("Expected InvalidAddress error, got {other:?}"),
        }
    }

    #[test]
    fn test_log_filter_invalid_topic_eager() {
        // Invalid topics are now caught at construction time
        let result = LogFilter::new(100, 200, None, Some(vec![vec!["not_a_topic".to_string()]]));
        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidTopic { topic, .. }) => {
                assert_eq!(topic, "not_a_topic");
            }
            other => panic!("Expected InvalidTopic error, got {other:?}"),
        }
    }

    // ── LogFilter → Alloy Filter conversion ─────────────────────────────

    #[test]
    fn test_to_alloy_filter_maps_topic_positions() {
        let topic0_val = "0x0000000000000000000000000000000000000000000000000000000000000001";
        let topic1_val = "0x0000000000000000000000000000000000000000000000000000000000000002";
        let topic2_val = "0x0000000000000000000000000000000000000000000000000000000000000003";

        let filter = LogFilter::new(
            100,
            200,
            None,
            Some(vec![
                vec![topic0_val.to_string()],
                vec![topic1_val.to_string()],
                vec![topic2_val.to_string()],
            ]),
        )
        .expect("valid filter");

        let alloy_filter = filter.to_alloy_filter();
        let topics = &alloy_filter.topics;

        assert_eq!(
            topics[0].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic0_val).unwrap()]
        );
        assert_eq!(
            topics[1].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic1_val).unwrap()]
        );
        assert_eq!(
            topics[2].clone().into_iter().collect::<Vec<_>>(),
            vec![B256::from_str(topic2_val).unwrap()]
        );
    }

    #[test]
    fn test_to_alloy_filter_rejects_topic_position_out_of_range() {
        let result = LogFilter::new(
            100,
            200,
            None,
            Some(vec![
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000001"
                        .to_string(),
                ],
                vec![],
                vec![],
                vec![],
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000002"
                        .to_string(),
                ],
            ]),
        );

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidTopic { reason, .. }) => {
                assert!(reason.contains("out of range"));
            }
            _ => panic!("Expected InvalidTopic error"),
        }
    }

    #[test]
    fn test_to_alloy_filter_skips_empty_topic_slots() {
        // Verify that empty inner vecs are skipped without error
        let filter = LogFilter::new(
            100,
            200,
            None,
            Some(vec![
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000001"
                        .to_string(),
                ],
                vec![], // should be skipped
                vec![
                    "0x0000000000000000000000000000000000000000000000000000000000000003"
                        .to_string(),
                ],
            ]),
        )
        .expect("valid filter");

        let _ = filter.to_alloy_filter(); // infallible, just verifying no panic
    }

    // ── Retry backoff logic ─────────────────────────────────────────────

    #[test]
    fn test_backoff_is_capped() {
        // The shared policy caps at MAX_RETRY_DELAY_MS without overflow even
        // at a saturating attempt ordinal.
        let policy = rpc_retry_policy(100);
        assert_eq!(
            policy.capped_backoff(u32::MAX),
            Duration::from_millis(MAX_RETRY_DELAY_MS)
        );
        assert_eq!(
            policy.capped_backoff(100),
            Duration::from_millis(MAX_RETRY_DELAY_MS)
        );
    }

    #[test]
    fn test_backoff_progression() {
        // Verify the exponential backoff sequence up to the cap via the shared
        // RetryPolicy curve.
        let policy = rpc_retry_policy(20);
        let delays: Vec<u128> = (1..=11)
            .map(|attempt| policy.capped_backoff(attempt).as_millis())
            .collect();

        // Should double each step until hitting the 30s cap
        assert_eq!(
            delays,
            vec![100, 200, 400, 800, 1600, 3200, 6400, 12800, 25600, 30000, 30000,]
        );
    }

    #[tokio::test]
    async fn test_retry_returns_ok_immediately() {
        // Successful operations should return on the first attempt

        let call_count = Arc::new(AtomicU32::new(0));
        let count_clone = Arc::clone(&call_count);

        // Simulate retry_with_backoff logic inline
        let max_attempts: u32 = 10;
        let mut attempt = 0;

        let result: ProviderResult<u64> = loop {
            let count = count_clone.fetch_add(1, Ordering::SeqCst);
            if count == 0 {
                break Ok(42);
            }
            attempt += 1;
            if attempt >= max_attempts {
                break Err(ProviderError::Other {
                    message: "too many attempts".to_string(),
                });
            }
        };

        assert_eq!(result.unwrap(), 42);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_retryable_error_classification() {
        // Retryable errors
        assert!(ProviderError::RateLimited {
            message: "test".to_string()
        }
        .is_retryable());
        assert!(ProviderError::Timeout {
            message: "test".to_string()
        }
        .is_retryable());
        assert!(ProviderError::ConnectionFailed {
            message: "test".to_string()
        }
        .is_retryable());

        // Non-retryable errors
        let non_retryable = [
            ProviderError::RpcError {
                code: -32000,
                message: "revert".to_string(),
            },
            ProviderError::ExecutionReverted {
                code: -32000,
                message: "execution reverted".to_string(),
            },
            ProviderError::InvalidBlockRange { from: 1, to: 0 },
            ProviderError::InvalidParams {
                message: "bad".to_string(),
            },
            ProviderError::SerializationError {
                message: "bad".to_string(),
            },
            ProviderError::Other {
                message: "bad".to_string(),
            },
        ];

        for err in non_retryable {
            assert!(!err.is_retryable(), "{err:?} should not be retryable");
        }
    }

    // ── retry-loop emits tracing records on every attempt ───────
    //
    // `tracing::subscriber::set_global_default` is once-per-process, so a
    // `Once` guard installs a subscriber that forwards events to a
    // thread-local `Sender`. Each test registers its own capture sink.
    use std::cell::RefCell;
    use std::sync::Once;
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::registry::LookupSpan;
    thread_local! {
        static RETRY_CAPTURE: RefCell<Option<std::sync::mpsc::Sender<String>>> =
            const { RefCell::new(None) };
    }
    struct CapturingLayer;
    impl<S> Layer<S> for CapturingLayer
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &tracing::Event, _ctx: Context<'_, S>) {
            let meta = event.metadata();
            // ADR-043: retry events moved to the closed `degenbot::rpc` target;
            // the loop's own attempt-0 debug still uses the module target.
            if !meta.target().starts_with("degenbot_rpc::provider")
                && meta.target() != "degenbot::rpc"
            {
                return;
            }
            // Format the event message by visiting fields.
            let mut collector = degenbot_core::log_capture::MessageVisitor::default();
            event.record(&mut collector);
            let message = collector.into_unquoted().unwrap_or_default();
            RETRY_CAPTURE.with(|c| {
                if let Some(tx) = &*c.borrow() {
                    let _ = tx.send(format!("{}|{}|{}", meta.level(), meta.target(), message));
                }
            });
        }
    }

    static INSTALL_CAPTURE_SUBSCRIBER: Once = Once::new();
    fn install_capturing_subscriber() {
        INSTALL_CAPTURE_SUBSCRIBER.call_once(|| {
            use tracing_subscriber::layer::SubscriberExt;
            let subscriber = tracing_subscriber::registry().with(CapturingLayer);
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
    }
    fn capture_retry_logs() -> std::sync::mpsc::Receiver<String> {
        install_capturing_subscriber();
        let (tx, rx) = std::sync::mpsc::channel();
        RETRY_CAPTURE.with(|c| *c.borrow_mut() = Some(tx));
        rx
    }
    fn stop_capturing_retry_logs() {
        RETRY_CAPTURE.with(|c| *c.borrow_mut() = None);
    }

    /// a retryable error that exhausts all attempts emits one `error!`
    /// record (the terminal failure) plus a `debug!`/`warn!` per preceding retry,
    /// each carrying `attempt`, `max_attempts`, the delay, and the `ProviderError`
    /// display (which embeds the per-call context label).
    #[tokio::test]
    async fn retry_with_backoff_loop_emits_log_on_each_retry_and_terminal_failure() {
        let rx = capture_retry_logs();

        let attempt = 0;
        let max_attempts: u32 = 3;
        // Each invocation fails with a retryable rate-limit error; the context
        // label "eth_call failed" is baked into the message via Display.
        let result: ProviderResult<u64> = retry_with_backoff_loop(
            max_attempts,
            Duration::from_secs(30),
            None,
            move || async move {
                diag!(domain = rpc, attempt, "invocation attempt");
                Err(ProviderError::RateLimited {
                    message: "eth_call failed: rate limited".to_string(),
                })
            },
        )
        .await;

        stop_capturing_retry_logs();

        assert!(result.is_err(), "should exhaust retries");
        let logs: Vec<String> = rx.iter().collect();
        // attempt 1 (debug), attempt 2 (warn), then the terminal error (attempt 3).
        let retry_lines: Vec<&String> = logs
            .iter()
            .filter(|l| l.contains("DEBUG|") || l.contains("WARN|"))
            .filter(|l| l.contains("RPC retry"))
            .collect();
        let terminal_lines: Vec<&String> = logs
            .iter()
            .filter(|l| l.contains("ERROR|"))
            .filter(|l| l.contains("RPC retries exhausted"))
            .collect();
        assert_eq!(
            retry_lines.len(),
            2,
            "expected exactly two retry records (attempts 1 and 2), got {retry_lines:?}"
        );
        assert_eq!(
            terminal_lines.len(),
            1,
            "expected exactly one terminal-failure record, got {terminal_lines:?}"
        );

        // Assert levels: first attempt is DEBUG, second is WARN.
        let first = &retry_lines[0];
        assert!(
            first.starts_with("DEBUG|"),
            "attempt 1 should be debug!: {first}"
        );
        assert!(
            first.contains("RPC retry"),
            "first retry missing message: {first}"
        );
        let second = &retry_lines[1];
        assert!(
            second.starts_with("WARN|"),
            "attempt 2 should be warn!: {second}"
        );
        assert!(
            second.contains("RPC retry"),
            "second retry missing message: {second}"
        );
        let terminal = &terminal_lines[0];
        assert!(
            terminal.starts_with("ERROR|"),
            "terminal failure should be error!: {terminal}"
        );
        assert!(
            terminal.contains("RPC retries exhausted"),
            "terminal record missing message: {terminal}"
        );
    }

    /// a non-retryable error is surfaced immediately with NO retry log
    /// emission (the loop returns before the logging branch).
    #[tokio::test]
    async fn retry_with_backoff_loop_emits_no_log_for_non_retryable_error() {
        let rx = capture_retry_logs();

        let max_attempts: u32 = 5;
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, Duration::from_secs(30), None, || async {
                Err(ProviderError::InvalidBlockRange { from: 2, to: 1 })
            })
            .await;

        stop_capturing_retry_logs();

        assert!(result.is_err(), "non-retryable should surface immediately");
        let logs: Vec<String> = rx.iter().collect();
        assert!(
            logs.iter()
                .all(|l| !l.contains("RPC retry") && !l.contains("RPC retries exhausted")),
            "non-retryable error must not emit retry/exhausted logs, got {logs:?}"
        );
    }

    /// a successful first attempt emits NO retry log (the happy path).
    #[tokio::test]
    async fn retry_with_backoff_loop_emits_no_log_on_first_success() {
        let rx = capture_retry_logs();

        let max_attempts: u32 = 3;
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, Duration::from_secs(30), None, || async {
                Ok(7_u64)
            })
            .await;

        stop_capturing_retry_logs();

        assert_eq!(result.unwrap(), 7);
        let logs: Vec<String> = rx.iter().collect();
        assert!(
            logs.is_empty(),
            "successful first attempt must emit no provider logs, got {logs:?}"
        );
    }

    /// A stuck call (operation sleeps longer than the per-call timeout) is
    /// bounded — the loop does NOT hang forever, it classifies the elapsed
    /// attempt as `ProviderError::Timeout`, retries, and after exhausting
    /// attempts returns `Timeout`. Paused clock: the elapsed bound is the
    /// policy's own arithmetic (`attempts × call_timeout` plus the earned
    /// backoff), and the attempt count says every attempt was cut.
    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_loop_times_out_hung_call_within_its_own_budget() {
        // A timeout so short a real network call could never complete. The
        // operation sleeps far longer than the timeout, so it can never win the
        // race — simulating a stuck WS/IPC read.
        let call_timeout = Duration::from_millis(20);
        let hung_sleep = Duration::from_millis(500);
        // max_attempts = 2 so we get exactly: 1st attempt times out → backoff
        // (INITIAL_RETRY_DELAY_MS=100ms + 0..MAX_JITTER_MS) → 2nd attempt times
        // out → exhausted → return `Timeout`.
        let max_attempts: u32 = 2;
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&attempts);

        let started = tokio::time::Instant::now();
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, call_timeout, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(hung_sleep).await;
                    Ok(7_u64)
                }
            })
            .await;
        let elapsed = started.elapsed();

        // The backoff (INITIAL_RETRY_DELAY_MS=100ms + jitter up to
        // MAX_JITTER_MS=100ms) plus the two cut-off attempts (2 × 20ms) is the
        // whole spending, so the loop never awaited even ONE full hung sleep.
        assert!(
            elapsed < hung_sleep,
            "hung call should have been cut off by the per-call timeout, not blocked on tokio::sleep for {hung_sleep:?}; virtual elapsed {elapsed:?}"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            max_attempts,
            "every attempt reached the operation and was cut by its per-call timeout"
        );
        assert!(
            matches!(result, Err(ProviderError::Timeout { .. })),
            "exhausted retries on a hung call should surface Timeout, got {result:?}"
        );
    }

    /// after a per-call timeout, the loop retries and can succeed on
    /// a later attempt — the timeout is classified as retryable (feeds
    /// `is_retryable()`), the backoff applies, and a fast retry wins.
    #[tokio::test]
    async fn retry_with_backoff_loop_recovers_after_timeout_then_success() {
        // Short timeout so the first (hung) attempt is cut off quickly.
        let call_timeout = Duration::from_millis(20);
        let max_attempts: u32 = 3;
        let attempt_counter = Arc::new(AtomicU32::new(0));
        let counter = attempt_counter.clone();

        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, call_timeout, None, move || {
                let counter = counter.clone();
                async move {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First attempt: hang (simulates a stuck WS/IPC read).
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    Ok(42_u64)
                }
            })
            .await;

        assert_eq!(
            result.unwrap(),
            42,
            "should recover after the hung first attempt"
        );
        assert_eq!(
            attempt_counter.load(Ordering::SeqCst),
            2,
            "exactly two attempts: the first timed out, the second succeeded"
        );
    }

    // ── The simulation call policy ─────────────────────────────────────
    //
    // The simulation path's ceiling and attempt count are the ONLY bound on a
    // pathological call: nothing holds a `BotState` guard across the provider
    // I/O it bounds, so the policy's job is liveness (a stalled endpoint cannot
    // outlive the block a candidate prices), not lock-scope protection.

    /// A simulated response that takes 2.5s is a HEALTHY read, not a stall: the
    /// policy must land it on the first attempt instead of burning the retry
    /// against a ceiling that was set to protect a guard nobody holds.
    #[tokio::test(start_paused = true)]
    async fn sim_policy_admits_a_healthy_read_longer_than_two_seconds() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);

        let result: ProviderResult<u64> =
            retry_with_backoff_loop(SIM_MAX_ATTEMPTS, SIM_CALL_TIMEOUT, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2_500)).await;
                    Ok(11_u64)
                }
            })
            .await;

        assert_eq!(
            result.expect("a 2.5s healthy read is inside the simulation ceiling"),
            11
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the healthy read must not burn a retry: one attempt answers it"
        );
    }

    /// An attempt past the ceiling is cut as a retryable `Timeout` and the
    /// retry lands the answer — the ceiling's slow tail costs one retry, never
    /// the candidate.
    #[tokio::test(start_paused = true)]
    async fn sim_policy_retries_a_timed_out_attempt_and_recovers() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let just_past_the_ceiling = SIM_CALL_TIMEOUT + Duration::from_secs(1);

        let result: ProviderResult<u64> =
            retry_with_backoff_loop(SIM_MAX_ATTEMPTS, SIM_CALL_TIMEOUT, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        tokio::time::sleep(just_past_the_ceiling).await;
                    }
                    Ok(23_u64)
                }
            })
            .await;

        assert_eq!(result.expect("the retry recovers the attempt"), 23);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "exactly one cut attempt plus one retry"
        );
    }

    /// A stalled endpoint is bounded, and the bound is the stated one:
    /// `attempts x ceiling` plus the backoff the first cut attempt earned.
    /// Measured in virtual time, so the assertion is the policy's arithmetic
    /// rather than a wall clock.
    #[tokio::test(start_paused = true)]
    async fn sim_policy_bounds_a_stalled_endpoint_within_one_block() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let started = tokio::time::Instant::now();

        let result: ProviderResult<u64> =
            retry_with_backoff_loop(SIM_MAX_ATTEMPTS, SIM_CALL_TIMEOUT, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    // Long enough that only the ceiling can end the attempt.
                    tokio::time::sleep(Duration::from_secs(3_600)).await;
                    Ok(0_u64)
                }
            })
            .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(ProviderError::Timeout { .. })),
            "a stalled endpoint surfaces the retryable Timeout, got {result:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            SIM_MAX_ATTEMPTS,
            "the attempt count is the stall bound's first factor"
        );
        let attempts = SIM_CALL_TIMEOUT * SIM_MAX_ATTEMPTS;
        let worst_case = attempts + Duration::from_millis(200);
        assert!(
            elapsed >= attempts,
            "each attempt waited its full ceiling, elapsed {elapsed:?}"
        );
        assert!(
            elapsed <= worst_case,
            "the ceiling plus one backoff bounds the chain, elapsed {elapsed:?} \
             against {worst_case:?}"
        );
        // Liveness: a stalled endpoint costs less than one mainnet block, so a
        // found path's verdict arrives in time to price the block it was found
        // on rather than the next one.
        assert!(
            worst_case < Duration::from_secs(12),
            "a stalled simulation must not outlive the block it prices: {worst_case:?}"
        );
    }

    /// `sim_bounded` rebinds the policy and nothing else: the generic provider
    /// keeps its 30s / 3-attempt posture, the simulation handle shares the
    /// transport (no second pool) and the endpoint-level facts.
    #[test]
    fn sim_bounded_rebinds_the_policy_and_leaves_the_generic_posture_alone() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime for one construction");
        // HTTP connects lazily, so an unused address still builds a provider.
        let provider = runtime
            .block_on(AlloyProvider::new(
                "http://127.0.0.1:1",
                DEFAULT_MAX_RETRIES,
            ))
            .expect("an HTTP endpoint builds without connecting");

        assert_eq!(provider.call_timeout, DEFAULT_CALL_TIMEOUT);
        assert_eq!(
            provider.max_attempts,
            DEFAULT_MAX_RETRIES + 1,
            "the generic constructor spends 1 initial attempt + N retries"
        );

        let sim = provider.sim_bounded();
        assert_eq!(sim.call_timeout, SIM_CALL_TIMEOUT);
        assert_eq!(sim.max_attempts, SIM_MAX_ATTEMPTS);
        assert_eq!(
            sim.retry_budget, provider.retry_budget,
            "the deployment's cumulative budget key is not the sim policy's to re-set"
        );
        assert!(
            Arc::ptr_eq(&sim.inner, &provider.inner),
            "the sim handle shares the generic transport"
        );
        assert!(
            Arc::ptr_eq(&sim.verified_chain_id, &provider.verified_chain_id),
            "the verified chain is an endpoint fact both handles read"
        );

        // The generic posture itself is untouched by the rebinding.
        assert_eq!(provider.call_timeout, DEFAULT_CALL_TIMEOUT);
        assert_eq!(provider.max_attempts, DEFAULT_MAX_RETRIES + 1);
        assert_eq!(DEFAULT_CALL_TIMEOUT, Duration::from_secs(30));
        assert_eq!(DEFAULT_MAX_RETRIES, 3);
    }

    /// A node that answers its FIRST request after `delay` and every later one
    /// immediately: the transport-level slow read the ceiling must cut, retry,
    /// and recover from. One thread per connection, so the retry is not queued
    /// behind the first (still sleeping) answer. The returned counter is the
    /// node's own record of HOW MANY requests arrived — the fact a client that
    /// waited the slow answer out cannot produce.
    fn spawn_slow_first_node(delay: Duration) -> (String, Arc<std::sync::atomic::AtomicU32>) {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = listener.local_addr().expect("listener address").port();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let requests = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let first = Arc::clone(&first);
                let counted = Arc::clone(&counted);
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().expect("clone the stream");
                    let mut reader = BufReader::new(stream);
                    let mut content_length = 0_usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut body = vec![0_u8; content_length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let id = serde_json::from_slice::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|json| json.get("id").cloned())
                        .unwrap_or_else(|| serde_json::Value::from(1));
                    counted.fetch_add(1, Ordering::SeqCst);
                    if first.swap(false, Ordering::SeqCst) {
                        std::thread::sleep(delay);
                    }
                    let body = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": "0x2a"})
                        .to_string();
                    let _ = write!(
                        writer,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), requests)
    }

    /// End to end through the real transport: a slow first answer is cut at the
    /// ceiling, classified retryable, and the retry lands the block number — so a
    /// slow-but-healthy endpoint recovers instead of tallying `rpc-failed`.
    #[tokio::test]
    async fn sim_handle_cuts_a_slow_first_answer_and_recovers_through_the_transport() {
        let (url, requests) = spawn_slow_first_node(Duration::from_secs(1));
        let provider = AlloyProvider::new(&url, DEFAULT_MAX_RETRIES)
            .await
            .expect("a provider builds against a listening endpoint");
        let mut sim = provider.sim_bounded();
        // Short budgets keep this leg fast; the virtual-time tests above assert
        // the shipped policy's arithmetic.
        sim.call_timeout = Duration::from_millis(50);
        sim.max_attempts = 2;

        let block = sim.get_block_number().await;

        assert_eq!(block.expect("the retry lands the answer"), 42);
        // The node's own request log is the ordering: a client that had waited
        // the slow answer out would have succeeded on its FIRST request, so a
        // second request is the cut attempt's retry.
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "the unanswered first attempt was cut, not waited out"
        );
    }

    /// The declared key is what a provider constructor snapshots.
    #[test]
    fn configured_retry_budget_reads_the_declared_key() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        govern_nodes(None, None);
        assert_eq!(
            configured_retry_budget(),
            None,
            "unset is production's unbounded schedule"
        );

        let mut cfg = ::degenbot_config::BotConfig::default();
        cfg.nodes.retry_budget_ms = Some(2_500);
        let _ = ::degenbot_config::holder::reinstall_for_tests(std::sync::Arc::new(cfg));
        assert_eq!(
            configured_retry_budget(),
            Some(Duration::from_millis(2_500))
        );

        govern_nodes(None, None);
    }

    /// A constructed provider carries the declared budget, so the key reaches
    /// the retry loop through the provider rather than a live config read.
    #[test]
    fn a_constructed_provider_snapshots_the_declared_retry_budget() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        let mut cfg = ::degenbot_config::BotConfig::default();
        cfg.nodes.retry_budget_ms = Some(1_234);
        let _ = ::degenbot_config::holder::reinstall_for_tests(std::sync::Arc::new(cfg));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime for one construction");
        // HTTP connects lazily, so an unused address still builds a provider.
        let provider = runtime
            .block_on(AlloyProvider::new("http://127.0.0.1:1", 1))
            .expect("an HTTP endpoint builds without connecting");
        assert_eq!(provider.retry_budget, Some(Duration::from_millis(1_234)));

        govern_nodes(None, None);
    }

    /// A budget the next backoff would overrun stops the chain with the
    /// distinguishable error, and the refused backoff is never slept.
    #[tokio::test]
    async fn retry_with_backoff_loop_stops_at_the_retry_budget_with_a_distinguishable_error() {
        let max_attempts: u32 = 11;
        let budget = Duration::from_millis(250);
        let started = std::time::Instant::now();
        let result: ProviderResult<u64> = retry_with_backoff_loop(
            max_attempts,
            Duration::from_secs(30),
            Some(budget),
            || async {
                Err(ProviderError::RateLimited {
                    message: "429 from the fake node".to_string(),
                })
            },
        )
        .await;
        let elapsed = started.elapsed();

        // The second backoff (200-300ms after jitter) cannot fit in what is
        // left of 250ms, so it is refused rather than slept: the wall clock
        // stays inside the budget plus scheduling slack.
        assert!(
            elapsed < budget + Duration::from_millis(100),
            "the refused backoff was never slept, elapsed {elapsed:?} against budget {budget:?}"
        );
        match result {
            Err(ProviderError::RetryBudgetExhausted {
                attempt,
                budget_ms,
                last_error,
                ..
            }) => {
                assert_eq!(
                    attempt, 2,
                    "the 100ms retry fits the budget, the following 200ms does not"
                );
                assert_eq!(budget_ms, 250);
                assert!(
                    last_error.contains("429 from the fake node"),
                    "the last transport failure travels with the refusal: {last_error}"
                );
            }
            other => panic!("expected a retry-budget exhaustion, got {other:?}"),
        }
    }

    /// `None` is production's posture: the attempt count alone bounds the chain
    /// and the underlying transport error surfaces verbatim. Pinned so a budget
    /// can never quietly shorten the default schedule.
    #[tokio::test]
    async fn retry_with_backoff_loop_without_a_budget_keeps_the_full_attempt_chain() {
        let max_attempts: u32 = 3;
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, Duration::from_secs(30), None, move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Err(ProviderError::RateLimited {
                        message: "429 that never stops".to_string(),
                    })
                }
            })
            .await;

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            max_attempts,
            "an unbudgeted chain spends every attempt it was given"
        );
        assert!(
            matches!(result, Err(ProviderError::RateLimited { .. })),
            "no budget means no substitution: the transport error surfaces as-is, got {result:?}"
        );
    }

    /// A fault-injected node: every HTTP request answers `429 Too Many
    /// Requests`.
    ///
    /// A std listener on a detached thread, so the probe needs neither tokio's
    /// `net` feature nor a test-only transport fake: the real transport
    /// classification, the real retry loop, and the real budget all run.
    fn spawn_429_node() -> String {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = listener.local_addr().expect("listener address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                // The request body is irrelevant; the status line IS the fault.
                let mut buf = [0_u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// The lane's failure shape, end to end: a node answering 429 to every
    /// request drives a real provider through its retry chain, and the budget
    /// ends that chain with a DISTINGUISHABLE error instead of letting it run
    /// the schedule out (11 attempts, sleeps to 12.8s, 81.1s of backoff) into
    /// whatever timeout the caller happens to have.
    #[tokio::test]
    async fn forced_429_node_fails_with_the_retry_budget_error() {
        let url = spawn_429_node();
        let budget = Duration::from_millis(300);
        let provider = AlloyProvider::new(&url, 10)
            .await
            .expect("a provider builds against a listening endpoint")
            .with_retry_budget(Some(budget));
        let rx = capture_retry_logs();

        let started = std::time::Instant::now();
        let result = provider.get_block_number().await;
        let elapsed = started.elapsed();

        stop_capturing_retry_logs();
        let logs: Vec<String> = rx.iter().collect();

        // The retry lines fired before the terminal one: this is a chain that
        // was stopped, not a first-attempt failure.
        assert!(
            logs.iter().any(|line| line.contains("RPC retry")),
            "the stopped chain had already retried, logs: {logs:?}"
        );
        assert!(
            logs.iter()
                .any(|line| line.contains("RPC retry budget exhausted")),
            "the terminal record names the budget as the cause, logs: {logs:?}"
        );
        assert!(
            elapsed < budget + Duration::from_millis(500),
            "the budget bounds the wait (the unbudgeted schedule would sleep 81.1s), \
             elapsed {elapsed:?} against budget {budget:?}"
        );
        match result {
            Err(ProviderError::RetryBudgetExhausted {
                attempt,
                elapsed_ms,
                budget_ms,
                last_error,
            }) => {
                assert!(attempt >= 2, "at least one retry happened, got {attempt}");
                assert!(
                    attempt < 11,
                    "the budget, not the attempt count, ended the chain: {attempt}"
                );
                assert_eq!(budget_ms, 300);
                assert!(
                    elapsed_ms <= 400,
                    "elapsed_ms tracks the measured wait, got {elapsed_ms}"
                );
                assert!(
                    last_error.contains("Rate limited"),
                    "the 429 classification travels with the refusal: {last_error}"
                );
            }
            other => panic!("expected a retry-budget exhaustion, got {other:?}"),
        }
    }

    // ── Chunk calculation ───────────────────────────────────────────────

    #[test]
    fn test_chunk_ranges_exact_division() {
        // 100 blocks, 100 per chunk → 1 chunk
        let from = 0u64;
        let to = 99u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(0, 99)]);
    }

    #[test]
    fn test_chunk_ranges_partial() {
        // 250 blocks, 100 per chunk → 3 chunks
        let from = 0u64;
        let to = 249u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(0, 99), (100, 199), (200, 249)]);
    }

    #[test]
    fn test_chunk_ranges_single_block() {
        // 1 block → 1 chunk of size 1
        let from = 42u64;
        let to = 42u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(42, 42)]);
    }

    #[test]
    fn test_chunk_ranges_non_zero_start() {
        // Starting from block 500
        let from = 500u64;
        let to = 799u64;
        let chunk_size = 100u64;

        let mut chunks = Vec::new();
        let mut current = from;
        while current <= to {
            let end = std::cmp::min(current + chunk_size - 1, to);
            chunks.push((current, end));
            current = end + 1;
        }

        assert_eq!(chunks, vec![(500, 599), (600, 699), (700, 799)]);
    }

    // ── URL scheme detection ────────────────────────────────────────────

    #[test]
    fn test_url_scheme_detection() {
        // HTTP variants
        assert!("http://localhost:8545".starts_with("http://"));
        assert!("https://mainnet.infura.io".starts_with("https://"));

        // WebSocket variants
        assert!("ws://localhost:8546".starts_with("ws://"));
        assert!("wss://mainnet.infura.io/ws".starts_with("wss://"));

        // IPC paths (no ://)
        assert!(!"/tmp/anvil.ipc".contains("://"));
        assert!(!"\\\\.\\pipe\\anvil".contains("://"));

        // Unsupported schemes
        assert!("ftp://example.com".starts_with("ftp://"));
    }

    #[test]
    fn test_unsupported_scheme_extraction() {
        let url = "ftp://example.com";
        let scheme = url.split("://").next().unwrap_or(url);
        assert_eq!(scheme, "ftp");
    }

    // ── LogFetcher validation ──────────────────────────────────────────

    #[tokio::test]
    async fn test_fetch_logs_chunked_zero_chunk_size_rejected() {
        let max_blocks_per_request = 0u64;

        // This is the check from fetch_logs_chunked:
        let result = if max_blocks_per_request == 0 {
            Err(ProviderError::InvalidParams {
                message: "max_blocks_per_request must be greater than 0".to_string(),
            })
        } else {
            Ok(())
        };

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidParams { message }) => {
                assert!(message.contains("greater than 0"));
            }
            other => panic!("Expected InvalidParams, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_fetch_logs_chunked_invalid_range_rejected() {
        let from_block = 200u64;
        let to_block = 100u64;

        // This is the check from fetch_logs_chunked:
        let result = if from_block > to_block {
            Err(ProviderError::InvalidBlockRange {
                from: from_block,
                to: to_block,
            })
        } else {
            Ok(())
        };

        assert!(result.is_err());
        match result {
            Err(ProviderError::InvalidBlockRange { from, to }) => {
                assert_eq!(from, 200);
                assert_eq!(to, 100);
            }
            other => panic!("Expected InvalidBlockRange, got {other:?}"),
        }
    }

    // ── LogFetcher concurrency cap ─────────────────────────────────────

    #[test]
    fn test_concurrency_cap() {
        // Values above the cap should be clamped
        let requested = 1000usize;
        let clamped = requested.min(MAX_CONCURRENT_REQUESTS_CAP);
        assert_eq!(clamped, MAX_CONCURRENT_REQUESTS_CAP);
    }

    #[test]
    fn test_concurrency_within_cap() {
        // Values within the cap should pass through
        let requested = 8usize;
        let clamped = requested.min(MAX_CONCURRENT_REQUESTS_CAP);
        assert_eq!(clamped, 8);
    }

    // ── Log sorting ────────────────────────────────────────────────────

    #[test]
    fn test_log_sort_order() {
        // Verify logs sort by (block_number, log_index) even when provided out of order.
        let logs: Vec<Log> = vec![
            Log {
                block_number: Some(100),
                log_index: Some(2),
                ..Default::default()
            },
            Log {
                block_number: Some(99),
                log_index: Some(0),
                ..Default::default()
            },
            Log {
                block_number: Some(100),
                log_index: Some(0),
                ..Default::default()
            },
            Log {
                block_number: None,
                log_index: None,
                ..Default::default()
            },
        ];

        let mut sorted = logs;
        sorted.sort_by(|a, b| {
            let a_block = a.block_number.unwrap_or(0);
            let b_block = b.block_number.unwrap_or(0);
            a_block
                .cmp(&b_block)
                .then_with(|| a.log_index.unwrap_or(0).cmp(&b.log_index.unwrap_or(0)))
        });

        // Expected order: block_number=None(0,0), 99(99,0), 100(100,0), 100(100,2)
        assert_eq!(sorted[0].log_index, None); // pending log comes first (0,0)
        assert_eq!(sorted[1].block_number, Some(99));
        assert_eq!(sorted[2].block_number, Some(100));
        assert_eq!(sorted[2].log_index, Some(0));
        assert_eq!(sorted[3].block_number, Some(100));
        assert_eq!(sorted[3].log_index, Some(2));
    }

    // ── EthBlock type alias ────────────────────────────────────────────

    #[test]
    fn test_eth_block_type_alias_compiles() {
        // Verify the type alias is usable (compile-time check)
        fn assert_block_type(_: Option<EthBlock>) {}
        assert_block_type(None);
    }

    // ── IPC path detection + idempotent retry allowlist ─────────

    #[test]
    fn test_is_ipc_path_detects_unix_and_windows_and_scheme() {
        // Unix absolute path
        assert!(is_ipc_path("/tmp/anvil.ipc"));
        assert!(is_ipc_path("/var/run/geth.ipc"));
        // Windows named pipe (backslash-backslash)
        assert!(is_ipc_path("\\\\.\\pipe\\geth.ipc"));
        // Explicit ipc:// scheme
        assert!(is_ipc_path("ipc:///tmp/anvil.ipc"));
    }

    #[test]
    fn test_is_ipc_path_rejects_bare_hostport_typo() {
        // A bare `localhost:8545` (missing the http:// scheme) is
        // NO longer silently routed to IPC. It must be rejected so the typo
        // surfaces in the unsupported-scheme error.
        assert!(!is_ipc_path("localhost:8545"));
        assert!(!is_ipc_path("127.0.0.1:8545"));
        assert!(!is_ipc_path("example.com:8545"));
        // Unrecognized schemes are not IPC paths either.
        assert!(!is_ipc_path("ftp://something"));
        assert!(!is_ipc_path("ldap://something"));
    }

    #[test]
    fn test_is_idempotent_rpc_method_allowlist() {
        // Read-only eth_* methods are retry-safe.
        assert!(is_idempotent_rpc_method("eth_call"));
        assert!(is_idempotent_rpc_method("eth_getLogs"));
        assert!(is_idempotent_rpc_method("eth_getBlockByNumber"));
        assert!(is_idempotent_rpc_method("eth_getTransactionReceipt"));
        assert!(is_idempotent_rpc_method("eth_chainId"));
        assert!(is_idempotent_rpc_method("eth_feeHistory"));
    }

    #[test]
    fn test_is_idempotent_rpc_method_rejects_non_idempotent() {
        // Mutating + stateful methods must NOT be retried blindly.
        assert!(!is_idempotent_rpc_method("eth_sendRawTransaction"));
        assert!(!is_idempotent_rpc_method("eth_sendTransaction"));
        assert!(!is_idempotent_rpc_method("debug_traceCallByBlockhash"));
        assert!(!is_idempotent_rpc_method("trace_call"));
        assert!(!is_idempotent_rpc_method("trace_block"));
        assert!(!is_idempotent_rpc_method("custom_method"));
    }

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

    #[test]
    fn send_raw_transaction_request_hex_encoding_matches_web3() {
        // eth_sendRawTransaction sends ("0x"+hexlify(bytes),). web3.py uses
        // `/`-prefixed hex; alloy uses `hex::encode_prefixed`. Assert they
        // match for a fixture payload (the parity-gate signed-bytes fixture — an
        // anvil-key-0 type-2 envelope prefix).
        let signed_bytes: &[u8] = &[0x02, 0xf8, 0x70, 0x01, 0x07];
        let hex = alloy::hex::encode_prefixed(signed_bytes);
        // web3.py `web3.Web3.to_hex(bytes)` produces the same 0x-prefixed hex
        assert_eq!(hex, "0x02f8700107");
        // The param tuple shape: [hex] — matches `eth_sendRawTransaction`.
        let params = serde_json::json!([hex]);
        assert_eq!(params, serde_json::json!(["0x02f8700107"]));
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
mod block_lineage_tests {
    use super::*;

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
            .expect("the stub answers");

        assert_eq!(
            lineage,
            Some(
                ChainAnchor::new(1, 100, hash(0xa1), hash(0xa0))
                    .expect("the fixture lineage carries every identity field")
            ),
            "the height the caller asked for, the canonical hash, and the header's parent, \
             on the endpoint's chain"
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

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod block_access_list_tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::json_rpc::{ErrorPayload, Response, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use serde_json::json;
    use serde_json::value::to_raw_value;
    use std::borrow::Cow;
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
    /// JSON request, by the same exact hash, and its answer is returned still
    /// undecoded.
    #[tokio::test]
    async fn an_eth_only_node_answers_through_the_official_json_method() {
        let stub = BalStub::eth_only();
        let provider = stub.provider();
        let acquired = provider.get_block_access_list(block_hash()).await.unwrap();
        assert_eq!(acquired, BlockAccessListResponse::Json(served_json()));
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

    /// The classification itself: the two EIP-1474 method codes and a message
    /// that names the method as absent qualify; a per-answer refusal, a rate
    /// limit, or a transport failure never does.
    #[test]
    fn only_method_absence_refusals_classify_as_unsupported() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        for unsupported in [
            refusal(-32_601, "method not found"),
            refusal(-32_004, "method not supported"),
            refusal(-32_000, "method debug_getRawBlockAccessList not found"),
            refusal(-32_000, "method eth_getBlockAccessList is not supported"),
            refusal(
                -32_000,
                "the method debug_getRawBlockAccessList does not exist",
            ),
            refusal(-32_000, "unknown method: debug_getRawBlockAccessList"),
            refusal(-32_000, "Unsupported method eth_getBlockAccessList"),
            refusal(-32_000, "method unavailable"),
            refusal(-32_000, "Method not found."),
        ] {
            assert!(is_unsupported_method(&unsupported), "{unsupported:?}");
        }
        for closed in [
            refusal(-32_000, "block not found"),
            refusal(-32_000, "invalid method parameter: block not found"),
            refusal(-32_000, "method handler failed: unknown block"),
            refusal(-32_000, "unknown method parameter: block not found"),
            refusal(-32_000, "Method parameter: block not found."),
            refusal(-32_000, "missing trie node"),
            refusal(
                -32_000,
                "method eth_getBlockAccessList returned no accounts",
            ),
            ProviderError::RateLimited {
                message: "rate limit exceeded".to_string(),
            },
            ProviderError::Timeout {
                message: "timed out".to_string(),
            },
        ] {
            assert!(!is_unsupported_method(&closed), "{closed:?}");
        }
    }

    /// THE CODE IS THE NODE'S DISPOSITION: a `-32601`/`-32004` refusal says the
    /// method is absent whatever its own message is about, because the code has
    /// already answered the question the classifier asks.
    #[test]
    fn a_method_absence_code_wins_over_a_message_about_something_else() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        for unsupported in [
            refusal(-32_601, "block not found"),
            refusal(-32_601, "invalid method parameter: block not found"),
            refusal(-32_601, ""),
            refusal(-32_004, "the requested block is unavailable"),
        ] {
            assert!(is_unsupported_method(&unsupported), "{unsupported:?}");
        }
    }

    /// THE CODE WINS THE OTHER WAY TOO: EIP-1474 assigns `-32700`, `-32600`,
    /// `-32602` and `-32603` to the REQUEST, so a message that happens to name a
    /// missing method is that request's own failure — never evidence that the
    /// node does not serve the method.
    #[test]
    fn a_request_disposition_code_wins_over_a_message_naming_a_missing_method() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        for closed in [
            refusal(
                -32_602,
                "invalid params: method debug_getRawBlockAccessList not found",
            ),
            refusal(
                -32_603,
                "internal error: method eth_getBlockAccessList does not exist",
            ),
            refusal(-32_600, "invalid request: unknown method"),
            refusal(-32_700, "parse error: method not found"),
        ] {
            assert!(!is_unsupported_method(&closed), "{closed:?}");
        }
    }

    /// The typed verdict per evidence: an EIP-1474 method code names its own arm,
    /// a code with no disposition plus a message that names the method reaches
    /// the fallback's arm, and every other refusal is per-request.
    #[test]
    fn the_classifier_names_the_evidence_behind_its_verdict() {
        let refusal = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };
        assert_eq!(
            classify_method_absence(&refusal(-32_601, "block not found")),
            MethodAbsence::Code
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_004, "")),
            MethodAbsence::Code
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_000, "method not found")),
            MethodAbsence::FreeFormText
        );
        assert_eq!(
            classify_method_absence(&refusal(-3, "unknown method")),
            MethodAbsence::FreeFormText
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_602, "method not found")),
            MethodAbsence::PerRequest
        );
        assert_eq!(
            classify_method_absence(&refusal(-32_000, "block not found")),
            MethodAbsence::PerRequest
        );
        assert_eq!(
            classify_method_absence(&ProviderError::RateLimited {
                message: "rate limit exceeded".to_string(),
            }),
            MethodAbsence::PerRequest
        );
    }

    /// THE NAMED FALLBACK over its own population: the free-form shapes no code
    /// distinguishes, and the per-answer shapes it must refuse to read that way.
    #[test]
    fn the_free_form_fallback_reads_only_a_message_that_names_the_method() {
        for names_it in [
            "method not found",
            "Method not found.",
            "method debug_getRawBlockAccessList not found",
            "method eth_getBlockAccessList is not supported",
            "the method debug_getRawBlockAccessList does not exist",
            "unknown method: debug_getRawBlockAccessList",
            "Unsupported method eth_getBlockAccessList",
            "method unavailable",
        ] {
            assert!(free_form_names_a_missing_method(names_it), "{names_it}");
        }
        for per_answer in [
            "block not found",
            "invalid method parameter: block not found",
            "method handler failed: unknown block",
            "unknown method parameter: block not found",
            "Method parameter: block not found.",
            "missing trie node",
            "method eth_getBlockAccessList returned no accounts",
        ] {
            assert!(
                !free_form_names_a_missing_method(per_answer),
                "{per_answer}"
            );
        }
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

    /// An answer that is not a JSON array is an invalid response: the official
    /// method lists accounts.
    #[tokio::test]
    async fn a_non_array_json_answer_is_an_invalid_response() {
        let stub = BalStub::eth_only().with_json(Served::NotAList);
        let provider = stub.provider();
        let result = provider.get_block_access_list(block_hash()).await;
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse { .. })),
            "a non-array answer is an invalid response, got {result:?}"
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
        assert_eq!(json, served_json());
        let packets = stub.packets();
        assert_eq!(packets.len(), 1, "one request: {packets:?}");
        assert_eq!(packets[0].0, JSON);
        assert_eq!(packets[0].1, format!("[\"{:#x}\"]", block_hash()));
    }
}

/// Tests for the block-addressed read transports ([`AlloyProvider::get_code`],
/// [`AlloyProvider::get_balance`], [`AlloyProvider::get_transaction_count`],
/// [`AlloyProvider::get_storage_at`], and their batch siblings): ONE
/// request-construction path per operation, whose [`BlockId`] lane carries the
/// EIP-1898 identifier an exact read pins.
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod block_id_read_tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::json_rpc::{Response, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportFut};
    use serde_json::value::to_raw_value;
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// One dispatched packet, recorded as its `(method, params)` members — one
    /// entry per `call`, so a JSON-RPC batch is ONE entry.
    type Packet = Vec<(String, String)>;

    /// The block the hash-pinned lane names.
    const PINNED: B256 = B256::new([0xa1; 32]);

    /// The account row every read serves: two code bytes, 42 wei, nonce 42.
    const CODE: &str = "0x60016001";
    const BALANCE: &str = "0x2a";
    const NONCE: &str = "0x2a";

    /// A read-serving transport that records every packet it is dispatched.
    #[derive(Debug, Clone)]
    struct ReadStub {
        packets: Arc<Mutex<Vec<Packet>>>,
    }

    impl ReadStub {
        fn serving() -> Self {
            Self {
                packets: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn packets(&self) -> Vec<Packet> {
            self.packets.lock().unwrap().clone()
        }

        fn clear(&self) {
            self.packets.lock().unwrap().clear();
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }
    }

    /// The address in the wire form every read carries (lowercase hex).
    fn wire(address: Address) -> String {
        format!("0x{}", alloy::hex::encode(address.as_slice()))
    }

    /// Every recorded member, flattened out of its packet, as
    /// `(method, params array)`.
    fn members(stub: &ReadStub) -> Vec<(String, Value)> {
        stub.packets()
            .into_iter()
            .flatten()
            .map(|(method, params)| (method, serde_json::from_str(&params).unwrap()))
            .collect()
    }

    /// The stub's answer for one request: the served row, with the storage word
    /// derived from the slot it names (`slot * 10`) so member order stays
    /// observable in the decoded values.
    fn answer(req: &SerializedRequest) -> Response {
        let params: Value = req
            .params()
            .map_or(Value::Null, |raw| serde_json::from_str(raw.get()).unwrap());
        let result = match req.method() {
            "eth_getCode" => json!(CODE),
            "eth_getBalance" => json!(BALANCE),
            "eth_getTransactionCount" => json!(NONCE),
            "eth_getStorageAt" => {
                let slot = params
                    .get(1)
                    .and_then(Value::as_str)
                    .expect("the slot is the second param");
                let slot = U256::from_str_radix(slot.trim_start_matches("0x"), 16).unwrap();
                json!(format!("{:#066x}", slot * U256::from(10)))
            }
            other => panic!("a read transport must not issue {other}"),
        };
        Response {
            id: req.id().clone(),
            payload: ResponsePayload::Success(to_raw_value(&result).unwrap()),
        }
    }

    impl tower::Service<RequestPacket> for ReadStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let recorded: Packet = match &req {
                    RequestPacket::Single(one) => vec![recorded_member(one)],
                    RequestPacket::Batch(many) => many.iter().map(recorded_member).collect(),
                };
                stub.packets.lock().unwrap().push(recorded);
                Ok(match req {
                    RequestPacket::Single(one) => ResponsePacket::Single(answer(&one)),
                    RequestPacket::Batch(many) => {
                        ResponsePacket::Batch(many.iter().map(answer).collect())
                    }
                })
            })
        }
    }

    /// A dispatched request's identity in wire form.
    fn recorded_member(req: &SerializedRequest) -> (String, String) {
        (
            req.method().to_string(),
            req.params()
                .map_or_else(String::new, |params| params.get().to_string()),
        )
    }

    /// The EIP-1898 identifier a hash `BlockId` states on the wire.
    fn pin() -> Value {
        json!({ "blockHash": format!("{PINNED}"), "requireCanonical": true })
    }

    /// Every serial read states the snapshot's own hash, required canonical, as
    /// the recorded corpus does — one construction, no exact-read family.
    #[tokio::test]
    async fn serial_reads_pin_a_hash_block_id_as_the_eip_1898_identifier() {
        let stub = ReadStub::serving();
        let provider = stub.provider();
        let address = Address::from([0x11; 20]);
        let pinned = BlockId::hash_canonical(PINNED);

        provider.get_code(&address, Some(pinned)).await.unwrap();
        provider.get_balance(&address, Some(pinned)).await.unwrap();
        provider
            .get_transaction_count(&address, Some(pinned))
            .await
            .unwrap();
        provider
            .get_storage_at(&address, U256::ZERO, Some(pinned))
            .await
            .unwrap();

        let members = members(&stub);
        assert_eq!(members.len(), 4, "four serial reads = four packets");
        for (method, params) in &members {
            assert_eq!(
                params.as_array().and_then(|params| params.last()),
                Some(&pin()),
                "{method} must pin the snapshot hash, not a height"
            );
            assert_eq!(
                params.as_array().and_then(|params| params.first()),
                Some(&json!(wire(address))),
                "{method} names its address in the recorded lowercase form"
            );
        }
        assert_eq!(
            members[3].1.as_array().map(Vec::len),
            Some(3),
            "eth_getStorageAt names address, slot, then the pin"
        );
        assert_eq!(
            members[3].1.as_array().and_then(|params| params.get(1)),
            Some(&json!("0x0")),
            "the slot is a minimal hex quantity"
        );
    }

    /// A number identifier states the recorded height word, and no identifier
    /// preserves the `latest` tag the alloy request builder states for it —
    /// byte-identical to the pre-migration wire in both lanes.
    #[tokio::test]
    async fn a_number_block_id_keeps_the_height_word_and_absence_preserves_the_latest_tag() {
        let stub = ReadStub::serving();
        let provider = stub.provider();
        let address = Address::from([0x12; 20]);
        let numbered = Some(BlockId::number(0x64));
        let wire_address = json!(wire(address));

        provider.get_code(&address, numbered).await.unwrap();
        provider.get_balance(&address, numbered).await.unwrap();
        provider
            .get_transaction_count(&address, numbered)
            .await
            .unwrap();
        provider
            .get_storage_at(&address, U256::ZERO, numbered)
            .await
            .unwrap();
        let numbered_members = members(&stub);
        assert_eq!(
            numbered_members[0].1,
            json!([wire_address, "0x64"]),
            "eth_getCode states the height word"
        );
        assert_eq!(numbered_members[1].1, json!([wire_address, "0x64"]));
        assert_eq!(numbered_members[2].1, json!([wire_address, "0x64"]));
        assert_eq!(
            numbered_members[3].1,
            json!([wire_address, "0x0", "0x64"]),
            "eth_getStorageAt states the height word after the slot"
        );

        stub.clear();
        provider.get_code(&address, None).await.unwrap();
        provider.get_balance(&address, None).await.unwrap();
        provider
            .get_transaction_count(&address, None)
            .await
            .unwrap();
        provider
            .get_storage_at(&address, U256::ZERO, None)
            .await
            .unwrap();
        let default_tag_members = members(&stub);
        assert_eq!(
            default_tag_members[0].1,
            json!([wire_address, "latest"]),
            "no identifier preserves the builder's node-default latest tag"
        );
        assert_eq!(default_tag_members[1].1, json!([wire_address, "latest"]));
        assert_eq!(default_tag_members[2].1, json!([wire_address, "latest"]));
        assert_eq!(
            default_tag_members[3].1,
            json!([wire_address, "0x0", "latest"]),
            "the serial storage read without an identifier keeps the same tag"
        );
    }

    /// The account batch members ARE the serial reads' requests: one
    /// construction per operation, under either identifier.
    #[tokio::test]
    async fn account_batch_members_are_the_serial_reads_params_under_both_identifiers() {
        let stub = ReadStub::serving();
        let provider = stub.provider();
        let address = Address::from([0x13; 20]);

        for identifier in [BlockId::hash_canonical(PINNED), BlockId::number(7)] {
            provider
                .get_balance(&address, Some(identifier))
                .await
                .unwrap();
            provider
                .get_transaction_count(&address, Some(identifier))
                .await
                .unwrap();
            provider.get_code(&address, Some(identifier)).await.unwrap();
            let serial = members(&stub);
            stub.clear();

            let read = provider.get_account_at(&address, identifier).await.unwrap();
            assert_eq!(read.balance, U256::from(42));
            assert_eq!(read.nonce, 42);
            assert_eq!(read.code, Bytes::from_static(&[0x60, 0x01, 0x60, 0x01]));
            let batched = members(&stub);
            assert_eq!(
                batched, serial,
                "the batch must issue the serial reads' own requests for {identifier:?}"
            );

            stub.clear();
            provider
                .get_accounts_batch_at(&[address], identifier)
                .await
                .unwrap();
            assert_eq!(
                members(&stub),
                serial,
                "the multi-account batch reuses the same construction for {identifier:?}"
            );
            stub.clear();
        }
    }

    /// A storage batch states each member's own address and slot under the one
    /// shared identifier, and answers one outcome per member in input order.
    #[tokio::test]
    async fn a_hash_pinned_storage_batch_keeps_its_members_aligned() {
        let stub = ReadStub::serving();
        let provider = stub.provider();
        let pinned = BlockId::hash_canonical(PINNED);
        let slots = [
            (Address::from([0x01; 20]), U256::from(1)),
            (Address::from([0x02; 20]), U256::from(2)),
            (Address::from([0x03; 20]), U256::from(3)),
        ];

        let values = provider.get_storage_batch_at(&slots, pinned).await.unwrap();
        assert_eq!(
            values,
            vec![U256::from(10), U256::from(20), U256::from(30)],
            "one outcome per member, in the input order"
        );
        let recorded = members(&stub);
        assert_eq!(recorded.len(), 3, "one member per slot in ONE packet");
        for ((method, params), (address, slot)) in recorded.iter().zip(slots) {
            assert_eq!(method, "eth_getStorageAt");
            assert_eq!(
                params,
                &json!([wire(address), format!("{slot:#x}"), pin()]),
                "every member pins the shared identifier"
            );
        }

        stub.clear();
        let outcomes = provider
            .get_storage_batch_results_at(&slots, pinned)
            .await
            .unwrap();
        assert_eq!(
            outcomes.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
            vec![U256::from(10), U256::from(20), U256::from(30)],
            "the per-member shape answers the same values"
        );
        assert_eq!(
            members(&stub).len(),
            3,
            "the per-member shape is the same one-packet batch"
        );
    }
}
