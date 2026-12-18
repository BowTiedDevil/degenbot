//! CLI integration coverage for `pool adopt-legacy` and the
//! `database migrate-pool-sync` legacy-adoption refusal gate (ADR-119 W1-W10).
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use alloy::primitives::{Address, B256};
use degenbot_cli_core::report::PoolAdoptLegacyReport;
use degenbot_cli_core::{
    run, CliContext, CliError, Command, CommandOutcome, CommandReport, DatabaseCommand, ExitCode,
    PoolCommand, PoolReport, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::discovery_coverage::{
    legacy_adoption_state_on_conn, mark_legacy_baseline_invalidated_on_conn,
    record_adopted_baseline_on_conn, record_legacy_baseline_subjects_on_conn,
    CanonicalVerification, LegacyBaselineSource, LegacySubjectKind,
};
use degenbot_db::ops;
use degenbot_db::schema::RUST_SCHEMA_VERSION;
use rusqlite::{params, Connection};
use serde_json::Value;
use tempfile::TempDir;

const CHAIN: i64 = 1;
const MARKER_BLOCK: u64 = 26_575_116;
const MARKER_HASH: &str = "0xcf0db8f1b2c7a8825007f16b39ba001040268d2c941ed8d5f39e2c6c281b1dcb";

struct RecordingPrompter {
    answer: bool,
    calls: RefCell<Vec<(String, bool)>>,
}

impl RecordingPrompter {
    fn new(answer: bool) -> Self {
        Self {
            answer,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, bool)> {
        self.calls.borrow().clone()
    }
}

impl Prompter for RecordingPrompter {
    fn confirm(&self, message: &str, default: bool) -> bool {
        self.calls.borrow_mut().push((message.to_string(), default));
        self.answer
    }
}

fn empty_env() -> MapEnv {
    MapEnv::new(BTreeMap::new())
}

fn hash_of(block: u64) -> String {
    format!("0x{block:064x}")
}

#[derive(Debug, Clone, Copy)]
enum BlockAnswer {
    Hash(B256),
    Null,
}

struct StubNode {
    url: String,
    requests: Arc<AtomicUsize>,
    chain_reads: Arc<AtomicUsize>,
    block_reads: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
}

impl StubNode {
    fn spawn(chain_id: u64, answer: BlockAnswer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let chain_reads = Arc::new(AtomicUsize::new(0));
        let block_reads = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let req = Arc::clone(&requests);
        let chain = Arc::clone(&chain_reads);
        let block = Arc::clone(&block_reads);
        let stop = Arc::clone(&shutdown);
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer_request(&mut stream, chain_id, answer, &req, &chain, &block);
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
            requests,
            chain_reads,
            block_reads,
            shutdown,
        }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }

    fn chain_reads(&self) -> usize {
        self.chain_reads.load(Ordering::Acquire)
    }

    fn block_reads(&self) -> usize {
        self.block_reads.load(Ordering::Acquire)
    }
}

impl Drop for StubNode {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

fn answer_request(
    stream: &mut TcpStream,
    chain_id: u64,
    block_answer: BlockAnswer,
    requests: &AtomicUsize,
    chain_reads: &AtomicUsize,
    block_reads: &AtomicUsize,
) -> std::io::Result<()> {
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
    let request: Value = serde_json::from_str(body.trim()).unwrap_or(Value::Null);
    let id = request["id"].clone();
    let method = request["method"].as_str().unwrap_or("");
    requests.fetch_add(1, Ordering::AcqRel);
    let response = match method {
        "eth_chainId" => {
            chain_reads.fetch_add(1, Ordering::AcqRel);
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": format!("0x{chain_id:x}"),
            })
        }
        "eth_getBlockByNumber" => {
            block_reads.fetch_add(1, Ordering::AcqRel);
            match block_answer {
                BlockAnswer::Hash(hash) => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"hash": hash.to_string()},
                }),
                BlockAnswer::Null => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": null,
                }),
            }
        }
        _ => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "method not found"},
        }),
    };
    let body = response.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len(),
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn create_db(dir: &Path) -> PathBuf {
    let path = dir.join("degenbot.db");
    ops::create_new_database(&path).unwrap();
    path
}

fn open(path: &Path) -> Connection {
    Connection::open(path).unwrap()
}

fn seed_tokens(conn: &Connection) {
    let t0 = Address::repeat_byte(0x01).to_checksum(None);
    let t1 = Address::repeat_byte(0x02).to_checksum(None);
    conn.execute(
        "INSERT OR IGNORE INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (1, ?1, ?2, 'T0', 'T0', 18), (2, ?1, ?3, 'T1', 'T1', 18)",
        params![CHAIN, t0, t1],
    )
    .unwrap();
}

fn seed_v4_exchange(path: &Path, exchange_id: i64, manager_id: i64, name: &str, active: bool) {
    let conn = open(path);
    seed_tokens(&conn);
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, factory, deployer) \
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
        params![
            exchange_id,
            CHAIN,
            name,
            i64::from(active),
            Address::repeat_byte(0xf1).to_checksum(None)
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) \
         VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
        params![
            manager_id,
            Address::repeat_byte(0xf2).to_checksum(None),
            CHAIN,
            name,
            exchange_id
        ],
    )
    .unwrap();
}

fn add_v4_pool(
    conn: &Connection,
    manager_id: i64,
    id: i64,
    stamp: Option<(i64, i64)>,
    map_rows: usize,
) {
    conn.execute(
        "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?1, 'uniswap_v4', ?2)",
        params![id, manager_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
         currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing, \
         liquidity_update_block, liquidity_update_log_index) \
         VALUES (?1, ?2, ?3, 1, 2, 500, 500, 1000000, 60, ?4, ?5)",
        params![
            id,
            format!("0x{id:064x}"),
            Address::repeat_byte(0x04).to_checksum(None),
            stamp.map(|s| s.0),
            stamp.map(|s| s.1)
        ],
    )
    .unwrap();
    for row in 0..map_rows {
        let tick = i64::try_from(row).unwrap();
        conn.execute(
            "INSERT INTO managed_pool_liquidity_positions \
             (id, managed_pool_id, tick, liquidity_net, liquidity_gross) \
             VALUES (?1, ?2, ?3, '1', '1')",
            params![id * 100 + tick + 1, id, tick],
        )
        .unwrap();
    }
}

fn add_v3_pool(
    conn: &Connection,
    exchange_id: i64,
    id: i64,
    stamp: Option<(i64, i64)>,
    map_rows: usize,
) {
    let address = format!("0x{:040x}", id + 1000);
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (?1, ?2, ?3, 'uniswap_v3', 1, 2, ?4)",
        params![id, address, CHAIN, exchange_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, liquidity_update_block, \
         liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) \
         VALUES (?1, 60, ?2, ?3, 500, 500, 1000000)",
        params![id, stamp.map(|s| s.0), stamp.map(|s| s.1)],
    )
    .unwrap();
    for row in 0..map_rows {
        let tick = i64::try_from(row).unwrap();
        conn.execute(
            "INSERT INTO liquidity_positions (id, pool_id, tick, liquidity_net, liquidity_gross) \
             VALUES (?1, ?2, ?3, '1', '1')",
            params![id * 100 + tick + 1, id, tick],
        )
        .unwrap();
    }
}

fn add_v2_pool(conn: &Connection, exchange_id: i64, id: i64) {
    let address = format!("0x{:040x}", id + 1000);
    conn.execute(
        "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
         VALUES (?1, ?2, ?3, 'uniswap_v2', 1, 2, ?4)",
        params![id, address, CHAIN, exchange_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) \
         VALUES (?1, 3, 3, 1000)",
        params![id],
    )
    .unwrap();
}

fn add_cursor(
    conn: &Connection,
    kind: &str,
    id: i64,
    exchange_id: i64,
    state: &str,
    snapshot: Option<(i64, &str)>,
    synced: Option<(i64, &str)>,
) {
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state, \
         snapshot_block, snapshot_hash, synced_through_block, synced_through_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            kind,
            id,
            exchange_id,
            state,
            snapshot.map(|s| s.0),
            snapshot.map(|s| s.1),
            synced.map(|s| s.0),
            synced.map(|s| s.1)
        ],
    )
    .unwrap();
}

fn add_staging(
    conn: &Connection,
    exchange_id: i64,
    marker_block: Option<i64>,
    marker_hash: Option<&str>,
    source: &str,
    resolution_state: &str,
) {
    conn.execute(
        "INSERT INTO legacy_exchange_sync_evidence \
         (exchange_id, marker_block, marker_hash, captured_at_ms, source, resolution_state) \
         VALUES (?1, ?2, ?3, 1, ?4, ?5)",
        params![
            exchange_id,
            marker_block,
            marker_hash,
            source,
            resolution_state
        ],
    )
    .unwrap();
}

fn query_rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut statement = conn.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            let mut parts = Vec::with_capacity(columns);
            for index in 0..columns {
                let value: rusqlite::types::Value = row.get(index)?;
                parts.push(format!("{value:?}"));
            }
            Ok(parts.join("|"))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn logical_footprint(path: &Path) -> String {
    let conn = open(path);
    let mut out = Vec::new();
    for sql in [
        "SELECT subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash FROM pool_sync_cursors ORDER BY subject_kind, subject_id",
        "SELECT exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin, legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, legacy_baseline_verification, legacy_baseline_invalidated, resolved_by_resnapshot FROM exchange_discovery_state ORDER BY exchange_id",
        "SELECT subject_kind, subject_id, exchange_id, adopted_block, adopted_hash FROM legacy_baseline_subjects ORDER BY subject_kind, subject_id",
        "SELECT exchange_id, marker_block, marker_hash, cursor_origin, scanned_block, scanned_hash, scanned_origin, cursor_provenance, source, resolution_state, adopted_block, adopted_hash FROM legacy_exchange_sync_evidence ORDER BY exchange_id",
        "SELECT exchange_id, subject_kind, subject_id, block_number, log_index FROM pool_sync_event_receipts ORDER BY exchange_id, subject_kind, subject_id, block_number, log_index",
        "SELECT exchange_id, completed, target, updated_at_ms FROM pool_sync_migration_checkpoints ORDER BY exchange_id",
    ] {
        out.extend(query_rows(&conn, sql));
    }
    out.join("\n")
}

