//! The scripted chain the activation and verification seams read against.
//!
//! One exact head block (and its parent), one answer per `(target, selector)`,
//! and the code each address holds there. Every hash-pinned read must name one
//! of those two blocks' hashes, so a seam that reads at an ambient position (or
//! at a third block) fails here instead of passing on a tolerant double.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::missing_panics_doc,
    clippy::new_without_default,
    reason = "the scripted chain is a test/soak harness, not a shipped surface: its builder \
              methods return Self by construction, its probes panic exactly where a test \
              assertion would, and every accessor's answer is its caller's assertion input"
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use alloy::primitives::{Address, Bytes, B256};
use alloy::providers::RootProvider;
use alloy::rpc::client::ClientBuilder;
use alloy::rpc::json_rpc::{
    ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
};
use alloy::transports::{TransportError, TransportFut};
use degenbot_rpc::provider::AlloyProvider;
use serde_json::{json, value::to_raw_value, Value};

/// The code every address holds unless the fixture says otherwise.
const DEFAULT_CODE: [u8; 2] = [0x60, 0x00];

/// The chain id every fixture serves.
pub const CHAIN_ID: u64 = 1;

/// The offset a replacement branch's identities are stated from, so a reorged
/// block never collides with the pre-reorg one at its height.
const REPLACEMENT_BASE: u64 = 100_000;

/// How often a request parked at a hold barrier re-checks its release.
const HOLD_SLICE: Duration = Duration::from_millis(2);

/// The identity the replacement branch states at `number`.
pub fn replacement_hash(number: u64) -> B256 {
    B256::from(alloy::primitives::U256::from(REPLACEMENT_BASE + number))
}

/// The height (and identity) every fixture serves, and its parent — the one pre-
/// block read position the refresh's parent anchors resolve to.
pub const HEAD_NUMBER: u64 = 100;
pub const HEAD_HASH: B256 = B256::new([0xaa; 32]);
pub const HEAD_PARENT: B256 = B256::new([0xbb; 32]);
pub const PARENT_NUMBER: u64 = HEAD_NUMBER - 1;
pub const PARENT_HASH: B256 = B256::new([0xcc; 32]);

/// What one scripted `eth_call` answers.
#[derive(Debug, Clone)]
pub enum Answer {
    /// The call returns these bytes.
    Return(Bytes),
    /// The call reverts at the anchor.
    Revert,
    /// The node refuses the call (a transport-class failure).
    Refuse { code: i64, message: String },
}

/// One request the seam issued, as the wire carried it.
#[derive(Debug, Clone)]
pub struct Issued {
    pub method: String,
    pub params: Value,
}

impl Issued {
    /// The calldata's 4-byte selector, lowercase, when this is an `eth_call`.
    pub fn selector(&self) -> Option<String> {
        let data = self.params.get(0)?.get("data")?.as_str()?;
        Some(data.get(..10)?.to_lowercase())
    }

    /// The block identifier this request named.
    pub fn block_id(&self) -> Option<&Value> {
        self.params.get(1)
    }

    /// The target address this request named.
    pub fn to(&self) -> Option<Address> {
        self.params.get(0)?.get("to")?.as_str()?.parse().ok()
    }
}

/// What one block TAG answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagAnswer {
    /// The tag names this height, answered as a complete block body.
    Block(u64),
    /// The tag answers no block at all (a null result).
    Null,
    /// The node rejects the tag's request shape.
    Unsupported,
    /// The node fails the request outright (a transport-class failure, answered
    /// with a generic server-error code rather than an unsupported-tag shape).
    Failed,
}

