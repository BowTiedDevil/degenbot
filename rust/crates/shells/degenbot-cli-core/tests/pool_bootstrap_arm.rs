//! Integration tests for the `pool bootstrap` arm (card BYKNEW A1/A2).
//!
//! The stub node is the whole seam: it answers factory enumeration, Multicall3
//! state reads, and block headers, and it RECORDS every request, so a suite can
//! assert what the arm did not ask for — `eth_getLogs` above all. A
//! 3,090,576 pair bootstrap is a row write, never a log scan.
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use alloy::dyn_abi::{DynSolType, DynSolValue};
use alloy::primitives::{keccak256, Address, U256};
use degenbot_cli_core::{
    bootstrap_with_sink, ensure_supported_registrations, run, run_with_cancel, CancelHandle,
    CliContext, CliError, Command, CommandReport, ExitCode, PoolBootstrapExchange, PoolCommand,
    PoolReport, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::ops;
use degenbot_pool_updater::{
    BootstrapBatch, BootstrapEnumeration, BootstrapSink, BootstrapStop, EnumerationBoundary,
};
use serde_json::{json, Value};
use tempfile::TempDir;

const CHAIN_ID: i64 = 8453;

struct NoPrompt;

impl Prompter for NoPrompt {
    fn confirm(&self, _message: &str, _default: bool) -> bool {
        false
    }
}

fn write_db(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    ops::create_new_database(&path).unwrap();
    ensure_supported_registrations(&path).unwrap();
    path
}

/// Activate ONE exchange and return its registered factory: the pool answers the
/// bootstrap compares every pool's `factory()` against.
fn activate(db_path: &Path, name: &str) -> Address {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute(
        "UPDATE exchanges SET active = 1 WHERE chain_id = ?1 AND name = ?2",
        rusqlite::params![CHAIN_ID, name],
    )
    .unwrap();
    let factory: String = conn
        .query_row(
            "SELECT factory FROM exchanges WHERE chain_id = ?1 AND name = ?2",
            rusqlite::params![CHAIN_ID, name],
            |row| row.get(0),
        )
        .unwrap();
    factory.parse().unwrap()
}

fn ctx_for(node_url: &str) -> MapEnv {
    let mut map = BTreeMap::new();
    map.insert(
        "DEGENBOT_DEFAULT_CHAIN_ID".to_string(),
        CHAIN_ID.to_string(),
    );
    map.insert(
        format!("DEGENBOT_RPC_CHAINID_{CHAIN_ID}"),
        node_url.to_string(),
    );
    MapEnv::new(map)
}

/// One enumerated pool's answers.
#[derive(Debug, Clone)]
struct StubPool {
    pool: Address,
    token0: Address,
    token1: Address,
    factory: Address,
    reserves: (u128, u128, u32),
}

/// The stub's whole mutable state, including every recorded request.
#[derive(Debug)]
struct StubState {
    chain_id: u64,
    latest: u64,
    finalized: u64,
    pools: Vec<StubPool>,
    /// Every method name the arm issued, in order.
    methods: Vec<String>,
    /// Every `eth_getLogs` request the arm issued.
    get_logs: Vec<Value>,
    /// Sub-call targets named inside an `aggregate3` batch envelope.
    batch_sub_calls: Vec<Address>,
    /// The width of every batch envelope the arm sent, in order: one entry per
    /// batched `eth_call`, never one per sub-call.
    batch_widths: Vec<usize>,
    /// Targets of `eth_call` requests issued OUTSIDE a batch envelope. A pool that
    /// appears here was read one call at a time — the degraded path.
    direct_calls: Vec<Address>,
    /// How many `eth_call` requests the arm issued.
    eth_calls: usize,
}

impl StubState {
    fn new(finalized: u64, pools: Vec<StubPool>) -> Self {
        Self {
            chain_id: u64::try_from(CHAIN_ID).unwrap(),
            latest: finalized + 2,
            finalized,
            pools,
            methods: Vec::new(),
            get_logs: Vec::new(),
            batch_sub_calls: Vec::new(),
            batch_widths: Vec::new(),
            direct_calls: Vec::new(),
            eth_calls: 0,
        }
    }

    fn count(&self, method: &str) -> usize {
        self.methods.iter().filter(|named| *named == method).count()
    }
}

struct StubNode {
    url: String,
    state: Arc<Mutex<StubState>>,
    shutdown: Arc<AtomicBool>,
}

impl StubNode {
    fn spawn(state: StubState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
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

    fn state(&self) -> MutexGuard<'_, StubState> {
        self.state.lock().unwrap()
    }
}

impl Drop for StubNode {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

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

fn block_hash(number: u64) -> String {
    format!(
        "0x{}",
        alloy::hex::encode(keccak256(U256::from(number).to_be_bytes::<32>()))
    )
}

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
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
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
    let request: Value = serde_json::from_str(String::from_utf8_lossy(&buf[header_end..]).trim())
        .unwrap_or(Value::Null);
    let id = request["id"].clone();
    let method = request["method"].as_str().unwrap_or_default().to_string();
    let params = request["params"].clone();
    let mut held = state.lock().unwrap();
    held.methods.push(method.clone());
    let result: Result<Value, String> = match method.as_str() {
        "eth_chainId" => Ok(json!(format!("0x{:x}", held.chain_id))),
        "eth_blockNumber" => Ok(json!(format!("0x{:x}", held.latest))),
        "eth_getBlockByNumber" => {
            let tag = params[0].as_str().unwrap_or_default().to_string();
            let height = match tag.as_str() {
                "latest" => held.latest,
                "finalized" => held.finalized,
                other => other
                    .strip_prefix("0x")
                    .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                    .unwrap_or(0),
            };
            Ok(block_body(height))
        }
        "eth_getLogs" => {
            held.get_logs.push(params.clone());
            Ok(json!([]))
        }
        "eth_call" => {
            held.eth_calls += 1;
            let to = params[0]["to"].as_str().unwrap_or_default().to_string();
            let data = params[0]["data"]
                .as_str()
                .or_else(|| params[0]["input"].as_str())
                .unwrap_or_default()
                .to_string();
            // Read the hex through the crate's one strict reader: a hand-rolled strip
            // in front of a tolerant decoder accepts shapes no node sends.
            let calldata = degenbot_core::hex_utils::decode_hex(&data).unwrap_or_default();
            let (ok, bytes) = call(&mut held, &to, &calldata);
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
            )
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

/// A complete block body: every header field a provider's deserialization
/// needs, each a pure function of the height.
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

/// Answer one `eth_call`: an `aggregate3` batch is decoded and each sub-call
/// answered through the same dispatcher a direct call takes.
///
/// The envelope is CANONICAL-ONLY — `aggregate3((address,bool,bytes)[])`, the
/// deployment's own `Call3` shape — and a batch carrying any other selector or
/// field order is REFUSED rather than tolerated. That is the oracle that matters:
/// an encoder regression back to a hand-ordered envelope must fail here, not be
/// answered by a permissive mock (and, through the driver's fallback, then show up
/// as `direct_calls` in A1's batch-path assertions).
fn call(state: &mut StubState, to: &str, calldata: &[u8]) -> (bool, Vec<u8>) {
    if to.eq_ignore_ascii_case(&degenbot_rpc::multicall3::MULTICALL3_ADDRESS.to_string()) {
        let canonical = selector("aggregate3((address,bool,bytes)[])");
        assert_eq!(
            degenbot_rpc::multicall3::AGGREGATE3_SELECTOR,
            canonical,
            "the stub's own signature and the crate's pinned selector must name one call"
        );
        if !calldata.starts_with(&canonical) {
            return (false, Vec::new());
        }
        // `Call3 { address target; bool allowFailure; bytes callData; }` — the
        // deployment's field order, not this crate's historical one.
        let ty: DynSolType = "(address,bool,bytes)[]".parse().unwrap();
        let target_index = 0_usize;
        let Ok(DynSolValue::Array(items)) = ty.abi_decode(&calldata[4..]) else {
            return (false, Vec::new());
        };
        state.batch_widths.push(items.len());
        let mut rows: Vec<DynSolValue> = Vec::with_capacity(items.len());
        for item in items {
            let DynSolValue::Tuple(fields) = item else {
                return (false, Vec::new());
            };
            let Some(DynSolValue::Address(target)) = fields.get(target_index) else {
                return (false, Vec::new());
            };
            let Some(data) = fields.iter().find_map(|field| match field {
                DynSolValue::Bytes(data) => Some(data.clone()),
                _ => None,
            }) else {
                return (false, Vec::new());
            };
            let target = *target;
            state.batch_sub_calls.push(target);
            let (ok, answer) = dispatch(state, target, &data);
            rows.push(DynSolValue::Tuple(vec![
                DynSolValue::Bool(ok),
                DynSolValue::Bytes(answer),
            ]));
        }
        return (true, DynSolValue::Array(rows).abi_encode());
    }
    let target: Address = to.parse().unwrap_or(Address::ZERO);
    state.direct_calls.push(target);
    dispatch(state, target, calldata)
}

/// The per-selector answers: the factory enumeration accessors and the V2 state
/// reads. `stable()` reverts, which is how a canonical V2 pair names its
/// family.
fn dispatch(state: &mut StubState, target: Address, calldata: &[u8]) -> (bool, Vec<u8>) {
    let Some(sel) = calldata.get(..4) else {
        return (false, Vec::new());
    };
    if sel == selector("allPairsLength()") || sel == selector("allPoolsLength()") {
        return (true, word(U256::from(state.pools.len())));
    }
    if sel == selector("allPairs(uint256)") || sel == selector("allPools(uint256)") {
        let index = U256::from_be_slice(&calldata[4..36]);
        let Ok(index) = usize::try_from(index) else {
            return (false, Vec::new());
        };
        let Some(pool) = state.pools.get(index) else {
            return (false, Vec::new());
        };
        return (true, word_address(pool.pool));
    }
    let Some(pool) = state.pools.iter().find(|pool| pool.pool == target).cloned() else {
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
    (false, Vec::new())
}

/// `count` pools enumerated from `factory`, each with distinct state.
fn stub_pools(factory: Address, count: usize) -> Vec<StubPool> {
    (0..count)
        .map(|index| {
            let mut pool = [0u8; 20];
            pool[19] = u8::try_from(index + 1).unwrap();
            let mut token0 = [0u8; 20];
            token0[19] = u8::try_from(index + 1).unwrap();
            token0[0] = 0xaa;
            let mut token1 = [0u8; 20];
            token1[19] = u8::try_from(index + 1).unwrap();
            token1[0] = 0xbb;
            StubPool {
                pool: Address::from(pool),
                token0: Address::from(token0),
                token1: Address::from(token1),
                factory,
                reserves: (
                    1_000_000 + index as u128,
                    2_000_000 + index as u128,
                    1_700_000_000,
                ),
            }
        })
        .collect()
}

fn run_bootstrap(
    db: &Path,
    node_url: &str,
    batch_size: usize,
    max_batches: Option<usize>,
) -> degenbot_cli_core::CommandOutcome {
    let e = ctx_for(node_url);
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let prompter = NoPrompt;
    run(
        &Command::Pool(PoolCommand::Bootstrap {
            batch_size,
            block: None,
            max_batches,
        }),
        &ctx,
        &prompter,
    )
}

fn bootstrapped(outcome: &degenbot_cli_core::CommandOutcome) -> &PoolReport {
    let Some(CommandReport::Pool(report)) = outcome.report() else {
        panic!("expected a pool report, got {:?}", outcome.report());
    };
    report
}

/// A1: the arm drives the snapshot end-to-end over a stub node — every enumerated
/// pool committed, the marker at the last batch's block, and ZERO `eth_getLogs`.
#[test]
fn bootstrap_commits_every_enumerated_pool_without_a_log_scan() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let factory = activate(&db, "uniswap_v2");
    let pools = stub_pools(factory, 3);
    let addresses: Vec<Address> = pools.iter().map(|pool| pool.pool).collect();
    let node = StubNode::spawn(StubState::new(100, pools));

    let outcome = run_bootstrap(&db, &node.url, 2, None);
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let PoolReport::Bootstrapped {
        chain_id,
        batches_committed,
        pools_committed,
        liquidity_maps_committed,
        block,
        committed_through,
        remaining,
        outcome: stop,
        exchanges,
    } = bootstrapped(&outcome)
    else {
        panic!("expected Bootstrapped, got {:?}", bootstrapped(&outcome));
    };
    assert_eq!(*chain_id, CHAIN_ID);
    assert_eq!(
        *batches_committed, 2,
        "three pools at two per transaction is two batches"
    );
    assert_eq!(*pools_committed, 3);
    assert_eq!(*liquidity_maps_committed, 0, "a V2 arm commits no tick map");
    assert_eq!(
        *remaining, 0,
        "a completed bootstrap owes the enumeration nothing"
    );
    assert_eq!(
        *block,
        Some(100),
        "ONE block is pinned for the whole run: every read answers at it"
    );
    assert_eq!(*stop, BootstrapStop::Complete);
    let through = committed_through.expect("a completed run writes the marker");
    assert_eq!(
        through, 100,
        "the marker states the one block every row was read at"
    );
    assert_eq!(exchanges.len(), 1);
    assert_eq!(exchanges[0].name, "uniswap_v2");
    assert_eq!(exchanges[0].enumerated, 3);
    assert_eq!(exchanges[0].committed, 3);
    assert_eq!(exchanges[0].committed + exchanges[0].remaining, 3);
    assert_eq!(exchanges[0].marker, Some(through));

    let state = node.state();
    assert_eq!(
        state.get_logs.len(),
        0,
        "a bootstrap NEVER scans logs: {:?}",
        state.get_logs
    );
    assert_eq!(state.count("eth_getLogs"), 0);
    assert!(
        state.eth_calls > 0,
        "the pool set and each pool's state are read as calls: {:?}",
        state.methods
    );
    // The batch path, not the one-call-per-sub-call fallback: every pool was named
    // INSIDE an `aggregate3` envelope and none was read one call at a time, so a
    // degraded driver cannot pass this as success.
    let batched: BTreeSet<Address> = state.batch_sub_calls.iter().copied().collect();
    for pool in &addresses {
        assert!(
            batched.contains(pool),
            "the batch envelope named {pool} in a sub-call: {batched:?}"
        );
        assert!(
            !state.direct_calls.contains(pool),
            "{pool} must be read inside a batch envelope, never one call at a time: {:?}",
            state.direct_calls
        );
    }
    assert!(
        state.batch_widths.iter().any(|width| *width > 1),
        "at least one envelope carried several sub-calls: {:?}",
        state.batch_widths
    );

    // The committed rows and the marker the run left, read back through the same
    // read-only handle a rerun starts from.
    let (database, _state) = degenbot_db::PoolUpdaterDb::open_read_only(&db).unwrap();
    for pool in &addresses {
        assert!(
            database.pool_by_address(*pool, CHAIN_ID).unwrap().is_some(),
            "{pool} is committed"
        );
    }
    let cursors = database.exchange_resume_cursors(CHAIN_ID).unwrap();
    let uniswap = cursors
        .iter()
        .find(|row| row.name == "uniswap_v2")
        .expect("the exchange row");
    assert_eq!(
        uniswap.last_update_block,
        Some(i64::try_from(through).unwrap()),
        "the marker states the run's read block"
    );
}

/// A2: one progress report per COMMITTED batch, carrying the pools this batch
/// committed, the run's running total, and the elapsed time.
///
/// The report is the batch boundary's own event: `BootstrapProgress` renders it as
/// the console's one line (the argv facade's progress layer owns the painting,
/// ADR-051 D9), so this suite pins the records and the facade pins the line.
#[test]
fn bootstrap_reports_one_progress_record_per_committed_batch() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let factory = activate(&db, "uniswap_v2");
    let node = StubNode::spawn(StubState::new(100, stub_pools(factory, 5)));
    let e = ctx_for(&node.url);
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let sink = Arc::new(RecordBatches::default());

    let report = bootstrap_with_sink(
        &ctx,
        &CancelHandle::new(),
        2,
        None,
        None,
        Arc::clone(&sink) as Arc<dyn BootstrapSink>,
    )
    .unwrap();
    assert!(matches!(report, PoolReport::Bootstrapped { .. }));

    let records = sink.batches.lock().unwrap().clone();
    assert_eq!(
        records.len(),
        3,
        "five pools at two per transaction is three batches, one report each: {records:?}"
    );
    let widths: Vec<usize> = records.iter().map(|batch| batch.pools_committed).collect();
    assert_eq!(widths, vec![2, 2, 1], "one report per committed batch");
    let totals: Vec<usize> = records
        .iter()
        .map(|batch| batch.pools_committed_total)
        .collect();
    assert_eq!(
        totals,
        vec![2, 4, 5],
        "the running total is the run's sum, not this batch's width"
    );
    let batch_counts: Vec<usize> = records
        .iter()
        .map(|batch| batch.batches_committed)
        .collect();
    assert_eq!(batch_counts, vec![1, 2, 3], "1-based and monotone");
    let blocks: Vec<u64> = records.iter().map(|batch| batch.block).collect();
    assert_eq!(
        blocks,
        vec![100, 100, 100],
        "ONE block is pinned for the whole run, so every batch reports the same read block"
    );
    let owed: Vec<usize> = records.iter().map(|batch| batch.pools_remaining).collect();
    assert_eq!(
        owed,
        vec![3, 1, 0],
        "each report states what the enumeration still owes: the number a 3.09M-pair run exists to watch"
    );
    assert!(
        records
            .windows(2)
            .all(|pair| pair[1].elapsed >= pair[0].elapsed),
        "the elapsed field is a running wall clock: {records:?}"
    );

    // boot-r1-05: enumeration progress reaches the console's sink THROUGH this arm.
    // Five pools answer in one 1024-entry leg, so the run reports one leg boundary
    // whose read covers the whole count.
    let enumerations = sink.enumerations.lock().unwrap().clone();
    assert_eq!(
        enumerations.len(),
        1,
        "one boundary per completed leg: {enumerations:?}"
    );
    assert_eq!(enumerations[0].name, "uniswap_v2");
    assert_eq!(enumerations[0].read, 5);
    assert_eq!(enumerations[0].total, 5);
}

/// The sink the progress contract is pinned through: the driver reports each
/// enumeration leg boundary and each committed batch here, and
/// `BootstrapProgress` is the operator's rendering of the same reports.
#[derive(Default)]
struct RecordBatches {
    batches: Mutex<Vec<BootstrapBatch>>,
    enumerations: Mutex<Vec<BootstrapEnumeration>>,
}

impl BootstrapSink for RecordBatches {
    fn report_batch(&self, batch: &BootstrapBatch) {
        self.batches.lock().unwrap().push(*batch);
    }

    fn report_enumeration(&self, progress: &BootstrapEnumeration) {
        self.enumerations.lock().unwrap().push(progress.clone());
    }
}

/// A2: a cooperative cancel lands at a BATCH BOUNDARY — the batch in flight is
/// committed whole, and the report states the block it committed through and the
/// pools still owed.
#[test]
fn bootstrap_cancel_stops_at_a_batch_boundary_and_states_remaining() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let factory = activate(&db, "uniswap_v2");
    let node = StubNode::spawn(StubState::new(100, stub_pools(factory, 3)));
    let cancel = CancelHandle::new();
    let sink = LatchAfter::new(1, cancel.clone());
    let e = ctx_for(&node.url);
    let ctx = CliContext::new(&e).with_database(db.display().to_string());

    let report = bootstrap_with_sink(&ctx, &cancel, 1, None, None, Arc::new(sink)).unwrap();
    let PoolReport::Bootstrapped {
        batches_committed,
        pools_committed,
        committed_through,
        remaining,
        outcome: stop,
        ..
    } = &report
    else {
        panic!("expected Bootstrapped, got {report:?}");
    };
    assert_eq!(*stop, BootstrapStop::Cancelled);
    assert_eq!(
        *batches_committed, 1,
        "the cancel is honoured at the boundary, not mid-batch"
    );
    assert_eq!(*pools_committed, 1, "one whole batch committed");
    assert_eq!(*remaining, 2, "two enumerated pools are still owed");
    assert_eq!(
        *committed_through, None,
        "only the FINAL batch's transaction writes the marker, so an interrupted run states none"
    );

    let rendered = report.render_lines().join("\n");
    assert!(
        rendered.contains("cancelled at a batch boundary"),
        "{rendered}"
    );
    assert!(
        rendered.contains("2 enumerated pool(s) remain"),
        "{rendered}"
    );
    assert!(rendered.contains("stay durable"), "{rendered}");
    assert!(
        rendered.contains("no marker was written, so the next run resumes over the committed rows"),
        "the report never claims a committed position the run did not reach: {rendered}"
    );

    let (database, _state) = degenbot_db::PoolUpdaterDb::open_read_only(&db).unwrap();
    let cursors = database.exchange_resume_cursors(CHAIN_ID).unwrap();
    assert_eq!(
        cursors
            .iter()
            .find(|row| row.name == "uniswap_v2")
            .unwrap()
            .last_update_block,
        None,
        "no marker on disk either: the committed rows are the resume point"
    );
}

/// boot-r1-02 (report side): the driver's `Unprocessed` outcome is rendered as an
/// INCOMPLETE snapshot that states the owed count and carries a supervisor
/// consequence, so a run that left enumerated pools unprocessed never reads as
/// clean and never exits success.
///
/// The outcome is the driver's to derive (it alone knows what it could not
/// process); this arm's contract is that no rendering and no exit code softens
/// it. The report is constructed directly because the driver reaches this outcome
/// only when an exchange it holds work for is skipped, which a stub run cannot
/// reproduce.
#[test]
fn an_unprocessed_bootstrap_renders_incomplete_and_exits_unavailable() {
    let report = PoolReport::Bootstrapped {
        chain_id: CHAIN_ID,
        block: Some(100),
        batches_committed: 2,
        pools_committed: 4,
        liquidity_maps_committed: 0,
        committed_through: None,
        remaining: 1,
        outcome: BootstrapStop::Unprocessed,
        exchanges: vec![PoolBootstrapExchange {
            name: "aerodrome_v3".to_string(),
            enumerated: 5,
            committed: 4,
            already_committed: 0,
            liquidity_maps: 0,
            remaining: 1,
            marker: None,
            interrupted_at: None,
        }],
    };

    let rendered = report.render_lines().join("\n");
    assert!(
        rendered.contains("INCOMPLETE"),
        "the report states the snapshot is incomplete: {rendered}"
    );
    assert!(
        !rendered.contains("every enumerated pool is committed"),
        "it must never claim completeness it did not reach: {rendered}"
    );
    assert!(
        rendered.contains("1 enumerated pool(s) remain"),
        "the owed count is stated: {rendered}"
    );
    assert!(
        rendered.contains("no run may report this as complete"),
        "the line says the outcome is not a completion: {rendered}"
    );

    let disposition = CommandReport::Pool(report).disposition();
    assert_eq!(
        ExitCode::from(disposition.expect("unprocessed pools carry a supervisor consequence")),
        ExitCode::Unavailable,
        "the database needs an explicit operator remedy, so the exit is not success"
    );
}

/// The enumeration boundary a mid-scan cancel reaches is rendered with the
/// FACTORY's whole count, never the prefix that was read.
///
/// The boundary is the driver's (`EnumerationBoundary { read, total }`, set when
/// `EnumerationOutcome::Cancelled` is observed mid-scan), so the report is
/// constructed directly: a stub node cannot raise the flag from inside a leg.
#[test]
fn an_interrupted_enumeration_states_its_boundary_and_the_whole_set() {
    let report = PoolReport::Bootstrapped {
        chain_id: CHAIN_ID,
        block: Some(100),
        batches_committed: 0,
        pools_committed: 0,
        liquidity_maps_committed: 0,
        committed_through: None,
        remaining: 1_100,
        outcome: BootstrapStop::Cancelled,
        exchanges: vec![PoolBootstrapExchange {
            name: "aerodrome_v2".to_string(),
            // The factory's count at the read block, not the 1,024 entries read.
            enumerated: 1_100,
            committed: 0,
            already_committed: 0,
            liquidity_maps: 0,
            remaining: 1_100,
            marker: None,
            interrupted_at: Some(EnumerationBoundary {
                read: 1_024,
                total: 1_100,
            }),
        }],
    };

    let rendered = report.render_lines().join("\n");
    assert!(
        rendered.contains("enumeration interrupted at 1024/1100"),
        "the boundary the scan reached is stated: {rendered}"
    );
    assert!(
        rendered.contains("the whole set is still owed"),
        "and so is the FACTORY's count, never the prefix read: {rendered}"
    );
    assert!(
        rendered.contains("1100 enumerated pool(s) remain"),
        "the owed work is the whole set: {rendered}"
    );
    assert!(
        !rendered.contains("remains 0") && !rendered.contains("every enumerated pool is committed"),
        "a cancelled enumeration never reads as a completed snapshot: {rendered}"
    );
    // A cancel is the caller's own stop: an outcome, never a failure.
    assert_eq!(
        CommandReport::Pool(report).disposition(),
        None,
        "a cooperative cancel carries no supervisor consequence"
    );
}

/// A pre-latched cancel commits nothing and is still a SUCCESS: a cooperative
/// stop is a terminal outcome, not a failure, exactly as `pool update` treats it.
#[test]
fn bootstrap_with_a_latched_cancel_commits_nothing_and_exits_success() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let factory = activate(&db, "uniswap_v2");
    let node = StubNode::spawn(StubState::new(100, stub_pools(factory, 3)));
    let e = ctx_for(&node.url);
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    let cancel = CancelHandle::new();
    cancel.cancel();

    let outcome = run_with_cancel(
        &Command::Pool(PoolCommand::Bootstrap {
            batch_size: 2,
            block: None,
            max_batches: None,
        }),
        &ctx,
        &NoPrompt,
        &cancel,
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "a cooperative cancel is not a failure: {:?}",
        outcome.error()
    );
    let PoolReport::Bootstrapped {
        batches_committed,
        pools_committed,
        committed_through,
        remaining,
        outcome: stop,
        ..
    } = bootstrapped(&outcome)
    else {
        panic!("expected Bootstrapped");
    };
    assert_eq!(*stop, BootstrapStop::Cancelled);
    assert_eq!(*batches_committed, 0);
    assert_eq!(*pools_committed, 0);
    assert_eq!(*committed_through, None);
    assert_eq!(
        *remaining, 0,
        "a cancel raised before the run costs zero enumeration legs, so this run owes nothing it read"
    );
    let rendered = bootstrapped(&outcome).render_lines().join("\n");
    assert!(
        rendered.contains("cancelled before the first batch committed"),
        "the report never lets an interrupted run read as a completed one: {rendered}"
    );
    assert!(
        rendered.contains("nothing was written"),
        "it states that nothing was written: {rendered}"
    );
    assert_eq!(node.state().get_logs.len(), 0);
}

