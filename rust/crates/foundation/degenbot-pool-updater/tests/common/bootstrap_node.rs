//! The stub node the bootstrap acceptance suites drive: one JSON-RPC endpoint that
//! answers factory enumeration, Multicall3 state reads, block headers, and an empty
//! log scan, while recording every request so a suite can assert what the driver did
//! NOT ask for (`eth_getLogs` above all).

#![expect(clippy::expect_used, dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use alloy::dyn_abi::{DynSolType, DynSolValue};
use alloy::primitives::{keccak256, Address, B256, I256, U128, U256};
use degenbot_pools::{
    encode_v4_liquidity_slot, encode_v4_slot0, encode_v4_tick_info_slot, v4_pool_id,
    v4_pool_state_base_slot, v4_tick_bitmap_word_slot, v4_tick_mapping_slot, TickInfo, V4PoolKey,
    V4Slot0Parts,
};
use serde_json::{json, Value};

/// The canonical Multicall3 deployment address.
pub const MULTICALL3: alloy::primitives::Address = degenbot_rpc::multicall3::MULTICALL3_ADDRESS;

/// `keccak256("aggregate3((address,bool,bytes)[])")` [0..4]: the real Multicall3
/// `Call3 { address target; bool allowFailure; bytes callData; }` envelope.
///
/// The only order this transport interprets: a body carrying the legacy
/// (bool,address,bytes) order under this selector reads its allow-failure word as a
/// target and fails every sub-call, so a regression cannot pass as a successful read.
pub const CANONICAL_AGGREGATE3_SELECTOR: [u8; 4] = [0x82, 0xad, 0x56, 0xcb];

/// The first four bytes of `keccak256(signature)` - the selectors the stub
/// dispatches on, derived here rather than hand-copied.
fn selector(signature: &str) -> [u8; 4] {
    let hash = keccak256(signature.as_bytes());
    [hash[0], hash[1], hash[2], hash[3]]
}

fn word(value: U256) -> Vec<u8> {
    value.to_be_bytes::<32>().to_vec()
}

fn word_address(address: Address) -> Vec<u8> {
    let mut out = vec![0u8; 32];
    out[12..].copy_from_slice(address.as_slice());
    out
}

fn word_bool(flag: bool) -> Vec<u8> {
    word(U256::from(u8::from(flag)))
}

/// A sign-extended 32-byte word for a solidity `int24` answer.
fn word_i32(value: i32) -> Vec<u8> {
    word(U256::from(i128::from(value)))
}

/// The block hash the stub states for `number`: the same pure function every suite
/// asserts the committed marker against.
pub fn block_hash(number: u64) -> String {
    format!(
        "0x{}",
        alloy::hex::encode(keccak256(U256::from(number).to_be_bytes::<32>()))
    )
}

/// One enumerated pool's answers.
#[derive(Debug, Clone)]
pub struct StubPool {
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub factory: Address,
    pub reserves: (u128, u128, u32),
    /// `Some((stable, fee))` for a Solidly pool; `None` answers `stable()` with a
    /// revert, which is how a canonical V2 pair names its family.
    pub solidly: Option<(bool, u64)>,
    /// The initialized ticks: `(tick, liquidity_gross, liquidity_net)`.
    pub ticks: Vec<(i32, u128, i128)>,
    pub tick_spacing: i32,
    /// Zero is a deployed-but-uninitialized V3 pool; nonzero initializes slot0.
    pub sqrt_price: u128,
    /// The V3-family per-pool fee the canonical `fee()` accessor answers, and the
    /// factory's `getSwapFee(pool)` answer. `None` reverts both.
    pub v3_fee: Option<u32>,
}

/// One PoolManager-owned V4 identity and its complete storage-backed state.
#[derive(Debug, Clone)]
#[expect(clippy::type_complexity)]
pub struct StubV4Pool {
    pub manager: Address,
    pub pool_id: B256,
    pub key: V4PoolKey,
    pub sqrt_price_x96: U256,
    pub slot0_tick: i32,
    pub lp_fee: u32,
    pub liquidity: u128,
    pub ticks: Vec<(i32, u128, i128)>,
    /// Tick maps that replace `ticks` for block-tagged reads at or after a height.
    pub ticks_after: Vec<(u64, Vec<(i32, u128, i128)>)>,
}

impl StubV4Pool {
    pub fn new(manager: Address, key: V4PoolKey) -> Self {
        Self {
            manager,
            pool_id: v4_pool_id(&key),
            sqrt_price_x96: U256::from(1_u8) << 96,
            slot0_tick: 0,
            lp_fee: key.fee,
            liquidity: 0,
            ticks: Vec::new(),
            ticks_after: Vec::new(),
            key,
        }
    }
}