#[derive(Clone)]
struct ChainState {
    chain_id: u64,
    code: BTreeMap<Address, Bytes>,
    answers: BTreeMap<(Address, [u8; 4]), Answer>,
    stall_calls: bool,
    latest: TagAnswer,
    finalized: TagAnswer,
    /// The numeric height span this chain serves with a coherent synthetic
    /// identity, beyond the fixture's own head and parent. A height outside it
    /// answers no block, exactly as an unscripted height always has.
    header_window: Option<(u64, u64)>,
    /// Every block hash this chain has served, plus the fixture's own two: the
    /// hash-pinned read seam accepts a pin only for a block it has named.
    served_hashes: std::collections::HashSet<B256>,
    /// The height a replacement branch forks at: every height at or above it
    /// answers a replacement identity.
    reorg_from: Option<u64>,
    /// The one height whose identity is stated by the caller rather than
    /// synthesized: a stored production anchor the window splices onto.
    anchor_identity: Option<(u64, B256)>,
    /// The one height whose header names a caller-stated parent instead of the
    /// synthesized linkage: a candidate's branch discontinuity.
    discontinuity: Option<(u64, B256)>,
    /// Every method whose requests answer a transport-class refusal.
    failed: std::collections::BTreeSet<String>,
    /// Every method whose requests park at the hold barrier until released.
    held: std::collections::BTreeSet<String>,
    /// The logs `eth_getLogs` answers, filtered to the requested range.
    logs: Vec<Value>,
    /// The receipts `eth_getTransactionReceipt` answers, by lowercase hash.
    receipts: BTreeMap<String, Value>,
}

/// A chain that answers one exact head block and its parent, and refuses
/// everything else.
#[derive(Clone)]
pub struct ScriptedChain {
    state: Arc<Mutex<ChainState>>,
    issued: Arc<Mutex<Vec<Issued>>>,
    in_flight: Arc<AtomicUsize>,
    /// The requests currently parked at a method's hold barrier.
    held_in_flight: Arc<AtomicUsize>,
}

/// One request's claim on the hold barrier: the count returns to zero whether
/// the barrier is released or the parked future is dropped first.
struct HeldRequest {
    held: Arc<AtomicUsize>,
}

impl HeldRequest {
    fn park(held: Arc<AtomicUsize>) -> Self {
        held.fetch_add(1, Ordering::SeqCst);
        Self { held }
    }
}

