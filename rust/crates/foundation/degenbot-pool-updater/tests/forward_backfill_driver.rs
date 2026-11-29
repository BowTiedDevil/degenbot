//! Red-first acceptance for the forward-only pool backfill driver (ADR-111
//! D1-D4/D7, ADR-112 D5/D6).
//!
//! Every test drives the driver's real provider path against a real file-backed
//! SQLite database created by the production head: the exchange rows, the run
//! registry, and the fences come from that schema. Only the node's answers are
//! scripted, by a minimal local JSON-RPC stub that serves the tag heights, its
//! own logs, and nothing else.

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use alloy::dyn_abi::DynSolValue;
use alloy::network::Ethereum;
use alloy::primitives::{keccak256, Address, I256, U128, U256};
use alloy::providers::Provider;
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{
    CursorOrigin, Lifecycle, ProjectionId, ProjectionWriterGuard, RecordOrigin, RefusedRequest,
    RunRecord, RunRegistry, StopReason, SyncError, TerminalDisposition,
};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    run_pool_backfill, LiquidityDivergence, NoProgress, PoolBackfillError, PoolBackfillReport,
    PoolBackfillSpec, RunError, POOL_BACKFILL_FAMILY,
};
use degenbot_rpc::block_target::{BlockTargetError, BlockTargetRequest, DEFAULT_REORG_HORIZON};
use degenbot_rpc::chain_evidence::ChainEvidenceError;
use degenbot_rpc::multicall3::MULTICALL3_ADDRESS;
use degenbot_rpc::provider::AlloyProvider;
use serde_json::{json, Value};
use tempfile::TempDir;

const CHAIN: i64 = 1;

const V2_FACTORY: Address = Address::repeat_byte(0xf1);
const POOL: Address = Address::repeat_byte(0xab);
const TOKEN0: Address = Address::repeat_byte(0x10);
const TOKEN1: Address = Address::repeat_byte(0x20);

/// What one block tag answers.
#[derive(Clone, Copy, Debug)]
enum TagAnswer {
    Block(u64),
    Null,
    Unsupported,
}

/// The head the stub serves for the `latest` and `finalized` tags.
#[derive(Clone, Copy, Debug)]
struct Head {
    latest: TagAnswer,
    finalized: TagAnswer,
}

impl Head {
    fn at(latest: u64, finalized: u64) -> Self {
        Self {
            latest: TagAnswer::Block(latest),
            finalized: TagAnswer::Block(finalized),
        }
    }
}

#[derive(Clone, Debug)]
struct Issued {
    method: String,
    detail: Option<String>,
}

/// A minimal JSON-RPC stub: one request per connection, one answer per request,
/// every request recorded so a test can assert what the run paid.
/// The V3 pool state the stub answers `eth_call` with, so a scripted chain can
/// diverge from the chunk's computed map.
#[derive(Clone, Debug, Default)]
struct V3State {
    /// `ticks(int24)` → `(liquidityGross, liquidityNet)`.
    ticks: BTreeMap<i32, (u128, i128)>,
    /// `tickBitmap(int16)` → the word; an unscripted word is zero.
    bitmaps: BTreeMap<i32, U256>,
}

/// Everything one stub serves: its chain identity, its head tags, its logs, and
/// the V3 state its `eth_call` arm answers.
#[derive(Clone)]
struct Script {
    chain_id: u64,
    head: Head,
    logs: Vec<Value>,
    v3: V3State,
}

struct StubNode {
    url: String,
    issued: Arc<Mutex<Vec<Issued>>>,
    shutdown: Arc<AtomicBool>,
}

impl StubNode {
    fn spawn(head: Head, logs: Vec<Value>) -> Self {
        Self::spawn_on(CHAIN as u64, head, logs)
    }

    /// Serve `chain_id` from `eth_chainId` — an endpoint that is not this run's
    /// chain.
    fn spawn_on(chain_id: u64, head: Head, logs: Vec<Value>) -> Self {
        Self::spawn_script(Script {
            chain_id,
            head,
            logs,
            v3: V3State::default(),
        })
    }

    /// Serve a scripted V3 state from `eth_call`, so the pre-commit verification
    /// gate compares the chunk's computed map against a scripted chain answer.
    fn spawn_with_v3(head: Head, logs: Vec<Value>, v3: V3State) -> Self {
        Self::spawn_script(Script {
            chain_id: CHAIN as u64,
            head,
            logs,
            v3,
        })
    }

    fn spawn_script(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let issued = Arc::new(Mutex::new(Vec::new()));
        let ledger = Arc::clone(&issued);
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _address)) => {
                        let _ = answer(&mut stream, &script, &ledger);
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            issued,
            shutdown,
        }
    }

    fn issued(&self) -> Vec<Issued> {
        self.issued.lock().unwrap().clone()
    }

    fn calls(&self) -> Vec<Issued> {
        self.issued()
            .into_iter()
            .filter(|issued| issued.method == "eth_call")
            .collect()
    }

    fn count(&self, method: &str) -> usize {
        self.issued()
            .iter()
            .filter(|issued| issued.method == method)
            .count()
    }

    /// The methods the run issued, in wire order — the binding's ordering probe.
    fn methods(&self) -> Vec<String> {
        self.issued()
            .into_iter()
            .map(|issued| issued.method)
            .collect()
    }

    fn clear(&self) {
        self.issued.lock().unwrap().clear();
    }
}