/// The stub's whole mutable state.
#[derive(Debug)]
#[expect(clippy::struct_excessive_bools, clippy::type_complexity)]
pub struct StubState {
    pub chain_id: u64,
    pub latest: u64,
    pub finalized: u64,
    /// Advance `finalized` (and the tip above it) by one on every `finalized` tag
    /// read, so a multi-batch run sees a strictly advancing ceiling.
    pub advance: bool,
    /// Factory deployment heights; enumeration calls before one revert.
    pub factory_deployments: Vec<(Address, u64)>,
    /// Factories that expose no pool enumerator at all: their enumeration
    /// selectors revert at every height (the canonical V3 shape).
    pub non_enumerating_factories: Vec<Address>,
    pub pools: Vec<StubPool>,
    /// Pool addresses whose state this stub still serves but whose factory
    /// enumeration omits them: a created pool the factory's census never lists.
    /// Keeps the census source distinct from the state source instead of having
    /// `pools` serve both.
    pub omitted_from_enumeration: Vec<Address>,
    pub v4_pools: Vec<StubV4Pool>,
    /// Every log the stub serves on `eth_getLogs`, in configuration order.
    pub logs: Vec<Value>,
    /// Whether `eth_getLogs` honors the request's address filter. Tests that do
    /// not exercise manager routing retain the historical unfiltered leftovers.
    pub honor_log_address_filter: bool,
    /// Whether `eth_getLogs` ignores the requested block range and serves every
    /// configured log: a node that over-delivers a range, which is what the
    /// cursor's duplicate/late-arrival classification exists to absorb.
    pub over_deliver_logs: bool,
    /// Tick answers that replace a pool's `ticks` for block-tagged reads at or
    /// after a height: `(pool, from_block, ticks)`. A burn at block B changes what
    /// `ticks()` answers from B on; reads below B keep the configured set.
    pub ticks_after: Vec<(Address, u64, Vec<(i32, u128, i128)>)>,
    /// The pruning ceiling: an `eth_call` pinned at or below this height names
    /// state the node no longer holds, so it answers the pruning error a real
    /// pruned node states instead of serving the read. `None` holds all state.
    pub pruned_state_below: Option<u64>,
    /// Header hash overrides by height, so a suite can move one block's identity
    /// between two reads of the same height (the reorg-before-commit shape).
    pub hash_overrides: Vec<(u64, B256)>,
    /// Header hashes that apply only after the first `eth_getBlockByNumber` read
    /// at a height: the head resolves its anchor first, then the coordinator's
    /// canonical-hash check sees the moved identity.
    pub hash_overrides_after_first_header_read: Vec<(u64, B256)>,
    /// Number of block-header reads served per height.
    pub header_reads: HashMap<u64, usize>,
    /// Every `eth_getLogs` request the driver issued.
    pub get_logs: Vec<Value>,
    /// Every method name the driver issued, in order.
    pub methods: Vec<String>,
    /// Every block tag or number the driver named.
    pub block_tags: Vec<String>,
    /// Every sub-call target the driver named inside a Multicall3 batch.
    pub sub_calls: Vec<Address>,
    /// Manager-direct V4 storage reads, including reads made through Multicall3.
    pub v4_extsload_calls: usize,
    /// Every manager-direct V4 storage read and its explicit block pin.
    pub v4_extsload_reads: Vec<(Address, Option<u64>)>,
    /// How many `eth_call` requests the driver issued (one per Multicall3 batch when
    /// the batch decoded, one per sub-call when it degraded).
    pub eth_calls: usize,
    /// The block identifier every `eth_call` stated, in issue order: `Some(n)`
    /// for a numeric pin, `None` for the blockless lane. A read that bypasses
    /// the pinned lane shows up here as `None`.
    pub call_pins: Vec<Option<u64>>,
    /// Whether `eth_getLogs` refuses every range as unavailable (a node past its
    /// log-retention window).
    pub log_range_unavailable: bool,
    /// Node-side maximum addresses per `eth_getLogs` filter (`None` = unlimited).
    /// A request over the cap answers the Reth -32602 shape.
    pub max_log_addresses: Option<usize>,
    /// Whether `eth_getLogs` answers HTTP 503 directly (a transient endpoint
    /// failure, not a JSON-RPC historical refusal).
    pub log_http_503: bool,
    /// Every JSON-RPC request the stub answered, whatever its method.
    pub requests: usize,
}

impl StubState {
    /// A fresh state serving `pools` at one fixed ceiling.
    pub fn new(chain_id: u64, ceils: u64, pools: Vec<StubPool>) -> Self {
        Self {
            chain_id,
            latest: ceils + 2,
            finalized: ceils,
            advance: false,
            factory_deployments: Vec::new(),
            non_enumerating_factories: Vec::new(),
            pools,
            omitted_from_enumeration: Vec::new(),
            v4_pools: Vec::new(),
            logs: Vec::new(),
            honor_log_address_filter: false,
            over_deliver_logs: false,
            ticks_after: Vec::new(),
            pruned_state_below: None,
            hash_overrides: Vec::new(),
            hash_overrides_after_first_header_read: Vec::new(),
            header_reads: HashMap::new(),
            get_logs: Vec::new(),
            methods: Vec::new(),
            block_tags: Vec::new(),
            sub_calls: Vec::new(),
            v4_extsload_calls: 0,
            v4_extsload_reads: Vec::new(),
            eth_calls: 0,
            call_pins: Vec::new(),
            log_range_unavailable: false,
            max_log_addresses: None,
            log_http_503: false,
            requests: 0,
        }
    }

    /// How many `eth_getLogs` requests the driver issued.
    pub fn get_logs_count(&self) -> usize {
        self.get_logs.len()
    }

    /// The lowest `fromBlock` any `eth_getLogs` request named, when one was issued.
    pub fn lowest_log_from_block(&self) -> Option<u64> {
        self.get_logs
            .iter()
            .filter_map(|params| {
                params
                    .get(0)?
                    .get("fromBlock")?
                    .as_str()?
                    .strip_prefix("0x")
            })
            .filter_map(|hex| u64::from_str_radix(hex, 16).ok())
            .min()
    }
}

/// A stub node listening on a loopback port.
pub struct StubNode {
    pub url: String,
    state: Arc<Mutex<StubState>>,
    shutdown: Arc<AtomicBool>,
}

