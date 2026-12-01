//! Integration tests for `aave sync`: the foreground continuous driver.
//!
//! Every test drives the production console arm over a file-backed database and
//! a scripted HTTP node, so the run registry, the fence, the market cursor, and
//! the continuous evidence are the production surfaces; only the node's answers
//! are scripted. The chain serves a linked header per height and no logs, so a
//! block is empty (every branch/sequence test here) or unresolvable (the
//! discontinuity arm).
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy::primitives::{Address, B256, U256};
use degenbot_cli_core::{
    run_with_cancel, AaveCommand, AaveReport, CancelHandle, CliContext, CliError, Command,
    CommandOutcome, ExitCode, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::ops;
use degenbot_db::sync::{ProjectionId, ProjectionWriterGuard, RunRecord, RunRegistry, StopReason};
use tempfile::TempDir;

const CHAIN: i64 = 1;
const MARKET_ID: i64 = 1;
const MARKET: &str = "Aave Ethereum Market";
/// The block the fixture's stored forward cursor names.
const BASE: u64 = 120;

fn hash_at(number: u64) -> B256 {
    B256::from(U256::from(number))
}

fn rendered(hash: B256) -> String {
    alloy::hex::encode_prefixed(hash)
}

/// The one parent hash a height the chain never linked reports.
const FOREIGN_PARENT: B256 = B256::new([0xdd; 32]);

struct NoPrompt;

impl Prompter for NoPrompt {
    fn confirm(&self, _message: &str, _default: bool) -> bool {
        false
    }
}

/// What the scripted node answers.
struct Plan {
    /// The height each successive head observation is answered with; the last
    /// entry repeats.
    heads: Vec<u64>,
    /// The finalized watermark every finalized read answers.
    finalized: u64,
    /// Cancel the run after serving this many head observations.
    cancel_after: Option<usize>,
    /// The one height whose parent hash names a block this chain never served.
    discontinuity: Option<u64>,
}

struct Chain {
    plan: Plan,
    head_reads: usize,
}

struct Node {
    url: String,
    chain: Arc<Mutex<Chain>>,
    shutdown: Arc<AtomicBool>,
}

impl Node {
    fn spawn(plan: Plan, cancel: &CancelHandle) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let chain = Arc::new(Mutex::new(Chain {
            plan,
            head_reads: 0,
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let state = Arc::clone(&chain);
        let handle = cancel.clone();
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer(&mut stream, &state, &handle);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            chain,
            shutdown,
        }
    }

    fn head_reads(&self) -> usize {
        self.chain.lock().unwrap().head_reads
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

fn answer(
    stream: &mut TcpStream,
    chain: &Arc<Mutex<Chain>>,
    cancel: &CancelHandle,
) -> std::io::Result<()> {
    use std::io::{Read, Write};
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
    let request: serde_json::Value =
        serde_json::from_slice(&buf[header_end..]).unwrap_or(serde_json::Value::Null);
    let id = request["id"].clone();
    let response = match request["method"].as_str().unwrap_or_default() {
        "eth_chainId" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": "0x1"}),
        "eth_getLogs" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": []}),
        "eth_getBlockByNumber" => block_answer(&request["params"][0], chain, cancel, &id),
        _ => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "method not found"},
        }),
    };
    let body = response.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn block_answer(
    id: &serde_json::Value,
    chain: &Arc<Mutex<Chain>>,
    cancel: &CancelHandle,
    request_id: &serde_json::Value,
) -> serde_json::Value {
    let Ok(mut state) = chain.lock() else {
        return serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32603, "message": "scripted chain poisoned"},
        });
    };
    let number = match id.as_str().unwrap_or_default() {
        "latest" => {
            let index = state
                .plan
                .heads
                .len()
                .saturating_sub(1)
                .min(state.head_reads);
            let number = state.plan.heads[index];
            state.head_reads += 1;
            let reached = state
                .plan
                .cancel_after
                .is_some_and(|limit| state.head_reads >= limit);
            let discontinuity = state.plan.discontinuity;
            drop(state);
            if reached {
                cancel.cancel();
            }
            return serde_json::json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": header(number, discontinuity),
            });
        }
        "finalized" => state.plan.finalized,
        raw => match u64::from_str_radix(raw.trim_start_matches("0x"), 16) {
            Ok(number) => number,
            Err(_) => {
                return serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32602, "message": "unexpected block id"},
                })
            }
        },
    };
    let discontinuity = state.plan.discontinuity;
    drop(state);
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": header(number, discontinuity),
    })
}