/// The batch cap is a second way to stop at a boundary, and it states the same
/// committed-through + remaining arithmetic.
#[test]
fn bootstrap_batch_cap_stops_at_the_boundary_and_states_remaining() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let factory = activate(&db, "uniswap_v2");
    let node = StubNode::spawn(StubState::new(100, stub_pools(factory, 3)));

    let outcome = run_bootstrap(&db, &node.url, 1, Some(2));
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let PoolReport::Bootstrapped {
        batches_committed,
        pools_committed,
        committed_through,
        remaining,
        outcome: stop,
        ..
    } = bootstrapped(&outcome)
    else {
        panic!("expected Bootstrapped");
    };
    assert_eq!(*stop, BootstrapStop::BatchLimit);
    assert_eq!(*batches_committed, 2);
    assert_eq!(*pools_committed, 2);
    assert_eq!(*remaining, 1);
    assert_eq!(
        *committed_through, None,
        "a capped run writes no marker: only the final batch's transaction states one"
    );
}

/// Zero widths would commit no progress and never terminate the loop, so both
/// are refused before any transport is built.
#[test]
fn bootstrap_refuses_zero_widths_before_any_rpc() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    activate(&db, "uniswap_v2");
    let e = ctx_for("http://127.0.0.1:1");
    let ctx = CliContext::new(&e).with_database(db.display().to_string());
    for (batch_size, max_batches, flag) in
        [(0, None, "--batch-size"), (1, Some(0), "--max-batches")]
    {
        let outcome = run(
            &Command::Pool(PoolCommand::Bootstrap {
                batch_size,
                block: None,
                max_batches,
            }),
            &ctx,
            &NoPrompt,
        );
        assert_eq!(
            outcome.exit_code,
            ExitCode::Failure,
            "{flag} must refuse zero"
        );
        match outcome.error() {
            Some(CliError::InvalidArgument(message)) => {
                assert!(message.contains(flag), "{message}");
            }
            other => panic!("{flag} must refuse zero: {other:?}"),
        }
    }
}

/// A sink that latches the run's own cancel flag at a chosen batch — the batch
/// boundary is where a cooperative cancel is observed, so this pins the contract
/// without a timing race.
struct LatchAfter {
    after: usize,
    seen: Mutex<usize>,
    cancel: CancelHandle,
}

impl LatchAfter {
    fn new(after: usize, cancel: CancelHandle) -> Self {
        Self {
            after,
            seen: Mutex::new(0),
            cancel,
        }
    }
}

impl BootstrapSink for LatchAfter {
    fn report_batch(&self, _batch: &BootstrapBatch) {
        let mut seen = self.seen.lock().unwrap();
        *seen += 1;
        if *seen >= self.after {
            self.cancel.cancel();
        }
    }
}