impl StubNode {
    /// Serve `state` until the handle drops.
    pub fn spawn(state: StubState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("test setup");
        let url = format!("http://{}", listener.local_addr().expect("test setup"));
        listener.set_nonblocking(true).expect("test setup");
        let state = Arc::new(Mutex::new(state));
        let shared = Arc::clone(&state);
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer(&mut stream, &shared);
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            state,
            shutdown,
        }
    }

    /// The stub's state, locked for an assertion or a mutation.
    pub fn state(&self) -> MutexGuard<'_, StubState> {
        self.state.lock().expect("test setup")
    }

    /// POST one `eth_call` to the node and return its raw result bytes, so a suite can
    /// drive the transport with an envelope the crate's own encoder does not produce.
    ///
    /// # Errors
    ///
    /// The transport's own failure, or a JSON-RPC error answer.
    pub fn raw_call(&self, to: Address, calldata: &[u8]) -> Result<Vec<u8>, String> {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_call",
            "params": [
                {"to": to.to_checksum(None), "input": format!("0x{}", alloy::hex::encode(calldata))},
                "latest"
            ],
        });
        let body = request.to_string();
        let head = format!(
            "POST / HTTP/1.1\r\nhost: stub\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        let address = self
            .url
            .strip_prefix("http://")
            .ok_or_else(|| format!("the stub url {} is not http", self.url))?;
        let mut stream = TcpStream::connect(address).map_err(|error| error.to_string())?;
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body.as_bytes()))
            .map_err(|error| error.to_string())?;
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .map_err(|error| error.to_string())?;
        let (_, payload) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| "the stub answered no body".to_string())?;
        let answer: Value = serde_json::from_str(payload.trim()).map_err(|e| e.to_string())?;
        if let Some(error) = answer.get("error") {
            return Err(error.to_string());
        }
        let result = answer["result"]
            .as_str()
            .ok_or_else(|| "the stub answered no result".to_string())?;
        let body = degenbot_core::hex_utils::strip_hex_prefix(result)
            .map_err(|error| error.to_string())?;
        alloy::hex::decode(body).map_err(|error| error.to_string())
    }
}

/// A canonical Multicall3 `aggregate3` envelope: `(address, bool, bytes)[]`.
pub fn canonical_aggregate3(calls: &[(Address, Vec<u8>)]) -> Vec<u8> {
    aggregate3_envelope(
        CANONICAL_AGGREGATE3_SELECTOR,
        "(address,bool,bytes)[]",
        calls,
    )
}

/// A body in the LEGACY `(bool, address, bytes)` order under the canonical selector: the
/// mismatch a strict reader must never interpret into a successful read.
pub fn mismatched_aggregate3(calls: &[(Address, Vec<u8>)]) -> Vec<u8> {
    aggregate3_envelope(
        degenbot_rpc::multicall3::AGGREGATE3_SELECTOR,
        "(bool,address,bytes)[]",
        calls,
    )
}

fn aggregate3_envelope(selector: [u8; 4], kind: &str, calls: &[(Address, Vec<u8>)]) -> Vec<u8> {
    let rows: Vec<DynSolValue> = calls
        .iter()
        .map(|(target, data)| {
            let (target, data) = (
                DynSolValue::Address(*target),
                DynSolValue::Bytes(data.clone()),
            );
            let flag = DynSolValue::Bool(true);
            DynSolValue::Tuple(if kind.starts_with("(address") {
                vec![target, flag, data]
            } else {
                vec![flag, target, data]
            })
        })
        .collect();
    let mut out = selector.to_vec();
    out.extend_from_slice(&DynSolValue::Array(rows).abi_encode());
    out
}

impl Drop for StubNode {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

#[expect(clippy::manual_unwrap_or_default, clippy::too_many_lines)]
fn answer(stream: &mut TcpStream, state: &Arc<Mutex<StubState>>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]);
    let request: Value = serde_json::from_str(body.trim()).unwrap_or(Value::Null);
    let id = request["id"].clone();
    let method = request["method"].as_str().unwrap_or_default().to_string();
    let params = request["params"].clone();
    let mut held = state.lock().expect("test setup");
    held.requests += 1;
    held.methods.push(method.clone());
    let result: Result<Value, String> = match method.as_str() {
        "eth_chainId" => Ok(json!(format!("0x{:x}", held.chain_id))),
        "eth_blockNumber" => Ok(json!(format!("0x{:x}", held.latest))),
        "eth_getBlockByNumber" => {
            let tag = params[0].as_str().unwrap_or_default().to_string();
            held.block_tags.push(tag.clone());
            let height = match tag.as_str() {
                "latest" => held.latest,
                "finalized" => {
                    if held.advance {
                        held.finalized += 1;
                        held.latest = held.finalized + 2;
                    }
                    held.finalized
                }
                other => match other
                    .strip_prefix("0x")
                    .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                {
                    Some(number) => number,
                    None => 0,
                },
            };
            let header_read = {
                let count = held.header_reads.entry(height).or_insert(0);
                *count += 1;
                *count
            };
            let mut body = block_body(height);
            if let Some((_, override_hash)) =
                held.hash_overrides.iter().find(|(at, _)| *at == height)
            {
                body["hash"] = json!(format!("{override_hash}"));
            } else if header_read > 1 {
                if let Some((_, override_hash)) = held
                    .hash_overrides_after_first_header_read
                    .iter()
                    .find(|(at, _)| *at == height)
                {
                    body["hash"] = json!(format!("{override_hash}"));
                }
            }
            Ok(body)
        }
        "eth_getLogs" => {
            if held.log_http_503 {
                return write_http_status(
                    stream,
                    503,
                    "Service Unavailable",
                    "node eth_call capacity saturated\n",
                );
            }
            if held.log_range_unavailable {
                return write_response(
                    stream,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32000,
                            "message": "block range is not available; logs pruned",
                        },
                    }),
                );
            }
            held.get_logs.push(params.clone());
            let requested_addresses = match params.get(0).and_then(|filter| filter.get("address")) {
                Some(Value::String(_)) => 1,
                Some(Value::Array(addresses)) => addresses.len(),
                _ => 0,
            };
            if let Some(cap) = held.max_log_addresses {
                if requested_addresses > cap {
                    return write_response(
                        stream,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32602,
                                "message": format!("query exceeds max addresses {cap}"),
                            },
                        }),
                    );
                }
            }
            // A node answers the RANGE it was asked for; the address/topic filters are
            // the client's to apply to what comes back, exactly as a real endpoint's
            // leftovers would be.
            let from = block_number_of(&params[0]["fromBlock"]).unwrap_or(0);
            let to = block_number_of(&params[0]["toBlock"]).unwrap_or(u64::MAX);
            let addresses: Vec<String> = if held.honor_log_address_filter {
                params[0]["address"]
                    .as_str()
                    .map(|address| vec![address.to_string()])
                    .or_else(|| {
                        params[0]["address"].as_array().map(|addresses| {
                            addresses
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let served: Vec<Value> = held
                .logs
                .iter()
                .filter(|log| {
                    (held.over_deliver_logs
                        || block_number_of(&log["blockNumber"])
                            .is_none_or(|at| (from..=to).contains(&at)))
                        && (addresses.is_empty()
                            || log["address"].as_str().is_some_and(|address| {
                                addresses
                                    .iter()
                                    .any(|candidate| candidate.eq_ignore_ascii_case(address))
                            }))
                })
                .cloned()
                .collect();
            Ok(Value::Array(served))
        }
        "eth_call" => {
            held.eth_calls += 1;
            let pinned = params.get(1).and_then(block_number_of);
            if let (Some(ceiling), Some(number)) = (held.pruned_state_below, pinned) {
                if number <= ceiling {
                    return write_response(
                        stream,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32000,
                                "message": format!(
                                    "missing trie node: state at block {number} is not available"
                                ),
                            },
                        }),
                    );
                }
            }
            let to = params[0]["to"].as_str().unwrap_or_default().to_string();
            let data = params[0]["data"]
                .as_str()
                .or_else(|| params[0]["input"].as_str())
                .unwrap_or_default()
                .to_string();
            let calldata = degenbot_core::hex_utils::strip_hex_prefix(&data)
                .ok()
                .and_then(|body| alloy::hex::decode(body).ok())
                .unwrap_or_default();
            let block = params.get(1).and_then(block_number_of);
            held.call_pins.push(block);
            let (ok, bytes) = call(&mut held, &to, &calldata, block);
            if !ok {
                return write_response(
                    stream,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": 3, "message": "execution reverted", "data": "0x"},
                    }),
                );
            }
            Ok(json!(format!("0x{}", alloy::hex::encode(bytes))))
        }
        _ => {
            return write_response(
                stream,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("{method} is not served")},
                }),
            );
        }
    };
    drop(held);
    let response = match result {
        Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
        Err(message) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": message}})
        }
    };
    write_response(stream, &response)
}