fn header(number: u64, discontinuity: Option<u64>) -> serde_json::Value {
    let word = |fill: u8| format!("0x{}", alloy::hex::encode([fill; 32]));
    let parent = if discontinuity == Some(number) {
        rendered(FOREIGN_PARENT)
    } else {
        rendered(hash_at(number.saturating_sub(1)))
    };
    serde_json::json!({
        "number": format!("0x{number:x}"),
        "hash": rendered(hash_at(number)),
        "parentHash": parent,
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

struct Fixture {
    path: PathBuf,
    node: Node,
    _dir: TempDir,
}

impl Fixture {
    /// A market whose stored forward cursor is [`BASE`], seeded with the four
    /// contract rows the continuous fetch plan requires.
    fn new(plan: Plan, cancel: &CancelHandle) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sync.db");
        ops::create_new_database(&path).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO aave_v3_markets \
             (id, chain_id, name, active, last_update_block, last_update_block_hash, cursor_origin) \
             VALUES (?1, ?2, ?3, 1, ?4, ?5, 'forward')",
            rusqlite::params![
                MARKET_ID,
                CHAIN,
                MARKET,
                i64::try_from(BASE).unwrap(),
                rendered(hash_at(BASE))
            ],
        )
        .unwrap();
        for (id, name, address) in [
            (1, "POOL", Address::repeat_byte(0x11)),
            (2, "POOL_CONFIGURATOR", Address::repeat_byte(0x22)),
            (3, "POOL_ADDRESS_PROVIDER", Address::repeat_byte(0x33)),
            (4, "PRICE_ORACLE", Address::repeat_byte(0x44)),
        ] {
            conn.execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (?1, ?2, ?3, ?4, NULL)",
                rusqlite::params![id, MARKET_ID, name, address.to_checksum(None)],
            )
            .unwrap();
        }
        drop(conn);
        Self {
            node: Node::spawn(plan, cancel),
            path,
            _dir: dir,
        }
    }

    fn reader(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.path).unwrap()
    }

    fn stamp(&self) -> Option<i64> {
        self.reader()
            .query_row(
                "SELECT last_update_block FROM aave_v3_markets WHERE id = ?1",
                rusqlite::params![MARKET_ID],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn origin(&self) -> String {
        self.reader()
            .query_row(
                "SELECT cursor_origin FROM aave_v3_markets WHERE id = ?1",
                rusqlite::params![MARKET_ID],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn branch(&self) -> Option<(i64, String)> {
        self.reader()
            .query_row(
                "SELECT block_number, block_hash FROM aave_v3_continuous_cursor \
                 WHERE market_id = ?1",
                rusqlite::params![MARKET_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()
    }

    fn frames(&self) -> Vec<i64> {
        let conn = self.reader();
        let mut statement = conn
            .prepare(
                "SELECT block_number FROM aave_v3_continuous_frames \
                 WHERE market_id = ?1 ORDER BY block_number ASC",
            )
            .unwrap();
        statement
            .query_map(rusqlite::params![MARKET_ID], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<i64>, _>>()
            .unwrap()
    }

    fn checkpoints(&self) -> Vec<i64> {
        let conn = self.reader();
        let mut statement = conn
            .prepare(
                "SELECT block_number FROM aave_v3_continuous_checkpoints \
                 WHERE market_id = ?1 ORDER BY block_number ASC",
            )
            .unwrap();
        statement
            .query_map(rusqlite::params![MARKET_ID], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<i64>, _>>()
            .unwrap()
    }

    fn deltas(&self) -> i64 {
        self.reader()
            .query_row(
                "SELECT COUNT(*) FROM aave_v3_continuous_deltas WHERE market_id = ?1",
                rusqlite::params![MARKET_ID],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn record(&self) -> RunRecord {
        let conn = self.reader();
        let projection = ProjectionId::aave_market(&self.path, MARKET_ID).unwrap();
        RunRegistry::new(&self.path)
            .unwrap()
            .load(&conn, &projection)
            .unwrap()
            .expect("the market's run record")
    }
}

fn sync_widths(chunk_size: u64, max_block_range: u64, checkpoint_cadence: u64) -> AaveCommand {
    AaveCommand::Sync {
        chain_id: u64::try_from(CHAIN).unwrap(),
        market_name: MARKET.to_string(),
        chunk_size,
        max_block_range,
        checkpoint_cadence,
        max_unfinalized_blocks: degenbot_db::sync::DEFAULT_MAX_UNFINALIZED_BLOCKS,
        max_evidence_bytes: degenbot_db::sync::DEFAULT_MAX_EVIDENCE_BYTES,
        verify_chunk: true,
        verify_all: false,
        verify_all_interval: 1_000_000,
    }
}

/// The same command under an explicit evidence policy: the two caps a paused run
/// is bounded by.
fn sync_caps(max_unfinalized_blocks: u64, max_evidence_bytes: u64) -> AaveCommand {
    AaveCommand::Sync {
        chain_id: u64::try_from(CHAIN).unwrap(),
        market_name: MARKET.to_string(),
        chunk_size: 2,
        max_block_range: 10_000,
        checkpoint_cadence: 32,
        max_unfinalized_blocks,
        max_evidence_bytes,
        verify_chunk: true,
        verify_all: false,
        verify_all_interval: 1_000_000,
    }
}

fn sync_command(chunk_size: u64, cadence: u64) -> AaveCommand {
    sync_widths(chunk_size, 10_000, cadence)
}

fn run_sync(fixture: &Fixture, cancel: &CancelHandle, command: AaveCommand) -> CommandOutcome {
    let mut map = BTreeMap::new();
    map.insert(
        "DEGENBOT_RPC_HTTP_CHAINID_1".to_string(),
        fixture.node.url.clone(),
    );
    let env = MapEnv::new(map);
    let ctx = CliContext::new(&env).with_database(fixture.path.display().to_string());
    run_with_cancel(&Command::Aave(command), &ctx, &NoPrompt, cancel)
}

fn report(outcome: &CommandOutcome) -> &AaveReport {
    let Some(degenbot_cli_core::CommandReport::Aave(report)) = outcome.report() else {
        panic!("expected an Aave report, got {:?}", outcome.report());
    };
    report
}

fn block_height(number: u64) -> i64 {
    i64::try_from(number).unwrap()
}

#[test]
fn sync_follows_an_already_baselined_cursor_block_by_block() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE, BASE + 3, BASE + 3],
            finalized: BASE,
            cancel_after: Some(3),
            discontinuity: None,
        },
        &cancel,
    );
    let outcome = run_sync(&fixture, &cancel, sync_command(2, 32));

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let AaveReport::Synced {
        chain_id,
        market_id,
        market_name,
        from_block,
        to_block,
        chunks_committed,
        total_events_applied,
        checkpoints,
        outcome: reason,
    } = report(&outcome)
    else {
        panic!("expected Synced, got {:?}", report(&outcome));
    };
    assert_eq!(*chain_id, CHAIN);
    assert_eq!(*market_id, MARKET_ID);
    assert_eq!(*market_name, MARKET);
    assert_eq!(*from_block, Some(BASE));
    assert_eq!(*to_block, Some(BASE + 3));
    assert_eq!(*chunks_committed, 3);
    assert_eq!(*total_events_applied, 0, "the scripted blocks are empty");
    assert!(
        checkpoints.is_empty(),
        "the default cadence selects no following block"
    );
    assert_eq!(*reason, StopReason::AdministrativeStop);

    assert_eq!(
        fixture.frames(),
        vec![
            block_height(BASE + 1),
            block_height(BASE + 2),
            block_height(BASE + 3)
        ],
        "every block from the branch to the observed head commits in order"
    );
    assert_eq!(fixture.deltas(), 0);
    assert_eq!(
        fixture.branch(),
        Some((block_height(BASE + 3), rendered(hash_at(BASE + 3))))
    );
    assert_eq!(fixture.stamp(), Some(block_height(BASE + 3)));
    assert_eq!(fixture.origin(), "continuous");
    assert_eq!(
        fixture.checkpoints(),
        vec![block_height(BASE)],
        "the baseline's checkpoint is the only one"
    );

    let record = fixture.record();
    assert_eq!(record.stop_reason, Some(StopReason::AdministrativeStop));
    assert_eq!(
        record.disposition,
        degenbot_db::sync::TerminalDisposition::Clean,
        "a cooperative cancel is a clean stop"
    );
    assert!(
        !record.is_active(),
        "the clean stop released the run's fence"
    );
    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    ProjectionWriterGuard::acquire(&fixture.path, std::slice::from_ref(&projection))
        .expect("the released fence admits the next writer");
}

#[test]
fn sync_catches_up_to_its_finalized_baseline_without_journal_rows() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE + 3, BASE + 3],
            finalized: BASE + 3,
            cancel_after: Some(2),
            discontinuity: None,
        },
        &cancel,
    );
    let outcome = run_sync(&fixture, &cancel, sync_command(2, 32));

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    let AaveReport::Synced {
        from_block,
        to_block,
        chunks_committed,
        outcome: reason,
        ..
    } = report(&outcome)
    else {
        panic!("expected Synced, got {:?}", report(&outcome));
    };
    assert_eq!(
        *from_block,
        Some(BASE + 3),
        "the catch-up reached its baseline"
    );
    assert_eq!(*to_block, Some(BASE + 3));
    assert_eq!(*chunks_committed, 0, "the following loop had no block left");
    assert_eq!(*reason, StopReason::AdministrativeStop);

    assert!(
        fixture.frames().is_empty(),
        "the journal-free catch-up writes no frame"
    );
    assert_eq!(fixture.deltas(), 0);
    assert_eq!(
        fixture.checkpoints(),
        vec![block_height(BASE + 3)],
        "the baseline captures one checkpoint, at the finalized block"
    );
    assert_eq!(
        fixture.branch(),
        Some((block_height(BASE + 3), rendered(hash_at(BASE + 3))))
    );
    assert_eq!(fixture.origin(), "continuous");
    assert_eq!(fixture.stamp(), Some(block_height(BASE + 3)));
    assert_eq!(
        fixture.record().stop_reason,
        Some(StopReason::AdministrativeStop)
    );
}

#[test]
fn sync_refreshes_the_observation_at_the_caught_up_head() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE, BASE + 1, BASE + 1],
            finalized: BASE,
            cancel_after: Some(3),
            discontinuity: None,
        },
        &cancel,
    );
    let outcome = run_sync(&fixture, &cancel, sync_command(2, 32));

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "{:?}",
        outcome.error()
    );
    assert_eq!(
        fixture.frames(),
        vec![block_height(BASE + 1)],
        "the caught-up loop re-observed and followed the new head"
    );
    assert_eq!(
        fixture.node.head_reads(),
        3,
        "one observation for startup and one per following round"
    );
    assert_eq!(
        fixture.record().stop_reason,
        Some(StopReason::AdministrativeStop)
    );
}