fn add_receipt(conn: &Connection, exchange_id: i64, kind: &str, id: i64, block: i64, log: i64) {
    conn.execute(
        "INSERT INTO pool_sync_event_receipts \
         (exchange_id, subject_kind, subject_id, block_number, log_index) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![exchange_id, kind, id, block, log],
    )
    .unwrap();
}

fn write_schema21_backup(
    path: &Path,
    exchange_id: i64,
    chain_id: i64,
    name: &str,
    marker_block: Option<i64>,
    marker_hash: Option<&str>,
) -> Vec<u8> {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE exchanges (id INTEGER PRIMARY KEY, chain_id INTEGER, name TEXT, \
         active BOOLEAN, factory VARCHAR(42), deployer VARCHAR(42), last_update_block INTEGER, \
         last_update_block_hash VARCHAR(66), cursor_origin TEXT, discovered_from_genesis INTEGER); \
         CREATE TABLE pool_sync_cursors (subject_kind TEXT, subject_id INTEGER, exchange_id INTEGER, state TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO exchanges (id, chain_id, name, active, factory, last_update_block, \
         last_update_block_hash, cursor_origin, discovered_from_genesis) \
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, 'windowed', 0)",
        params![
            exchange_id,
            chain_id,
            name,
            Address::repeat_byte(0xf1).to_checksum(None),
            marker_block,
            marker_hash
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
         VALUES ('pool', 1, ?1, 'pending')",
        params![exchange_id],
    )
    .unwrap();
    drop(conn);
    std::fs::read(path).unwrap()
}

fn big_chain1_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let path = create_db(dir);
    let backup_path = dir.join("degenbot.db.pre-b14-live-backup");
    let conn = open(&path);
    seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
    let hooks = Address::repeat_byte(0x04).to_checksum(None);
    let sql = format!(
        "BEGIN; \
         WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 221352) \
         INSERT INTO managed_pools (id, kind, manager_id) \
         SELECT n, 'uniswap_v4', 1 FROM seq; \
         WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 221352) \
         INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
           currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing, \
           liquidity_update_block, liquidity_update_log_index) \
         SELECT n, printf('0x%064x', n), '{hooks}', 1, 2, 500, 500, 1000000, 60, \
           CASE WHEN n <= 208902 THEN 26500000 + (n % 75000) ELSE NULL END, \
           CASE WHEN n <= 208902 THEN 0 ELSE NULL END FROM seq; \
         INSERT INTO managed_pool_liquidity_positions \
           (id, managed_pool_id, tick, liquidity_net, liquidity_gross) VALUES \
           (900001, 210000, 0, '1', '1'), \
           (900002, 210001, 0, '1', '1'), \
           (900003, 1, 0, '1', '1'); \
         COMMIT;"
    );
    conn.execute_batch(&sql).unwrap();
    add_staging(
        &conn,
        7,
        Some(i64::try_from(MARKER_BLOCK).unwrap()),
        Some(MARKER_HASH),
        "v25_staging",
        "unresolved",
    );
    drop(conn);
    let _backup = write_schema21_backup(
        &backup_path,
        7,
        CHAIN,
        "uniswap_v4",
        Some(i64::try_from(MARKER_BLOCK).unwrap()),
        Some(MARKER_HASH),
    );
    (path, backup_path)
}

#[expect(clippy::ignored_unit_patterns, clippy::let_unit_value)]
fn mixed_v4_fixture(dir: &Path) -> PathBuf {
    let path = create_db(dir);
    let conn_holder = ();
    let _ = conn_holder;
    let conn = {
        seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
        open(&path)
    };
    add_v4_pool(&conn, 1, 1, Some((9000, 0)), 0);
    add_v4_pool(&conn, 1, 2, Some((10_000, 0)), 0);
    add_v4_pool(&conn, 1, 3, Some((8000, 0)), 0);
    add_v4_pool(&conn, 1, 4, Some((8000, 0)), 0);
    add_v4_pool(&conn, 1, 5, Some((12_000, 0)), 0);
    add_v4_pool(&conn, 1, 6, None, 0);
    add_v4_pool(&conn, 1, 7, None, 1);
    add_v4_pool(&conn, 1, 8, None, 0);
    add_v4_pool(&conn, 1, 9, Some((7000, 0)), 0);
    let marker = MARKER_HASH;
    add_cursor(
        &conn,
        "managed_pool",
        2,
        7,
        "ready",
        Some((10_000, marker)),
        Some((10_000, marker)),
    );
    add_cursor(
        &conn,
        "managed_pool",
        3,
        7,
        "catching_up",
        Some((4000, marker)),
        Some((4000, marker)),
    );
    add_cursor(
        &conn,
        "managed_pool",
        4,
        7,
        "pending",
        Some((3000, marker)),
        Some((3000, marker)),
    );
    let ahead = hash_of(12_000);
    add_cursor(
        &conn,
        "managed_pool",
        8,
        7,
        "ready",
        Some((12_000, ahead.as_str())),
        Some((12_000, ahead.as_str())),
    );
    add_cursor(
        &conn,
        "managed_pool",
        9,
        7,
        "ready",
        Some((4000, marker)),
        Some((4000, marker)),
    );
    add_receipt(&conn, 7, "managed_pool", 2, 9000, 0);
    add_receipt(&conn, 7, "managed_pool", 3, 3200, 0);
    add_receipt(&conn, 7, "managed_pool", 9, 3500, 0);
    add_staging(
        &conn,
        7,
        Some(10_000),
        Some(MARKER_HASH),
        "v25_staging",
        "unresolved",
    );
    path
}

fn one_v4_pool_fixture(dir: &Path, with_staging: bool) -> PathBuf {
    let path = create_db(dir);
    seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
    let conn = open(&path);
    add_v4_pool(&conn, 1, 1, Some((9000, 0)), 0);
    if with_staging {
        add_staging(
            &conn,
            7,
            Some(10_000),
            Some(MARKER_HASH),
            "v25_staging",
            "unresolved",
        );
    }
    path
}

fn run_pool(command: PoolCommand, path: &Path, prompter: &RecordingPrompter) -> CommandOutcome {
    let env = empty_env();
    let ctx = CliContext::new(&env).with_database(path.display().to_string());
    run(&Command::Pool(command), &ctx, prompter)
}

#[expect(
    clippy::too_many_arguments,
    reason = "test helper names one flag per CLI input"
)]
fn adopt(
    path: &Path,
    chain: &str,
    name: &str,
    legacy_db: Option<&Path>,
    anchor: Option<(u64, &str)>,
    rpc_url: Option<&str>,
    resnapshot_unresolved: bool,
    dry_run: bool,
    force: bool,
    prompter: &RecordingPrompter,
) -> CommandOutcome {
    run_pool(
        PoolCommand::AdoptLegacy {
            chain: chain.to_string(),
            name: name.to_string(),
            legacy_db: legacy_db.map(Path::to_path_buf),
            anchor_block: anchor.map(|a| a.0),
            anchor_hash: anchor.map(|a| a.1.to_string()),
            rpc_url: rpc_url.map(str::to_string),
            resnapshot_unresolved,
            dry_run,
            force,
        },
        path,
        prompter,
    )
}

fn adopt_report(outcome: &CommandOutcome) -> &PoolAdoptLegacyReport {
    match outcome.report().expect("adopt-legacy must return a report") {
        CommandReport::Pool(PoolReport::AdoptLegacy(report)) => report,
        other => panic!("expected an adopt-legacy report, got {other:?}"),
    }
}

fn whole_class(report: &PoolAdoptLegacyReport) -> Option<&str> {
    report
        .refusals
        .iter()
        .find(|refusal| refusal.scope == "whole_run")
        .map(|refusal| refusal.class)
}

fn refusal_classes(report: &PoolAdoptLegacyReport) -> Vec<&str> {
    report
        .refusals
        .iter()
        .filter(|refusal| refusal.scope == "subject")
        .map(|refusal| refusal.class)
        .collect()
}

#[test]
#[expect(clippy::assert_is_empty)]
fn dry_run_chain1_fixture_reports_208902_and_12450_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let (path, backup_path) = big_chain1_fixture(dir.path());
    let backup_before = std::fs::read(&backup_path).unwrap();
    let marker_hash: B256 = MARKER_HASH.parse().unwrap();
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(marker_hash),
    );
    let before = logical_footprint(&path);
    let prompter = RecordingPrompter::new(false);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        Some(&backup_path),
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &prompter,
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    assert!(outcome.error().is_none());
    let report = adopt_report(&outcome);
    assert_eq!(report.mode, "adopt");
    assert!(report.dry_run);
    assert_eq!(report.evidence_source, Some("legacy_backup"));
    assert_eq!(report.marker_block, Some(MARKER_BLOCK));
    assert_eq!(report.marker_hash.as_deref(), Some(MARKER_HASH));
    assert_eq!(report.canonical_verification, Some("verified"));
    assert_eq!(report.adoptable_count, 208_902);
    assert_eq!(report.pending_count, 12_450);
    assert_eq!(report.resnapshot_required_count, 0);
    let baseline = report.baseline.as_ref().expect("baseline outcome");
    assert_eq!(baseline.block, MARKER_BLOCK);
    assert_eq!(baseline.hash, MARKER_HASH);
    assert_eq!(baseline.source, "legacy_backup");
    assert!(!baseline.already_present);
    assert!(report.resolution.is_none());
    assert!(whole_class(report).is_none());
    assert_eq!(report.refusals.len(), 12_450);
    let classes = refusal_classes(report);
    assert_eq!(
        classes
            .iter()
            .filter(|class| **class == "ambiguous_family_state")
            .count(),
        2
    );
    assert_eq!(
        classes
            .iter()
            .filter(|class| **class == "null_stamp")
            .count(),
        12_448
    );
    let subjects: Vec<&str> = report
        .refusals
        .iter()
        .filter_map(|refusal| refusal.subject.as_deref())
        .collect();
    let mut sorted = subjects.clone();
    sorted.sort_unstable();
    assert_eq!(subjects, sorted, "subject refusals are sorted ascending");
    assert_eq!(std::fs::read(&backup_path).unwrap(), backup_before);
    assert_eq!(logical_footprint(&path), before);
    assert_eq!(stub.chain_reads(), 1);
    assert_eq!(stub.block_reads(), 1);
    assert!(prompter.calls().is_empty());
}