impl Drop for HeldRequest {
    fn drop(&mut self) {
        self.held.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ScriptedChain {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ChainState {
                chain_id: CHAIN_ID,
                code: BTreeMap::new(),
                answers: BTreeMap::new(),
                stall_calls: false,
                latest: TagAnswer::Block(HEAD_NUMBER),
                finalized: TagAnswer::Block(HEAD_NUMBER),
                header_window: None,
                served_hashes: [HEAD_HASH, HEAD_PARENT].into_iter().collect(),
                reorg_from: None,
                anchor_identity: None,
                discontinuity: None,
                failed: std::collections::BTreeSet::new(),
                held: std::collections::BTreeSet::new(),
                logs: Vec::new(),
                receipts: BTreeMap::new(),
            })),
            issued: Arc::new(Mutex::new(Vec::new())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            held_in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Script the answer for `selector` on `to`.
    pub fn answer(self, to: Address, selector: [u8; 4], answer: Answer) -> Self {
        self.state
            .lock()
            .unwrap()
            .answers
            .insert((to, selector), answer);
        self
    }

    /// Serve the `latest` / `finalized` tags at `latest` / `finalized`.
    pub fn head(self, latest: u64, finalized: u64) -> Self {
        let mut state = self.state.lock().unwrap();
        state.latest = TagAnswer::Block(latest);
        state.finalized = TagAnswer::Block(finalized);
        drop(state);
        self
    }

    /// Answer the `finalized` tag with `answer`: a null result, or the node
    /// rejecting that request shape.
    pub fn finalized(self, answer: TagAnswer) -> Self {
        self.state.lock().unwrap().finalized = answer;
        self
    }

    /// Serve every height in `from..=to` with a coherent synthetic identity
    /// (one hash per height, each naming the previous height as its parent), so
    /// a run's first-block and terminal anchors link up. Heights outside the
    /// span keep answering no block.
    pub fn headers_over(self, from: u64, to: u64) -> Self {
        self.state.lock().unwrap().header_window = Some((from, to));
        self
    }

    /// Replace every block at or above `fork`: each height answers a
    /// replacement identity that names the previous replacement block as its
    /// parent and the pre-fork block below it as the branch's own anchor, so the
    /// replacement branch links onto the canonical prefix.
    pub fn reorg(self, fork: u64) -> Self {
        self.state.lock().unwrap().reorg_from = Some(fork);
        self
    }

    /// Serve `height`'s header with exactly `hash` as its identity: the splice
    /// that anchors a scripted window onto a stored production cursor. Every
    /// height above links onto it as its parent, so a run's first-block and
    /// terminal anchors resolve to the stored hash and the window builds on it.
    pub fn anchored_at(self, height: u64, hash: B256) -> Self {
        self.state.lock().unwrap().anchor_identity = Some((height, hash));
        self
    }

    /// Serve `number`'s header naming exactly `parent` as its parent hash: the
    /// one-height linkage break a candidate's branch discontinuity is made of,
    /// cleared again by [`Self::linked_headers`].
    pub fn discontinuity(self, number: u64, parent: B256) -> Self {
        self.state.lock().unwrap().discontinuity = Some((number, parent));
        self
    }

    /// Return the window to one linked synthesized identity per height, after a
    /// scripted discontinuity has done its work.
    pub fn linked_headers(self) -> Self {
        self.state.lock().unwrap().discontinuity = None;
        self
    }

    /// Answer every request of `method` with a transport-class refusal: the
    /// injected RPC fault, cleared again by [`Self::restore`].
    pub fn fail(self, method: &str) -> Self {
        self.state.lock().unwrap().failed.insert(method.to_string());
        self
    }

    /// Return the window to one synthesized canonical identity per height: the
    /// splice above [`Self::anchored_at`]'s anchor, after a scripted reorg has
    /// served its replacement branch.
    pub fn canonical_branch(self) -> Self {
        self.state.lock().unwrap().reorg_from = None;
        self
    }

    /// Clear the injected fault on `method`.
    pub fn restore(self, method: &str) -> Self {
        self.state.lock().unwrap().failed.remove(method);
        self
    }

    /// Park every request of `method` at the hold barrier until
    /// [`Self::release`] clears it: the seam under test reaches its RPC, the
    /// barrier reports it through [`Self::held_in_flight`], and the caller can
    /// assert what the seam holds while it is parked.
    pub fn hold(self, method: &str) -> Self {
        self.state.lock().unwrap().held.insert(method.to_string());
        self
    }

    /// Release the hold on `method`: every parked request is served.
    pub fn release(self, method: &str) -> Self {
        self.state.lock().unwrap().held.remove(method);
        self
    }

    /// The requests parked at a hold barrier right now: a caller waits for a
    /// nonzero count to know the seam actually reached the parked method.
    pub fn held_in_flight(&self) -> usize {
        self.held_in_flight.load(Ordering::SeqCst)
    }

    fn is_held(&self, req: &RequestPacket) -> bool {
        let state = self.state.lock().unwrap();
        match req {
            RequestPacket::Single(single) => state.held.contains(single.method()),
            RequestPacket::Batch(batch) => batch
                .iter()
                .any(|single| state.held.contains(single.method())),
        }
    }

    /// Serve one packet: record every request on the issued ledger and answer it.
    fn serve(&self, req: &RequestPacket) -> ResponsePacket {
        let respond = |req: &SerializedRequest| -> Response {
            let params = req
                .params()
                .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                .unwrap_or(Value::Null);
            self.issued.lock().unwrap().push(Issued {
                method: req.method().to_string(),
                params,
            });
            Response {
                id: req.id().clone(),
                payload: reply(self, req),
            }
        };
        match req {
            RequestPacket::Single(single) => ResponsePacket::Single(respond(single)),
            RequestPacket::Batch(batch) => {
                ResponsePacket::Batch(batch.iter().map(respond).collect())
            }
        }
    }

    /// Serve `eth_getLogs` with these logs, answered only for the range the
    /// request names, so a chunk at another span sees none of them.
    pub fn logs(self, logs: Vec<Value>) -> Self {
        self.state.lock().unwrap().logs = logs;
        self
    }

    /// Serve `tx_hash`'s receipt exactly as the node would.
    pub fn receipt(self, tx_hash: B256, receipt: Value) -> Self {
        self.state
            .lock()
            .unwrap()
            .receipts
            .insert(format!("{tx_hash}"), receipt);
        self
    }

    /// Serve this chain id from `eth_chainId` — an endpoint bound to another
    /// chain than the caller's market.
    pub fn chain(self, chain_id: u64) -> Self {
        self.state.lock().unwrap().chain_id = chain_id;
        self
    }

    /// Park every `eth_call` forever: the seam under test reaches its RPC and
    /// never returns, so a caller can observe what it holds while parked.
    pub fn stall_calls(self) -> Self {
        self.state.lock().unwrap().stall_calls = true;
        self
    }

    /// The `eth_call`s that reached the transport and are still parked. With
    /// [`Self::stall_calls`] this is the caller's concurrent width: every request
    /// the seam issued and has not been answered parks here.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// Record a parked request exactly as a served one: its wire form on the
    /// issued ledger, and one more call the transport has not answered.
    fn begin_stalled(&self, req: &RequestPacket) {
        let record = |single: &SerializedRequest| {
            let params = single
                .params()
                .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                .unwrap_or(Value::Null);
            self.issued.lock().unwrap().push(Issued {
                method: single.method().to_string(),
                params,
            });
            self.in_flight.fetch_add(1, Ordering::SeqCst);
        };
        match req {
            RequestPacket::Single(single) => record(single),
            RequestPacket::Batch(batch) => batch.iter().for_each(record),
        }
    }

    /// Script `to` as an address that holds no code at the head block.
    pub fn no_code(self, to: Address) -> Self {
        self.state.lock().unwrap().code.insert(to, Bytes::new());
        self
    }

    pub fn issued(&self) -> Vec<Issued> {
        self.issued.lock().unwrap().clone()
    }

    /// The requests that named `selector` on `to`.
    pub fn calls_to(&self, to: Address, selector: [u8; 4]) -> Vec<Issued> {
        let wanted = format!("0x{}", alloy::hex::encode(selector));
        self.issued()
            .into_iter()
            .filter(|issued| issued.method == "eth_call")
            .filter(|issued| issued.to() == Some(to))
            .filter(|issued| issued.selector() == Some(wanted.clone()))
            .collect()
    }

    /// The numeric heights this chain served a block header for, in request
    /// order: the one read per height a canonical walk deliberately pays, as
    /// opposed to the `latest` / `finalized` tag reads a run's observation takes.
    pub fn header_reads(&self) -> Vec<u64> {
        self.issued()
            .into_iter()
            .filter(|issued| issued.method == "eth_getBlockByNumber")
            .filter_map(|issued| {
                issued
                    .params
                    .get(0)?
                    .as_str()?
                    .strip_prefix("0x")
                    .and_then(|raw| u64::from_str_radix(raw, 16).ok())
            })
            .collect()
    }

    /// The read requests (`eth_call` / `eth_getCode`) the seam issued.
    pub fn reads(&self) -> Vec<Issued> {
        self.issued()
            .into_iter()
            .filter(|issued| issued.method == "eth_call" || issued.method == "eth_getCode")
            .collect()
    }

    /// A provider bound to this chain with the binding's own traffic forgotten,
    /// so every request the test inspects belongs to the seam under test.
    pub async fn provider(&self) -> AlloyProvider {
        let client = ClientBuilder::default().transport(self.clone(), true);
        let root: RootProvider = RootProvider::new(client);
        let provider = AlloyProvider::from_provider(Arc::new(root));
        let chain_id = self.state.lock().unwrap().chain_id;
        provider
            .bind_to_chain(chain_id)
            .await
            .expect("the scripted chain serves its own chain id");
        self.issued.lock().unwrap().clear();
        provider
    }

    fn code_of(&self, address: Address) -> Bytes {
        let state = self.state.lock().unwrap();
        match state.code.get(&address) {
            Some(code) => code.clone(),
            None => Bytes::copy_from_slice(&DEFAULT_CODE),
        }
    }

    fn answer_of(&self, to: Address, data: &str) -> Answer {
        let selector: [u8; 4] = {
            let raw = degenbot_core::hex_utils::strip_hex_prefix(data)
                .expect("calldata carries at most one 0x prefix");
            let mut selector = [0u8; 4];
            for (slot, byte) in selector.iter_mut().zip(raw.as_bytes().chunks(2)) {
                *slot = u8::from_str_radix(std::str::from_utf8(byte).unwrap(), 16).unwrap();
            }
            selector
        };
        let state = self.state.lock().unwrap();
        state
            .answers
            .get(&(to, selector))
            .cloned()
            .unwrap_or_else(|| Answer::Refuse {
                code: -32_603,
                message: format!("scripted chain: no answer for {to} {data}"),
            })
    }
}

/// The identity this chain states for `number`: the fixture's own head and parent
/// keep their published hashes, and a height inside the scripted window gets one
/// hash per height, each naming the previous height as its parent.
fn header_at(state: &ChainState, number: u64) -> Option<(B256, B256)> {
    match number {
        HEAD_NUMBER => Some((HEAD_HASH, HEAD_PARENT)),
        PARENT_NUMBER => Some((HEAD_PARENT, PARENT_HASH)),
        other => {
            let (from, to) = state.header_window?;
            if !(from..=to).contains(&other) {
                return None;
            }
            let identity = |number: u64| match (state.anchor_identity, state.reorg_from) {
                (Some((height, hash)), _) if number == height => hash,
                (_, Some(fork)) if number >= fork => replacement_hash(number),
                _ => B256::from(alloy::primitives::U256::from(number)),
            };
            if let Some((height, parent)) = state.discontinuity {
                if other == height {
                    return Some((identity(other), parent));
                }
            }
            Some((identity(other), identity(other.saturating_sub(1))))
        }
    }
}

/// A complete block body for `number` under the `hash`/`parent` identity the
/// chain states at that height: alloy's RPC header deserialization requires
/// every header field, so a tag-based or numeric read answers one full body.
fn full_block(number: u64, hash: B256, parent: B256) -> Value {
    json!({
        "number": format!("0x{number:x}"),
        "hash": format!("{hash}"),
        "parentHash": format!("{parent}"),
        "sha3Uncles": format!("0x{}", "11".repeat(32)),
        "miner": format!("0x{}", "ee".repeat(20)),
        "stateRoot": format!("0x{}", "22".repeat(32)),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": "0x64",
        "extraData": "0x",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "totalDifficulty": "0x1",
        "size": "0x20a",
        "transactions": [],
        "uncles": [],
        "withdrawals": [],
    })
}

/// A tag's answer, as the wire carries it: the body the chain states at the
/// tagged height, so the tag and a numeric read at that height agree.
fn tag_reply(state: &ChainState, answer: TagAnswer) -> ResponsePayload {
    match answer {
        TagAnswer::Block(number) => {
            let (hash, parent) = header_at(state, number).unwrap_or((
                B256::from(alloy::primitives::U256::from(number)),
                B256::from(alloy::primitives::U256::from(number.saturating_sub(1))),
            ));
            success(&full_block(number, hash, parent))
        }
        TagAnswer::Null => success(&Value::Null),
        TagAnswer::Unsupported => refusal(
            -32_602,
            String::from("invalid params: unknown block tag: finalized"),
        ),
        TagAnswer::Failed => refusal(-32_000, String::from("scripted chain: tag read failed")),
    }
}

/// The number a raw JSON-RPC quantity states.
fn quantity(raw: &str) -> Option<u64> {
    u64::from_str_radix(degenbot_core::hex_utils::strip_hex_prefix(raw).ok()?, 16).ok()
}

/// Whether `id` names a block this chain has served, as EIP-1898 states it.
fn names_pinned(state: &ChainState, id: Option<&Value>) -> bool {
    let Some(id) = id else { return false };
    let hash = id.get("blockHash").and_then(Value::as_str);
    let canonical = id.get("requireCanonical").and_then(Value::as_bool);
    canonical == Some(true)
        && hash
            .and_then(|hash| hash.parse::<B256>().ok())
            .is_some_and(|hash| state.served_hashes.contains(&hash))
}

fn success(value: &Value) -> ResponsePayload {
    ResponsePayload::Success(to_raw_value(value).unwrap())
}

fn refusal(code: i64, message: String) -> ResponsePayload {
    ResponsePayload::Failure(ErrorPayload {
        code,
        message: message.into(),
        data: None,
    })
}

/// One `eth_getLogs` request's selectors. A fixture chunk issues several passes
/// over the same span that differ only in their address and topic filters, so a
/// scripted log is served only to the passes that would match it on a node.
struct LogQuery {
    span: Option<(u64, u64)>,
    addresses: Vec<String>,
    topics: Vec<String>,
}

impl LogQuery {
    fn of(filter: &Value) -> Self {
        let bound = |field: &str| filter.get(field).and_then(Value::as_str).and_then(quantity);
        let lowered = |raw: &Value| {
            raw.as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_lowercase)
                        .collect()
                })
                .map_or_default(|values| values)
        };
        Self {
            span: bound("fromBlock").zip(bound("toBlock")),
            addresses: match filter.get("address") {
                Some(Value::String(raw)) => vec![raw.to_lowercase()],
                Some(raw @ Value::Array(_)) => lowered(raw),
                _ => Vec::new(),
            },
            topics: filter
                .get("topics")
                .and_then(Value::as_array)
                .and_then(|positions| positions.first())
                .map_or_else(Vec::new, &lowered),
        }
    }

    fn selects(&self, log: &Value) -> bool {
        let field = |name: &str| log.get(name).and_then(Value::as_str);
        let in_span = match self.span {
            Some((from, to)) => field("blockNumber")
                .and_then(quantity)
                .is_some_and(|number| number >= from && number <= to),
            None => true,
        };
        let address = self.addresses.is_empty()
            || field("address")
                .is_some_and(|address| self.addresses.contains(&address.to_lowercase()));
        let topic = self.topics.is_empty()
            || log
                .get("topics")
                .and_then(Value::as_array)
                .and_then(|held| held.first())
                .and_then(Value::as_str)
                .is_some_and(|topic| self.topics.contains(&topic.to_lowercase()));
        in_span && address && topic
    }
}