#[test]
fn a_branch_discontinuity_fails_loudly_and_moves_no_cursor() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE, BASE + 1],
            finalized: BASE,
            cancel_after: None,
            discontinuity: Some(BASE + 1),
        },
        &cancel,
    );
    let outcome = run_sync(&fixture, &cancel, sync_command(2, 32));

    assert_eq!(outcome.exit_code, ExitCode::Unavailable, "69");
    let message = outcome.error().unwrap().message();
    assert!(
        message.contains("continuous evidence"),
        "the discontinuity is a loud typed evidence failure: {message}"
    );
    assert!(
        fixture.frames().is_empty(),
        "a refused block appends no frame"
    );
    assert_eq!(fixture.stamp(), Some(block_height(BASE)));
    assert_eq!(
        fixture.branch(),
        Some((block_height(BASE), rendered(hash_at(BASE)))),
        "a branch discontinuity never resets or rebases the cursor"
    );
    let record = fixture.record();
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    assert_eq!(
        record.disposition,
        degenbot_db::sync::TerminalDisposition::InterventionRequired
    );
}

#[test]
fn a_market_another_writer_holds_is_the_retryable_refusal() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE],
            finalized: BASE,
            cancel_after: None,
            discontinuity: None,
        },
        &cancel,
    );
    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    let holder =
        ProjectionWriterGuard::acquire(&fixture.path, std::slice::from_ref(&projection)).unwrap();

    let outcome = run_sync(&fixture, &cancel, sync_command(2, 32));
    assert_eq!(outcome.exit_code, ExitCode::TempFail);
    assert_eq!(outcome.exit_code.code(), 75);
    assert!(
        matches!(
            outcome.error(),
            Some(CliError::AaveMarketMidUpdate { market_id, .. }) if *market_id == MARKET_ID
        ),
        "got {:?}",
        outcome.error()
    );
    assert!(
        fixture.frames().is_empty(),
        "a refused acquisition writes no evidence"
    );
    drop(holder);
}