/// The block height a JSON-RPC tag or hex quantity names, when it names one.
fn block_number_of(value: &Value) -> Option<u64> {
    let text = value.as_str()?;
    let hex = text.strip_prefix("0x")?;
    u64::from_str_radix(hex, 16).ok()
}

/// An Aerodrome V2 `PoolCreated` log as a node serves it: `token0`/`token1`/`stable`
/// indexed, the pool address the first data word.
pub fn aerodrome_v2_pool_created_log(
    factory: Address,
    pool: Address,
    token0: Address,
    token1: Address,
    stable: bool,
    block: u64,
) -> Value {
    let mut data = vec![0_u8; 32];
    data[12..32].copy_from_slice(pool.as_slice());
    data.extend_from_slice(&[0_u8; 32]);
    let mut stable_word = [0_u8; 32];
    stable_word[31] = u8::from(stable);
    let topics = vec![
        degenbot_decoders::pool_created_decoder::AERODROME_V2_POOL_CREATED_TOPIC,
        B256::from_slice(&word_address(token0)),
        B256::from_slice(&word_address(token1)),
        B256::new(stable_word),
    ];
    let log = alloy::rpc::types::Log {
        inner: alloy::primitives::Log::new_unchecked(
            factory,
            topics,
            alloy::primitives::Bytes::from(data),
        ),
        block_hash: Some(B256::from(keccak256(U256::from(block).to_be_bytes::<32>()))),
        block_number: Some(block),
        block_timestamp: Some(1_700_000_000 + block),
        transaction_hash: Some(B256::from(keccak256(format!("log-{block}")))),
        transaction_index: Some(0),
        log_index: Some(0),
        removed: false,
    };
    serde_json::to_value(log).expect("the served log serializes")
}

/// The same log marked `removed`: what a node answers for a log whose branch it
/// has abandoned.
#[must_use]
pub fn mark_removed(mut log: Value) -> Value {
    log["removed"] = json!(true);
    log
}

/// An Aerodrome V3 `Burn` log as a node serves it: `owner`/`tickLower`/`tickUpper`
/// indexed (ticks sign-extended int24 words), `(amount, 0, 0)` the data words.
pub fn aerodrome_v3_burn_log(
    pool: Address,
    owner: Address,
    tick_lower: i32,
    tick_upper: i32,
    amount: u128,
    block: u64,
) -> Value {
    fn tick_word(tick: i32) -> B256 {
        let mut word = [0_u8; 32];
        word[28..32].copy_from_slice(&tick.to_be_bytes());
        if tick < 0 {
            word[..28].fill(0xff);
        }
        B256::new(word)
    }
    let mut data = Vec::with_capacity(96);
    for value in [U256::from(amount), U256::ZERO, U256::ZERO] {
        data.extend_from_slice(&value.to_be_bytes::<32>());
    }
    let topics = vec![
        degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
        B256::from_slice(&word_address(owner)),
        tick_word(tick_lower),
        tick_word(tick_upper),
    ];
    let log = alloy::rpc::types::Log {
        inner: alloy::primitives::Log::new_unchecked(
            pool,
            topics,
            alloy::primitives::Bytes::from(data),
        ),
        block_hash: Some(B256::from(keccak256(U256::from(block).to_be_bytes::<32>()))),
        block_number: Some(block),
        block_timestamp: Some(1_700_000_000 + block),
        transaction_hash: Some(B256::from(keccak256(format!("log-{block}")))),
        transaction_index: Some(0),
        log_index: Some(0),
        removed: false,
    };
    serde_json::to_value(log).expect("the served log serializes")
}