#[test]
#[expect(clippy::too_many_lines)]
fn apply_admits_subjects_atomically_and_is_idempotent_after_catch_up_progress() {
    let dir = TempDir::new().unwrap();
    let path = mixed_v4_fixture(dir.path());
    let marker_hash: B256 = MARKER_HASH.parse().unwrap();
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(marker_hash),
    );
    let prompter = RecordingPrompter::new(true);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        false,
        false,
        &prompter,
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    assert_eq!(prompter.calls().len(), 1);
    let report = adopt_report(&outcome);
    assert_eq!(report.adoptable_count, 2);
    assert_eq!(report.pending_count, 4);
    assert_eq!(report.resnapshot_required_count, 2);
    assert!(whole_class(report).is_none());
    assert_eq!(
        refusal_classes(report),
        vec![
            "evidence_behind",
            "evidence_behind",
            "stamp_after_anchor",
            "null_stamp",
            "ambiguous_family_state",
            "evidence_ahead",
            "evidence_behind",
        ]
    );
    assert_eq!(report.evidence_source, Some("operator_attestation"));
    let baseline = report.baseline.as_ref().expect("baseline");
    assert_eq!(baseline.source, "operator_attestation");
    assert!(!baseline.already_present);
    let conn = open(&path);
    let baseline_row: (Option<i64>, Option<String>, Option<String>, Option<String>, i64, i64) =
        conn.query_row(
            "SELECT legacy_adopted_block, legacy_adopted_hash, legacy_adopted_source, \
                    legacy_baseline_verification, legacy_baseline_invalidated, resolved_by_resnapshot \
             FROM exchange_discovery_state WHERE exchange_id = 7",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        baseline_row,
        (
            Some(10_000),
            Some(MARKER_HASH.to_string()),
            Some("operator_attestation".to_string()),
            Some("verified".to_string()),
            0,
            0
        )
    );
    let members: Vec<i64> = conn
        .prepare("SELECT subject_id FROM legacy_baseline_subjects WHERE exchange_id = 7 ORDER BY subject_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(members, vec![1, 2]);
    let cursor_state = |id: i64| -> (
        String,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<String>,
    ) {
        conn.query_row(
            "SELECT state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash \
             FROM pool_sync_cursors WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .unwrap()
    };
    let marker_hash_text = MARKER_HASH.to_string();
    assert_eq!(
        cursor_state(1),
        (
            "catching_up".to_string(),
            Some(10_000),
            Some(marker_hash_text.clone()),
            Some(10_000),
            Some(marker_hash_text.clone())
        )
    );
    assert_eq!(
        cursor_state(2),
        (
            "catching_up".to_string(),
            Some(10_000),
            Some(marker_hash_text.clone()),
            Some(10_000),
            Some(marker_hash_text.clone())
        )
    );
    assert_eq!(cursor_state(3).0, "resnapshot_required");
    assert_eq!(cursor_state(3).1, Some(4000));
    assert_eq!(cursor_state(4).0, "pending");
    assert_eq!(cursor_state(8).0, "ready");
    assert_eq!(cursor_state(9).0, "resnapshot_required");
    let receipt_count = |id: i64| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        receipt_count(3),
        0,
        "evidence_behind live row invalidates receipts"
    );
    assert_eq!(
        receipt_count(9),
        0,
        "evidence_behind live row invalidates receipts"
    );
    assert_eq!(
        receipt_count(2),
        1,
        "preserved ready row keeps its receipts"
    );
    let staging: (String, Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT resolution_state, adopted_block, adopted_hash FROM legacy_exchange_sync_evidence WHERE exchange_id = 7",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        staging,
        (
            "adopted".to_string(),
            Some(10_000),
            Some(MARKER_HASH.to_string())
        )
    );

    // Catch-up progress past the marker on an adopted member must not be
    // reported as evidence_ahead/evidence_behind on an idempotent rerun.
    let advanced_hash = hash_of(11_000);
    conn.execute(
        "UPDATE pool_sync_cursors SET state = 'ready', synced_through_block = 11_000, synced_through_hash = ?1 \
         WHERE subject_kind = 'managed_pool' AND subject_id = 1",
        params![advanced_hash],
    )
    .unwrap();
    let member_one_before = cursor_state(1);
    let stub2 = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(marker_hash),
    );
    let outcome2 = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub2.url),
        false,
        false,
        true,
        &RecordingPrompter::new(true),
    );
    assert_eq!(
        outcome2.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome2.error()
    );
    let report2 = adopt_report(&outcome2);
    assert!(whole_class(report2).is_none());
    assert_eq!(report2.adoptable_count, 2);
    assert_eq!(report2.pending_count, 4);
    assert_eq!(report2.resnapshot_required_count, 2);
    let baseline2 = report2.baseline.as_ref().expect("baseline");
    assert!(baseline2.already_present);
    assert_eq!(baseline2.source, "operator_attestation");
    assert_eq!(
        refusal_classes(report2),
        vec![
            "evidence_behind",
            "evidence_behind",
            "stamp_after_anchor",
            "null_stamp",
            "ambiguous_family_state",
            "evidence_ahead",
            "evidence_behind",
        ]
    );
    assert_eq!(cursor_state(1), member_one_before);
    let baseline_after: (Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT legacy_adopted_block, legacy_adopted_hash FROM exchange_discovery_state WHERE exchange_id = 7",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        baseline_after,
        (Some(10_000), Some(MARKER_HASH.to_string()))
    );
}

#[test]
fn injected_cursor_or_baseline_write_fault_rolls_back_every_cursor() {
    for fault in ["cursor", "baseline"] {
        let dir = TempDir::new().unwrap();
        let path = mixed_v4_fixture(dir.path());
        let marker_hash: B256 = MARKER_HASH.parse().unwrap();
        let stub = StubNode::spawn(
            u64::try_from(CHAIN).unwrap(),
            BlockAnswer::Hash(marker_hash),
        );
        let before = logical_footprint(&path);
        {
            let conn = open(&path);
            match fault {
                "cursor" => conn
                    .execute_batch(
                        "CREATE TRIGGER fail_adoption_cursor BEFORE INSERT ON pool_sync_cursors \
                         BEGIN SELECT RAISE(ABORT, 'injected cursor failure'); END;",
                    )
                    .unwrap(),
                _ => conn
                    .execute_batch(
                        "CREATE TRIGGER fail_adoption_baseline BEFORE INSERT ON exchange_discovery_state \
                         BEGIN SELECT RAISE(ABORT, 'injected baseline failure'); END;",
                    )
                    .unwrap(),
            }
        }
        let outcome = adopt(
            &path,
            "1",
            "uniswap_v4",
            None,
            Some((10_000, MARKER_HASH)),
            Some(&stub.url),
            false,
            false,
            true,
            &RecordingPrompter::new(true),
        );
        assert_ne!(outcome.exit_code, ExitCode::Success, "fault {fault}");
        assert!(outcome.error().is_some(), "fault {fault}");
        assert_eq!(
            logical_footprint(&path),
            before,
            "fault at {fault} write leaves every cursor/baseline row unchanged"
        );
    }
}

#[test]
fn hashless_malformed_and_missing_marker_evidence_refuses_before_rpc() {
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let before = logical_footprint(&path);
    {
        let conn = open(&path);
        conn.execute(
            "UPDATE legacy_exchange_sync_evidence SET marker_hash = NULL WHERE exchange_id = 7",
            [],
        )
        .unwrap();
    }
    let before_hashless = logical_footprint(&path);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("missing_marker_hash"));
    assert_eq!(report.canonical_verification, Some("missing_hash"));
    assert_eq!(report.marker_block, Some(10_000));
    assert_eq!(report.marker_hash, None);
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(report.pending_count, 1);
    assert!(report.baseline.is_none());
    assert_eq!(report.refusals.len(), 1);
    assert_eq!(stub.requests(), 0, "hashless marker must refuse before RPC");
    assert_eq!(logical_footprint(&path), before_hashless);

    {
        let conn = open(&path);
        conn.execute(
            "UPDATE legacy_exchange_sync_evidence SET marker_hash = '0x1234' WHERE exchange_id = 7",
            [],
        )
        .unwrap();
    }
    let before_malformed = logical_footprint(&path);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("malformed_marker_hash"));
    assert_eq!(report.canonical_verification, Some("malformed_hash"));
    assert_eq!(report.marker_hash.as_deref(), Some("0x1234"));
    assert_eq!(
        stub.requests(),
        0,
        "malformed marker must refuse before RPC"
    );
    assert_eq!(logical_footprint(&path), before_malformed);

    // No source and no staged evidence at all.
    let dir2 = TempDir::new().unwrap();
    let path2 = one_v4_pool_fixture(dir2.path(), false);
    let before_missing = logical_footprint(&path2);
    let outcome = adopt(
        &path2,
        "1",
        "uniswap_v4",
        None,
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("no_legacy_evidence"));
    assert_eq!(report.canonical_verification, None);
    assert_eq!(report.marker_block, None);
    assert_eq!(report.marker_hash, None);
    assert_eq!(stub.requests(), 0);
    assert_eq!(logical_footprint(&path2), before_missing);
    let _ = before;
}