#[test]
fn a_zero_width_is_refused_before_acquisition() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE],
            finalized: BASE,
            cancel_after: None,
            discontinuity: None,
        },
        &cancel,
    );
    for command in [
        sync_widths(0, 10_000, 32),
        sync_widths(2, 0, 32),
        sync_widths(2, 10_000, 0),
    ] {
        let outcome = run_sync(&fixture, &cancel, command);
        assert_eq!(
            outcome.exit_code,
            ExitCode::Failure,
            "{:?}",
            outcome.error()
        );
        assert!(
            matches!(outcome.error(), Some(CliError::InvalidArgument(message)) if message.contains("at least one block")),
            "got {:?}",
            outcome.error()
        );
    }
    assert_eq!(fixture.node.head_reads(), 0, "no chain read was made");
    assert!(fixture.frames().is_empty());
}

#[test]
fn sync_never_installs_a_second_signal_listener() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE, BASE],
            finalized: BASE,
            cancel_after: Some(2),
            discontinuity: None,
        },
        &cancel,
    );
    let outcome = run_sync(&fixture, &cancel, sync_command(2, 32));
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let census = degenbot_core::worker_census::snapshot();
    assert!(
        !census
            .iter()
            .any(|entry| entry.resource == "cli_sigint_listener"),
        "the sync arm installs no signal listener; the facade owns the one listener"
    );
}