/// A V4 `ModifyLiquidity` log as a node serves it: `poolId`/`sender` indexed,
/// `(tickLower, tickUpper, liquidityDelta, feeGrowth)` the data words
/// (ticks sign-extended int24, delta sign-extended int128 via I256 words).
pub fn v4_modify_liquidity_log(
    manager: Address,
    pool_id: B256,
    tick_lower: i32,
    tick_upper: i32,
    liquidity_delta: i128,
    block: u64,
    log_index: u64,
) -> Value {
    fn signed_word(value: i128) -> [u8; 32] {
        I256::try_from(value)
            .expect("test tick/delta fits I256")
            .to_be_bytes::<32>()
    }
    let mut data = Vec::with_capacity(128);
    data.extend_from_slice(&signed_word(i128::from(tick_lower)));
    data.extend_from_slice(&signed_word(i128::from(tick_upper)));
    data.extend_from_slice(&signed_word(liquidity_delta));
    data.extend_from_slice(&[0_u8; 32]);
    let topics = vec![
        degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
        pool_id,
        Address::repeat_byte(0x11).into_word(),
    ];
    let log = alloy::rpc::types::Log {
        inner: alloy::primitives::Log::new_unchecked(
            manager,
            topics,
            alloy::primitives::Bytes::from(data),
        ),
        block_hash: Some(B256::from(keccak256(U256::from(block).to_be_bytes::<32>()))),
        block_number: Some(block),
        block_timestamp: Some(1_700_000_000 + block),
        transaction_hash: Some(B256::from(keccak256(format!("v4-log-{block}-{log_index}")))),
        transaction_index: Some(0),
        log_index: Some(log_index),
        removed: false,
    };
    serde_json::to_value(log).expect("the served log serializes")
}

/// A V4 `Initialize` log as a node serves it: `id`/`currency0`/`currency1`
/// indexed, then the five-word body (`fee`, `tickSpacing`, `hooks`,
/// `sqrtPriceX96`, `tick`) the decoder reads the leading three of.
pub fn v4_initialize_log(
    manager: Address,
    key: &V4PoolKey,
    sqrt_price_x96: U256,
    tick: i32,
    block: u64,
    log_index: u64,
) -> Value {
    let mut data = vec![0_u8; 160];
    data[29..32].copy_from_slice(&key.fee.to_be_bytes()[1..4]);
    data[32..64].copy_from_slice(&word_i32(key.tick_spacing));
    data[64 + 12..64 + 32].copy_from_slice(key.hooks.as_slice());
    data[96..128].copy_from_slice(&word(sqrt_price_x96));
    data[128..160].copy_from_slice(&word_i32(tick));
    let topics = vec![
        degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC,
        v4_pool_id(key),
        B256::from_slice(&word_address(key.currency0)),
        B256::from_slice(&word_address(key.currency1)),
    ];
    v4_log(manager, topics, data, block, log_index)
}

/// A V4 `Swap` log as a node serves it: `id`/`sender` indexed, then the
/// six-word body (`amount0`, `amount1`, `sqrtPriceX96`, `liquidity`, `tick`,
/// `fee`).
pub fn v4_swap_log(
    manager: Address,
    pool_id: B256,
    tick: i32,
    liquidity: u128,
    block: u64,
    log_index: u64,
) -> Value {
    let mut data = Vec::with_capacity(192);
    data.extend_from_slice(&[0_u8; 32]);
    data.extend_from_slice(&[0_u8; 32]);
    data.extend_from_slice(&word(U256::from(1_u8) << 96));
    data.extend_from_slice(&word(U256::from(liquidity)));
    data.extend_from_slice(&word_i32(tick));
    data.extend_from_slice(&[0_u8; 32]);
    let topics = vec![
        degenbot_decoders::v4_swap_decoder::V4_SWAP_TOPIC,
        pool_id,
        Address::repeat_byte(0x11).into_word(),
    ];
    v4_log(manager, topics, data, block, log_index)
}

/// One `PoolManager` log at its claimed position.
pub fn v4_log(
    manager: Address,
    topics: Vec<B256>,
    data: Vec<u8>,
    block: u64,
    log_index: u64,
) -> Value {
    let log = alloy::rpc::types::Log {
        inner: alloy::primitives::Log::new_unchecked(
            manager,
            topics,
            alloy::primitives::Bytes::from(data),
        ),
        block_hash: Some(B256::from(keccak256(U256::from(block).to_be_bytes::<32>()))),
        block_number: Some(block),
        block_timestamp: Some(1_700_000_000 + block),
        transaction_hash: Some(B256::from(keccak256(format!("v4-log-{block}-{log_index}")))),
        transaction_index: Some(0),
        log_index: Some(log_index),
        removed: false,
    };
    serde_json::to_value(log).expect("the served log serializes")
}

/// A canonical V2 `PairCreated` log: `token0`/`token1` indexed, then
/// `(pair, totalSupply)`.
pub fn v2_pair_created_log(
    factory: Address,
    pair: Address,
    token0: Address,
    token1: Address,
    block: u64,
    log_index: u64,
) -> Value {
    let mut data = vec![0_u8; 64];
    data[12..32].copy_from_slice(pair.as_slice());
    let topics = vec![
        degenbot_decoders::pool_created_decoder::V2_PAIR_CREATED_TOPIC,
        B256::from_slice(&word_address(token0)),
        B256::from_slice(&word_address(token1)),
    ];
    v4_log(factory, topics, data, block, log_index)
}

/// A canonical V2 `Sync` log: no topics beyond the signature, then
/// `(reserve0, reserve1)` as two uint112 words.
pub fn v2_sync_log(
    pool: Address,
    reserve0: u128,
    reserve1: u128,
    block: u64,
    log_index: u64,
) -> Value {
    let mut data = Vec::with_capacity(64);
    data.extend_from_slice(&word(U256::from(reserve0)));
    data.extend_from_slice(&word(U256::from(reserve1)));
    let topics = vec![degenbot_decoders::v2_sync_decoder::V2_SYNC_TOPIC];
    v4_log(pool, topics, data, block, log_index)
}