#[test]
#[expect(clippy::too_many_lines)]
fn backup_exchange_and_chain_conflicts_refuse_before_rpc() {
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), false);
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let before = logical_footprint(&path);
    let wrong_chain_backup = dir.path().join("wrong-chain.db");
    let _ = write_schema21_backup(
        &wrong_chain_backup,
        7,
        2,
        "uniswap_v4",
        Some(10_000),
        Some(MARKER_HASH),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        Some(&wrong_chain_backup),
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("exchange_evidence_conflict"));
    assert_eq!(report.canonical_verification, None);
    assert_eq!(stub.requests(), 0);
    assert_eq!(logical_footprint(&path), before);

    let wrong_id_backup = dir.path().join("wrong-id.db");
    let _ = write_schema21_backup(
        &wrong_id_backup,
        8,
        1,
        "uniswap_v4",
        Some(10_000),
        Some(MARKER_HASH),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        Some(&wrong_id_backup),
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("exchange_evidence_conflict"));
    assert_eq!(report.canonical_verification, None);
    assert_eq!(stub.requests(), 0);
    assert_eq!(logical_footprint(&path), before);

    let missing_backup = dir.path().join("missing-exchange.db");
    let _ = write_schema21_backup(
        &missing_backup,
        7,
        1,
        "other_dex",
        Some(10_000),
        Some(MARKER_HASH),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        Some(&missing_backup),
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("no_legacy_evidence"));
    assert_eq!(report.canonical_verification, None);
    assert_eq!(stub.requests(), 0);
    assert_eq!(logical_footprint(&path), before);

    let outcome = adopt(
        &path,
        "1",
        "not_a_dex",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("exchange_evidence_conflict"));
    assert_eq!(report.exchange_id, None);
    assert_eq!(report.canonical_verification, None);
    assert_eq!(stub.requests(), 0);
}

#[test]
fn rpc_verification_refusals_preserve_cv_and_zero_writes() {
    let marker_hash: B256 = MARKER_HASH.parse().unwrap();
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    let before = logical_footprint(&path);

    let wrong_chain = StubNode::spawn(2, BlockAnswer::Hash(marker_hash));
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&wrong_chain.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("wrong_chain_rpc"));
    assert_eq!(report.canonical_verification, Some("wrong_chain"));
    assert_eq!(report.marker_block, Some(10_000));
    assert_eq!(report.marker_hash.as_deref(), Some(MARKER_HASH));
    assert!(report.baseline.is_none());
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(wrong_chain.chain_reads(), 1);
    assert_eq!(wrong_chain.block_reads(), 0);
    assert_eq!(logical_footprint(&path), before);

    let other_hash: B256 = hash_of(9999).parse().unwrap();
    let mismatch = StubNode::spawn(1, BlockAnswer::Hash(other_hash));
    let prompter = RecordingPrompter::new(true);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&mismatch.url),
        false,
        false,
        true,
        &prompter,
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("canonical_mismatch"));
    assert_eq!(report.canonical_verification, Some("mismatch"));
    assert_eq!(report.marker_hash.as_deref(), Some(MARKER_HASH));
    assert!(report.baseline.is_none());
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(mismatch.block_reads(), 1);
    assert!(
        prompter.calls().is_empty(),
        "--force never overrides a mismatch refusal"
    );
    assert_eq!(logical_footprint(&path), before);

    let unavailable = StubNode::spawn(1, BlockAnswer::Null);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&unavailable.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::TempFail);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("canonical_unavailable"));
    assert_eq!(report.canonical_verification, Some("unavailable"));
    assert_eq!(report.marker_block, Some(10_000));
    assert!(report.baseline.is_none());
    assert_eq!(logical_footprint(&path), before);
}

#[test]
#[expect(clippy::assert_is_empty, clippy::too_many_lines)]
fn lookback_and_v2_zero_adoptable_refuse_then_resolution_preserves_independent_cursor() {
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    let marker_hash: B256 = MARKER_HASH.parse().unwrap();
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(marker_hash),
    );
    let before = logical_footprint(&path);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((5000, MARKER_HASH)),
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("anchor_within_lookback"));
    assert_eq!(report.canonical_verification, Some("verified"));
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(report.pending_count, 1);
    assert!(report.baseline.is_none());
    assert_eq!(logical_footprint(&path), before);

    let dir = TempDir::new().unwrap();
    let path = create_db(dir.path());
    {
        let conn = {
            seed_tokens(&open(&path));
            open(&path)
        };
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory, deployer) \
             VALUES (8, ?1, 'uniswap_v2', 1, ?2, NULL)",
            params![CHAIN, Address::repeat_byte(0xf1).to_checksum(None)],
        )
        .unwrap();
        add_v2_pool(&conn, 8, 1);
        add_v2_pool(&conn, 8, 2);
        let h = hash_of(100);
        add_cursor(
            &conn,
            "pool",
            1,
            8,
            "ready",
            Some((100, h.as_str())),
            Some((100, h.as_str())),
        );
        add_staging(
            &conn,
            8,
            Some(100),
            Some(h.as_str()),
            "v25_staging",
            "unresolved",
        );
    }
    let h100 = hash_of(100);
    let v2_hash: B256 = h100.parse().unwrap();
    let stub = StubNode::spawn(u64::try_from(CHAIN).unwrap(), BlockAnswer::Hash(v2_hash));
    let before_v2 = logical_footprint(&path);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v2",
        None,
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("no_adoptable_subjects"));
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(report.pending_count, 1);
    assert!(report.baseline.is_none());
    assert_eq!(
        report
            .refusals
            .iter()
            .filter(|r| r.class == "family_no_per_subject_stamp")
            .count(),
        2
    );
    assert_eq!(report.refusals[0].scope, "whole_run");
    assert_eq!(report.refusals[0].class, "no_adoptable_subjects");
    assert_eq!(logical_footprint(&path), before_v2);

    let apply_refusal = adopt(
        &path,
        "1",
        "uniswap_v2",
        None,
        None,
        Some(&stub.url),
        false,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(apply_refusal.exit_code, ExitCode::Usage);
    let apply_report = adopt_report(&apply_refusal);
    assert_eq!(whole_class(apply_report), Some("no_adoptable_subjects"));
    assert_eq!(apply_report.adoptable_count, 0);
    assert!(apply_report.baseline.is_none());
    assert_eq!(
        logical_footprint(&path),
        before_v2,
        "non-dry V2 zero-adoptable refusal writes nothing"
    );

    let dry = adopt(
        &path,
        "1",
        "uniswap_v2",
        None,
        None,
        None,
        true,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(dry.exit_code, ExitCode::Success, "{:?}", dry.error());
    let dry_report = adopt_report(&dry);
    assert_eq!(dry_report.mode, "resnapshot_unresolved");
    assert!(dry_report.dry_run);
    assert_eq!(dry_report.evidence_source, None);
    assert_eq!(dry_report.marker_block, None);
    assert_eq!(dry_report.canonical_verification, None);
    assert_eq!(dry_report.adoptable_count, 0);
    assert_eq!(dry_report.pending_count, 1);
    assert_eq!(dry_report.resnapshot_required_count, 0);
    assert!(dry_report.baseline.is_none());
    assert!(dry_report.refusals.is_empty());
    let resolution = dry_report.resolution.as_ref().expect("resolution");
    assert_eq!(resolution.preserved_count, 2);
    assert_eq!(resolution.reset_count, 0);
    assert!(resolution.cleared_staged_evidence);
    assert!(!resolution.cleared_baseline);
    assert_eq!(logical_footprint(&path), before_v2);

    let applied = adopt(
        &path,
        "1",
        "uniswap_v2",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        applied.exit_code,
        ExitCode::Success,
        "{:?}",
        applied.error()
    );
    let applied_report = adopt_report(&applied);
    assert!(!applied_report.dry_run);
    assert_eq!(applied_report.mode, "resnapshot_unresolved");
    assert_eq!(applied_report.pending_count, 1);
    let conn = open(&path);
    let state = legacy_adoption_state_on_conn(&conn, CHAIN, 8).unwrap();
    assert!(state.baseline.is_none());
    assert!(!state.staged_evidence);
    assert!(state.resolved_by_resnapshot);
    assert!(!state.blocks_as_adoption_required());
    let cursor: (String, Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT state, snapshot_block, snapshot_hash FROM pool_sync_cursors \
             WHERE subject_kind = 'pool' AND subject_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(cursor, ("ready".to_string(), Some(100), Some(h100)));
    let pool2_cursors: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors WHERE subject_kind = 'pool' AND subject_id = 2",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        pool2_cursors, 0,
        "pending unresolved subject stays synthetic pending"
    );
    drop(conn);

    let resolved_footprint = logical_footprint(&path);
    let rerun = adopt(
        &path,
        "1",
        "uniswap_v2",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(rerun.exit_code, ExitCode::Success, "{:?}", rerun.error());
    let rerun_report = adopt_report(&rerun);
    assert!(!rerun_report.dry_run);
    let rerun_resolution = rerun_report.resolution.as_ref().expect("resolution");
    assert_eq!(rerun_resolution.preserved_count, 2);
    assert_eq!(rerun_resolution.reset_count, 0);
    assert!(!rerun_resolution.cleared_staged_evidence);
    assert!(!rerun_resolution.cleared_baseline);
    assert_eq!(rerun_report.pending_count, 1);
    assert_eq!(
        logical_footprint(&path),
        resolved_footprint,
        "already-resolved rerun is a zero-write idempotent success"
    );

    let status = run_pool(
        PoolCommand::Status {
            chain: "1".to_string(),
            name: Some("uniswap_v2".to_string()),
            json: true,
        },
        &path,
        &RecordingPrompter::new(false),
    );
    assert_eq!(status.exit_code, ExitCode::Success, "{:?}", status.error());
    let rendered = status.report().unwrap().render_lines().join("\n");
    let value: Value = serde_json::from_str(&rendered).unwrap();
    let entry = value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "uniswap_v2")
        .unwrap();
    assert_eq!(entry["discovery_state"], "resolved_by_resnapshot");
    assert_eq!(entry["resolved_by_resnapshot"], true);
    assert_eq!(entry["legacy_adoption_required"], false);
    assert_eq!(entry["legacy_baseline_invalidated"], false);
}

#[test]
fn all_null_v4_zero_adoptable_refuses_then_resolution_clears_staged_evidence() {
    let dir = TempDir::new().unwrap();
    let path = create_db(dir.path());
    {
        seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
        let conn = open(&path);
        add_v4_pool(&conn, 1, 1, None, 0);
        add_v4_pool(&conn, 1, 2, None, 0);
        add_staging(
            &conn,
            7,
            Some(10_000),
            Some(MARKER_HASH),
            "v25_staging",
            "unresolved",
        );
    }
    let marker_hash: B256 = MARKER_HASH.parse().unwrap();
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(marker_hash),
    );
    let before = logical_footprint(&path);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("no_adoptable_subjects"));
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(report.pending_count, 2);
    assert_eq!(
        report
            .refusals
            .iter()
            .filter(|r| r.class == "null_stamp" && r.scope == "subject")
            .count(),
        2
    );
    assert!(report.baseline.is_none());
    assert_eq!(logical_footprint(&path), before);

    let apply_refusal = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(apply_refusal.exit_code, ExitCode::Usage);
    let apply_report = adopt_report(&apply_refusal);
    assert_eq!(whole_class(apply_report), Some("no_adoptable_subjects"));
    assert_eq!(apply_report.adoptable_count, 0);
    assert!(apply_report.baseline.is_none());
    assert_eq!(
        logical_footprint(&path),
        before,
        "non-dry all-NULL V4 zero-adoptable refusal writes nothing"
    );

    let applied = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        applied.exit_code,
        ExitCode::Success,
        "{:?}",
        applied.error()
    );
    let report = adopt_report(&applied);
    let resolution = report.resolution.as_ref().expect("resolution");
    assert!(resolution.cleared_staged_evidence);
    assert!(!resolution.cleared_baseline);
    assert_eq!(report.pending_count, 2);
    assert_eq!(report.resnapshot_required_count, 0);
    let conn = open(&path);
    let state = legacy_adoption_state_on_conn(&conn, CHAIN, 7).unwrap();
    assert!(!state.staged_evidence);
    assert!(state.resolved_by_resnapshot);
    assert!(state.baseline.is_none());
}