fn reply(chain: &ScriptedChain, req: &SerializedRequest) -> ResponsePayload {
    let params: Value = req
        .params()
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or(Value::Null);
    if chain.state.lock().unwrap().failed.contains(req.method()) {
        return refusal(
            -32_000,
            format!("scripted chain: injected fault on {}", req.method()),
        );
    }
    match req.method() {
        "eth_chainId" => {
            let chain_id = chain.state.lock().unwrap().chain_id;
            success(&json!(format!("0x{chain_id:x}")))
        }
        "eth_blockNumber" => success(&json!(format!("0x{HEAD_NUMBER:x}"))),
        "eth_getBlockByNumber" => {
            let asked = params.get(0).and_then(Value::as_str).unwrap_or_default();
            let mut state = chain.state.lock().unwrap();
            match asked {
                "latest" => tag_reply(&state, state.latest),
                "finalized" => tag_reply(&state, state.finalized),
                raw => {
                    let header = degenbot_core::hex_utils::strip_hex_prefix(raw)
                        .ok()
                        .and_then(|body| u64::from_str_radix(body, 16).ok())
                        .and_then(|number| header_at(&state, number).map(|pair| (number, pair)));
                    match header {
                        Some((number, (hash, parent))) => {
                            state.served_hashes.insert(hash);
                            success(&full_block(number, hash, parent))
                        }
                        None => success(&Value::Null),
                    }
                }
            }
        }
        "eth_getLogs" => {
            let query = LogQuery::of(params.get(0).unwrap_or(&Value::Null));
            let state = chain.state.lock().unwrap();
            let logs: Vec<Value> = state
                .logs
                .iter()
                .filter(|log| query.selects(log))
                .cloned()
                .collect();
            success(&Value::Array(logs))
        }
        "eth_getTransactionReceipt" => {
            let hash = params
                .get(0)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_lowercase();
            let receipt = chain.state.lock().unwrap().receipts.get(&hash).cloned();
            success(&receipt.unwrap_or(Value::Null))
        }
        "eth_getCode" | "eth_call" => {
            if !names_pinned(&chain.state.lock().unwrap(), params.get(1)) {
                return refusal(
                    -32_000,
                    format!(
                        "scripted chain holds no canonical block {}",
                        params
                            .get(1)
                            .map_or_else(|| "<none>".to_string(), Value::to_string)
                    ),
                );
            }
            let to: Address = match params.get(0) {
                Some(Value::String(raw)) => raw.parse().ok(),
                Some(call) => call
                    .get("to")
                    .and_then(Value::as_str)
                    .and_then(|raw| raw.parse().ok()),
                None => None,
            }
            .unwrap_or(Address::ZERO);
            if req.method() == "eth_getCode" {
                return success(&json!(format!(
                    "0x{}",
                    alloy::hex::encode(chain.code_of(to))
                )));
            }
            let data = params
                .get(0)
                .and_then(|call| call.get("data"))
                .and_then(Value::as_str)
                .unwrap_or("0x");
            match chain.answer_of(to, data) {
                Answer::Return(bytes) => {
                    success(&json!(format!("0x{}", alloy::hex::encode(bytes))))
                }
                Answer::Revert => refusal(-32_000, String::from("execution reverted")),
                Answer::Refuse { code, message } => refusal(code, message),
            }
        }
        other => refusal(-32_601, format!("scripted chain serves no {other}")),
    }
}

