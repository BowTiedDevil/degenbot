//! Provider-lifecycle contract for the pool backfill driver.
//!
//! The driver is provider-INJECTED (ADR-068 D5): the core never builds a
//! transport — the caller constructs ONE `Arc<dyn Provider>` and the whole run
//! (the run-scoped chain binding, the authoritative target observation, every
//! chunk's fetches, and both pre-commit verification gates: the per-chunk map
//! gate and `PreCommitFullVerifyCtx`) is driven over that one injected handle. A
//! per-chunk or per-verification transport was the resource churn that
//! intermittently surfaced as alloy's `TransportErrorKind::BackendGone`
//! ("backend connection task has stopped"); injection makes that shape
//! structurally impossible — the core has no construction site left to get
//! wrong.
//!
//! The run is driven end-to-end against a minimal local JSON-RPC stub (answers
//! `eth_getLogs` with an empty list, `eth_chainId` with the run's chain, and the
//! `latest`/`finalized` block tags with complete headers; every other method is a
//! `-32601` refusal): with empty logs every chunk commits and the cursor
//! advances, so a genuine multi-chunk run completes without state the stub
//! would have to serve. The cassette-replay e2e suite (`cassette_replay_run.rs`)
//! drives the same surface with zero network.

#![expect(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use alloy::primitives::Address;
use degenbot_core::runtime::get_runtime;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::StoppingPolicy;
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{run_pool_sync, NoProgress, PoolSyncSpec, ProgressSink};
use degenbot_rpc::provider::AlloyProvider;
use tempfile::TempDir;

const CHAIN: i64 = 8453;
/// The ceiling the stub states: the run's target is finalized, and the tip sits
/// one reorg horizon above it, so the target is admissible.
const FINALIZED: u64 = 50;
const LATEST: u64 = FINALIZED + 64;

/// A minimal one-request-per-connection JSON-RPC stub for the driver's
/// transport: `eth_getLogs` → empty list (an empty chunk), `eth_chainId` → the
/// run's chain, the two ceiling tags → complete headers, every other method →
/// `-32601`.
struct StubNode {
    url: String,
    shutdown: Arc<AtomicBool>,
}

impl StubNode {
    fn spawn(chain_id: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_flag = Arc::clone(&shutdown);
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !shutdown_flag.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer(&mut stream, chain_id);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { url, shutdown }
    }
}

impl Drop for StubNode {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

fn answer(stream: &mut TcpStream, chain_id: u64) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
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
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]);
    let request: serde_json::Value =
        serde_json::from_str(body.trim()).unwrap_or(serde_json::Value::Null);
    let id = request["id"].clone();
    let method = request["method"].as_str().unwrap_or("").to_string();
    let payload = match method.as_str() {
        "eth_getLogs" => serde_json::json!([]),
        "eth_chainId" => serde_json::json!(format!("0x{chain_id:x}")),
        "eth_getBlockByNumber" => {
            let height = match request["params"][0].as_str().unwrap_or_default() {
                "latest" => LATEST,
                "finalized" => FINALIZED,
                _ => {
                    return write_response(
                        stream,
                        &serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32602,
                                "message": "the stub serves the two ceiling tags only",
                            },
                        }),
                    )
                }
            };
            block(height)
        }
        _ => {
            let error = serde_json::json!({"code": -32601, "message": "method not found"});
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": error,
            });
            return write_response(stream, &response);
        }
    };
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": payload,
    });
    write_response(stream, &response)
}

/// A complete block body: every header field a provider's block deserialization
/// requires, each a pure function of the height.
fn block(number: u64) -> serde_json::Value {
    let word = |fill: u8| format!("0x{}", alloy::hex::encode([fill; 32]));
    let hash = |height: u64| {
        format!(
            "0x{}",
            alloy::hex::encode(alloy::primitives::keccak256(
                alloy::primitives::U256::from(height).to_be_bytes::<32>()
            ))
        )
    };
    serde_json::json!({
        "number": format!("0x{number:x}"),
        "hash": hash(number),
        "parentHash": hash(number.saturating_sub(1)),
        "sha3Uncles": word(0x1d),
        "miner": format!("0x{}", alloy::hex::encode([0xee; 20])),
        "stateRoot": word(0x22),
        "transactionsRoot": word(0x33),
        "receiptsRoot": word(0x44),
        "logsBloom": format!("0x{}", alloy::hex::encode([0x00; 256])),
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": format!("0x{:x}", 1_700_000_000u64 + number),
        "extraData": "0x",
        "mixHash": word(0x55),
        "nonce": "0x0000000000000000",
    })
}