#[test]
fn missing_staged_marker_recovers_offline_without_rpc() {
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    let conn = open(&path);
    add_v4_pool(&conn, 1, 2, Some((9000, 0)), 0);
    conn.execute(
        "UPDATE legacy_exchange_sync_evidence SET marker_block = NULL, marker_hash = NULL WHERE exchange_id = 7",
        [],
    )
    .unwrap();
    drop(conn);
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("missing_marker_hash"));
    assert_eq!(report.canonical_verification, Some("missing_hash"));
    assert_eq!(stub.requests(), 0);

    let dry = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        Some("http://127.0.0.1:1"),
        true,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(dry.exit_code, ExitCode::Success, "{:?}", dry.error());
    let report = adopt_report(&dry);
    assert_eq!(report.mode, "resnapshot_unresolved");
    let resolution = report.resolution.as_ref().expect("resolution");
    assert!(resolution.cleared_staged_evidence);
    assert!(!resolution.cleared_baseline);
    assert_eq!(report.pending_count, 2);
    let applied = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        applied.exit_code,
        ExitCode::Success,
        "{:?}",
        applied.error()
    );
    assert_eq!(report.resolution, adopt_report(&applied).resolution);
    assert_eq!(stub.requests(), 0, "recovery never issues RPC");
    let conn = open(&path);
    let state = legacy_adoption_state_on_conn(&conn, CHAIN, 7).unwrap();
    assert!(!state.staged_evidence);
    assert!(state.resolved_by_resnapshot);
}

