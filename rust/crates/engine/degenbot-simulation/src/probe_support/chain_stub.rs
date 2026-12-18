//! The scripted chain stub the delta and retention suites drive: one storage
//! word per `(height, account, slot)` request and one raw list per exact block
//! hash, recording every dispatched request so a test can count exactly what
//! took the dynamic path. Hand-scripted scenarios set the chain truth directly
//! (values may change from block to block); the modeled chain
//! ([`modeled_chain::StubChain`]) derives its answers instead — pick this stub
//! when the test names the values.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use alloy::primitives::{Address, B256, U256};
use alloy::providers::RootProvider;
use alloy::rpc::client::ClientBuilder;
use alloy::rpc::json_rpc::{
    ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
};
use alloy::transports::{TransportError, TransportFut};
use serde_json::value::to_raw_value;
use serde_json::Value;

// The codec family the engine decodes with, named through the crate that OWNS
// the BAL decode (`degenbot_simulation` re-exports it): a shared fixture that
// pinned its own copy would let the two drift apart.
use crate::alloy_eip7928::bal::{Bal, DecodedBal};
use crate::sim::storage_memo::ReadAnchor;

use degenbot_rpc::provider::AlloyProvider;

/// The stub's per-`(height, account, slot)` answer table — one block's chain
/// truth.
pub type ChainValues = HashMap<(u64, Address, U256), u64>;

/// The value every unlisted storage word answers with.
pub const SERVED: u64 = 42;

/// The worked EIP-7928 list the codec and capability suites share: one account,
/// four slot changes, two read-only slots, and the three account-level change
/// lists. Bytes this tree FULLY decodes, so a fixture serving them can only fail
/// where the test means it to.
#[must_use]
pub fn worked_list() -> Vec<u8> {
    alloy::hex::decode(concat!(
        "f845f843941111111111111111111111111111111111111111d4c801c6c28007c2022aca02c8",
        "c4018203e8c20380c20304cbca05880de0b6b3a7640000c3c2062ac5c407826000",
    ))
    .expect("the worked fixture is valid hex")
}

/// A chain stub serving the serial storage read and the raw block access list
/// at exact hashes, recording every dispatched request.
#[derive(Debug, Clone)]
pub struct ChainStub {
    requests: Arc<Mutex<Vec<String>>>,
    bal_by_hash: Arc<Mutex<HashMap<B256, Vec<u8>>>>,
    bal_json_by_hash: Arc<Mutex<HashMap<B256, Value>>>,
    bal_raw_unsupported: Arc<AtomicBool>,
    bal_json_unsupported: Arc<AtomicBool>,
    bal_null: Arc<AtomicBool>,
    head: Arc<AtomicU64>,
    lineage: Arc<Mutex<HashMap<u64, (B256, B256)>>>,
    /// The optional EIP-7928 `blockAccessListHash` each scripted header serves.
    header_bal_hash: Arc<Mutex<HashMap<u64, B256>>>,
    /// The height each exact block hash names — the resolution a hash-pinned
    /// storage read needs. A pin at a hash no scripted header and no
    /// [`Self::exact`] registration names refuses.
    pins: Arc<Mutex<HashMap<B256, u64>>>,
    head_unreadable: Arc<AtomicBool>,
    lineage_unreadable: Arc<AtomicBool>,
    down: Arc<AtomicBool>,
    values: Arc<Mutex<ChainValues>>,
    refused: Arc<Mutex<HashSet<(u64, Address, U256)>>>,
    /// Explicit opt-in for the legacy constant default word `SERVED` on an
    /// unscripted triple; default OFF so a misspelled slot refuses loudly.
    serve_default_word: Arc<AtomicBool>,
    hold: Arc<AtomicBool>,
    slow: Arc<AtomicBool>,
    /// The deferred BAL gate: while armed, a BAL fetch is genuinely in flight
    /// and only [`Self::release_bal`] answers it.
    bal_deferred: Arc<AtomicBool>,
    bal_release: Arc<tokio::sync::watch::Sender<bool>>,
    storage_singles: Arc<AtomicUsize>,
    storage_batched: Arc<AtomicUsize>,
}