#[test]
fn a_block_cap_pause_waits_for_a_fresh_observation_and_cancels_clean() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE + 3, BASE + 3, BASE + 3],
            finalized: BASE,
            cancel_after: Some(3),
            discontinuity: None,
        },
        &cancel,
    );
    let outcome = run_sync(&fixture, &cancel, sync_caps(1, 256 * 1024 * 1024));

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "a cap pause is not a failure: {:?}",
        outcome.error()
    );
    let AaveReport::Synced {
        to_block,
        chunks_committed,
        outcome: reason,
        ..
    } = report(&outcome)
    else {
        panic!("expected Synced, got {:?}", report(&outcome));
    };
    assert_eq!(
        *to_block,
        Some(BASE + 1),
        "only the block inside the cap commits"
    );
    assert_eq!(*chunks_committed, 1);
    assert_eq!(*reason, StopReason::AdministrativeStop);
    assert_eq!(
        fixture.frames(),
        vec![block_height(BASE + 1)],
        "the candidate past the cap never starts"
    );
    assert_eq!(
        fixture.node.head_reads(),
        3,
        "the paused run re-observes under the bounded wait instead of spinning on the stale observation"
    );

    let record = fixture.record();
    assert_eq!(
        record.stop_reason,
        Some(StopReason::AdministrativeStop),
        "cancellation while paused records the operator's stop"
    );
    assert_eq!(
        record.disposition,
        degenbot_db::sync::TerminalDisposition::Clean
    );
    assert!(!record.is_active());
    let projection = ProjectionId::aave_market(&fixture.path, MARKET_ID).unwrap();
    ProjectionWriterGuard::acquire(&fixture.path, std::slice::from_ref(&projection))
        .expect("the released fence admits the next writer");
}