#[test]
#[expect(clippy::too_many_lines, clippy::type_complexity)]
fn recovery_transition_table_preserves_independent_state_and_clears_invalidated_baseline() {
    let dir = TempDir::new().unwrap();
    let path = create_db(dir.path());
    seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
    let conn = open(&path);
    for id in 1..=8 {
        add_v4_pool(&conn, 1, id, Some((9000, 0)), 0);
    }
    let h100 = hash_of(100);
    let h200 = hash_of(200);
    add_staging(
        &conn,
        7,
        Some(100),
        Some(h100.as_str()),
        "v25_staging",
        "unresolved",
    );
    record_adopted_baseline_on_conn(
        &conn,
        CHAIN,
        7,
        100,
        h100.parse().unwrap(),
        LegacyBaselineSource::V25Staging,
        CanonicalVerification::Verified,
    )
    .unwrap();
    record_legacy_baseline_subjects_on_conn(
        &conn,
        CHAIN,
        7,
        &[
            (LegacySubjectKind::ManagedPool, 1),
            (LegacySubjectKind::ManagedPool, 2),
            (LegacySubjectKind::ManagedPool, 3),
            (LegacySubjectKind::ManagedPool, 4),
        ],
    )
    .unwrap();
    conn.execute(
        "UPDATE exchange_discovery_state SET covered_from_genesis = 0, scanned_block = 200, \
         scanned_hash = ?1, scanned_origin = 'windowed' WHERE exchange_id = 7",
        params![h200],
    )
    .unwrap();
    add_cursor(
        &conn,
        "managed_pool",
        1,
        7,
        "catching_up",
        Some((100, h100.as_str())),
        Some((100, h100.as_str())),
    );
    add_cursor(
        &conn,
        "managed_pool",
        2,
        7,
        "ready",
        Some((100, h100.as_str())),
        Some((100, h100.as_str())),
    );
    add_cursor(
        &conn,
        "managed_pool",
        3,
        7,
        "snapshotting",
        Some((100, h100.as_str())),
        Some((100, h100.as_str())),
    );
    add_cursor(&conn, "managed_pool", 4, 7, "pending", None, None);
    add_cursor(
        &conn,
        "managed_pool",
        5,
        7,
        "snapshotting",
        Some((100, h100.as_str())),
        Some((100, h100.as_str())),
    );
    add_cursor(
        &conn,
        "managed_pool",
        6,
        7,
        "ready",
        Some((100, h100.as_str())),
        Some((100, h100.as_str())),
    );
    add_cursor(&conn, "managed_pool", 7, 7, "pending", None, None);
    add_receipt(&conn, 7, "managed_pool", 1, 90, 0);
    add_receipt(&conn, 7, "managed_pool", 2, 90, 0);
    add_receipt(&conn, 7, "managed_pool", 3, 90, 0);
    add_receipt(&conn, 7, "managed_pool", 5, 90, 0);
    mark_legacy_baseline_invalidated_on_conn(&conn, CHAIN, 7).unwrap();
    drop(conn);

    let status_before = run_pool(
        PoolCommand::Status {
            chain: "1".to_string(),
            name: Some("uniswap_v4".to_string()),
            json: true,
        },
        &path,
        &RecordingPrompter::new(false),
    );
    let rendered_before = status_before.report().unwrap().render_lines().join("\n");
    let value_before: Value = serde_json::from_str(&rendered_before).unwrap();
    let entry_before = &value_before["entries"][0];
    assert_eq!(
        entry_before["discovery_state"],
        "legacy_baseline_invalidated"
    );

    let before = logical_footprint(&path);
    let dry = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        None,
        true,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(dry.exit_code, ExitCode::Success, "{:?}", dry.error());
    let report = adopt_report(&dry);
    assert_eq!(report.mode, "resnapshot_unresolved");
    assert!(report.dry_run);
    assert_eq!(report.baseline, None);
    assert_eq!(report.evidence_source, None);
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(report.pending_count, 3);
    assert_eq!(report.resnapshot_required_count, 3);
    let resolution = report.resolution.as_ref().expect("resolution");
    assert_eq!(resolution.preserved_count, 4);
    assert_eq!(resolution.reset_count, 4);
    assert!(!resolution.cleared_staged_evidence);
    assert!(resolution.cleared_baseline);
    assert_eq!(logical_footprint(&path), before);

    let applied = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        applied.exit_code,
        ExitCode::Success,
        "{:?}",
        applied.error()
    );
    let applied_report = adopt_report(&applied);
    assert_eq!(applied_report.pending_count, 3);
    assert_eq!(applied_report.resnapshot_required_count, 3);
    assert_eq!(applied_report.resolution, report.resolution);
    let conn = open(&path);
    let discovery: (
        Option<i64>,
        Option<String>,
        Option<String>,
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT covered_from_genesis, scanned_hash, scanned_origin, resolved_by_resnapshot, \
                    scanned_block, legacy_adopted_block, legacy_adopted_hash \
             FROM exchange_discovery_state WHERE exchange_id = 7",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        discovery,
        (
            Some(0),
            Some(h200),
            Some("windowed".to_string()),
            1,
            Some(200),
            None,
            None
        )
    );
    let state_of = |id: i64| -> String {
        conn.query_row(
            "SELECT state FROM pool_sync_cursors WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(state_of(1), "resnapshot_required");
    assert_eq!(state_of(2), "resnapshot_required");
    assert_eq!(state_of(3), "resnapshot_required");
    assert_eq!(state_of(4), "pending");
    assert_eq!(state_of(5), "snapshotting");
    assert_eq!(state_of(6), "ready");
    assert_eq!(state_of(7), "pending");
    let no_cursor: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors WHERE subject_kind = 'managed_pool' AND subject_id = 8",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(no_cursor, 0);
    let receipts = |id: i64| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM pool_sync_event_receipts WHERE subject_kind = 'managed_pool' AND subject_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(receipts(1), 0);
    assert_eq!(receipts(2), 0);
    assert_eq!(receipts(3), 0);
    assert_eq!(
        receipts(5),
        1,
        "independent snapshotting keeps its receipts"
    );
    let membership: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM legacy_baseline_subjects WHERE exchange_id = 7",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(membership, 0);
    let staging: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM legacy_exchange_sync_evidence WHERE exchange_id = 7",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(staging, 0);
    let state = legacy_adoption_state_on_conn(&conn, CHAIN, 7).unwrap();
    assert!(!state.blocks_as_adoption_required());
    assert!(state.baseline.is_none());
    assert!(state.resolved_by_resnapshot);
    drop(conn);

    let status_after = run_pool(
        PoolCommand::Status {
            chain: "1".to_string(),
            name: Some("uniswap_v4".to_string()),
            json: true,
        },
        &path,
        &RecordingPrompter::new(false),
    );
    let rendered_after = status_after.report().unwrap().render_lines().join("\n");
    let value_after: Value = serde_json::from_str(&rendered_after).unwrap();
    let entry_after = &value_after["entries"][0];
    assert_eq!(entry_after["discovery_state"], "resolved_by_resnapshot");
    assert_eq!(entry_after["resolved_by_resnapshot"], true);
    assert_eq!(entry_after["legacy_baseline_invalidated"], false);
    assert_eq!(entry_after["legacy_adoption_required"], false);
    assert_eq!(entry_after["discovery_scanned_block"], 200);
    assert_eq!(entry_after["discovery_from_genesis"], false);
    assert_eq!(entry_after["legacy_baseline_block"], Value::Null);
}

fn run_database(
    command: DatabaseCommand,
    path: &Path,
    prompter: &RecordingPrompter,
) -> CommandOutcome {
    let env = empty_env();
    let ctx = CliContext::new(&env).with_database(path.display().to_string());
    run(&Command::Database(command), &ctx, prompter)
}

#[test]
fn schema_v24_returns_typed_migration_required_before_rpc() {
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    {
        let conn = open(&path);
        conn.execute(
            "UPDATE _degenbot_db_schema_version SET schema_version = 24",
            [],
        )
        .unwrap();
    }
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Unavailable);
    match outcome.error() {
        Some(CliError::MigrationRequired { current, required }) => {
            assert_eq!(*current, 24);
            assert_eq!(*required, RUST_SCHEMA_VERSION);
        }
        other => panic!("expected MigrationRequired, got {other:?}"),
    }
    assert!(outcome
        .error()
        .unwrap()
        .message()
        .contains("degenbot database upgrade"));
    assert_eq!(stub.requests(), 0, "schema refusal precedes RPC");
    let conn = open(&path);
    let version: u32 = conn
        .query_row(
            "SELECT schema_version FROM _degenbot_db_schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version, 24, "ordinary opens never auto-upgrade");
    let cursors: i64 = conn
        .query_row("SELECT COUNT(*) FROM pool_sync_cursors", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(cursors, 0);
}

fn migration_refusal_fixture(dir: &Path, kind: &str) -> PathBuf {
    let path = create_db(dir);
    seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
    let conn = open(&path);
    add_v4_pool(&conn, 1, 1, None, 0);
    add_staging(
        &conn,
        7,
        Some(10_000),
        Some(MARKER_HASH),
        "v25_staging",
        "unresolved",
    );
    if kind != "staged" {
        record_adopted_baseline_on_conn(
            &conn,
            CHAIN,
            7,
            10_000,
            MARKER_HASH.parse().unwrap(),
            LegacyBaselineSource::V25Staging,
            CanonicalVerification::Verified,
        )
        .unwrap();
    }
    if kind == "invalidated" {
        mark_legacy_baseline_invalidated_on_conn(&conn, CHAIN, 7).unwrap();
    }
    path
}

#[test]
fn migrate_pool_sync_refuses_legacy_adoption_state_with_zero_writes() {
    for kind in ["staged", "adopted", "invalidated"] {
        for dry_run in [true, false] {
            let dir = TempDir::new().unwrap();
            let path = migration_refusal_fixture(dir.path(), kind);
            let before = logical_footprint(&path);
            let prompter = RecordingPrompter::new(true);
            let outcome = run_database(
                DatabaseCommand::MigratePoolSync {
                    exchange: 7,
                    target: 100_000,
                    resnapshot_unit: Some(1),
                    dry_run,
                    force: dry_run,
                },
                &path,
                &prompter,
            );
            assert_eq!(
                outcome.exit_code,
                ExitCode::Usage,
                "kind {kind} dry_run {dry_run}"
            );
            match outcome.error() {
                Some(CliError::LegacyAdoptionRefusal { exchange, reason }) => {
                    assert_eq!(*exchange, 7);
                    assert!(reason.contains("exchange 7"), "{reason}");
                    assert!(reason.contains("degenbot pool adopt-legacy"), "{reason}");
                    assert!(reason.contains("--resnapshot-unresolved"), "{reason}");
                }
                other => panic!("expected LegacyAdoptionRefusal for {kind}, got {other:?}"),
            }
            assert_eq!(
                prompter.calls().len(),
                0,
                "refusal precedes confirmation for {kind} dry_run {dry_run}"
            );
            assert_eq!(
                logical_footprint(&path),
                before,
                "refusal writes zero cursors/checkpoints for {kind} dry_run {dry_run}"
            );
        }
    }
}

#[test]
fn v3_family_stamps_use_the_same_admission_rules() {
    let dir = TempDir::new().unwrap();
    let path = create_db(dir.path());
    {
        let conn = open(&path);
        seed_tokens(&conn);
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory, deployer) \
             VALUES (9, ?1, 'uniswap_v3', 1, ?2, NULL)",
            params![CHAIN, Address::repeat_byte(0xf1).to_checksum(None)],
        )
        .unwrap();
        add_v3_pool(&conn, 9, 1, Some((9000, 0)), 0);
        add_v3_pool(&conn, 9, 2, Some((8000, 0)), 1);
        add_v3_pool(&conn, 9, 3, None, 1);
        add_v3_pool(&conn, 9, 4, None, 0);
        add_v3_pool(&conn, 9, 5, Some((12_000, 0)), 0);
        add_staging(
            &conn,
            9,
            Some(10_000),
            Some(MARKER_HASH),
            "v25_staging",
            "unresolved",
        );
    }
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v3",
        None,
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let report = adopt_report(&outcome);
    assert_eq!(report.evidence_source, Some("v25_staging"));
    assert_eq!(report.canonical_verification, Some("verified"));
    assert_eq!(report.adoptable_count, 2);
    assert_eq!(report.pending_count, 3);
    assert_eq!(report.resnapshot_required_count, 0);
    let classes = refusal_classes(report);
    assert_eq!(
        classes,
        vec!["ambiguous_family_state", "null_stamp", "stamp_after_anchor"]
    );
}

#[test]
fn existing_baseline_at_different_coordinate_refuses_preserving_verification() {
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    {
        let conn = open(&path);
        let h100 = hash_of(100);
        record_adopted_baseline_on_conn(
            &conn,
            CHAIN,
            7,
            100,
            h100.parse().unwrap(),
            LegacyBaselineSource::V25Staging,
            CanonicalVerification::Verified,
        )
        .unwrap();
    }
    let before = logical_footprint(&path);
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("exchange_evidence_conflict"));
    assert_eq!(report.canonical_verification, Some("verified"));
    assert_eq!(report.marker_block, Some(10_000));
    assert_eq!(report.baseline, None);
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(logical_footprint(&path), before);
}

#[test]
#[expect(clippy::too_many_lines)]
fn report_json_has_the_exact_contract_keys_and_deterministic_shape() {
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let lines = outcome.report().unwrap().render_lines();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("{\"adoptableCount\":"), "{}", lines[0]);
    let value: Value = serde_json::from_str(&lines[0]).unwrap();
    let object = value.as_object().unwrap();
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "adoptableCount",
            "baseline",
            "canonicalVerification",
            "chainId",
            "command",
            "dryRun",
            "evidenceSource",
            "exchangeId",
            "markerBlock",
            "markerHash",
            "mode",
            "name",
            "pendingCount",
            "refusals",
            "resnapshotRequiredCount",
            "resolution",
        ]
    );
    assert_eq!(value["command"], "pool adopt-legacy");
    assert_eq!(value["mode"], "adopt");
    assert_eq!(value["dryRun"], true);
    assert_eq!(value["evidenceSource"], "operator_attestation");
    assert_eq!(value["canonicalVerification"], "verified");
    assert_eq!(value["resolution"], Value::Null);
    let baseline = value["baseline"].as_object().unwrap();
    let mut baseline_keys: Vec<&str> = baseline.keys().map(String::as_str).collect();
    baseline_keys.sort_unstable();
    assert_eq!(
        baseline_keys,
        vec!["alreadyPresent", "block", "hash", "label", "source"]
    );
    assert_eq!(baseline["label"], "legacy_baseline");
    assert_eq!(baseline["alreadyPresent"], false);

    let recovery = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        None,
        true,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        recovery.exit_code,
        ExitCode::Success,
        "{:?}",
        recovery.error()
    );
    let recovery_lines = recovery.report().unwrap().render_lines();
    let recovery_value: Value = serde_json::from_str(&recovery_lines[0]).unwrap();
    assert!(recovery_lines[0].starts_with("{\"adoptableCount\":"));
    assert_eq!(recovery_value["mode"], "resnapshot_unresolved");
    assert_eq!(recovery_value["evidenceSource"], Value::Null);
    assert_eq!(recovery_value["markerBlock"], Value::Null);
    assert_eq!(recovery_value["canonicalVerification"], Value::Null);
    assert_eq!(recovery_value["refusals"], serde_json::json!([]));
    let resolution = recovery_value["resolution"].as_object().unwrap();
    let mut resolution_keys: Vec<&str> = resolution.keys().map(String::as_str).collect();
    resolution_keys.sort_unstable();
    assert_eq!(
        resolution_keys,
        vec![
            "clearedBaseline",
            "clearedStagedEvidence",
            "label",
            "preservedCount",
            "resetCount",
        ]
    );
    assert_eq!(resolution["label"], "resolved_by_resnapshot");
}