impl Drop for StubNode {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

fn answer(
    stream: &mut TcpStream,
    script: &Script,
    issued: &Mutex<Vec<Issued>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&buffer[header_end..]).to_string();
    let request: Value = serde_json::from_str(body.trim()).unwrap_or(Value::Null);
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    match method.as_str() {
        "eth_chainId" => {
            issued.lock().unwrap().push(Issued {
                method: method.clone(),
                detail: None,
            });
            reply(stream, &id, &json!(format!("0x{:x}", script.chain_id)))
        }
        "eth_getBlockByNumber" => {
            issued.lock().unwrap().push(Issued {
                method: method.clone(),
                detail: None,
            });
            let asked = params.get(0).and_then(Value::as_str).unwrap_or_default();
            match asked {
                "latest" => tag_reply(stream, &id, script.head.latest),
                "finalized" => tag_reply(stream, &id, script.head.finalized),
                _ => reply(stream, &id, &Value::Null),
            }
        }
        "eth_getLogs" => {
            issued.lock().unwrap().push(Issued {
                method: method.clone(),
                detail: None,
            });
            reply(stream, &id, &Value::Array(script.logs.clone()))
        }
        "eth_call" => {
            issued.lock().unwrap().push(Issued {
                method: method.clone(),
                detail: call_detail(&params),
            });
            match call_reply(script, &params) {
                Some(data) => reply(
                    stream,
                    &id,
                    &json!(format!("0x{}", alloy::hex::encode(data))),
                ),
                None => refuse(stream, &id, -32_601, "the stub serves no such read"),
            }
        }
        other => refuse(stream, &id, -32_601, &format!("the stub serves no {other}")),
    }
}

fn tag_reply(stream: &mut TcpStream, id: &Value, answer: TagAnswer) -> std::io::Result<()> {
    match answer {
        TagAnswer::Block(number) => reply(stream, id, &full_block(number)),
        TagAnswer::Null => reply(stream, id, &Value::Null),
        TagAnswer::Unsupported => refuse(
            stream,
            id,
            -32_602,
            "invalid params: unknown block tag: finalized",
        ),
    }
}

fn full_block(number: u64) -> Value {
    json!({
        "number": format!("0x{number:x}"),
        "hash": format!("0x{}", "ab".repeat(32)),
        "parentHash": format!("0x{}", "cd".repeat(32)),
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
    })
}

fn reply(stream: &mut TcpStream, id: &Value, result: &Value) -> std::io::Result<()> {
    let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
    write_response(stream, &response)
}

fn refuse(stream: &mut TcpStream, id: &Value, code: i64, message: &str) -> std::io::Result<()> {
    let response = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    });
    write_response(stream, &response)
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

/// One V2 `PairCreated` log the stub serves for every `eth_getLogs`, so a chunk
/// that creates the pool re-creates it on the next chunk.
fn pair_created_log(block_number: u64) -> Value {
    let mut data = vec![0u8; 64];
    data[12..32].copy_from_slice(POOL.as_slice());
    json!({
        "address": format!("{V2_FACTORY}"),
        "topics": [
            format!("{}", degenbot_decoders::pool_created_decoder::V2_PAIR_CREATED_TOPIC),
            format!("0x{}{}", "00".repeat(12), alloy::hex::encode(TOKEN0)),
            format!("0x{}{}", "00".repeat(12), alloy::hex::encode(TOKEN1)),
        ],
        "data": format!("0x{}", alloy::hex::encode(data)),
        "blockNumber": format!("0x{block_number:x}"),
        "blockHash": format!("0x{}", "ab".repeat(32)),
        "transactionHash": format!("0x{}", "cd".repeat(32)),
        "transactionIndex": "0x0",
        "logIndex": "0x0",
        "removed": false,
    })
}

const V3_FACTORY: Address = Address::repeat_byte(0xf3);
const V3_POOL: Address = Address::repeat_byte(0xcd);
const TICK_LOWER: i32 = -10;
const TICK_UPPER: i32 = 10;
const TICK_SPACING: i32 = 10;
const LIQUIDITY: u128 = 1_000;

fn address_word(address: Address) -> String {
    format!("0x{}{}", "00".repeat(12), alloy::hex::encode(address))
}

fn int24_word(tick: i32) -> String {
    let mut word = if tick < 0 { [0xffu8; 32] } else { [0u8; 32] };
    word[28..32].copy_from_slice(&tick.to_be_bytes());
    format!("0x{}", alloy::hex::encode(word))
}

fn uint24_word(fee: u32) -> String {
    let mut word = [0u8; 32];
    word[29..32].copy_from_slice(&fee.to_be_bytes()[1..4]);
    format!("0x{}", alloy::hex::encode(word))
}

fn v3_pool_created_log() -> Value {
    let mut data = [0u8; 64];
    data[28..32].copy_from_slice(&TICK_SPACING.to_be_bytes());
    data[44..64].copy_from_slice(V3_POOL.as_slice());
    json!({
        "address": format!("{V3_FACTORY}"),
        "topics": [
            format!(
                "{}",
                degenbot_decoders::pool_created_decoder::V3_POOL_CREATED_TOPIC
            ),
            address_word(TOKEN0),
            address_word(TOKEN1),
            uint24_word(500),
        ],
        "data": format!("0x{}", alloy::hex::encode(data)),
        "blockNumber": "0x1",
        "blockHash": format!("0x{}", "ab".repeat(32)),
        "transactionHash": format!("0x{}", "cd".repeat(32)),
        "transactionIndex": "0x0",
        "logIndex": "0x0",
        "removed": false,
    })
}