impl Default for ChainStub {
    fn default() -> Self {
        let (bal_release, _) = tokio::sync::watch::channel(false);
        Self {
            requests: Arc::default(),
            bal_by_hash: Arc::default(),
            bal_json_by_hash: Arc::default(),
            bal_raw_unsupported: Arc::default(),
            bal_json_unsupported: Arc::default(),
            bal_null: Arc::default(),
            head: Arc::default(),
            lineage: Arc::default(),
            header_bal_hash: Arc::default(),
            pins: Arc::default(),
            head_unreadable: Arc::default(),
            lineage_unreadable: Arc::default(),
            down: Arc::default(),
            values: Arc::default(),
            refused: Arc::default(),
            serve_default_word: Arc::default(),
            hold: Arc::default(),
            slow: Arc::default(),
            bal_deferred: Arc::default(),
            bal_release: Arc::new(bal_release),
            storage_singles: Arc::default(),
            storage_batched: Arc::default(),
        }
    }
}

impl ChainStub {
    #[must_use]
    pub fn serving() -> Self {
        Self::default()
    }

    /// Serving mode WITH the explicit legacy opt-in: any unscripted storage
    /// triple answers the constant `SERVED` word. Fixtures that script every
    /// read they care about should stay on `serving()` so a misspelt slot
    /// refuses loudly.
    #[must_use]
    pub fn serving_unscripted() -> Self {
        let stub = Self::default();
        stub.serve_unscripted_default_word();
        stub
    }

    /// Explicitly opt into serving the constant `SERVED` word for any
    /// `(height, address, slot)` the scenario never scripted. Off by default:
    /// a misspelled slot or forgotten leg must refuse loudly, not read 42.
    pub fn serve_unscripted_default_word(&self) {
        self.serve_default_word.store(true, Ordering::Relaxed);
    }

    /// Serve one storage word of one block's post state — the chain truth a
    /// dynamic read at `height` returns.
    pub fn serve_at(&self, height: u64, address: Address, slot: U256, value: u64) {
        self.values
            .lock()
            .unwrap()
            .insert((height, address, slot), value);
    }

    /// Serve `debug_getRawBlockAccessList` with these raw bytes at ONE exact
    /// block hash.
    pub fn serve_bal_at(&self, hash: B256, bytes: Vec<u8>) {
        self.bal_by_hash.lock().unwrap().insert(hash, bytes);
    }

    /// Serve `eth_getBlockAccessList` with this JSON value VERBATIM at ONE exact
    /// block hash — the malformed / non-array / missing-field answers a raw
    /// fixture cannot express.
    pub fn serve_bal_json_at(&self, hash: B256, json: Value) {
        self.bal_json_by_hash.lock().unwrap().insert(hash, json);
    }

    /// Serve the current canonical head: `eth_blockNumber` answers `number`, and
    /// that number's header names `hash` (its parent is the zero hash).
    pub fn serve_head(&self, number: u64, hash: B256, parent_hash: B256) {
        self.set_head_number(number);
        self.lineage
            .lock()
            .unwrap()
            .insert(number, (hash, parent_hash));
    }

    /// Serve an EIP-7928 `blockAccessListHash` on the scripted header at
    /// `number` — the header field a BAL fetch binds against. A header without
    /// one skips the binding.
    pub fn serve_head_bal_hash(&self, number: u64, bal_hash: B256) {
        self.header_bal_hash
            .lock()
            .unwrap()
            .insert(number, bal_hash);
    }

    /// Report `number` as the head while serving NO header at it — a node whose
    /// reported height has no canonical block.
    pub fn set_head_number(&self, number: u64) {
        self.head.store(number, Ordering::Relaxed);
    }

    /// Fail `eth_blockNumber` the way an endpoint that cannot report its head
    /// answers.
    pub fn set_head_unreadable(&self, unreadable: bool) {
        self.head_unreadable.store(unreadable, Ordering::Relaxed);
    }