impl tower::Service<RequestPacket> for ScriptedChain {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        let chain = self.clone();
        if chain.state.lock().unwrap().stall_calls {
            let stalled = matches!(&req, RequestPacket::Single(single) if single.method() == "eth_call")
                || matches!(&req, RequestPacket::Batch(batch) if batch.iter().any(|single| single.method() == "eth_call"));
            if stalled {
                chain.begin_stalled(&req);
                return Box::pin(std::future::pending());
            }
        }
        if chain.is_held(&req) {
            let held = HeldRequest::park(Arc::clone(&chain.held_in_flight));
            return Box::pin(async move {
                let _held = held;
                while chain.is_held(&req) {
                    tokio::time::sleep(HOLD_SLICE).await;
                }
                Ok(chain.serve(&req))
            });
        }
        Box::pin(async move { Ok(chain.serve(&req)) })
    }
}

#[cfg(test)]
mod tests {
    use super::{ScriptedChain, HEAD_NUMBER};
    use degenbot_core::runtime::get_runtime;
    use futures_util::poll;

    const HELD_METHOD: &str = "eth_getBlockByNumber";

    #[test]
    fn a_dropped_parked_request_returns_the_barrier_to_zero() {
        let chain = ScriptedChain::new().hold(HELD_METHOD);
        get_runtime().block_on(async {
            let provider = chain.provider().await;
            let mut parked = Box::pin(provider.get_block(HEAD_NUMBER));
            assert!(
                poll!(parked.as_mut()).is_pending(),
                "the hold parks the request"
            );
            assert_eq!(chain.held_in_flight(), 1, "the parked request is counted");
            drop(parked);
            assert_eq!(
                chain.held_in_flight(),
                0,
                "dropping the parked future releases its claim"
            );
            chain.clone().release(HELD_METHOD);
            let served = provider
                .get_block(HEAD_NUMBER)
                .await
                .expect("the released request reaches the scripted head");
            assert!(served.is_some(), "the scripted head answers its own height");
            assert_eq!(
                chain.held_in_flight(),
                0,
                "a served request leaves no claim"
            );
        });
    }
}