/// A canonical V3 `Mint` log: `owner`/`tickLower`/`tickUpper` indexed, then
/// `(sender, amount, amount0, amount1)`.
pub fn v3_mint_log(
    pool: Address,
    owner: Address,
    tick_lower: i32,
    tick_upper: i32,
    amount: u128,
    block: u64,
    log_index: u64,
) -> Value {
    fn tick_word(tick: i32) -> B256 {
        let mut word = [0_u8; 32];
        word[28..32].copy_from_slice(&tick.to_be_bytes());
        if tick < 0 {
            word[..28].fill(0xff);
        }
        B256::new(word)
    }
    let mut data = Vec::with_capacity(128);
    data.extend_from_slice(&word_address(owner));
    for value in [U256::from(amount), U256::from(amount), U256::from(amount)] {
        data.extend_from_slice(&value.to_be_bytes::<32>());
    }
    let topics = vec![
        degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
        B256::from_slice(&word_address(owner)),
        tick_word(tick_lower),
        tick_word(tick_upper),
    ];
    v4_log(pool, topics, data, block, log_index)
}

/// A canonical V3 `Burn` log: `owner`/`tickLower`/`tickUpper` indexed, then
/// `(amount, amount0, amount1)`.
pub fn v3_burn_log(
    pool: Address,
    owner: Address,
    tick_lower: i32,
    tick_upper: i32,
    amount: u128,
    block: u64,
    log_index: u64,
) -> Value {
    fn tick_word(tick: i32) -> B256 {
        let mut word = [0_u8; 32];
        word[28..32].copy_from_slice(&tick.to_be_bytes());
        if tick < 0 {
            word[..28].fill(0xff);
        }
        B256::new(word)
    }
    let mut data = Vec::with_capacity(96);
    for value in [U256::from(amount), U256::ZERO, U256::ZERO] {
        data.extend_from_slice(&value.to_be_bytes::<32>());
    }
    let topics = vec![
        degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
        B256::from_slice(&word_address(owner)),
        tick_word(tick_lower),
        tick_word(tick_upper),
    ];
    v4_log(pool, topics, data, block, log_index)
}

/// An Aerodrome V3 (CL) `PoolCreated` log: `token0`/`token1`/`tickSpacing`
/// indexed, then the single `pool` data word. The event carries no fee.
pub fn aerodrome_v3_pool_created_log(
    factory: Address,
    token0: Address,
    token1: Address,
    tick_spacing: i32,
    pool: Address,
    block: u64,
    log_index: u64,
) -> Value {
    let mut spacing_word = [0_u8; 32];
    spacing_word[28..32].copy_from_slice(&tick_spacing.to_be_bytes());
    if tick_spacing < 0 {
        spacing_word[..28].fill(0xff);
    }
    let topics = vec![
        degenbot_decoders::pool_created_decoder::AERODROME_V3_POOL_CREATED_TOPIC,
        B256::from_slice(&word_address(token0)),
        B256::from_slice(&word_address(token1)),
        B256::new(spacing_word),
    ];
    v4_log(factory, topics, word_address(pool), block, log_index)
}

/// A canonical V3 `PoolCreated` log: `token0`/`token1`/`fee` indexed, then
/// `(tickSpacing, pool)`.
#[expect(clippy::too_many_arguments)]
pub fn v3_pool_created_log(
    factory: Address,
    token0: Address,
    token1: Address,
    fee: u32,
    tick_spacing: i32,
    pool: Address,
    block: u64,
    log_index: u64,
) -> Value {
    let mut fee_word = [0_u8; 32];
    fee_word[29..32].copy_from_slice(&fee.to_be_bytes()[1..4]);
    let mut data = Vec::with_capacity(64);
    let mut spacing_word = [0_u8; 32];
    spacing_word[28..32].copy_from_slice(&tick_spacing.to_be_bytes());
    if tick_spacing < 0 {
        spacing_word[..28].fill(0xff);
    }
    data.extend_from_slice(&spacing_word);
    data.extend_from_slice(&word_address(pool));
    let topics = vec![
        degenbot_decoders::pool_created_decoder::V3_POOL_CREATED_TOPIC,
        B256::from_slice(&word_address(token0)),
        B256::from_slice(&word_address(token1)),
        B256::new(fee_word),
    ];
    v4_log(factory, topics, data, block, log_index)
}

fn write_http_status(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn write_response(stream: &mut TcpStream, response: &Value) -> std::io::Result<()> {
    let body = response.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

/// A complete block body: every header field a provider's deserialization needs,
/// each a pure function of the height.
fn block_body(number: u64) -> Value {
    let filler = |fill: u8| format!("0x{}", alloy::hex::encode([fill; 32]));
    json!({
        "number": format!("0x{number:x}"),
        "hash": block_hash(number),
        "parentHash": block_hash(number.saturating_sub(1)),
        "sha3Uncles": filler(0x1d),
        "miner": format!("0x{}", alloy::hex::encode([0xee; 20])),
        "stateRoot": filler(0x22),
        "transactionsRoot": filler(0x33),
        "receiptsRoot": filler(0x44),
        "logsBloom": format!("0x{}", alloy::hex::encode([0x00; 256])),
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": format!("0x{:x}", 1_700_000_000u64 + number),
        "extraData": "0x",
        "mixHash": filler(0x55),
        "nonce": "0x0000000000000000",
    })
}

/// Answer one `eth_call`: a Multicall3 batch is decoded and each sub-call answered
/// through the same dispatcher a direct call takes.
fn call(state: &mut StubState, to: &str, calldata: &[u8], block: Option<u64>) -> (bool, Vec<u8>) {
    let selector: Option<[u8; 4]> = calldata.get(..4).and_then(|head| head.try_into().ok());
    if to.eq_ignore_ascii_case(&MULTICALL3.to_string())
        && selector == Some(degenbot_rpc::multicall3::AGGREGATE3_SELECTOR)
    {
        let ty: DynSolType = "(address,bool,bytes)[]".parse().expect("test setup");
        let Ok(DynSolValue::Array(items)) = ty.abi_decode(&calldata[4..]) else {
            return (false, Vec::new());
        };
        let mut rows: Vec<DynSolValue> = Vec::with_capacity(items.len());
        for item in items {
            let DynSolValue::Tuple(fields) = item else {
                return (false, Vec::new());
            };
            let DynSolValue::Address(target) = fields[0] else {
                return (false, Vec::new());
            };
            let DynSolValue::Bytes(data) = &fields[2] else {
                return (false, Vec::new());
            };
            state.sub_calls.push(target);
            let (ok, answer) = dispatch(state, target, data, block);
            rows.push(DynSolValue::Tuple(vec![
                DynSolValue::Bool(ok),
                DynSolValue::Bytes(answer),
            ]));
        }
        return (true, DynSolValue::Array(rows).abi_encode());
    }
    let target: Address = to.parse().unwrap_or(Address::ZERO);
    state.sub_calls.push(target);
    dispatch(state, target, calldata, block)
}

/// The tick set a block-tagged read answers: the pool's configured set, replaced by
/// its `ticks_after` entry once the read block reaches that entry's height.
fn ticks_at<'a>(
    state: &'a StubState,
    pool: &'a StubPool,
    block: Option<u64>,
) -> &'a Vec<(i32, u128, i128)> {
    if let Some(block) = block {
        if let Some((_, _, after)) = state
            .ticks_after
            .iter()
            .find(|(address, from, _)| *address == pool.pool && block >= *from)
        {
            return after;
        }
    }
    &pool.ticks
}