    /// Fail `eth_getBlockByNumber` the way a refused header read answers.
    pub fn set_lineage_unreadable(&self, unreadable: bool) {
        self.lineage_unreadable.store(unreadable, Ordering::Relaxed);
    }

    /// Fail EVERY request at the transport: a node that answers nothing at all.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::Relaxed);
    }

    /// Refuse BOTH BAL representations the way a node without EIP-7928 support
    /// answers.
    pub fn set_bal_unsupported(&self, unsupported: bool) {
        self.set_bal_raw_unsupported(unsupported);
        self.set_bal_json_unsupported(unsupported);
    }

    /// Refuse ONLY the raw RLP representation
    /// (`debug_getRawBlockAccessList`) — the eth-only node.
    pub fn set_bal_raw_unsupported(&self, unsupported: bool) {
        self.bal_raw_unsupported
            .store(unsupported, Ordering::Relaxed);
    }

    /// Refuse ONLY the official JSON representation
    /// (`eth_getBlockAccessList`) — the raw-only node.
    pub fn set_bal_json_unsupported(&self, unsupported: bool) {
        self.bal_json_unsupported
            .store(unsupported, Ordering::Relaxed);
    }

    /// Answer the BAL request with JSON `null` — no list at that hash.
    pub fn set_bal_null(&self, null: bool) {
        self.bal_null.store(null, Ordering::Relaxed);
    }

    /// Refuse one storage word at one height the way a node that cannot serve
    /// the slot answers — the member's own failure, not the round's.
    pub fn refuse_at(&self, height: u64, address: Address, slot: U256) {
        self.refused.lock().unwrap().insert((height, address, slot));
    }

    /// Serve a previously refused storage word again — the healed node a
    /// retried identity reads from.
    pub fn allow_at(&self, height: u64, address: Address, slot: U256) {
        self.refused
            .lock()
            .unwrap()
            .remove(&(height, address, slot));
    }

    /// Hold every request without answering: the round is genuinely in flight
    /// and only a dropped caller ends it (the abandoned-round path).
    pub fn set_hold(&self, hold: bool) {
        self.hold.store(hold, Ordering::Relaxed);
    }

    /// Answer every request one cooperative yield later, so a round is
    /// observably in flight across a poll (the in-flight coalescing path).
    pub fn set_slow(&self, slow: bool) {
        self.slow.store(slow, Ordering::Relaxed);
    }

    /// Defer every BAL answer until [`Self::release_bal`]: the fetch is
    /// genuinely in flight — the caller's future is pending on a gate only the
    /// test can open — which is what makes a wait's registration observable
    /// before its notification.
    pub fn defer_bal(&self) {
        self.bal_release.send_replace(false);
        self.bal_deferred.store(true, Ordering::Relaxed);
    }

    /// Answer the deferred BAL fetches, completing every preparation parked on
    /// the gate.
    pub fn release_bal(&self) {
        self.bal_deferred.store(false, Ordering::Relaxed);
        self.bal_release.send_replace(true);
    }

    pub fn clear(&self) {
        self.requests.lock().unwrap().clear();
        self.storage_singles.store(0, Ordering::Relaxed);
        self.storage_batched.store(0, Ordering::Relaxed);
    }

    /// Storage reads dispatched as their own single request — the shape a
    /// serial fallback would produce.
    #[must_use]
    pub fn storage_singles(&self) -> usize {
        self.storage_singles.load(Ordering::Relaxed)
    }

    /// Storage reads dispatched as batch members — the shape the read hub's
    /// rounds produce.
    #[must_use]
    pub fn storage_batched(&self) -> usize {
        self.storage_batched.load(Ordering::Relaxed)
    }

    /// BAL fetches dispatched, through EITHER official representation.
    #[must_use]
    pub fn bal_requests(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request.starts_with("debug_getRawBlockAccessList")
                    || request.starts_with("eth_getBlockAccessList")
            })
            .count()
    }

    /// Every dispatched request's `method params` identity, in order.
    #[must_use]
    pub fn dispatched(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// Every dispatched method's name, in order — what the negotiation chose.
    #[must_use]
    pub fn methods(&self) -> Vec<String> {
        self.dispatched()
            .into_iter()
            .map(|request| request.split(' ').next().unwrap_or_default().to_string())
            .collect()
    }

    /// Storage reads dispatched — one `eth_getStorageAt` per dynamic miss.
    #[must_use]
    pub fn storage_members(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with("eth_getStorageAt"))
            .count()
    }

    #[must_use]
    pub fn provider(&self) -> AlloyProvider {
        let client = ClientBuilder::default().transport(self.clone(), true);
        let root: RootProvider = RootProvider::new(client);
        AlloyProvider::from_provider(Arc::new(root))
    }

    /// Record one dispatched request's identity. `eth_chainId` is skipped: the
    /// chain id is the ENDPOINT's binding fact (read once to name a
    /// [`ChainAnchor`](degenbot_core::canonical_head::ChainAnchor)), not one of
    /// the scripted reads the tests' dispatch assertions count.
    fn record(&self, one: &SerializedRequest) {
        if one.method() == "eth_chainId" {
            return;
        }
        self.requests.lock().unwrap().push(format!(
            "{} {}",
            one.method(),
            one.params()
                .map_or_else(String::new, |p| p.get().to_string())
        ));
    }

    /// One dispatched request's identity in wire form.
    fn answer(&self, req: &SerializedRequest) -> Response {
        let payload = if req.method() == "debug_getRawBlockAccessList" {
            self.answer_bal(req)
        } else if req.method() == "eth_getBlockAccessList" {
            self.answer_bal_json(req)
        } else if req.method() == "eth_getStorageAt" {
            self.answer_storage(req)
        } else if req.method() == "eth_blockNumber" {
            self.answer_head()
        } else if req.method() == "eth_getBlockByNumber" {
            self.answer_lineage(req)
        } else if req.method() == "eth_chainId" {
            // The lineage read names its ChainAnchor with the endpoint's chain
            // (ADR-105 D1); the stub is the scripted chain's only endpoint.
            ResponsePayload::Success(
                to_raw_value(&Value::String("0x1".to_string())).expect("a quantity serializes"),
            )
        } else {
            panic!("a scripted read must not issue {}", req.method())
        };
        Response {
            id: req.id().clone(),
            payload,
        }
    }

    /// Register `hash` as the block at `number` — the test's own statement of
    /// the chain's lineage, whose minting site knows both halves while the wire
    /// pin carries only one.
    pub fn pin(&self, number: u64, hash: B256) {
        self.pins.lock().unwrap().insert(hash, number);
    }

    /// The exact anchor `number` names at `hash`, registered so a hash-pinned
    /// read resolves to that block's scripted truth.
    #[must_use]
    pub fn exact(&self, number: u64, hash: B256) -> ReadAnchor {
        self.pin(number, hash);
        ReadAnchor::identified(number, hash)
    }

    /// The height a storage member's block identifier names: the quantity an
    /// unresolved observation states, or the height this scripted chain holds
    /// for an EIP-1898 pin. A pin at a hash the chain does not hold — an
    /// abandoned or replaced block — is a HARD refusal, so the stub's default
    /// word can never stand in for a block it never scripted.
    fn pinned_height(&self, req: &SerializedRequest) -> Result<u64, ResponsePayload> {
        let params: Value =
            serde_json::from_str(req.params().expect("a member carries params").get())
                .expect("member params are JSON");
        match params.get(2) {
            Some(Value::String(tag)) => Ok(degenbot_core::hex_utils::parse_hex_digits::<u64>(
                tag.strip_prefix("0x").unwrap_or(tag),
            )
            .expect("the block tag is a hex quantity")),
            Some(identifier) => {
                if identifier.get("requireCanonical").and_then(Value::as_bool) != Some(true) {
                    return Err(rpc_failure("a pinned read requires a canonical block"));
                }
                let hash: B256 = identifier
                    .get("blockHash")
                    .and_then(Value::as_str)
                    .expect("the pin names a block hash")
                    .parse()
                    .expect("the pinned hash parses");
                if let Some(number) = self.pins.lock().unwrap().get(&hash).copied() {
                    return Ok(number);
                }
                self.lineage
                    .lock()
                    .unwrap()
                    .iter()
                    .find_map(|(number, (held, _))| (*held == hash).then_some(*number))
                    .ok_or_else(|| rpc_failure("the scripted chain holds no block at that hash"))
            }
            None => Err(rpc_failure("the member carries no block identifier")),
        }
    }

    /// The head number a probe reads: the stub's scripted canonical height.
    fn answer_head(&self) -> ResponsePayload {
        if self.head_unreadable.load(Ordering::Relaxed) {
            return rpc_failure("the node cannot report its current head");
        }
        let head = self.head.load(Ordering::Relaxed);
        ResponsePayload::Success(
            to_raw_value(&Value::String(format!("{head:#x}"))).expect("a quantity serializes"),
        )
    }

    /// One header read: the identity `(number, hash)` the cell's lineage names,
    /// or JSON `null` for a number this chain has no block at.
    fn answer_lineage(&self, req: &SerializedRequest) -> ResponsePayload {
        if self.lineage_unreadable.load(Ordering::Relaxed) {
            return rpc_failure("the node refuses this header");
        }
        let tag = first_param(req);
        let number = degenbot_core::hex_utils::parse_hex_digits::<u64>(
            tag.strip_prefix("0x").unwrap_or(&tag),
        )
        .expect("the block number is a hex quantity");
        match self.lineage.lock().unwrap().get(&number) {
            Some((hash, parent_hash)) => {
                let block_access_list_hash =
                    self.header_bal_hash.lock().unwrap().get(&number).copied();
                let mut header = serde_json::json!({
                    "number": format!("0x{number:x}"),
                    "hash": hash,
                    "parentHash": parent_hash,
                });
                if let Some(block_access_list_hash) = block_access_list_hash {
                    header["blockAccessListHash"] = serde_json::json!(block_access_list_hash);
                }
                ResponsePayload::Success(to_raw_value(&header).expect("a header serializes"))
            }
            None => ResponsePayload::Success(to_raw_value(&Value::Null).expect("null")),
        }
    }

    fn answer_bal(&self, req: &SerializedRequest) -> ResponsePayload {
        if self.bal_raw_unsupported.load(Ordering::Relaxed) {
            return ResponsePayload::Failure(ErrorPayload {
                code: -32_601,
                message: Cow::Borrowed("the method debug_getRawBlockAccessList does not exist"),
                data: None,
            });
        }
        if self.bal_null.load(Ordering::Relaxed) {
            return ResponsePayload::Success(to_raw_value(&Value::Null).unwrap());
        }
        let hash: B256 = first_param(req)
            .parse()
            .expect("the block hash is the first param");
        match self.bal_by_hash.lock().unwrap().get(&hash) {
            Some(raw) => ResponsePayload::Success(
                to_raw_value(&alloy::primitives::Bytes::copy_from_slice(raw)).unwrap(),
            ),
            None => ResponsePayload::Failure(ErrorPayload {
                code: -32_000,
                message: Cow::Borrowed("no block access list at that hash"),
                data: None,
            }),
        }
    }

    /// The same list through the OFFICIAL JSON method: one fixture, both
    /// representations, so a scenario reads the same either way.
    fn answer_bal_json(&self, req: &SerializedRequest) -> ResponsePayload {
        if self.bal_json_unsupported.load(Ordering::Relaxed) {
            return ResponsePayload::Failure(ErrorPayload {
                code: -32_601,
                message: Cow::Borrowed("the method eth_getBlockAccessList does not exist"),
                data: None,
            });
        }
        if self.bal_null.load(Ordering::Relaxed) {
            return ResponsePayload::Success(to_raw_value(&Value::Null).unwrap());
        }
        let hash: B256 = first_param(req)
            .parse()
            .expect("the block hash is the first param");
        if let Some(json) = self.bal_json_by_hash.lock().unwrap().get(&hash) {
            return ResponsePayload::Success(to_raw_value(json).expect("a JSON answer"));
        }
        match self.bal_by_hash.lock().unwrap().get(&hash) {
            Some(raw) => ResponsePayload::Success(to_raw_value(&bal_json(raw)).unwrap()),
            None => ResponsePayload::Failure(ErrorPayload {
                code: -32_000,
                message: Cow::Borrowed("no block access list at that hash"),
                data: None,
            }),
        }
    }

    fn answer_storage(&self, req: &SerializedRequest) -> ResponsePayload {
        let address = param(req, 0)
            .parse()
            .expect("the address is the first param");
        let slot = storage_slot(&param(req, 1)).expect("the slot is the second param");
        let height = match self.pinned_height(req) {
            Ok(height) => height,
            Err(refusal) => return refusal,
        };
        if self
            .refused
            .lock()
            .unwrap()
            .contains(&(height, address, slot))
        {
            return ResponsePayload::Failure(ErrorPayload {
                code: -32_000,
                message: Cow::Borrowed("the node refuses this storage slot"),
                data: None,
            });
        }
        let value = match self
            .values
            .lock()
            .unwrap()
            .get(&(height, address, slot))
            .copied()
        {
            Some(value) => value,
            None if self.serve_default_word.load(Ordering::Relaxed) => SERVED,
            None => {
                return rpc_failure(&format!(
                    "the scripted chain serves no storage word for ({height}, {address}, {slot})"
                ));
            }
        };
        ResponsePayload::Success(to_raw_value(&Value::String(format!("{value:#x}"))).unwrap())
    }
}