#[test]
#[expect(clippy::assert_is_empty)]
fn declined_confirmation_writes_nothing_and_all_member_rerun_is_idempotent() {
    let dir = TempDir::new().unwrap();
    let path = mixed_v4_fixture(dir.path());
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let before = logical_footprint(&path);
    let declined = RecordingPrompter::new(false);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub.url),
        false,
        false,
        false,
        &declined,
    );
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    assert_eq!(declined.calls().len(), 1);
    assert_eq!(logical_footprint(&path), before);

    let recovery_before = logical_footprint(&path);
    let declined_recovery = RecordingPrompter::new(false);
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        None,
        true,
        false,
        false,
        &declined_recovery,
    );
    assert!(matches!(outcome.error(), Some(CliError::Aborted)));
    assert_eq!(declined_recovery.calls().len(), 1);
    assert_eq!(logical_footprint(&path), recovery_before);

    let dir2 = TempDir::new().unwrap();
    let path2 = one_v4_pool_fixture(dir2.path(), true);
    let stub2 = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let first = adopt(
        &path2,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub2.url),
        false,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(first.exit_code, ExitCode::Success, "{:?}", first.error());
    assert_eq!(adopt_report(&first).adoptable_count, 1);
    let after_apply = logical_footprint(&path2);
    let stub3 = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let rerun = adopt(
        &path2,
        "1",
        "uniswap_v4",
        None,
        Some((10_000, MARKER_HASH)),
        Some(&stub3.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(rerun.exit_code, ExitCode::Success, "{:?}", rerun.error());
    let report = adopt_report(&rerun);
    assert!(
        whole_class(report).is_none(),
        "all-member rerun is not zero-adoptable"
    );
    assert_eq!(report.adoptable_count, 1);
    assert_eq!(report.pending_count, 0);
    assert!(report.refusals.is_empty());
    assert!(report
        .baseline
        .as_ref()
        .is_some_and(|baseline| baseline.already_present));
    assert_eq!(logical_footprint(&path2), after_apply);
}

#[test]
fn oversized_marker_hash_is_malformed_refusal() {
    let sixty_six_hex = format!("{MARKER_HASH}aa");
    let dir = TempDir::new().unwrap();
    let path = one_v4_pool_fixture(dir.path(), true);
    {
        let conn = open(&path);
        conn.execute(
            "UPDATE legacy_exchange_sync_evidence SET marker_hash = ?1 WHERE exchange_id = 7",
            params![sixty_six_hex],
        )
        .unwrap();
    }
    let before = logical_footprint(&path);
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(outcome.exit_code, ExitCode::Usage);
    let report = adopt_report(&outcome);
    assert_eq!(whole_class(report), Some("malformed_marker_hash"));
    assert_eq!(report.canonical_verification, Some("malformed_hash"));
    assert_eq!(report.marker_hash.as_deref(), Some(sixty_six_hex.as_str()));
    assert_eq!(stub.requests(), 0);
    assert_eq!(logical_footprint(&path), before);
}

#[test]
fn recovery_refuses_no_legacy_state_with_zero_writes() {
    let dir = TempDir::new().unwrap();
    let path = create_db(dir.path());
    seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
    let conn = open(&path);
    add_v4_pool(&conn, 1, 1, Some((9000, 0)), 0);
    drop(conn);
    let before = logical_footprint(&path);
    let dry = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        Some("http://127.0.0.1:1"),
        true,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(dry.exit_code, ExitCode::Usage);
    let report = adopt_report(&dry);
    assert_eq!(report.mode, "resnapshot_unresolved");
    assert_eq!(whole_class(report), Some("no_legacy_evidence"));
    assert!(report.resolution.is_none());
    assert!(report.baseline.is_none());
    assert_eq!(report.evidence_source, None);
    assert_eq!(report.marker_block, None);
    assert_eq!(report.canonical_verification, None);
    assert_eq!(report.adoptable_count, 0);
    assert_eq!(report.pending_count, 1);
    assert_eq!(report.refusals.len(), 1);
    assert_eq!(logical_footprint(&path), before);
    let apply = adopt(
        &path,
        "1",
        "uniswap_v4",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(apply.exit_code, ExitCode::Usage);
    let report = adopt_report(&apply);
    assert_eq!(whole_class(report), Some("no_legacy_evidence"));
    assert!(report.resolution.is_none());
    assert_eq!(
        logical_footprint(&path),
        before,
        "no-state recovery refusal writes zero rows"
    );
    let conn = open(&path);
    let discovery_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM exchange_discovery_state WHERE exchange_id = 7",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(discovery_rows, 0);
}

#[test]
fn real_schema21_backup_marker_dry_run_is_read_only_when_present() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let backup_path =
        PathBuf::from(home).join(".local/state/degenbot/db/degenbot.db.pre-b14-live-backup");
    if !backup_path.is_file() {
        return;
    }
    let backup_meta_before = std::fs::metadata(&backup_path).unwrap();
    let backup_len_before = backup_meta_before.len();
    let backup_modified_before = backup_meta_before.modified().ok();
    let dir = TempDir::new().unwrap();
    let path = create_db(dir.path());
    seed_v4_exchange(&path, 7, 1, "uniswap_v4", true);
    let conn = open(&path);
    add_v4_pool(&conn, 1, 1, Some((9000, 0)), 0);
    drop(conn);
    let before = logical_footprint(&path);
    let stub = StubNode::spawn(
        u64::try_from(CHAIN).unwrap(),
        BlockAnswer::Hash(MARKER_HASH.parse().unwrap()),
    );
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v4",
        Some(&backup_path),
        None,
        Some(&stub.url),
        false,
        true,
        false,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let report = adopt_report(&outcome);
    assert_eq!(report.evidence_source, Some("legacy_backup"));
    assert_eq!(report.marker_block, Some(MARKER_BLOCK));
    assert_eq!(report.marker_hash.as_deref(), Some(MARKER_HASH));
    assert_eq!(report.canonical_verification, Some("verified"));
    assert_eq!(report.adoptable_count, 1);
    assert_eq!(report.pending_count, 0);
    assert_eq!(
        report.baseline.as_ref().map(|baseline| baseline.source),
        Some("legacy_backup")
    );
    assert_eq!(logical_footprint(&path), before);
    let backup_meta_after = std::fs::metadata(&backup_path).unwrap();
    assert_eq!(backup_meta_after.len(), backup_len_before);
    assert_eq!(backup_meta_after.modified().ok(), backup_modified_before);
}

/// A minimal HTTP JSON-RPC node for coordinator-driven `pool update` runs:
/// chain 1, empty factory (`eth_call` -> zero word), empty logs, and full block
/// headers whose hash is the fixed stub hash.
struct CoordinatorStubNode {
    url: String,
    shutdown: Arc<AtomicBool>,
}

impl CoordinatorStubNode {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer_coordinator(&mut stream);
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { url, shutdown }
    }
}

impl Drop for CoordinatorStubNode {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

fn coordinator_block(number: u64) -> Value {
    let word = |fill: u8| format!("0x{}", alloy::hex::encode([fill; 32]));
    let parent_hash = if number == 0 { word(0x00) } else { word(0xab) };
    serde_json::json!({
        "number": format!("0x{number:x}"),
        "hash": word(0xab),
        "parentHash": parent_hash,
        "sha3Uncles": word(0x11),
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

fn answer_coordinator(stream: &mut TcpStream) -> std::io::Result<()> {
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
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let request: Value = serde_json::from_slice(&buf[header_end..]).unwrap_or(Value::Null);
    let id = request["id"].clone();
    let response = match request["method"].as_str().unwrap_or_default() {
        "eth_getLogs" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": []}),
        "eth_chainId" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": "0x1"}),
        "eth_blockNumber" => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": format!("0x{:x}", 5000_u64),
        }),
        "eth_call" => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": format!("0x{}", alloy::hex::encode([0u8; 32])),
        }),
        "eth_getBlockByNumber" => {
            let tag = request["params"][0].as_str().unwrap_or_default();
            let number = match tag {
                "latest" => Some(5000),
                "finalized" => Some(50),
                _ => tag
                    .strip_prefix("0x")
                    .and_then(|hex| u64::from_str_radix(hex, 16).ok()),
            };
            match number {
                Some(number) => {
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": coordinator_block(number)})
                }
                None => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32602, "message": "unexpected block id"},
                }),
            }
        }
        _ => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "method not found"},
        }),
    };
    let body = response.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len(),
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn active_registered_v3_fixture(dir: &Path) -> (PathBuf, i64) {
    let path = create_db(dir);
    degenbot_cli_core::ensure_supported_registrations(&path).unwrap();
    let conn = open(&path);
    seed_tokens(&conn);
    conn.execute(
        "UPDATE exchanges SET active = 1 WHERE chain_id = ?1 AND name = 'uniswap_v3'",
        params![CHAIN],
    )
    .unwrap();
    let exchange_id: i64 = conn
        .query_row(
            "SELECT id FROM exchanges WHERE chain_id = ?1 AND name = 'uniswap_v3'",
            params![CHAIN],
            |row| row.get(0),
        )
        .unwrap();
    (path, exchange_id)
}

fn run_pool_update(
    path: &Path,
    rpc_url: &str,
    to_block: &str,
    prompter: &RecordingPrompter,
) -> CommandOutcome {
    let mut map = BTreeMap::new();
    map.insert("DEGENBOT_DEFAULT_CHAIN_ID".to_string(), "1".to_string());
    map.insert("DEGENBOT_RPC_CHAINID_1".to_string(), rpc_url.to_string());
    let env = MapEnv::new(map);
    let ctx = CliContext::new(&env).with_database(path.display().to_string());
    run(
        &Command::Pool(PoolCommand::Update {
            follow: false,
            to_block: Some(to_block.to_string()),
        }),
        &ctx,
        prompter,
    )
}