#[test]
fn a_byte_cap_pause_records_the_observation_and_cancels_clean() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE + 3, BASE + 3, BASE + 3],
            finalized: BASE,
            cancel_after: Some(3),
            discontinuity: None,
        },
        &cancel,
    );
    let outcome = run_sync(&fixture, &cancel, sync_caps(256, 1));

    assert_eq!(
        outcome.exit_code,
        ExitCode::Success,
        "a byte-cap pause is not a failure: {:?}",
        outcome.error()
    );
    let AaveReport::Synced {
        chunks_committed,
        outcome: reason,
        ..
    } = report(&outcome)
    else {
        panic!("expected Synced, got {:?}", report(&outcome));
    };
    assert_eq!(
        *chunks_committed, 0,
        "no candidate commits under a one-byte cap"
    );
    assert_eq!(*reason, StopReason::AdministrativeStop);
    assert!(
        fixture.frames().is_empty(),
        "a candidate past the byte bound rolls back whole"
    );
    assert_eq!(
        fixture.branch(),
        Some((block_height(BASE), rendered(hash_at(BASE)))),
        "the baseline position survives every refused candidate"
    );

    let record = fixture.record();
    assert_eq!(record.stop_reason, Some(StopReason::AdministrativeStop));
    assert_eq!(
        record.disposition,
        degenbot_db::sync::TerminalDisposition::Clean
    );
    assert_eq!(
        record.evidence.rows,
        Some(1),
        "the pause mirrors the retained measurement: the baseline's one checkpoint"
    );
}

#[test]
fn zero_evidence_caps_are_refused_before_acquisition() {
    let cancel = CancelHandle::new();
    let fixture = Fixture::new(
        Plan {
            heads: vec![BASE],
            finalized: BASE,
            cancel_after: None,
            discontinuity: None,
        },
        &cancel,
    );
    for (command, flag) in [
        (sync_caps(0, 256 * 1024 * 1024), "--max-unfinalized-blocks"),
        (sync_caps(256, 0), "--max-evidence-bytes"),
    ] {
        let outcome = run_sync(&fixture, &cancel, command);
        assert_eq!(outcome.exit_code, ExitCode::Failure, "{flag}");
        assert!(
            matches!(outcome.error(), Some(CliError::InvalidArgument(message)) if message.contains(flag)),
            "{flag} must name itself: {:?}",
            outcome.error()
        );
    }
    assert_eq!(
        fixture.node.head_reads(),
        0,
        "an unusable evidence policy is refused before the chain is read"
    );
    assert!(fixture.frames().is_empty());
}