fn write_response(stream: &mut TcpStream, response: &serde_json::Value) -> std::io::Result<()> {
    let body = response.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

/// A migrated temp DB with one ACTIVE `uniswap_v2` exchange (a known spec
/// name; its fetches stay entirely within `eth_getLogs`) claiming the cold-boot
/// cursor, so the run starts at block 1.
fn seeded_db(dir: &Path, file_name: &str) -> PathBuf {
    let path = dir.join(file_name);
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let factory = Address::repeat_byte(0xf1);
    let exchange = db
        .upsert_exchange(CHAIN, "uniswap_v2", factory, None)
        .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE exchanges SET active = 1, cursor_origin = 'cold_boot' WHERE id = ?1",
        [exchange.id],
    )
    .unwrap();
    path
}

/// One run's spec: an exact numeric target, no chunk cap, no market-wide gate.
fn spec(
    to_block: u64,
    chunk_size: u64,
    provider: Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>,
) -> PoolSyncSpec {
    PoolSyncSpec {
        chain_id: CHAIN,
        stopping: StoppingPolicy::update_at(to_block),
        chunk_size,
        max_block_range: 10_000,
        max_chunks: None,
        verify_all_interval: None,
        verify_all_at_completion: false,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(NoProgress) as Arc<dyn ProgressSink>,
        provider,
        now_ms: 1_000,
        poll_ms: 1,
        checkpoint_cadence: 0,
    }
}

/// ONE injected transport covers a genuine 5-chunk run (both gates borrow the
/// same injected handle); a run with no active exchanges completes a trivial
/// report over the same handle. One test fn: both scenarios share the one stub +
/// one built provider.
#[test]
fn injected_provider_serves_a_multi_chunk_run_and_a_no_work_run() {
    let stub = StubNode::spawn(CHAIN as u64);
    let provider = get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 5))
        .unwrap()
        .provider_arc();

    let dir = TempDir::new().unwrap();
    let path = seeded_db(dir.path(), "multi_chunk.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
    let report = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&db),
        spec(50, 10, Arc::clone(&provider)),
    )
    .unwrap();

    assert_eq!(
        report.chunks_committed, 5,
        "the run must genuinely span multiple chunks"
    );
    assert_eq!(report.from_block, 1, "a cold-boot scope begins at block 1");
    assert_eq!(report.to_block, 50, "the run reaches its exact target");
    assert_eq!(report.committed_through, Some(50));
    assert_eq!(
        report.outcome,
        degenbot_db::sync::StopReason::TargetComplete
    );
    drop(db);

    let empty = TempDir::new().unwrap();
    let empty_path = empty.path().join("empty.db");
    let (empty_db, _state) = FixtureDb::open_for_writes(&empty_path).unwrap();
    let report = run_pool_sync(
        &PoolUpdaterDb::borrow_fixture(&empty_db),
        spec(50, 10, provider),
    )
    .unwrap();
    assert_eq!(report.chunks_committed, 0);
    assert_eq!(
        report.outcome,
        degenbot_db::sync::StopReason::AlreadyAdvanced,
        "no active exchange leaves nothing to advance"
    );
}

/// The provider-injected entry point states one forward run's report over the
/// run's own write handle: a completed run maps onto `RunTerminal::Completed`
/// with the run's durable progress, and a cancel maps onto
/// `RunTerminal::Cancelled` with the chunks that committed.
#[test]
fn the_legacy_entry_point_maps_a_forward_run_onto_its_report() {
    let stub = StubNode::spawn(CHAIN as u64);
    let provider = get_runtime()
        .block_on(AlloyProvider::new(&stub.url, 5))
        .unwrap();

    let dir = TempDir::new().unwrap();
    let path = seeded_db(dir.path(), "legacy.db");
    let (handle, _state) = PoolUpdaterDb::open(&path).unwrap();
    let report = degenbot_pool_updater::run_pool_update(
        &handle,
        CHAIN,
        Some(50),
        10,
        10_000,
        provider.clone(),
        Arc::new(AtomicBool::new(false)),
        Arc::new(NoProgress),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        report.terminal,
        degenbot_pool_updater::RunTerminal::Completed
    );
    assert_eq!(report.chunks_committed, 5);
    assert_eq!(report.committed_through, 50);
    assert_eq!(report.from_block, 1);
    assert_eq!(report.to_block, 50);

    let cancelled_dir = TempDir::new().unwrap();
    let cancelled_path = seeded_db(cancelled_dir.path(), "legacy_cancel.db");
    let (cancelled_handle, _state) = PoolUpdaterDb::open(&cancelled_path).unwrap();
    let cancel = Arc::new(AtomicBool::new(true));
    let report = degenbot_pool_updater::run_pool_update(
        &cancelled_handle,
        CHAIN,
        Some(50),
        10,
        10_000,
        provider,
        cancel,
        Arc::new(NoProgress),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        report.terminal,
        degenbot_pool_updater::RunTerminal::Cancelled,
        "an operator cancel is a terminal outcome, never a failure"
    );
    assert_eq!(report.chunks_committed, 0);
    assert_eq!(report.committed_through, 0, "nothing committed");
    assert_eq!(
        report.to_block, 1,
        "a run cancelled before it resolves its stop states the one position it read: the \
         journal-free advance is resolved after acquisition, so no target was ever judged"
    );
}
