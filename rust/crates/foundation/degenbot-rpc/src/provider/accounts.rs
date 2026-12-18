//! The account and storage read family: one address's balance / nonce / code,
//! one storage slot, and the JSON-RPC batch shapes that read N of them in ONE
//! pinned-block round trip.

use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, StorageValue, B256, U256, U64};
use alloy::providers::ParamsWithBlock;
use alloy::rpc::client::BatchRequest;
use alloy::rpc::json_rpc::{RpcRecv, RpcSend};

use degenbot_core::errors::ProviderResult;

use super::AlloyProvider;
use crate::error_class::IntoProviderError;

/// One member of a JSON-RPC batch before dispatch. The inner waiter is private
/// so a caller cannot read it before the batch has been sent.
struct BatchMember<T> {
    waiter: alloy::rpc::client::Waiter<T>,
}

/// The sent round trip. Waiting members are only settleable through this
/// value, which exists only after `BatchRound::dispatch` awaited the send;
/// the dispatch-before-settle order is therefore carried by the types rather
/// than repeated as a comment at each call site.
struct DispatchedBatch {
    context: &'static str,
}

impl DispatchedBatch {
    async fn settle<T: RpcRecv>(&self, member: BatchMember<T>) -> ProviderResult<T> {
        member
            .waiter
            .await
            .map_err(|e| e.into_provider_error(self.context))
    }
}

/// A JSON-RPC batch under construction. Members are added through `Self::add`
/// and can only be settled after `Self::dispatch` consumes the builder.
struct BatchRound<'a> {
    batch: BatchRequest<'a>,
    context: &'static str,
}

impl<'a> BatchRound<'a> {
    fn new(batch: BatchRequest<'a>, context: &'static str) -> Self {
        Self { batch, context }
    }

    fn add<T: RpcRecv, P: RpcSend>(
        &mut self,
        method: &'static str,
        params: &P,
    ) -> ProviderResult<BatchMember<T>> {
        let waiter = self
            .batch
            .add_call::<_, T>(method, params)
            .map_err(|e| e.into_provider_error(self.context))?;
        Ok(BatchMember { waiter })
    }