fn v4_ticks_at(pool: &StubV4Pool, block: Option<u64>) -> &Vec<(i32, u128, i128)> {
    if let Some(block) = block {
        if let Some((_, ticks)) = pool.ticks_after.iter().find(|(from, _)| block >= *from) {
            return ticks;
        }
    }
    &pool.ticks
}

/// Materialize every slot the production V4 reader can name for one identity.
/// Zero bitmap words are included explicitly, so a missing answer is always a
/// wrong-manager/wrong-slot refusal rather than an accidental empty map.
fn v4_storage(pool: &StubV4Pool, block: Option<u64>) -> HashMap<B256, U256> {
    let state = v4_pool_state_base_slot(pool.pool_id);
    let ticks = v4_ticks_at(pool, block);
    let mut storage = HashMap::new();
    storage.insert(
        B256::from(state.to_be_bytes::<32>()),
        encode_v4_slot0(V4Slot0Parts {
            sqrt_price_x96: pool.sqrt_price_x96,
            tick: pool.slot0_tick,
            protocol_fee: 0,
            lp_fee: pool.lp_fee,
        }),
    );
    storage.insert(
        B256::from((state + U256::from(3_u8)).to_be_bytes::<32>()),
        encode_v4_liquidity_slot(pool.liquidity),
    );
    for (tick, gross, net) in ticks {
        storage.insert(
            B256::from(v4_tick_mapping_slot(*tick, state).to_be_bytes::<32>()),
            encode_v4_tick_info_slot(&TickInfo {
                liquidity_gross: U128::from(*gross),
                liquidity_net: *net,
                block: 0,
            }),
        );
    }

    // V4's inclusive int24 tick domain. These constants keep the test node
    // independent of the production reader's private bitmap-bound helper.
    #[expect(clippy::items_after_statements)]
    const MIN_TICK: i32 = -887_272;
    #[expect(clippy::items_after_statements)]
    const MAX_TICK: i32 = 887_272;
    let spacing = pool.key.tick_spacing;
    let min_compressed =
        MIN_TICK.div_euclid(spacing) + i32::from(MIN_TICK.rem_euclid(spacing) != 0);
    let max_compressed = MAX_TICK.div_euclid(spacing);
    let lowest = min_compressed.div_euclid(256);
    let highest = max_compressed.div_euclid(256);
    for word_pos in lowest..=highest {
        let word_pos = i16::try_from(word_pos).expect("V4 bitmap word fits int16");
        let mut bitmap = U256::ZERO;
        for (tick, _, _) in ticks {
            let compressed = tick.div_euclid(spacing);
            if compressed.div_euclid(256) == i32::from(word_pos) {
                bitmap |= U256::ONE << compressed.rem_euclid(256).unsigned_abs();
            }
        }
        storage.insert(
            B256::from(v4_tick_bitmap_word_slot(word_pos, state).to_be_bytes::<32>()),
            bitmap,
        );
    }
    storage
}

#[expect(clippy::chunks_exact_to_as_chunks)]
fn v4_extsload(
    state: &mut StubState,
    target: Address,
    calldata: &[u8],
    block: Option<u64>,
) -> Option<(bool, Vec<u8>)> {
    if calldata.get(..4) != Some(&selector("extsload(bytes32[])")) {
        return None;
    }
    state.v4_extsload_calls += 1;
    state.v4_extsload_reads.push((target, block));
    // extsload(bytes32[]) has one dynamic argument: offset, length, then
    // exactly `length` fixed-width words. Decode that narrow envelope directly.
    let (Some(offset), Some(length)) = (calldata.get(4..36), calldata.get(36..68)) else {
        return Some((false, Vec::new()));
    };
    if U256::from_be_slice(offset) != U256::from(32_u8) {
        return Some((false, Vec::new()));
    }
    let Ok(count) = usize::try_from(U256::from_be_slice(length)) else {
        return Some((false, Vec::new()));
    };
    let Some(body_len) = count.checked_mul(32) else {
        return Some((false, Vec::new()));
    };
    if calldata.len() != 68 + body_len {
        return Some((false, Vec::new()));
    }
    let slots: Vec<B256> = calldata[68..]
        .chunks_exact(32)
        .map(B256::from_slice)
        .collect();
    let storage: Vec<HashMap<B256, U256>> = state
        .v4_pools
        .iter()
        .filter(|pool| pool.manager == target)
        .map(|pool| v4_storage(pool, block))
        .collect();
    let mut words = Vec::with_capacity(slots.len());
    for slot in slots {
        // One manager-scoped tick request may combine slots from several pools.
        let Some(word) = storage.iter().find_map(|storage| storage.get(&slot)) else {
            return Some((false, Vec::new()));
        };
        words.push(*word);
    }
    let answer = DynSolValue::Array(
        words
            .into_iter()
            .map(|word| DynSolValue::FixedBytes(B256::from(word.to_be_bytes::<32>()), 32))
            .collect(),
    )
    .abi_encode();
    Some((true, answer))
}