/// A JSON-RPC failure payload: the node answered, and the answer is an error.
fn rpc_failure(message: &str) -> ResponsePayload {
    ResponsePayload::Failure(ErrorPayload {
        code: -32_000,
        message: Cow::Owned(message.to_string()),
        data: None,
    })
}

/// The official `eth_getBlockAccessList` JSON equivalent of these raw list bytes
/// — the SAME fixture in the node's other representation. Bytes that are not one
/// complete list answer with a JSON list whose account carries an unparseable
/// address, so a malformed fixture stays malformed in both representations.
fn bal_json(raw: &[u8]) -> Value {
    match DecodedBal::from_rlp_bytes_as::<Bal>(alloy::primitives::Bytes::copy_from_slice(raw)) {
        Ok(decoded) => serde_json::to_value(decoded.as_bal()).expect("the list serializes"),
        Err(_) => serde_json::json!([{"address": "0xnothex"}]),
    }
}

/// One `eth_getStorageAt` slot parameter, as the stub node reads it.
///
/// The caller expects it — a slot the probe misspells is a broken probe call,
/// not a serving decision — so this door only owns the READ. Quantities follow
/// [`degenbot_core::hex_utils::parse_prefixed_quantity`]: `0x`/`0X` selects
/// hex, `0o`/`0O` octal, `0b`/`0B` binary, otherwise decimal; a digit-free body
/// is refused rather than answered as zero (the zero word the probe never
/// asked for).
fn storage_slot(text: &str) -> Result<U256, String> {
    degenbot_core::hex_utils::parse_prefixed_quantity::<U256>(text)
        .map_err(|error| format!("the slot {text:?} does not parse: {error}"))
}