    async fn dispatch(self) -> ProviderResult<DispatchedBatch> {
        self.batch
            .send()
            .await
            .map_err(|e| e.into_provider_error(self.context))?;
        Ok(DispatchedBatch {
            context: self.context,
        })
    }
}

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
    /// The [`ProviderError`](degenbot_core::errors::ProviderError) classified from the round's own failure.
    pub async fn get_storage_batch_results_at(
        &self,
        slots: &[(Address, U256)],
        block: BlockId,
    ) -> ProviderResult<Vec<ProviderResult<StorageValue>>> {
        if slots.is_empty() {
            return Ok(Vec::new());
        }
        self.retry_with_backoff(|| async {
            let mut round =
                BatchRound::new(BatchRequest::new(self.inner.client()), GET_STORAGE_CONTEXT);
            let mut waiters = Vec::with_capacity(slots.len());
            for (address, position) in slots {
                // One `ParamsWithBlock` shape per member: the block tag
                // cannot differ across the batch by construction, and the
                // serialized params match `get_storage_at(..).block_id(..)` —
                // height quantity and EIP-1898 pin alike, since `block` IS the
                // serial read's own `BlockId`.
                let params = ParamsWithBlock::new((*address, *position), block);
                waiters.push(round.add::<StorageValue, _>("eth_getStorageAt", &params)?);
            }
            let dispatched = round.dispatch().await?;
            let mut outcomes = Vec::with_capacity(waiters.len());
            for waiter in waiters {
                // One slot's member settles here and its failure stops here: a
                // refused member is THIS slot's answer, never the round's.
                outcomes.push(dispatched.settle(waiter).await);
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
    /// The [`ProviderError`](degenbot_core::errors::ProviderError) classified from the batch's first failing member,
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
    /// The [`ProviderError`](degenbot_core::errors::ProviderError) classified from the batch's first failing member —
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
            let mut round =
                BatchRound::new(BatchRequest::new(self.inner.client()), GET_ACCOUNT_CONTEXT);
            let balance = round.add::<U256, _>("eth_getBalance", &params)?;
            let nonce = round.add::<U64, _>("eth_getTransactionCount", &params)?;
            let code = round.add::<Bytes, _>("eth_getCode", &params)?;
            let dispatched = round.dispatch().await?;
            let balance = dispatched.settle(balance).await?;
            let nonce = dispatched.settle(nonce).await?;
            let code = dispatched.settle(code).await?;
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
    /// The [`ProviderError`](degenbot_core::errors::ProviderError) classified from the round's own failure.
    pub async fn get_accounts_batch_at(
        &self,
        addresses: &[Address],
        block: BlockId,
    ) -> ProviderResult<Vec<ProviderResult<AccountRead>>> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        self.retry_with_backoff(|| async {
            let mut round =
                BatchRound::new(BatchRequest::new(self.inner.client()), GET_ACCOUNTS_CONTEXT);
            let mut waiters = Vec::with_capacity(addresses.len());
            for address in addresses {
                // One `ParamsWithBlock` per address: every member pins the same
                // block tag, and each address's three reads share one pair.
                let params = ParamsWithBlock::new(*address, block);
                let balance = round.add::<U256, _>("eth_getBalance", &params)?;
                let nonce = round.add::<U64, _>("eth_getTransactionCount", &params)?;
                let code = round.add::<Bytes, _>("eth_getCode", &params)?;
                waiters.push((balance, nonce, code));
            }
            let dispatched = round.dispatch().await?;
            let mut reads = Vec::with_capacity(waiters.len());
            for (balance, nonce, code) in waiters {
                // One address's three members settle here and their failures
                // stop here: a refused member is THIS address's answer, never
                // the round's.
                let read: ProviderResult<AccountRead> = async {
                    let balance = dispatched.settle(balance).await?;
                    let nonce = dispatched.settle(nonce).await?;
                    let code = dispatched.settle(code).await?;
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
}
/// Tests for the one-round-trip account read ([`AlloyProvider::get_account_at`]):
/// the batch shape, its byte-identical parameter parity with the serial reads,
/// and its failure classification.
#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod account_read_batch_tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
    use alloy::rpc::json_rpc::{Response, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use degenbot_core::errors::ProviderError;
    use serde_json::json;
    use serde_json::value::to_raw_value;
    use std::sync::Arc;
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
    /// [`ProviderError`](degenbot_core::errors::ProviderError) variant the serial read produced for the same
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
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{ErrorPayload, Response, ResponsePayload, SerializedRequest};
    use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use degenbot_core::errors::ProviderError;
    use serde_json::value::to_raw_value;
    use serde_json::Value;
    use std::borrow::Cow;
    use std::sync::Arc;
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
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{ErrorPayload, Response, ResponsePayload, SerializedRequest};
    use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use degenbot_core::errors::ProviderError;
    use serde_json::value::to_raw_value;
    use std::borrow::Cow;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    /// One dispatched packet, recorded as its `(method, params)` members —
    /// one entry per `call`, so a JSON-RPC batch is ONE entry.
    type Packet = Vec<(String, String)>;

    /// The stub transport's answer for a slot: the slot's own value plus one,
    /// so distinct slots answer distinctly and a misordered batch is visible.
    fn answer_for(slot: &str) -> String {
        let parsed = U256::from_str_radix(slot.strip_prefix("0x").unwrap_or(slot), 16)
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
            let slot_value = U256::from_str_radix(slot.strip_prefix("0x").unwrap_or(slot), 16)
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
    /// [`ProviderError`](degenbot_core::errors::ProviderError) variant the serial read produced.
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
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
    use alloy::rpc::json_rpc::{Response, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportFut};
    use serde_json::value::to_raw_value;
    use serde_json::{json, Value};
    use std::sync::Arc;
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
                let slot =
                    U256::from_str_radix(slot.strip_prefix("0x").unwrap_or(slot), 16).unwrap();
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

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod transaction_count_read_tests {
    use super::*;
    use alloy::eips::BlockNumberOrTag;
    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::ErrorPayload;
    use alloy::transports::mock::{Asserter, MockTransport};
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

    /// `latest` and `pending` tags stay exact and the typed wrapper is
    /// byte-identical to the raw `eth_getTransactionCount` request.
    #[tokio::test]
    async fn transaction_count_latest_and_pending_match_the_raw_call() {
        let asserter = Asserter::new();
        for _ in 0..4 {
            asserter.push_success(&serde_json::json!("0x2a"));
        }
        let provider = mock_provider(&asserter);
        let address = Address::from([0x11; 20]);

        let latest = provider
            .get_transaction_count(&address, Some(BlockId::Number(BlockNumberOrTag::Latest)))
            .await
            .unwrap();
        let pending = provider
            .get_transaction_count(&address, Some(BlockId::Number(BlockNumberOrTag::Pending)))
            .await
            .unwrap();
        let raw_latest = provider
            .make_request(
                "eth_getTransactionCount",
                serde_json::json!([address, "latest"]),
            )
            .await
            .unwrap();
        let raw_pending = provider
            .make_request(
                "eth_getTransactionCount",
                serde_json::json!([address, "pending"]),
            )
            .await
            .unwrap();

        assert_eq!(latest, 42);
        assert_eq!(pending, 42);
        assert_eq!(raw_latest, serde_json::json!("0x2a"));
        assert_eq!(raw_pending, serde_json::json!("0x2a"));
        let requests = asserter.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].method(), "eth_getTransactionCount");
        assert_eq!(
            params(&asserter, 0),
            serde_json::json!(["0x1111111111111111111111111111111111111111", "latest"])
        );
        assert_eq!(
            params(&asserter, 1),
            serde_json::json!(["0x1111111111111111111111111111111111111111", "pending"])
        );
        assert_eq!(params(&asserter, 2), params(&asserter, 0));
        assert_eq!(params(&asserter, 3), params(&asserter, 1));
    }

    /// Strict quantity decoding still refuses doubled prefixes and oversized
    /// nonces before an evidence value can exist.
    #[tokio::test]
    async fn transaction_count_refuses_non_quantity_and_oversized_answers() {
        for spelling in [
            "0x0x1f",
            "0x0X1f",
            "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        ] {
            let asserter = Asserter::new();
            asserter.push_success(&serde_json::json!(spelling));
            let provider = mock_provider(&asserter);
            let result = provider
                .get_transaction_count(
                    &Address::ZERO,
                    Some(BlockId::Number(BlockNumberOrTag::Latest)),
                )
                .await;
            assert!(
                result.is_err(),
                "{spelling} is not a u64 quantity and must not decode"
            );
        }
    }

    /// The idempotent nonce read retries a rate-limited failure exactly like
    /// the raw `make_request` path (which allowlists `eth_getTransactionCount`).
    #[tokio::test(start_paused = true)]
    async fn transaction_count_retries_a_rate_limited_read_like_the_raw_call() {
        let refusal = || ErrorPayload {
            code: -32_005,
            message: "rate limit exceeded".into(),
            data: None,
        };

        let typed_asserter = Asserter::new();
        typed_asserter.push_failure(refusal());
        typed_asserter.push_success(&serde_json::json!("0x7"));
        let typed_provider = mock_provider(&typed_asserter);
        let typed = typed_provider
            .get_transaction_count(
                &Address::ZERO,
                Some(BlockId::Number(BlockNumberOrTag::Latest)),
            )
            .await
            .unwrap();
        assert_eq!(typed, 7);
        assert_eq!(typed_asserter.requests().len(), 2);

        let raw_asserter = Asserter::new();
        raw_asserter.push_failure(refusal());
        raw_asserter.push_success(&serde_json::json!("0x7"));
        let raw_provider = mock_provider(&raw_asserter);
        let raw = raw_provider
            .make_request(
                "eth_getTransactionCount",
                serde_json::json!([Address::ZERO, "latest"]),
            )
            .await
            .unwrap();
        assert_eq!(raw, serde_json::json!("0x7"));
        assert_eq!(raw_asserter.requests().len(), 2);
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod state_cache_retention_tests {
    use super::*;
    use std::sync::Arc;

    use alloy::eips::BlockNumberOrTag;
    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::mock::{Asserter, MockTransport};

    /// Removing the reorgable log/receipt reads from alloy's cache must not
    /// silently disable the default cache layer: a repeated numeric snapshot
    /// state read still resolves from the cache without a second round trip.
    #[tokio::test]
    async fn numeric_snapshot_state_reads_keep_the_default_cache() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!("0x2a"));
        let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
        let inner = ProviderBuilder::default()
            .with_default_caching()
            .connect_client(client)
            .erased();
        let provider = AlloyProvider::from_provider(Arc::new(inner) as Arc<dyn Provider<Ethereum>>);

        let block = Some(BlockId::Number(BlockNumberOrTag::Number(100)));
        let first = provider
            .get_transaction_count(&Address::ZERO, block)
            .await
            .unwrap();
        let second = provider
            .get_transaction_count(&Address::ZERO, block)
            .await
            .unwrap();
        assert_eq!(first, 42);
        assert_eq!(second, 42);
        assert_eq!(
            asserter.requests().len(),
            1,
            "the repeated snapshot state read is still served by the retained cache layer"
        );
    }
}