fn v3_mint_log() -> Value {
    let mut data = [0u8; 128];
    data[48..64].copy_from_slice(&LIQUIDITY.to_be_bytes());
    json!({
        "address": format!("{V3_POOL}"),
        "topics": [
            format!(
                "{}",
                degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC
            ),
            address_word(Address::ZERO),
            int24_word(TICK_LOWER),
            int24_word(TICK_UPPER),
        ],
        "data": format!("0x{}", alloy::hex::encode(data)),
        "blockNumber": "0x1",
        "blockHash": format!("0x{}", "ab".repeat(32)),
        "transactionHash": format!("0x{}", "cd".repeat(32)),
        "transactionIndex": "0x0",
        "logIndex": "0x1",
        "removed": false,
    })
}

fn bitmap_word_of(tick: i32) -> i32 {
    tick.div_euclid(TICK_SPACING) >> 8
}

fn bitmap_of(tick: i32) -> U256 {
    let bit = tick.div_euclid(TICK_SPACING).rem_euclid(256);
    U256::from(1u8) << u32::try_from(bit).unwrap()
}

/// The chain state the verifier reads: both bitmaps agree with the chunk's
/// computed map, and tick `TICK_LOWER` carries `1` gross instead of the
/// computed `LIQUIDITY` — one named divergence.
fn divergent_v3_state() -> V3State {
    V3State {
        ticks: BTreeMap::from([
            (TICK_LOWER, (1u128, i128::try_from(LIQUIDITY).unwrap())),
            (TICK_UPPER, (LIQUIDITY, -i128::try_from(LIQUIDITY).unwrap())),
        ]),
        bitmaps: BTreeMap::from([
            (bitmap_word_of(TICK_LOWER), bitmap_of(TICK_LOWER)),
            (bitmap_word_of(TICK_UPPER), bitmap_of(TICK_UPPER)),
        ]),
    }
}

/// What the stub answers for a `eth_call` it can serve: raw return bytes.
fn call_reply(script: &Script, params: &Value) -> Option<Vec<u8>> {
    let to: Address = params.get(0)?.get("to")?.as_str()?.parse().ok()?;
    let data = call_calldata(params)?;
    let raw = alloy::hex::decode(data.trim_start_matches("0x")).ok()?;
    if to == MULTICALL3_ADDRESS {
        // An empty aggregate3 return: the verifier's batch leg degrades to one
        // call per sub-call, exactly as it does on a chain without Multicall3.
        return Some(Vec::new());
    }
    let (selector, argument) = raw.split_at_checked(4)?;
    if selector == selector_of("ticks(int24)") {
        let tick = int24_argument(argument)?;
        let (gross, net) = script.v3.ticks.get(&tick).copied().unwrap_or((0, 0));
        let mut out = DynSolValue::Uint(U256::from(gross), 128).abi_encode();
        out.extend(DynSolValue::Int(I256::try_from(net).ok()?, 128).abi_encode());
        return Some(out);
    }
    if selector == selector_of("tickBitmap(int16)") {
        let word = int24_argument(argument)?;
        let bitmap = script.v3.bitmaps.get(&word).copied().unwrap_or(U256::ZERO);
        return Some(bitmap.to_be_bytes::<32>().to_vec());
    }
    None
}

/// The `to:selector` a scripted read named, so a refused read is identifiable.
fn call_detail(params: &Value) -> Option<String> {
    let to = params.get(0)?.get("to")?.as_str()?;
    let selector = call_calldata(params)?.get(..10)?.to_string();
    Some(format!("{to}:{selector}"))
}

/// The calldata a JSON-RPC `eth_call` carries: alloy serializes it as `input`,
/// while a recorded fixture spells it `data`.
fn call_calldata(params: &Value) -> Option<&str> {
    let call = params.get(0)?;
    call.get("input")
        .or_else(|| call.get("data"))
        .and_then(Value::as_str)
}

fn selector_of(signature: &str) -> [u8; 4] {
    let digest = keccak256(signature.as_bytes());
    [digest[0], digest[1], digest[2], digest[3]]
}

fn int24_argument(word: &[u8]) -> Option<i32> {
    Some(i32::from_be_bytes(word.get(28..32)?.try_into().ok()?))
}

struct Fixture {
    db: FixtureDb,
    path: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn create(name: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(name);
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        Self {
            db,
            path,
            _dir: dir,
        }
    }

    fn add_exchange(&self, name: &str, factory: Address) -> i64 {
        let row = self.db.upsert_exchange(CHAIN, name, factory, None).unwrap();
        self.db.set_exchange_active(row.id, true).unwrap();
        row.id
    }

    /// Store one exchange's marker and origin. The `exchanges` column admits
    /// only `cold_boot`/`forward`/NULL, so `unknown` is stored as its own NULL.
    fn set_cursor(&self, exchange_id: i64, marker: Option<i64>, origin: &str) {
        let stored = (origin != "unknown").then_some(origin);
        let conn = self.db.lock();
        conn.execute(
            "UPDATE exchanges SET last_update_block = ?1, cursor_origin = ?2 WHERE id = ?3",
            rusqlite::params![marker, stored, exchange_id],
        )
        .unwrap();
    }