/// The `n`th request param as raw text.
fn param(req: &SerializedRequest, n: usize) -> String {
    let params: Value = serde_json::from_str(req.params().expect("a member carries params").get())
        .expect("member params are JSON");
    params
        .get(n)
        .and_then(Value::as_str)
        .expect("the member carries the param")
        .to_string()
}

fn first_param(req: &SerializedRequest) -> String {
    param(req, 0)
}

impl tower::Service<RequestPacket> for ChainStub {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        let stub = self.clone();
        let defers_bal = stub.bal_deferred.load(Ordering::Relaxed)
            && match &req {
                RequestPacket::Single(one) => one.method().ends_with("BlockAccessList"),
                RequestPacket::Batch(many) => many
                    .iter()
                    .any(|one| one.method().ends_with("BlockAccessList")),
            };
        if defers_bal {
            // The deferred mock: the BAL fetch is dispatched and parked on the
            // test's gate, so a preparation is observably in flight and only
            // the release answers it.
            let mut released = stub.bal_release.subscribe();
            return Box::pin(async move {
                let _ = released.wait_for(|open| *open).await;
                stub.call_now(req).await
            });
        }
        stub.call_now(req)
    }
}

impl ChainStub {
    /// The answering future for one request — the node's own response
    /// construction, after the hold/down/slow handling.
    fn call_now(&self, req: RequestPacket) -> TransportFut<'static> {
        let stub = self.clone();
        if stub.hold.load(Ordering::Relaxed) {
            // A request the node never answers: the caller's round stays in
            // flight until it is abandoned.
            return Box::pin(std::future::pending());
        }
        if stub.down.load(Ordering::Relaxed) {
            return Box::pin(async { Err(TransportError::local_usage_str("the node is down")) });
        }
        let slow = stub.slow.load(Ordering::Relaxed);
        Box::pin(async move {
            if slow {
                tokio::task::yield_now().await;
            }
            match req {
                RequestPacket::Single(one) => {
                    stub.record(&one);
                    if one.method() == "eth_getStorageAt" {
                        stub.storage_singles.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(ResponsePacket::Single(stub.answer(&one)))
                }
                RequestPacket::Batch(many) => {
                    for one in &many {
                        if one.method() == "eth_getStorageAt" {
                            stub.storage_batched.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Ok(ResponsePacket::Batch(
                        many.iter()
                            .map(|one| {
                                stub.record(one);
                                stub.answer(one)
                            })
                            .collect(),
                    ))
                }
            }
        })
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, clippy::panic)]
mod tests {
    use super::{storage_slot, ChainStub, ResponsePayload, SERVED};
    use alloy::primitives::{Address, U256};
    use alloy::rpc::json_rpc::{Id, Request, SerializedRequest};

    /// The digit-free family at the stub node's slot door: the shared
    /// `parse_prefixed_quantity` reader refuses a digit-free body, so the slot
    /// door refuses instead of serving the zero word the probe never asked for.
    /// (The caller `expect`s, so a misspelled slot still fails the run loudly.)
    #[test]
    fn the_stub_slot_door_refuses_digit_free_bodies_in_every_spelling() {
        for text in ["", "  ", "0x", "0X", "_", "0x_"] {
            assert!(
                storage_slot(text).is_err(),
                "stub slot {text:?} must refuse a digit-free body"
            );
        }
        // The pinned readable cases: the wire spelling and a decimal body.
        assert_eq!(storage_slot("0x7").expect("a wire slot"), U256::from(7u8));
        assert_eq!(storage_slot("7").expect("a decimal slot"), U256::from(7u8));

        for text in [" 10", "10 ", " 0x10 "] {
            assert!(
                storage_slot(text).is_err(),
                "{text:?} must refuse a padded body"
            );
        }
    }

    /// An unscripted `(height, address, slot)` refuses by default; the legacy
    /// constant word is served only after an explicit opt-in.
    #[test]
    fn an_unscripted_storage_triple_refuses_unless_the_default_word_is_opted_in() {
        let stub = ChainStub::serving();
        let address = Address::new([0x11; 20]);
        let slot = U256::from(2u64);
        let request = SerializedRequest::try_from(Request::new(
            "eth_getStorageAt",
            Id::Number(1),
            serde_json::json!([format!("{address:#x}"), format!("{slot:#x}"), "0x64"]),
        ))
        .expect("a storage request serializes");

        let ResponsePayload::Failure(payload) = stub.answer_storage(&request) else {
            panic!("an unscripted storage triple must refuse, not serve a plausible word");
        };
        assert!(
            payload.message.contains("serves no storage word"),
            "the refusal names the unscripted triple: {}",
            payload.message
        );

        stub.serve_unscripted_default_word();
        let ResponsePayload::Success(raw) = stub.answer_storage(&request) else {
            panic!("the opted-in default word answers");
        };
        assert!(
            raw.get().contains(&format!("{SERVED:#x}")),
            "the explicit opt-in serves SERVED: {}",
            raw.get()
        );
    }
}