fn run_registry_record(
    path: &Path,
    projection_key: &str,
) -> (
    Option<i64>,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<i64>,
) {
    let conn = open(path);
    conn.query_row(
        "SELECT run_id, stop_reason, disposition, lifecycle, last_error, predecessor_run_id \
         FROM updater_run_registry WHERE projection_key = ?1",
        params![projection_key],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )
    .unwrap()
}

#[test]
fn legacy_adoption_required_recovery_allows_normal_pool_update_without_reset() {
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = active_registered_v3_fixture(dir.path());
    {
        let conn = open(&path);
        add_staging(
            &conn,
            exchange_id,
            Some(100),
            Some(MARKER_HASH),
            "v25_staging",
            "unresolved",
        );
    }
    let node = CoordinatorStubNode::spawn();
    let projection_key = format!("pool-exchange:1:{exchange_id}");
    let first = run_pool_update(&path, &node.url, "100", &RecordingPrompter::new(false));
    assert_eq!(first.exit_code, ExitCode::Failure);
    let message = first.error().expect("legacy refusal error").message();
    assert!(
        message.contains("legacy_adoption_required"),
        "typed refusal text preserved: {message}"
    );
    let (first_run_id, stop_reason, disposition, lifecycle, last_error, _) =
        run_registry_record(&path, &projection_key);
    assert_eq!(stop_reason.as_deref(), Some("anchor_unavailable"));
    assert_eq!(disposition, "retryable");
    assert_eq!(lifecycle, "stopped");
    assert!(
        last_error
            .as_deref()
            .is_some_and(|text| text.contains("legacy_adoption_required")),
        "typed refusal evidence preserved"
    );
    assert!(first_run_id.is_some());

    let recovery = adopt(
        &path,
        "1",
        "uniswap_v3",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        recovery.exit_code,
        ExitCode::Success,
        "{:?}",
        recovery.error()
    );
    let report = adopt_report(&recovery);
    let resolution = report.resolution.as_ref().expect("resolution");
    assert!(resolution.cleared_staged_evidence);
    assert!(!resolution.cleared_baseline);
    let conn = open(&path);
    let state = legacy_adoption_state_on_conn(&conn, CHAIN, exchange_id).unwrap();
    assert!(!state.staged_evidence);
    assert!(state.resolved_by_resnapshot);
    assert!(!state.blocks_as_adoption_required());
    drop(conn);
    let status = run_pool(
        PoolCommand::Status {
            chain: "1".to_string(),
            name: Some("uniswap_v3".to_string()),
            json: true,
        },
        &path,
        &RecordingPrompter::new(false),
    );
    let value: Value =
        serde_json::from_str(&status.report().unwrap().render_lines().join("\n")).unwrap();
    let entry = value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "uniswap_v3")
        .unwrap();
    assert_eq!(entry["discovery_state"], "resolved_by_resnapshot");

    let second = run_pool_update(&path, &node.url, "100", &RecordingPrompter::new(false));
    assert_eq!(second.exit_code, ExitCode::Success, "{:?}", second.error());
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = second.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", second.report());
    };
    assert_eq!(sync.target, Some(100));
    assert!(
        sync.is_complete(),
        "post-recovery update completes: {sync:?}"
    );
    let (second_run_id, second_stop, second_disposition, _, _, predecessor) =
        run_registry_record(&path, &projection_key);
    assert_ne!(second_run_id, first_run_id, "a new run was admitted");
    assert_eq!(
        predecessor, first_run_id,
        "admitted run supersedes refused record"
    );
    assert_ne!(second_stop.as_deref(), Some("reset_required"));
    assert_ne!(second_disposition, "intervention_required");
}

#[test]
#[expect(clippy::too_many_lines)]
fn legacy_baseline_invalidated_recovery_preserves_independent_state_and_allows_update() {
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = active_registered_v3_fixture(dir.path());
    let stub_hash = B256::repeat_byte(0xab).to_string();
    {
        let conn = open(&path);
        add_v3_pool(&conn, exchange_id, 1, Some((90, 0)), 0);
        add_cursor(
            &conn,
            "pool",
            1,
            exchange_id,
            "ready",
            Some((100, stub_hash.as_str())),
            Some((100, stub_hash.as_str())),
        );
        record_adopted_baseline_on_conn(
            &conn,
            CHAIN,
            exchange_id,
            50,
            hash_of(50).parse().unwrap(),
            LegacyBaselineSource::V25Staging,
            CanonicalVerification::Verified,
        )
        .unwrap();
        conn.execute(
            "UPDATE exchange_discovery_state SET covered_from_genesis = 1, \
             scanned_block = 100, scanned_hash = ?1, scanned_origin = 'genesis' \
             WHERE exchange_id = ?2",
            params![stub_hash, exchange_id],
        )
        .unwrap();
        mark_legacy_baseline_invalidated_on_conn(&conn, CHAIN, exchange_id).unwrap();
    }
    let node = CoordinatorStubNode::spawn();
    let projection_key = format!("pool-exchange:1:{exchange_id}");
    let first = run_pool_update(&path, &node.url, "100", &RecordingPrompter::new(false));
    assert_eq!(first.exit_code, ExitCode::Failure);
    let message = first.error().expect("legacy refusal error").message();
    assert!(
        message.contains("legacy_baseline_invalidated"),
        "typed refusal text preserved: {message}"
    );
    let (first_run_id, stop_reason, disposition, _, _, _) =
        run_registry_record(&path, &projection_key);
    assert_eq!(stop_reason.as_deref(), Some("anchor_unavailable"));
    assert_eq!(disposition, "retryable");
    assert!(first_run_id.is_some());

    let recovery = adopt(
        &path,
        "1",
        "uniswap_v3",
        None,
        None,
        None,
        true,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        recovery.exit_code,
        ExitCode::Success,
        "{:?}",
        recovery.error()
    );
    let report = adopt_report(&recovery);
    let resolution = report.resolution.as_ref().expect("resolution");
    assert_eq!(resolution.preserved_count, 1);
    assert_eq!(resolution.reset_count, 0);
    assert!(!resolution.cleared_staged_evidence);
    assert!(resolution.cleared_baseline);
    assert_eq!(report.pending_count, 0);
    {
        let conn = open(&path);
        let cursor: (String, Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT state, snapshot_block, snapshot_hash FROM pool_sync_cursors \
                 WHERE subject_kind = 'pool' AND subject_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            cursor,
            ("ready".to_string(), Some(100), Some(stub_hash.clone()))
        );
        let discovery: (i64, Option<i64>, Option<String>, Option<String>, i64) = conn
            .query_row(
                "SELECT covered_from_genesis, scanned_block, scanned_hash, scanned_origin, \
                        resolved_by_resnapshot FROM exchange_discovery_state WHERE exchange_id = ?1",
                params![exchange_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            discovery,
            (
                1,
                Some(100),
                Some(stub_hash.clone()),
                Some("genesis".to_string()),
                1
            )
        );
        let state = legacy_adoption_state_on_conn(&conn, CHAIN, exchange_id).unwrap();
        assert!(state.baseline.is_none());
        assert!(state.resolved_by_resnapshot);
    }
    let status = run_pool(
        PoolCommand::Status {
            chain: "1".to_string(),
            name: Some("uniswap_v3".to_string()),
            json: true,
        },
        &path,
        &RecordingPrompter::new(false),
    );
    let value: Value =
        serde_json::from_str(&status.report().unwrap().render_lines().join("\n")).unwrap();
    let entry = value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "uniswap_v3")
        .unwrap();
    assert_eq!(entry["discovery_state"], "resolved_by_resnapshot");

    let second = run_pool_update(&path, &node.url, "100", &RecordingPrompter::new(false));
    assert_eq!(second.exit_code, ExitCode::Success, "{:?}", second.error());
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = second.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", second.report());
    };
    assert!(
        sync.is_complete(),
        "post-recovery update completes: {sync:?}"
    );
    let (second_run_id, second_stop, second_disposition, _, _, predecessor) =
        run_registry_record(&path, &projection_key);
    assert_ne!(second_run_id, first_run_id);
    assert_eq!(predecessor, first_run_id);
    assert_ne!(second_stop.as_deref(), Some("reset_required"));
    assert_ne!(second_disposition, "intervention_required");
}

#[test]
fn adopt_legacy_apply_then_normal_pool_update_succeeds_without_reset() {
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) = active_registered_v3_fixture(dir.path());
    let stub_hash = B256::repeat_byte(0xab).to_string();
    {
        let conn = open(&path);
        add_v3_pool(&conn, exchange_id, 1, Some((90, 0)), 0);
        add_staging(
            &conn,
            exchange_id,
            Some(100),
            Some(stub_hash.as_str()),
            "v25_staging",
            "unresolved",
        );
    }
    let node = CoordinatorStubNode::spawn();
    let outcome = adopt(
        &path,
        "1",
        "uniswap_v3",
        None,
        None,
        Some(&node.url),
        false,
        false,
        true,
        &RecordingPrompter::new(false),
    );
    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let report = adopt_report(&outcome);
    assert_eq!(report.adoptable_count, 1);
    assert!(report
        .baseline
        .as_ref()
        .is_some_and(|baseline| !baseline.already_present));
    let second = run_pool_update(&path, &node.url, "100", &RecordingPrompter::new(false));
    assert_eq!(second.exit_code, ExitCode::Success, "{:?}", second.error());
    let Some(CommandReport::Pool(PoolReport::UpdatedCoordinated { sync, .. })) = second.report()
    else {
        panic!("expected UpdatedCoordinated, got {:?}", second.report());
    };
    assert!(
        sync.is_complete(),
        "post-adoption update completes: {sync:?}"
    );
}