/// The per-selector answers: the V2 state batch, the Solidly fee read, the factory
/// enumeration accessors, and the V3/V4 tick accessors.
#[expect(clippy::too_many_lines)]
fn dispatch(
    state: &mut StubState,
    target: Address,
    calldata: &[u8],
    block: Option<u64>,
) -> (bool, Vec<u8>) {
    let Some(sel) = calldata.get(..4) else {
        return (false, Vec::new());
    };
    let pool = state.pools.iter().find(|pool| pool.pool == target).cloned();
    let mut enumerated: Vec<StubPool> = state
        .pools
        .iter()
        .filter(|pool| {
            pool.factory == target && !state.omitted_from_enumeration.contains(&pool.pool)
        })
        .cloned()
        .collect();
    // A wholly foreign fixture stays enumerable so the production identity check,
    // rather than an empty factory, is what exercises the factory-mismatch refusal.
    if enumerated.is_empty() && !state.pools.iter().any(|pool| pool.factory == target) {
        enumerated.clone_from(&state.pools);
    }
    let enumeration = sel == selector("allPairsLength()")
        || sel == selector("allPoolsLength()")
        || sel == selector("allPairs(uint256)")
        || sel == selector("allPools(uint256)");
    if enumeration
        && (state.non_enumerating_factories.contains(&target)
            || state.factory_deployments.iter().any(|(factory, deployed)| {
                *factory == target && block.is_none_or(|block| block < *deployed)
            }))
    {
        return (false, Vec::new());
    }
    if sel == selector("allPairsLength()") || sel == selector("allPoolsLength()") {
        return (true, word(U256::from(enumerated.len())));
    }
    if sel == selector("allPairs(uint256)") || sel == selector("allPools(uint256)") {
        let index = U256::from_be_slice(&calldata[4..36]);
        let Ok(index) = usize::try_from(index) else {
            return (false, Vec::new());
        };
        let Some(pool) = enumerated.get(index) else {
            return (false, Vec::new());
        };
        return (true, word_address(pool.pool));
    }
    // getSwapFee(pool) is the FACTORY's CL accessor: the pool is the call's first
    // argument, not the call's target.
    if sel == selector("getSwapFee(address)") {
        let Some(named) = calldata.get(16..36) else {
            return (false, Vec::new());
        };
        let named = Address::from_slice(named);
        let Some(named) = state.pools.iter().find(|pool| pool.pool == named).cloned() else {
            return (false, Vec::new());
        };
        return match named.v3_fee {
            Some(fee) => (true, word(U256::from(fee))),
            None => (false, Vec::new()),
        };
    }
    // getFee(pool, stable) is the FACTORY's accessor: the pool is the call's first
    // argument, not the call's target.
    if sel == selector("getFee(address,bool)") {
        let Some(named) = calldata.get(16..36) else {
            return (false, Vec::new());
        };
        let named = Address::from_slice(named);
        let Some(named) = state.pools.iter().find(|pool| pool.pool == named).cloned() else {
            return (false, Vec::new());
        };
        return match named.solidly {
            Some((_, fee)) => (true, word(U256::from(fee))),
            None => (false, Vec::new()),
        };
    }
    if let Some(answer) = v4_extsload(state, target, calldata, block) {
        return answer;
    }
    let Some(pool) = pool else {
        return (false, Vec::new());
    };
    if sel == selector("getReserves()") {
        let (reserve0, reserve1, timestamp) = pool.reserves;
        let mut out = word(U256::from(reserve0));
        out.extend_from_slice(&word(U256::from(reserve1)));
        out.extend_from_slice(&word(U256::from(timestamp)));
        return (true, out);
    }
    if sel == selector("token0()") {
        return (true, word_address(pool.token0));
    }
    if sel == selector("token1()") {
        return (true, word_address(pool.token1));
    }
    if sel == selector("factory()") {
        return (true, word_address(pool.factory));
    }
    if sel == selector("stable()") {
        return match pool.solidly {
            Some((stable, _)) => (true, word_bool(stable)),
            None => (false, Vec::new()),
        };
    }
    if sel == selector("slot0()") {
        return (
            true,
            [
                word(U256::from(pool.sqrt_price)),
                word_i32(0),
                word(U256::ZERO),
                word(U256::ZERO),
                word(U256::ZERO),
                word(U256::ZERO),
                word_bool(true),
            ]
            .concat(),
        );
    }
    if sel == selector("tickSpacing()") {
        return (true, word_i32(pool.tick_spacing));
    }
    if sel == selector("fee()") {
        return match pool.v3_fee {
            Some(fee) => (true, word(U256::from(fee))),
            None => (false, Vec::new()),
        };
    }
    if sel == selector("tickBitmap(int16)") {
        let compressed_word =
            i64::try_from(I256::try_from_be_slice(&calldata[4..36]).unwrap_or(I256::ZERO))
                .unwrap_or_default();
        let mut bitmap = U256::ZERO;
        for (tick, _, _) in ticks_at(state, &pool, block) {
            let compressed = tick / pool.tick_spacing;
            if i64::from(compressed >> 8) != compressed_word {
                continue;
            }
            bitmap |= U256::ONE << usize::try_from(compressed & 0xff).unwrap_or_default();
        }
        return (true, word(bitmap));
    }
    if sel == selector("ticks(int24)") {
        let tick = i64::try_from(I256::try_from_be_slice(&calldata[4..36]).unwrap_or(I256::ZERO))
            .unwrap_or_default();
        let Some((_, gross, net)) = ticks_at(state, &pool, block)
            .iter()
            .find(|(named, _, _)| i64::from(*named) == tick)
        else {
            return (false, Vec::new());
        };
        let mut out = word(U256::from(*gross));
        let net = I256::try_from(*net).unwrap_or(I256::ZERO);
        out.extend_from_slice(&word(net.into_raw()));
        return (true, out);
    }
    (false, Vec::new())
}