    fn cursor_row(&self, exchange_id: i64) -> (Option<i64>, Option<String>) {
        let conn = self.db.lock();
        conn.query_row(
            "SELECT last_update_block, cursor_origin FROM exchanges WHERE id = ?1",
            rusqlite::params![exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn projection(&self, exchange_id: i64) -> ProjectionId {
        ProjectionId::pool_exchange(&self.path, CHAIN, exchange_id).unwrap()
    }

    fn record(&self, exchange_id: i64) -> Option<RunRecord> {
        let registry = RunRegistry::new(&self.path).unwrap();
        let conn = self.db.lock();
        registry.load(&conn, &self.projection(exchange_id)).unwrap()
    }

    fn registry_rows(&self) -> i64 {
        let conn = self.db.lock();
        conn.query_row("SELECT COUNT(*) FROM updater_run_registry", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn pool_rows(&self) -> i64 {
        let conn = self.db.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM pools WHERE chain = ?1",
            [CHAIN],
            |row| row.get(0),
        )
        .unwrap()
    }
}

/// The erased provider the driver resolves over: the production wiring over the
/// stub, with the stub's build-time traffic forgotten so every recorded request
/// belongs to the run under test.
fn provider(stub: &StubNode) -> Arc<dyn Provider<Ethereum>> {
    let built = get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 3))
        .expect("the stub node is reachable");
    stub.clear();
    built.provider_arc()
}

fn spec(
    stub: &StubNode,
    target: BlockTargetRequest,
    target_text: Option<String>,
    chunk_size: u64,
) -> PoolBackfillSpec {
    PoolBackfillSpec {
        chain_id: CHAIN,
        target,
        target_text,
        chunk_size,
        max_block_range: 10_000,
        max_chunks: None,
        verify_all_interval: None,
        verify_all_at_completion: false,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(NoProgress),
        provider: provider(stub),
        now_ms: 1_000,
    }
}

fn numeric(target: u64) -> (BlockTargetRequest, Option<String>) {
    (
        BlockTargetRequest::parse(Some(&target.to_string())).unwrap(),
        Some(target.to_string()),
    )
}

fn default_target() -> (BlockTargetRequest, Option<String>) {
    (BlockTargetRequest::parse(None).unwrap(), None)
}

fn run(
    fixture: &Fixture,
    stub: &StubNode,
    target: (BlockTargetRequest, Option<String>),
    chunk_size: u64,
) -> Result<PoolBackfillReport, PoolBackfillError> {
    run_pool_backfill(
        &PoolUpdaterDb::borrow_fixture(&fixture.db),
        spec(stub, target.0, target.1, chunk_size),
    )
}

/// The tag heights every ordinary fixture observes: far above the processed
/// window, so the horizon-bounded ceiling never refuses a legal target.
const HEAD_BLOCK: u64 = 100_000;

fn head() -> Head {
    Head::at(HEAD_BLOCK, HEAD_BLOCK - 10)
}

#[test]
fn the_default_request_targets_the_finalized_bounded_ceiling() {
    let fixture = Fixture::create("default-target.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(head(), Vec::new());
    let ceiling = (HEAD_BLOCK - 10).min(HEAD_BLOCK - DEFAULT_REORG_HORIZON);

    let report = run(&fixture, &stub, default_target(), 50_000).unwrap();

    assert_eq!(
        report.to_block, ceiling,
        "the default target is the ceiling, never the tip"
    );
    assert_eq!(report.chunks_committed, 2, "the ceiling spans two chunks");
    assert_eq!(
        stub.count("eth_blockNumber"),
        0,
        "the driver never asks for the bare tip"
    );
    assert_eq!(
        fixture.cursor_row(exchange).0,
        Some(i64::try_from(ceiling).unwrap())
    );
}

#[test]
fn a_numeric_target_is_exact_and_stays_exact_below_the_ceiling() {
    let fixture = Fixture::create("numeric-target.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(head(), Vec::new());

    let report = run(&fixture, &stub, numeric(120), 50).unwrap();

    assert_eq!(report.to_block, 120, "a numeric target is exact");
    assert_eq!(report.committed_through, Some(120));
    assert_eq!(
        stub.count("eth_blockNumber"),
        0,
        "a numeric target never reads the tip"
    );
    assert_eq!(
        stub.count("eth_getBlockByNumber"),
        2,
        "the authoritative latest/finalized pair is the only height read"
    );
}

#[test]
fn an_unsupported_finalized_tag_is_a_typed_refusal_with_a_diagnostic() {
    let fixture = Fixture::create("finalized-unsupported.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(
        Head {
            latest: TagAnswer::Block(HEAD_BLOCK),
            finalized: TagAnswer::Unsupported,
        },
        Vec::new(),
    );

    let error = run(&fixture, &stub, default_target(), 50).unwrap_err();

    assert!(
        matches!(
            error,
            PoolBackfillError::Target(BlockTargetError::FinalizedUnsupported(_))
        ),
        "got {error:?}"
    );
    assert_eq!(
        stub.count("eth_getLogs"),
        0,
        "a refused preview acquires no chunk evidence"
    );
    let record = fixture.record(exchange).unwrap();
    assert_eq!(record.origin, RecordOrigin::Diagnostic);
    assert_eq!(record.run_id, None, "a diagnostic fabricates no run");
    assert_eq!(record.stop_reason, Some(StopReason::FinalizedUnsupported));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(
        record.refused,
        Some(RefusedRequest {
            target_spec: "default".to_string(),
            family: POOL_BACKFILL_FAMILY.to_string(),
        }),
        "an absent target is one canonical request, never a wildcard"
    );
}

#[test]
fn a_null_finalized_answer_is_a_failed_observation_every_scope_records() {
    let fixture = Fixture::create("finalized-null.db");
    let first = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    let second = fixture.add_exchange("sushiswap_v2", Address::repeat_byte(0xf2));
    fixture.set_cursor(first, None, "cold_boot");
    fixture.set_cursor(second, Some(41), "forward");
    let stub = StubNode::spawn(
        Head {
            latest: TagAnswer::Block(HEAD_BLOCK),
            finalized: TagAnswer::Null,
        },
        Vec::new(),
    );

    let error = run(&fixture, &stub, numeric(100), 10).unwrap_err();

    assert!(
        matches!(
            error,
            PoolBackfillError::Target(BlockTargetError::FinalizedObservationFailed(_))
        ),
        "a null finalized answer has no fallback target, got {error:?}"
    );
    for exchange in [first, second] {
        let record = fixture.record(exchange).unwrap();
        assert_eq!(
            record.origin,
            RecordOrigin::RunOwned,
            "a numeric target resolves without a read, so the refusal lands after admission"
        );
        assert_eq!(
            record.stop_reason,
            Some(StopReason::FinalizedObservationFailed)
        );
        assert_eq!(
            record.disposition,
            TerminalDisposition::Retryable,
            "a failed finalized observation is a retry, never a fallback target"
        );
        assert!(record.last_error.is_some(), "the refusal text is recorded");
    }
    assert_eq!(
        stub.count("eth_getLogs"),
        0,
        "the refused run acquired no chunk evidence"
    );
}

#[test]
fn a_target_above_the_fresh_ceiling_is_refused_and_moves_nothing() {
    let fixture = Fixture::create("above-ceiling.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(head(), Vec::new());
    let ceiling = i64::try_from((HEAD_BLOCK - 10).min(HEAD_BLOCK - DEFAULT_REORG_HORIZON)).unwrap();
    let above = u64::try_from(ceiling + 1).unwrap();

    let error = run(&fixture, &stub, numeric(above), 10).unwrap_err();

    match error {
        PoolBackfillError::Target(BlockTargetError::TargetAboveAllowedCeiling {
            target,
            ceiling: refused,
        }) => {
            assert_eq!(target, above);
            assert_eq!(refused, u64::try_from(ceiling).unwrap());
        }
        other => panic!("an above-ceiling target is a typed refusal, got {other:?}"),
    }
    assert_eq!(
        fixture.cursor_row(exchange),
        (None, Some("cold_boot".to_string())),
        "a refused target writes no cursor"
    );
    let record = fixture.record(exchange).unwrap();
    assert_eq!(
        record.stop_reason,
        Some(StopReason::TargetAboveAllowedCeiling)
    );
    assert_eq!(
        record.disposition,
        TerminalDisposition::OperatorActionRequired
    );
}

#[test]
fn a_cold_boot_scope_begins_at_block_one() {
    let fixture = Fixture::create("cold-boot.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(head(), Vec::new());

    let report = run(&fixture, &stub, numeric(5), 5).unwrap();

    assert_eq!(report.from_block, 1);
    assert_eq!(report.to_block, 5);
    assert_eq!(report.chunks_committed, 1);
    assert_eq!(report.committed_through, Some(5));
    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(
        fixture.cursor_row(exchange),
        (Some(5), Some("forward".to_string())),
        "the first chunk advances the marker and the origin"
    );
    let record = fixture.record(exchange).unwrap();
    assert_eq!(record.cursor, Some(5));
    assert_eq!(record.cursor_origin, Some(CursorOrigin::Forward));
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.stop_reason, Some(StopReason::TargetComplete));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

#[test]
fn a_forward_scope_resumes_at_its_marker_plus_one() {
    let fixture = Fixture::create("forward.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, Some(100), "forward");
    let stub = StubNode::spawn(head(), Vec::new());

    let report = run(&fixture, &stub, numeric(110), 5).unwrap();

    assert_eq!(
        report.from_block, 101,
        "a forward run resumes one block past the stored marker"
    );
    assert_eq!(report.chunks_committed, 2);
    assert_eq!(fixture.cursor_row(exchange).0, Some(110));
}

#[test]
fn the_run_binds_its_chain_once_before_any_chunk() {
    let fixture = Fixture::create("binding.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, Some(10), "forward");
    let stub = StubNode::spawn(head(), Vec::new());

    let report = run(&fixture, &stub, numeric(20), 5).unwrap();

    assert_eq!(
        report.chunks_committed, 2,
        "two chunks over the bound endpoint"
    );
    assert_eq!(
        stub.count("eth_chainId"),
        1,
        "one run-scoped binding serves every chunk: {:?}",
        stub.methods()
    );
    assert_eq!(
        stub.methods().first().map(String::as_str),
        Some("eth_chainId"),
        "the binding precedes every other read: {:?}",
        stub.methods()
    );
}

#[test]
fn an_endpoint_on_another_chain_is_refused_before_any_chunk_evidence() {
    let fixture = Fixture::create("cross-chain.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn_on(2, head(), vec![pair_created_log(1)]);

    let error = run(&fixture, &stub, numeric(10), 5).unwrap_err();

    match error {
        PoolBackfillError::Chain(ChainEvidenceError::Provider(ProviderError::ChainMismatch {
            expected,
            actual,
            ..
        })) => {
            assert_eq!(expected, u64::try_from(CHAIN).unwrap());
            assert_eq!(actual, 2);
        }
        other => panic!("a foreign endpoint is a typed chain refusal, got {other:?}"),
    }
    assert_eq!(
        stub.methods(),
        vec!["eth_chainId".to_string()],
        "the binding is the run's only request: no chunk evidence was fetched"
    );
    assert_eq!(
        fixture.cursor_row(exchange),
        (None, Some("cold_boot".to_string())),
        "a refused binding writes no cursor"
    );
    let record = fixture.record(exchange).unwrap();
    assert_eq!(record.origin, RecordOrigin::RunOwned);
    assert_eq!(record.stop_reason, Some(StopReason::ObservationUnavailable));
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert!(record.last_error.is_some(), "the refusal text is recorded");
}

#[test]
fn mixed_heights_advance_to_one_common_chunk_end() {
    let fixture = Fixture::create("mixed.db");
    let laggard = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    let ahead = fixture.add_exchange("sushiswap_v2", Address::repeat_byte(0xf2));
    fixture.set_cursor(laggard, Some(90), "forward");
    fixture.set_cursor(ahead, Some(94), "forward");
    let stub = StubNode::spawn(head(), Vec::new());

    let report = run(&fixture, &stub, numeric(100), 5).unwrap();

    assert_eq!(report.from_block, 91);
    assert_eq!(
        report.chunks_committed, 2,
        "the shared end splits the range"
    );
    assert_eq!(report.committed_through, Some(100));
    for exchange in [laggard, ahead] {
        assert_eq!(
            fixture.cursor_row(exchange).0,
            Some(100),
            "both exchanges land on the same end"
        );
        assert_eq!(fixture.record(exchange).unwrap().cursor, Some(100));
    }
    let laggard_record = fixture.record(laggard).unwrap();
    let ahead_record = fixture.record(ahead).unwrap();
    assert_eq!(
        laggard_record.run_id, ahead_record.run_id,
        "one run identity covers every selected exchange scope"
    );
    assert_eq!(laggard_record.writer_epoch, ahead_record.writer_epoch);
    assert!(
        report.total_pools_written == 0,
        "an empty log set writes no pool rows"
    );
}

#[test]
fn a_partially_covered_run_selects_only_the_unprocessed_exchange() {
    let fixture = Fixture::create("partial.db");
    let covered = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    let pending = fixture.add_exchange("sushiswap_v2", Address::repeat_byte(0xf2));
    fixture.set_cursor(covered, Some(50), "forward");
    fixture.set_cursor(pending, Some(20), "forward");
    let stub = StubNode::spawn(head(), Vec::new());

    let report = run(&fixture, &stub, numeric(50), 10).unwrap();

    assert_eq!(report.from_block, 21);
    assert_eq!(report.committed_through, Some(50));
    assert_eq!(
        fixture.cursor_row(covered),
        (Some(50), Some("forward".to_string())),
        "the covered exchange is untouched and holds no fence"
    );
    assert_eq!(fixture.cursor_row(pending).0, Some(50));
    assert_eq!(
        fixture.registry_rows(),
        1,
        "only the selected scope carries a registry record"
    );
}

#[test]
fn an_all_covered_run_is_a_clean_no_op_that_reads_nothing() {
    let fixture = Fixture::create("no-op.db");
    let first = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    let second = fixture.add_exchange("sushiswap_v2", Address::repeat_byte(0xf2));
    fixture.set_cursor(first, Some(100), "forward");
    fixture.set_cursor(second, Some(140), "forward");
    let stub = StubNode::spawn(head(), Vec::new());

    let report = run(&fixture, &stub, numeric(100), 10).unwrap();

    assert_eq!(report.outcome, StopReason::AlreadyAdvanced);
    assert_eq!(report.chunks_committed, 0);
    assert_eq!(report.committed_through, None);
    assert!(
        stub.issued().is_empty(),
        "an all-covered run takes no fence and no post-acquisition read: {:?}",
        stub.issued()
    );
    assert_eq!(fixture.registry_rows(), 0, "no scope, no registry write");
    assert_eq!(fixture.cursor_row(first).0, Some(100));
}

#[test]
fn a_scope_held_by_another_writer_refuses_the_run_before_any_write() {
    let fixture = Fixture::create("held.db");
    let held = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    let free = fixture.add_exchange("sushiswap_v2", Address::repeat_byte(0xf2));
    fixture.set_cursor(held, Some(10), "forward");
    fixture.set_cursor(free, Some(20), "forward");
    let stub = StubNode::spawn(head(), Vec::new());
    let _holder =
        ProjectionWriterGuard::acquire(&fixture.path, &[fixture.projection(held)]).unwrap();

    let error = run(&fixture, &stub, numeric(30), 10).unwrap_err();

    match error {
        PoolBackfillError::Sync(SyncError::MarketHeld { projection, .. }) => {
            assert!(
                projection.contains(&fixture.projection(held).key()),
                "the refusal names the held scope: {projection}"
            );
        }
        other => panic!("a held scope is a typed coordination refusal, got {other:?}"),
    }
    assert_eq!(fixture.cursor_row(held).0, Some(10));
    assert_eq!(fixture.cursor_row(free).0, Some(20));
    assert_eq!(fixture.registry_rows(), 0, "no run was admitted");
    assert_eq!(stub.count("eth_getLogs"), 0);
}

#[test]
fn a_cancelled_run_stops_before_its_first_chunk() {
    let fixture = Fixture::create("cancelled.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(head(), Vec::new());
    let mut cancelled = spec(&stub, numeric(50).0, numeric(50).1, 10);
    cancelled.cancel = Arc::new(AtomicBool::new(true));

    let report = run_pool_backfill(&PoolUpdaterDb::borrow_fixture(&fixture.db), cancelled).unwrap();

    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(report.chunks_committed, 0);
    assert_eq!(report.committed_through, None);
    assert!(
        stub.issued().is_empty(),
        "a cancelled run starts no chunk and reads no target"
    );
    let record = fixture.record(exchange).unwrap();
    assert_eq!(record.stop_reason, Some(StopReason::AdministrativeStop));
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_eq!(
        fixture.cursor_row(exchange),
        (None, Some("cold_boot".to_string()))
    );
}

#[test]
fn a_max_chunks_cap_below_the_target_stops_administratively() {
    let fixture = Fixture::create("capped.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, Some(10), "forward");
    let stub = StubNode::spawn(head(), Vec::new());
    let mut capped = spec(&stub, numeric(50).0, numeric(50).1, 10);
    capped.max_chunks = Some(1);

    let report = run_pool_backfill(&PoolUpdaterDb::borrow_fixture(&fixture.db), capped).unwrap();

    assert_eq!(report.chunks_committed, 1);
    assert_eq!(report.committed_through, Some(20));
    assert_eq!(report.to_block, 50, "the request's own upper bound");
    assert_eq!(report.outcome, StopReason::AdministrativeStop);
    assert_eq!(fixture.cursor_row(exchange).0, Some(20));
}

#[test]
fn an_apply_failure_rolls_back_every_exchange_and_registry_mirror() {
    let fixture = Fixture::create("rollback.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(head(), vec![pair_created_log(1)]);

    let error = run(&fixture, &stub, numeric(10), 5).unwrap_err();

    assert!(
        matches!(error, PoolBackfillError::Run(RunError::Db(_))),
        "the duplicate pool insert is the apply's own refusal, got {error:?}"
    );
    assert_eq!(
        fixture.cursor_row(exchange),
        (Some(5), Some("forward".to_string())),
        "the refused chunk rolled its cursor back to the committed end"
    );
    let record = fixture.record(exchange).unwrap();
    assert_eq!(record.cursor, Some(5), "the mirror never advanced either");
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    assert_eq!(record.lifecycle, Lifecycle::Failed);
    assert_eq!(
        fixture.pool_rows(),
        1,
        "the committed chunk's pool row is the only one, and it is durable"
    );
}

#[test]
fn a_verification_divergence_refuses_the_chunk_and_moves_nothing() {
    let fixture = Fixture::create("verification-red.db");
    let exchange = fixture.add_exchange("uniswap_v3", V3_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    assert!(
        fixture.record(exchange).is_none(),
        "the mirror starts absent"
    );
    let stub = StubNode::spawn_with_v3(
        head(),
        vec![v3_pool_created_log(), v3_mint_log()],
        divergent_v3_state(),
    );

    let error = run(&fixture, &stub, numeric(5), 5).unwrap_err();

    match error {
        PoolBackfillError::Run(RunError::Verification {
            pool,
            block_number,
            divergences,
        }) => {
            assert_eq!(
                pool,
                V3_POOL.to_checksum(None),
                "the refusal names the pool"
            );
            assert_eq!(block_number, 5, "the gate compared at the chunk end");
            assert_eq!(
                divergences,
                vec![LiquidityDivergence::TickGross {
                    tick: TICK_LOWER,
                    expected: U128::from(LIQUIDITY),
                    actual: U128::from(1u128),
                }],
                "the scripted chain state diverges on exactly one named fact"
            );
        }
        other => panic!(
            "a diverging chain state is a verification refusal, got {other:?}; calls: {:?}",
            stub.issued()
        ),
    }
    let pool_hex = format!("{V3_POOL}").to_lowercase();
    assert!(
        stub.calls().iter().any(|read| read
            .detail
            .as_deref()
            .is_some_and(|detail| detail.to_lowercase().contains(&pool_hex))),
        "the gate read the scripted pool state: {:?}",
        stub.calls()
    );
    assert_eq!(
        fixture.pool_rows(),
        0,
        "a refused verification never opens the chunk's transaction, so no pool row commits"
    );
    assert_eq!(
        fixture.cursor_row(exchange),
        (None, Some("cold_boot".to_string())),
        "no exchange cursor moved"
    );
    let record = fixture.record(exchange).unwrap();
    assert_eq!(record.cursor, None, "the registry mirror never advanced");
    assert_eq!(record.cursor_origin, Some(CursorOrigin::ColdBoot));
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    assert_eq!(
        record.lifecycle,
        Lifecycle::Failed,
        "a refused verification lands the run in Failed"
    );
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert!(record.last_error.is_some(), "the divergence is recorded");
}

#[test]
fn a_repeated_above_ceiling_request_proceeds_once_finality_admits_it() {
    let fixture = Fixture::create("repeat.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let above = 5;
    let stub = StubNode::spawn(Head::at(100, 0), Vec::new());

    let refused = run(&fixture, &stub, numeric(above), 5).unwrap_err();
    assert!(matches!(
        refused,
        PoolBackfillError::Target(BlockTargetError::TargetAboveAllowedCeiling { .. })
    ));
    let refused_record = fixture.record(exchange).unwrap();
    assert_eq!(
        refused_record.disposition,
        TerminalDisposition::OperatorActionRequired
    );

    let seeking = StubNode::spawn(Head::at(100, above), Vec::new());
    let report = run(&fixture, &seeking, numeric(above), 5).unwrap();

    assert_eq!(report.outcome, StopReason::TargetComplete);
    assert_eq!(report.to_block, above);
    let record = fixture.record(exchange).unwrap();
    assert_eq!(record.disposition, TerminalDisposition::Clean);
    assert_eq!(
        record.predecessor_run_id, refused_record.run_id,
        "the eligible repeat supersedes the refused run"
    );
}

#[test]
fn a_malformed_marker_fails_closed_as_a_reset() {
    let fixture = Fixture::create("malformed.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, Some(-5), "forward");
    let stub = StubNode::spawn(head(), Vec::new());

    let error = run(&fixture, &stub, numeric(10), 5).unwrap_err();

    assert!(
        matches!(
            error,
            PoolBackfillError::Sync(SyncError::Unknown {
                field: "exchanges.last_update_block",
                ..
            })
        ),
        "a negative marker cannot resume, got {error:?}"
    );
    assert_eq!(fixture.cursor_row(exchange).0, Some(-5));
    assert_eq!(stub.count("eth_getLogs"), 0);
}

#[test]
fn an_unknown_origin_fails_closed_before_any_chain_observation() {
    let fixture = Fixture::create("unknown-origin.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "unknown");
    let stub = StubNode::spawn(head(), Vec::new());

    let error = run(&fixture, &stub, numeric(10), 5).unwrap_err();

    assert!(
        matches!(
            error,
            PoolBackfillError::Sync(SyncError::Refused {
                refusal: degenbot_db::sync::ChunkRefusal::ResetRequired,
                ..
            })
        ),
        "an unknown origin needs a reset, got {error:?}"
    );
    assert_eq!(
        fixture.record(exchange).unwrap().stop_reason,
        Some(StopReason::ResetRequired)
    );
    assert_eq!(stub.count("eth_getLogs"), 0);
}

#[test]
fn a_file_backed_database_is_required() {
    let (db, _state) = FixtureDb::open_in_memory_for_writes().unwrap();
    let stub = StubNode::spawn(head(), Vec::new());

    let error = run_pool_backfill(
        &PoolUpdaterDb::borrow_fixture(&db),
        spec(&stub, numeric(10).0, numeric(10).1, 5),
    )
    .unwrap_err();

    assert!(
        matches!(error, PoolBackfillError::Run(RunError::Db(_))),
        "an in-memory database cannot carry a fence, got {error:?}"
    );
}

#[test]
fn a_zero_chunk_size_is_refused() {
    let fixture = Fixture::create("zero-chunk.db");
    let stub = StubNode::spawn(head(), Vec::new());

    let error = run(&fixture, &stub, numeric(10), 0).unwrap_err();

    assert!(
        matches!(error, PoolBackfillError::Run(RunError::Provider(_))),
        "a zero-width chunk is an invalid range, got {error:?}"
    );
}

#[test]
fn progress_reports_every_committed_chunk() {
    let fixture = Fixture::create("progress.db");
    let exchange = fixture.add_exchange("uniswap_v2", V2_FACTORY);
    fixture.set_cursor(exchange, None, "cold_boot");
    let stub = StubNode::spawn(head(), Vec::new());
    let sink = Arc::new(CollectSink::default());
    let mut observed = spec(&stub, numeric(10).0, numeric(10).1, 5);
    observed.progress = sink.clone();

    let report = run_pool_backfill(&PoolUpdaterDb::borrow_fixture(&fixture.db), observed).unwrap();

    assert_eq!(report.chunks_committed, 2);
    let reported = sink.0.lock().unwrap();
    assert_eq!(reported.len(), 2, "one report per committed chunk");
    assert_eq!(reported[0].chunk_start, 1);
    assert_eq!(reported[0].chunk_end, 5);
    assert!(reported[0].committed);
    assert!(reported[1].is_final);
    assert_eq!(reported[1].chunk_end, 10);
}

#[derive(Default)]
struct CollectSink(Mutex<Vec<degenbot_pool_updater::ChunkProgress>>);

impl degenbot_pool_updater::ProgressSink for CollectSink {
    fn report_chunk(&self, progress: &degenbot_pool_updater::ChunkProgress) {
        self.0.lock().unwrap().push(*progress);
    }
}

#[test]
fn the_fixture_carries_the_post_cutover_columns() {
    let fixture = Fixture::create("shape.db");
    let conn = fixture.db.lock();
    let mut statement = conn.prepare("PRAGMA table_info(exchanges)").unwrap();
    let columns: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        columns.iter().any(|column| column == "cursor_origin"),
        "the exchange row carries the cursor origin"
    );
    drop(statement);
    drop(conn);
    let path: &Path = &fixture.path;
    assert!(path.exists(), "the fixture names a real file");
}
