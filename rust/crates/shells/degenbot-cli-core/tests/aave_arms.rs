//! Integration tests for the `aave` command arms.
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
// The `abi_string` helper writes hex through `fmt::Write`; `io::Write` (the
// stub's response body) is imported by name, so this one rides anonymously.
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use alloy::primitives::Address;
use degenbot_aave::RunError;
use degenbot_cli_core::{
    resolve_aave_deployment, run, AaveCommand, AaveReport, AaveUpdateOutcome, CliContext, CliError,
    Command, DeactivateOutcome, ExitCode, PromptPlan, Prompter,
};
use degenbot_config::MapEnv;
use degenbot_db::ops;
use degenbot_db::sync::StopReason;
use tempfile::TempDir;

struct NoPrompt {
    calls: RefCell<usize>,
}

impl NoPrompt {
    fn new() -> Self {
        Self {
            calls: RefCell::new(0),
        }
    }
}

impl Prompter for NoPrompt {
    fn confirm(&self, _message: &str, _default: bool) -> bool {
        *self.calls.borrow_mut() += 1;
        false
    }
}

fn write_db(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("degenbot.db");
    ops::create_new_database(&path).unwrap();
    path
}

fn env_with_rpc_url(url: &str) -> MapEnv {
    let mut map = BTreeMap::new();
    map.insert("DEGENBOT_RPC_CHAINID_1".to_string(), url.to_string());
    MapEnv::new(map)
}

fn env_with_rpc() -> MapEnv {
    env_with_rpc_url("http://127.0.0.1:1")
}

fn seed_market(path: &Path, id: i64, name: &str, active: bool, last_update_block: Option<i64>) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
         VALUES (?1, 1, ?2, ?3, ?4)",
        rusqlite::params![id, name, active, last_update_block],
    )
    .unwrap();
}

const USER_ADDRESS: &str = "0x1111111111111111111111111111111111111111";

fn checksum(raw: &str) -> String {
    raw.parse::<Address>().unwrap().to_checksum(None)
}

fn seed_user(path: &Path, id: i64, market_id: i64) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO aave_v3_users (id, market_id, address, e_mode, gho_discount, \
         stk_aave_balance, isolation_mode_collateral_asset_id, isolation_mode_debt) \
         VALUES (?1, ?2, ?3, 0, 0, NULL, NULL, '0')",
        rusqlite::params![id, market_id, checksum(USER_ADDRESS)],
    )
    .unwrap();
}

fn seed_positions(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
         VALUES (1, 1, '0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48', 'Usd Coin', 'USDC', 6)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_assets (id, market_id, underlying_asset_id, a_token_id, \
         a_token_revision, v_token_id, v_token_revision, e_mode_category_id, price_source, \
         last_update_block, liquidity_index, liquidity_rate, borrow_index, borrow_rate) \
         VALUES (1, 1, 1, 1, 0, 1, 0, NULL, NULL, NULL, '1', '0', '1', '0')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_collateral_positions (id, user_id, asset_id, balance, last_index) \
         VALUES (1, 1, 1, '1000', '1')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO aave_v3_debt_positions (id, user_id, asset_id, balance, last_index) \
         VALUES (1, 1, 1, '500', '1')",
        [],
    )
    .unwrap();
}

/// The reset-required record a market that stopped on an untrustworthy cursor
/// carries: the registry's own admission and stop doors, as the run writes it.
fn reset_required_record(path: &Path, market_id: i64) -> degenbot_db::sync::RunRecord {
    use degenbot_db::sync::{
        Mode, ProjectionId, ProjectionWriterGuard, RunOutcome, RunRegistry, RunStart, StopReason,
    };

    let projection = ProjectionId::aave_market(path, market_id).unwrap();
    let registry = RunRegistry::new(path).unwrap();
    let guard = ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection)).unwrap();
    let mut conn = rusqlite::Connection::open(path).unwrap();
    let started = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Backfill,
                target_spec: Some("16291071".to_string()),
                family: Some("aave".to_string()),
                pending_action_resolved: false,
                now_ms: 1_000,
            },
        )
        .unwrap();
    registry
        .stop(
            &mut conn,
            &started,
            RunOutcome {
                reason: StopReason::ResetRequired,
                last_error: None,
            },
            2_000,
        )
        .unwrap()[0]
        .clone()
}

/// The stored record `market_id`'s projection carries.
fn stored_run_record(path: &Path, market_id: i64) -> degenbot_db::sync::RunRecord {
    use degenbot_db::sync::{ProjectionId, RunRegistry};

    RunRegistry::new(path)
        .unwrap()
        .load(
            &rusqlite::Connection::open(path).unwrap(),
            &ProjectionId::aave_market(path, market_id).unwrap(),
        )
        .unwrap()
        .expect("the market's run record")
}

fn run_aave(command: AaveCommand, path: &Path, e: &MapEnv) -> degenbot_cli_core::CommandOutcome {
    let ctx = CliContext::new(e).with_database(path.display().to_string());
    let prompter = NoPrompt::new();
    run(&Command::Aave(command), &ctx, &prompter)
}

/// The checksummed address provider `resolve_aave_deployment(1)` names.
const POOL_ADDRESS_PROVIDER: &str = "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e";

const GHO_TOKEN: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";

/// The head block the activation metadata reads pin.
const HEAD_BLOCK: u64 = 16_291_071;

/// The exact identity the activation's ONE head anchor resolves to, and the
/// block hash every activation read is pinned to.
const HEAD_HASH: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
const HEAD_PARENT: &str = "0x00000000000000000000000000000000000000000000000000000000000000bb";

/// The code each activation target holds at that anchor.
const TARGET_CODE: &str = "0x6000";

/// The no-arg selectors the activation RPC issues.
const GET_MARKET_ID_SELECTOR: &str = "0x568ef470";
const NAME_SELECTOR: &str = "0x06fdde03";
const SYMBOL_SELECTOR: &str = "0x95d89b41";
const DECIMALS_SELECTOR: &str = "0x313ce567";

/// ABI-encode a dynamic `string` return: the 0x20 offset word, the byte-length
/// word, then the bytes right-padded to a 32-byte multiple. Mirrors alloy's
/// `eth_abi` decode the module reads back.
fn abi_string(value: &str) -> String {
    let bytes = value.as_bytes();
    let len = bytes.len();
    let mut padded = bytes.to_vec();
    padded.resize(len + (32 - len % 32) % 32, 0);
    let mut out = format!("0x{:064x}{len:064x}", 32);
    for byte in &padded {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// One stub answer: the JSON-RPC `result`, or a refusal's code + message.
enum Answer {
    Result(serde_json::Value),
    Error(i64, &'static str),
}

/// Whether `params` names the fixture's exact head block as EIP-1898 states it.
fn names_head_pin(params: &serde_json::Value) -> bool {
    let pin = &params[1];
    pin["blockHash"].as_str() == Some(HEAD_HASH) && pin["requireCanonical"].as_bool() == Some(true)
}

/// The head's header, or JSON null for any height the fixture does not hold.
fn head_header(params: &serde_json::Value) -> serde_json::Value {
    let asked = params[0]
        .as_str()
        .and_then(|raw| u64::from_str_radix(raw.trim_start_matches("0x"), 16).ok());
    if asked == Some(HEAD_BLOCK) {
        serde_json::json!({
            "number": format!("0x{HEAD_BLOCK:x}"),
            "hash": HEAD_HASH,
            "parentHash": HEAD_PARENT,
        })
    } else {
        serde_json::Value::Null
    }
}

/// The activation metadata one pinned `eth_call` asks for.
fn activation_call(params: &serde_json::Value, market_name: &str) -> Answer {
    let call = &params[0];
    let to = call["to"].as_str().unwrap_or("").to_ascii_lowercase();
    let input = call
        .get("data")
        .or_else(|| call.get("input"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if to == POOL_ADDRESS_PROVIDER.to_ascii_lowercase() && input.starts_with(GET_MARKET_ID_SELECTOR)
    {
        Answer::Result(serde_json::json!(abi_string(market_name)))
    } else if to == GHO_TOKEN.to_ascii_lowercase() {
        if input.starts_with(NAME_SELECTOR) {
            Answer::Result(serde_json::json!(abi_string("Gho Token")))
        } else if input.starts_with(SYMBOL_SELECTOR) {
            Answer::Result(serde_json::json!(abi_string("GHO")))
        } else if input.starts_with(DECIMALS_SELECTOR) {
            Answer::Result(serde_json::json!(format!("0x{:064x}", 18)))
        } else {
            Answer::Error(-32_601, "method not found")
        }
    } else {
        Answer::Error(-32_601, "method not found")
    }
}
/// A minimal one-request-per-connection JSON-RPC stub serving the activation
/// reads the reset module issues through the CLI's provider, at the wire
/// contract the activation seam states:
///
/// - `eth_chainId` (the anchor's chain) and `eth_blockNumber` (the head height);
/// - `eth_getBlockByNumber` for the head, answering the header its anchor is
///   built from (hash + parent hash);
/// - `eth_getCode` and `eth_call` ONLY under the `{blockHash, requireCanonical:
///   true}` pin that names that header's hash — an ambient or height-addressed
///   read is refused, so the stub cannot let an unpinned read pass;
/// - `getMarketId()` naming `market_name`, and the GHO token's `name()` /
///   `symbol()` / `decimals()`.
///
/// Every other call is a `-32601` refusal.
struct ResetRpcStub {
    url: String,
    shutdown: Arc<AtomicBool>,
}

impl ResetRpcStub {
    fn spawn(market_name: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let name = market_name.to_string();
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer_activation(&mut stream, &name);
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

impl Drop for ResetRpcStub {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

fn answer_activation(stream: &mut TcpStream, market_name: &str) -> std::io::Result<()> {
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
    let method = request["method"].as_str().unwrap_or("");
    let params = &request["params"];
    let answer = match method {
        "eth_chainId" => Answer::Result(serde_json::json!("0x1")),
        "eth_blockNumber" => Answer::Result(serde_json::json!(format!("0x{HEAD_BLOCK:x}"))),
        "eth_getBlockByNumber" => Answer::Result(head_header(params)),
        "eth_getCode" | "eth_call" => {
            if !names_head_pin(params) {
                let refusal = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32_000,
                        "message": format!(
                            "stub holds no canonical block {}",
                            params.get(1).unwrap_or(&serde_json::Value::Null)
                        ),
                    },
                });
                return write_rpc_response(stream, &refusal);
            }
            if method == "eth_getCode" {
                Answer::Result(serde_json::json!(TARGET_CODE))
            } else {
                activation_call(params, market_name)
            }
        }
        _ => Answer::Error(-32_601, "method not found"),
    };
    let response = match answer {
        Answer::Result(result) => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Answer::Error(code, message) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }),
    };
    write_rpc_response(stream, &response)
}

fn write_rpc_response(stream: &mut TcpStream, response: &serde_json::Value) -> std::io::Result<()> {
    let body = response.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len(),
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

#[test]
fn only_ethereum_mainnet_has_an_aave_deployment() {
    let deployment = resolve_aave_deployment(1).unwrap();
    assert_eq!(
        deployment.pool_address_provider.to_checksum(None),
        "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e"
    );
    assert_eq!(
        deployment.gho_token_address.to_checksum(None),
        "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f"
    );
    assert!(matches!(
        resolve_aave_deployment(8453),
        Err(CliError::UnknownDeployment { .. })
    ));
}

#[test]
fn deactivate_without_a_market_reports_no_entry() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let outcome = run_aave(
        AaveCommand::Deactivate {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(matches!(
        outcome.report(),
        Some(degenbot_cli_core::CommandReport::Aave(
            AaveReport::Deactivated {
                outcome: DeactivateOutcome::NoEntry,
                ..
            }
        ))
    ));
}

#[test]
fn deactivate_flips_active_and_reports_already_inactive_silently() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
    let e = MapEnv::new(BTreeMap::new());
    let outcome = run_aave(
        AaveCommand::Deactivate {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(matches!(
        outcome.report(),
        Some(degenbot_cli_core::CommandReport::Aave(
            AaveReport::Deactivated {
                outcome: DeactivateOutcome::Deactivated,
                ..
            }
        ))
    ));
    let conn = rusqlite::Connection::open(&db).unwrap();
    let active: bool = conn
        .query_row("SELECT active FROM aave_v3_markets WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(!active);

    let again = run_aave(
        AaveCommand::Deactivate {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
        },
        &db,
        &e,
    );
    let report = again.report().unwrap();
    assert!(matches!(
        report,
        degenbot_cli_core::CommandReport::Aave(AaveReport::Deactivated {
            outcome: DeactivateOutcome::AlreadyDeactivated,
            ..
        })
    ));
    assert!(
        report.render_lines().is_empty(),
        "already-inactive is silent"
    );
}

#[test]
fn position_show_rejects_an_invalid_address() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let outcome = run_aave(
        AaveCommand::PositionShow {
            address: "nope".to_string(),
            market: "Aave Ethereum Market".to_string(),
            chain_id: 1,
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert_eq!(outcome.error().unwrap().message(), "Invalid address: nope");
}

#[test]
fn position_show_reports_missing_market_and_missing_user() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = MapEnv::new(BTreeMap::new());
    let no_market = run_aave(
        AaveCommand::PositionShow {
            address: USER_ADDRESS.to_string(),
            market: "Aave Ethereum Market".to_string(),
            chain_id: 1,
        },
        &db,
        &e,
    );
    assert!(matches!(
        no_market.report(),
        Some(degenbot_cli_core::CommandReport::Aave(
            AaveReport::PositionNoMarket { .. }
        ))
    ));

    seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
    let no_user = run_aave(
        AaveCommand::PositionShow {
            address: USER_ADDRESS.to_string(),
            market: "Aave Ethereum Market".to_string(),
            chain_id: 1,
        },
        &db,
        &e,
    );
    assert!(matches!(
        no_user.report(),
        Some(degenbot_cli_core::CommandReport::Aave(
            AaveReport::PositionNoUser { .. }
        ))
    ));
}

#[test]
fn position_show_reads_the_scalar_market_user_and_position_rows() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
    seed_user(&db, 1, 1);
    seed_positions(&db);
    let e = MapEnv::new(BTreeMap::new());
    let outcome = run_aave(
        AaveCommand::PositionShow {
            address: USER_ADDRESS.to_string(),
            market: "Aave Ethereum Market".to_string(),
            chain_id: 1,
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(degenbot_cli_core::CommandReport::Aave(AaveReport::Position {
        user_address,
        collateral,
        debt,
        ..
    })) = outcome.report()
    else {
        panic!("expected Position, got {:?}", outcome.report());
    };
    assert_eq!(user_address, &checksum(USER_ADDRESS));
    assert_eq!(collateral.len(), 1);
    assert_eq!(collateral[0].symbol, "USDC");
    assert_eq!(collateral[0].balance.to_string(), "1000");
    assert_eq!(debt.len(), 1);
    assert_eq!(debt[0].balance.to_string(), "500");
}

#[test]
fn update_without_active_markets_is_a_typed_failure() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let e = env_with_rpc();
    let outcome = run_aave(update_command(Some("latest"), false), &db, &e);
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::NoActiveAaveMarkets)
    ));
}

#[test]
fn update_resolves_its_target_through_the_chain_before_the_run() {
    // A bare tag and an absent `--to-block` are both resolved by the arm, so
    // an unusable endpoint fails at target resolution instead of handing the
    // core a "chain tip" target. The default request observes the finalized
    // watermark first (that is the bound it selects with), the bare tag reads
    // its own block first.
    for (to_block, finalized_first) in [(None, true), (Some("latest"), false)] {
        let dir = TempDir::new().unwrap();
        let db = write_db(dir.path());
        seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
        let outcome = run_aave(update_command(to_block, true), &db, &env_with_rpc());
        let expected = if finalized_first {
            ExitCode::TempFail
        } else {
            ExitCode::Failure
        };
        assert_eq!(
            outcome.exit_code, expected,
            "{to_block:?} must fail at resolution with its own disposition"
        );
        match outcome.error() {
            Some(CliError::FinalizedObservationFailed(_)) if finalized_first => {}
            Some(CliError::BlockResolution(_)) if !finalized_first => {}
            other => panic!("{to_block:?}: unexpected failure {other:?}"),
        }
    }
}

#[test]
fn update_dry_run_previews_without_a_core_call() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
    let e = env_with_rpc();
    let outcome = run_aave(update_command(Some("1000"), true), &db, &e);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(degenbot_cli_core::CommandReport::Aave(AaveReport::Updated { entries })) =
        outcome.report()
    else {
        panic!("expected Updated, got {:?}", outcome.report());
    };
    assert_eq!(entries.len(), 1);
    assert!(matches!(
        entries[0].outcome,
        AaveUpdateOutcome::DryRun {
            last_update_block: 100,
            to_block: 1000
        }
    ));
    assert!(entries[0].market_name.contains("Aave Ethereum Market"));
}

#[test]
fn update_skips_a_market_needing_bootstrap() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, None);
    let e = env_with_rpc();
    let outcome = run_aave(update_command(Some("1000"), false), &db, &e);
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(degenbot_cli_core::CommandReport::Aave(AaveReport::Updated { entries })) =
        outcome.report()
    else {
        panic!("expected Updated, got {:?}", outcome.report());
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].outcome, AaveUpdateOutcome::NeedsBootstrap);
}

const UNKNOWN_MARKET: &str = "No Such Aave Market";

/// A market another writer holds refuses BOTH arms before either's first chain
/// read: the CLI is one of the writers the market's fences exclude, never a
/// path around it. The holder is a run's projection writer guard — its shared
/// global participation excludes the reset's exclusive maintenance hold, and
/// its scope fence excludes the update run's own acquisition.
#[test]
fn the_cli_refuses_a_market_another_writer_holds() {
    use degenbot_db::sync::{ProjectionId, ProjectionWriterGuard};

    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(26_130_445));
    seed_user(&db, 1, 1);
    let projection = ProjectionId::aave_market(&db, 1).unwrap();
    let holder = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();
    // Both arms build a transport (no I/O) before taking their fences; the
    // refusal lands before the arm's first chain read, so the endpoint here
    // never answering is immaterial.
    let e = env_with_rpc();

    let reset = run_aave(
        AaveCommand::Reset {
            chain_id: 1,
            market_name: None,
            dry_run: false,
        },
        &db,
        &e,
    );
    assert_eq!(reset.exit_code, ExitCode::TempFail);
    assert!(
        matches!(
            reset.error(),
            Some(CliError::AaveMarketMidUpdate { market_id: 1, .. })
        ),
        "got {:?}",
        reset.error()
    );

    let update = run_aave(update_command(Some("1000"), false), &db, &e);
    assert_eq!(
        update.exit_code,
        ExitCode::TempFail,
        "a writer another process holds is retryable, not a diagnosis"
    );
    assert_eq!(update.exit_code.code(), 75);
    assert!(
        matches!(
            update.error(),
            Some(CliError::AaveMarketMidUpdate { market_id: 1, .. })
        ),
        "got {:?}",
        update.error()
    );

    // The refusal wrote nothing: the warm market's user row is still there.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let users: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(users, 1, "a refused writer never touched the market");
    drop(holder);
}

#[test]
fn reset_refuses_an_unknown_market_without_touching_data() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
    let e = MapEnv::new(BTreeMap::new());
    let outcome = run_aave(
        AaveCommand::Reset {
            chain_id: 1,
            market_name: Some(UNKNOWN_MARKET.to_string()),
            dry_run: true,
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::UnknownAaveMarket { .. })
    ));
    let message = outcome.error().unwrap().message();
    assert!(message.contains(UNKNOWN_MARKET), "{message}");

    // No name given: the refusal still names the shipped deployment's market,
    // so the aggregate's `None` keeps the arm's answer text.
    let other = TempDir::new().unwrap();
    let empty = write_db(other.path());
    let outcome = run_aave(
        AaveCommand::Reset {
            chain_id: 1,
            market_name: None,
            dry_run: true,
        },
        &empty,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(matches!(
        outcome.error(),
        Some(CliError::UnknownAaveMarket { .. })
    ));
    let message = outcome.error().unwrap().message();
    assert!(message.contains("Aave Ethereum Market"), "{message}");
}

/// `aave reset` is the clear a `ResetRequired` record declares, so the console
/// writes that acknowledgement in the reset's own transaction and prints the
/// version it pinned; the market carries no other command's clear.
#[test]
fn reset_acknowledges_a_reset_required_record_and_prints_the_cleared_version() {
    use degenbot_db::aave_lifecycle::AaveResetClearOutcome;

    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(26_130_445));
    seed_user(&db, 1, 1);
    seed_positions(&db);
    let stopped = reset_required_record(&db, 1);

    let stub = ResetRpcStub::spawn("Aave Ethereum Market");
    let e = env_with_rpc_url(&stub.url);
    let outcome = run_aave(
        AaveCommand::Reset {
            chain_id: 1,
            market_name: None,
            dry_run: false,
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(degenbot_cli_core::CommandReport::Aave(AaveReport::Reset { reinit, .. })) =
        outcome.report()
    else {
        panic!("expected Reset, got {:?}", outcome.report());
    };
    let cleared_version = stopped.record_version + 1;
    assert_eq!(
        reinit.as_ref().unwrap().clear,
        AaveResetClearOutcome::Acknowledged {
            record_version: cleared_version,
        }
    );
    let lines = outcome.report().unwrap().render_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&format!("acknowledged record version {cleared_version}"))),
        "{lines:?}"
    );

    let cleared = stored_run_record(&db, 1);
    assert_eq!(cleared.record_version, cleared_version);
    assert!(
        cleared.clear_satisfied(),
        "the console's reset writes the clear its record declares"
    );
}

#[test]
fn reset_dry_run_prints_the_plan_without_deleting() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
    seed_user(&db, 1, 1);
    seed_positions(&db);
    let e = MapEnv::new(BTreeMap::new());
    let outcome = run_aave(
        AaveCommand::Reset {
            chain_id: 1,
            market_name: None,
            dry_run: true,
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(degenbot_cli_core::CommandReport::Aave(AaveReport::Reset {
        market_id,
        counts,
        dry_run,
        reinit,
        ..
    })) = outcome.report()
    else {
        panic!("expected Reset, got {:?}", outcome.report());
    };
    assert_eq!(*market_id, 1);
    assert!(*dry_run);
    assert!(reinit.is_none(), "a preview never re-initializes");
    let by_table = |t: &str| counts.iter().find(|c| c.table == t).unwrap().rows;
    assert_eq!(by_table("aave_v3_collateral_positions"), 1);
    assert_eq!(by_table("aave_v3_debt_positions"), 1);
    assert_eq!(by_table("aave_v3_users"), 1);
    // The preview's plan IS the coherent aggregate's: one door answers the market
    // row and the counts a purge of THAT market removes, in one snapshot, so the
    // arm cannot print one market's counts under another market's identity.
    let (handle, _state) =
        degenbot_db::AaveUpdaterDb::open_read_only(&db).expect("the plan's read handle");
    let plan = handle
        .purge_plan(1, "Aave Ethereum Market")
        .expect("the plan resolves")
        .expect("the seeded market has a plan");
    assert_eq!(plan.market().id, *market_id);
    assert_eq!(
        plan.counts(),
        counts.as_slice(),
        "the preview prints the aggregate's counts"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let users: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(users, 1);
    let lines = outcome.report().unwrap().render_lines();
    assert!(
        lines.iter().any(|l| l.contains("aave_v3_users: 1 row(s)")),
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l.contains("Dry run")), "{lines:?}");
}

/// The synced line states the branch the run started from and the one it
/// stopped at: a catch-up that committed a chunk before its cancel is a real
/// range, so the operator reads progress rather than one position twice.
#[test]
fn a_synced_report_renders_the_branch_it_started_from_and_the_one_it_stopped_at() {
    let report = AaveReport::Synced {
        chain_id: 1,
        market_id: 1,
        market_name: String::from("Aave Ethereum Market"),
        from_block: Some(120),
        to_block: Some(122),
        chunks_committed: 1,
        total_events_applied: 0,
        checkpoints: Vec::new(),
        outcome: StopReason::AdministrativeStop,
    };
    let line = report
        .render_lines()
        .first()
        .cloned()
        .expect("the synced report renders one line");
    assert!(
        line.contains("continuous sync from 120 to 122 in 1 chunks"),
        "{line}"
    );
}

/// A cold-boot catch-up that never held a starting branch position says so, and
/// still states the position it stopped at.
#[test]
fn a_synced_report_with_no_starting_branch_renders_the_position_it_stopped_at() {
    let report = AaveReport::Synced {
        chain_id: 1,
        market_id: 1,
        market_name: String::from("Aave Ethereum Market"),
        from_block: None,
        to_block: Some(122),
        chunks_committed: 2,
        total_events_applied: 0,
        checkpoints: Vec::new(),
        outcome: StopReason::AdministrativeStop,
    };
    let line = report
        .render_lines()
        .first()
        .cloned()
        .expect("the synced report renders one line");
    assert!(
        line.contains("continuous sync from no block to 122 in 2 chunks"),
        "{line}"
    );
}

#[test]
fn reset_reinits_through_the_activate_seam_without_an_update() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(26_130_445));
    seed_user(&db, 1, 1);
    seed_positions(&db);
    // The module's re-seed reads the on-chain market name through the
    // activation RPC, and the arm builds its provider from the configured RPC
    // URL — so the stub must answer it (a name that keyed another row would be
    // refused, and a dead endpoint would fail the arm).
    let stub = ResetRpcStub::spawn("Aave Ethereum Market");
    let e = env_with_rpc_url(&stub.url);
    let outcome = run_aave(
        AaveCommand::Reset {
            chain_id: 1,
            market_name: None,
            dry_run: false,
        },
        &db,
        &e,
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    let Some(degenbot_cli_core::CommandReport::Aave(AaveReport::Reset {
        market_id,
        counts,
        dry_run,
        reinit,
        ..
    })) = outcome.report()
    else {
        panic!("expected Reset, got {:?}", outcome.report());
    };
    assert_eq!(*market_id, 1);
    assert!(!*dry_run);
    let reinit = reinit.as_ref().unwrap();
    assert!(reinit.market_activated);
    assert!(reinit.contract_row_present);
    assert_eq!(
        reinit.last_update_block,
        Some(16_291_070),
        "the cursor sits at the bootstrap block, not the pre-reset cursor"
    );
    assert_eq!(
        reinit.clear,
        degenbot_db::aave_lifecycle::AaveResetClearOutcome::NoRecord,
        "a market that never ran owes no acknowledgement, and the reset fabricates none"
    );
    let by_table = |t: &str| counts.iter().find(|c| c.table == t).unwrap().rows;
    assert_eq!(by_table("aave_v3_collateral_positions"), 1);
    assert_eq!(by_table("aave_v3_debt_positions"), 1);
    assert_eq!(by_table("aave_v3_users"), 1);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let users: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(users, 0, "the reset purged the users");
    let active: i64 = conn
        .query_row("SELECT active FROM aave_v3_markets WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(active, 1, "the re-init re-activated the market row");
    let stamp: Option<i64> = conn
        .query_row(
            "SELECT last_update_block FROM aave_v3_markets WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stamp, Some(16_291_070));
    let ap_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_contracts \
             WHERE market_id = 1 AND name = 'POOL_ADDRESS_PROVIDER'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ap_rows, 1, "the re-init ensured the address-provider row");
    let lines = outcome.report().unwrap().render_lines();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("re-initialized via the activate seam")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("no updater run record to clear")),
        "{lines:?}"
    );
}

/// A warm market row claiming `origin`, stamped so the update arm does not
/// skip it as needing bootstrap. The claim is what the run's own startup reads
/// before any chain observation.
fn seed_market_claiming(path: &Path, origin: &str, block: i64) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO aave_v3_markets \
         (id, chain_id, name, active, last_update_block, cursor_origin) \
         VALUES (1, 1, 'Aave Ethereum Market', 1, ?1, ?2)",
        rusqlite::params![block, origin],
    )
    .unwrap();
}

/// A stopped run record admitted under `target_spec`: the registry's own doors,
/// as the driver writes them on its terminal epilogue.
fn stopped_record(
    path: &Path,
    market_id: i64,
    reason: degenbot_db::sync::StopReason,
    target_spec: &str,
) -> degenbot_db::sync::RunRecord {
    use degenbot_db::sync::{
        Mode, ProjectionId, ProjectionWriterGuard, RunOutcome, RunRegistry, RunStart,
    };

    let projection = ProjectionId::aave_market(path, market_id).unwrap();
    let registry = RunRegistry::new(path).unwrap();
    let guard = ProjectionWriterGuard::acquire(path, std::slice::from_ref(&projection)).unwrap();
    let mut conn = rusqlite::Connection::open(path).unwrap();
    let started = registry
        .start(
            &mut conn,
            &guard,
            RunStart {
                mode: Mode::Backfill,
                target_spec: Some(target_spec.to_string()),
                family: Some("aave-backfill".to_string()),
                pending_action_resolved: false,
                now_ms: 1_000,
            },
        )
        .unwrap();
    registry
        .stop(
            &mut conn,
            &started,
            RunOutcome {
                reason,
                last_error: None,
            },
            2_000,
        )
        .unwrap()[0]
        .clone()
}

/// A stopped run exits the disposition its record carries, never success: a
/// continuous cursor is a mode selection only a person makes, so the console
/// exits `EX_USAGE` and the record says `OperatorActionRequired`.
#[test]
fn a_stopped_run_exits_its_recorded_disposition() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market_claiming(&db, "continuous", 16_130_445);

    let outcome = run_aave(update_command(Some("1000"), false), &db, &env_with_rpc());
    assert_eq!(
        outcome.exit_code,
        ExitCode::Usage,
        "a mode mismatch is the operator's selection, not a diagnosis: {:?}",
        outcome.error()
    );
    assert_eq!(outcome.exit_code.code(), 64);
    assert_ne!(outcome.exit_code, ExitCode::Success);
    let message = outcome.error().unwrap().message();
    assert!(message.contains("continuous"), "{message}");

    let record = stored_run_record(&db, 1);
    assert_eq!(
        record.disposition,
        degenbot_db::sync::TerminalDisposition::OperatorActionRequired
    );
    assert_eq!(
        record.stop_reason,
        Some(degenbot_db::sync::StopReason::ModeMismatch)
    );
    assert_eq!(market_stamp(&db), 16_130_445, "nothing advanced");
}

/// An ambiguous stored origin stops the run as `ResetRequired`: the console exits
/// `EX_UNAVAILABLE`, the code the record's `InterventionRequired` disposition names.
#[test]
fn a_run_that_requires_a_reset_exits_unavailable() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market_claiming(&db, "unknown", 16_130_445);

    let outcome = run_aave(update_command(Some("1000"), false), &db, &env_with_rpc());
    assert_eq!(
        outcome.exit_code,
        ExitCode::Unavailable,
        "got {:?}",
        outcome.error()
    );
    assert_eq!(outcome.exit_code.code(), 69);
    let message = outcome.error().unwrap().message();
    assert!(message.contains("reset"), "{message}");

    let record = stored_run_record(&db, 1);
    assert_eq!(
        record.disposition,
        degenbot_db::sync::TerminalDisposition::InterventionRequired
    );
    assert_eq!(
        record.stop_reason,
        Some(degenbot_db::sync::StopReason::ResetRequired)
    );
}

/// A record whose `InterventionRequired` disposition has no acknowledgement
/// refuses admission: `EX_UNAVAILABLE` names the clear the operator must run.
#[test]
fn a_record_awaiting_its_declared_clear_exits_unavailable() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_cold_boot_market(&db);
    reset_required_record(&db, 1);

    let outcome = run_aave(update_command(Some("1000"), false), &db, &env_with_rpc());
    assert_eq!(
        outcome.exit_code,
        ExitCode::Unavailable,
        "got {:?}",
        outcome.error()
    );
    match outcome.error() {
        Some(CliError::Sync(degenbot_db::sync::SyncError::ClearRequired {
            projection,
            declared,
        })) => {
            assert_eq!(projection, "aave-market:1");
            assert_eq!(*declared, degenbot_db::sync::DeclaredClear::AaveReset);
        }
        other => panic!("expected ClearRequired, got {other:?}"),
    }
    let message = outcome.error().unwrap().message();
    assert!(message.contains("aave reset"), "{message}");
}

/// A repeat request the record's pending `OperatorActionRequired` disposition still
/// refuses exits `EX_USAGE`, and the message names the CURRENT request rather than
/// leaving the operator to guess which spec was judged.
#[test]
fn an_ineligible_preview_exits_operator_action_with_the_current_spec() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_cold_boot_market(&db);
    stopped_record(&db, 1, degenbot_db::sync::StopReason::ModeMismatch, "1000");

    let outcome = run_aave(update_command(Some("1000"), false), &db, &env_with_rpc());
    assert_eq!(
        outcome.exit_code,
        ExitCode::Usage,
        "a pending action is the operator's call: {:?}",
        outcome.error()
    );
    assert_eq!(outcome.exit_code.code(), 64);
    match outcome.error() {
        Some(CliError::OperatorActionPending {
            projection,
            pending,
            request,
        }) => {
            assert_eq!(projection, "aave-market:1");
            assert_eq!(*pending, degenbot_db::sync::PendingAction::ModeSelection);
            assert_eq!(request.as_deref(), Some("1000"));
        }
        other => panic!("expected OperatorActionPending, got {other:?}"),
    }
    let message = outcome.error().unwrap().message();
    assert!(message.contains("1000"), "{message}");
}

fn update_command(to_block: Option<&str>, dry_run: bool) -> AaveCommand {
    AaveCommand::Update {
        chunk_size: 10_000,
        max_block_range: 10_000,
        to_block: to_block.map(ToString::to_string),
        verify_chunk: true,
        verify_all: false,
        verify_all_interval: 1_000_000,
        stop_after_one_chunk: false,
        dry_run,
        enable_backup: false,
    }
}

/// A market stamped with the cursor triple the forward driver reads: a cold-boot
/// row (no terminal hash) at the shipped deployment block, which is the shape
/// activation and `aave reset` leave. The deployment stamp is the "activated
/// here" marker the run start ignores, not a completeness claim.
fn seed_cold_boot_market(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO aave_v3_markets \
         (id, chain_id, name, active, last_update_block, cursor_origin) \
         VALUES (1, 1, 'Aave Ethereum Market', 1, 16_291_070, 'cold_boot')",
        [],
    )
    .unwrap();
}

fn market_stamp(path: &Path) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(
        "SELECT last_update_block FROM aave_v3_markets WHERE id = 1",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// The live update path takes the driver's OWN projection fence and no other:
/// the run is admitted, records its own terminal disposition, and fails only at
/// its first chain read — the run-scoped binding's `eth_chainId` against the
/// unreachable endpoint, reported as a typed provider failure. A second
/// acquisition of that SAME fence would have refused this run as mid-update
/// before any of that, so this is the no-self-conflict proof. A second
/// identical run proves the first released the fence.
#[test]
fn the_live_update_path_takes_its_own_fence_without_conflicting_with_itself() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_cold_boot_market(&db);
    let env = env_with_rpc();

    for attempt in 1..=2 {
        let outcome = run_aave(update_command(Some("1000"), false), &db, &env);
        assert_eq!(
            outcome.exit_code,
            ExitCode::TempFail,
            "attempt {attempt}: an exhausted observation is retryable: {:?}",
            outcome.error()
        );
        assert!(
            matches!(
                outcome.error(),
                Some(CliError::AaveUpdate(RunError::Provider(_)))
            ),
            "attempt {attempt}: the run fails at its first chain read — the run-scoped \
             binding's eth_chainId against an unreachable endpoint — as a typed provider \
             failure, not at a self-held fence: {:?}",
            outcome.error()
        );
        assert!(
            !matches!(outcome.error(), Some(CliError::AaveMarketMidUpdate { .. })),
            "attempt {attempt}: the run never refuses itself as mid-update: {:?}",
            outcome.error()
        );
    }

    // The admitted run recorded the backfill mode and its own stop reason: the
    // registry only mirrors a run that held the projection fence, and an
    // unreachable endpoint's chain read is an exhausted observation.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let (mode, reason): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT mode, stop_reason FROM updater_run_registry \
             WHERE projection_key = 'aave-market:1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(mode.as_deref(), Some("backfill"));
    assert_eq!(reason.as_deref(), Some("observation_exhausted"));
    assert_eq!(market_stamp(&db), 16_291_070, "nothing advanced");
}

/// A second writer of the same market — a Rust consumer holding the projection
/// fence — is refused through the named mid-update arm, before any chunk.
#[test]
fn update_refuses_a_market_whose_projection_fence_another_writer_holds() {
    use degenbot_db::sync::{ProjectionId, ProjectionWriterGuard};

    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_cold_boot_market(&db);
    let projection = ProjectionId::aave_market(&db, 1).unwrap();
    let holder = ProjectionWriterGuard::acquire(&db, std::slice::from_ref(&projection)).unwrap();

    let outcome = run_aave(update_command(Some("1000"), false), &db, &env_with_rpc());
    assert_eq!(
        outcome.exit_code,
        ExitCode::TempFail,
        "the held fence is the retryable refusal"
    );
    match outcome.error() {
        Some(CliError::AaveMarketMidUpdate {
            market_id,
            lock_path,
        }) => {
            assert_eq!(*market_id, 1);
            assert!(
                lock_path.ends_with(".aave-market-1.lock"),
                "the refusal names the held fence: {lock_path}"
            );
        }
        other => panic!("expected AaveMarketMidUpdate, got {other:?}"),
    }
    drop(holder);
    assert_eq!(market_stamp(&db), 16_291_070, "nothing advanced");
}

#[test]
fn prompt_plans_are_none_and_exit_codes_are_ported() {
    let e = MapEnv::new(BTreeMap::new());
    let ctx = CliContext::new(&e);
    assert_eq!(
        AaveCommand::PositionShow {
            address: "x".to_string(),
            market: "m".to_string(),
            chain_id: 1,
        }
        .prompt_plan(&ctx),
        PromptPlan::None
    );
    assert_eq!(
        AaveCommand::Activate { chain_id: 1 }.prompt_plan(&ctx),
        PromptPlan::None
    );
    assert_eq!(
        ExitCode::from(&CliError::NoActiveAaveMarkets),
        ExitCode::Failure
    );
}

// ── `aave verify`: the read-only ad-hoc check (ADR-111 D13/Q31) ──────────

#[test]
fn verify_without_a_registered_market_reports_no_market() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    let outcome = run_aave(
        AaveCommand::Verify {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
            block_number: Some(100),
        },
        &db,
        &MapEnv::new(BTreeMap::new()),
    );
    assert_eq!(outcome.exit_code, ExitCode::Success);
    assert!(matches!(
        outcome.report(),
        Some(degenbot_cli_core::CommandReport::Aave(
            AaveReport::VerifyNoMarket { .. }
        ))
    ));
    let lines = outcome.report().unwrap().render_lines();
    assert!(
        lines.join("\n").contains("No Aave market"),
        "the operator sees the pair the database does not name: {lines:?}"
    );
}

#[test]
fn verify_on_a_never_committed_market_requires_a_block() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, None);
    let outcome = run_aave(
        AaveCommand::Verify {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
            block_number: None,
        },
        &db,
        &MapEnv::new(BTreeMap::new()),
    );
    assert_eq!(outcome.exit_code, ExitCode::Failure);
    assert!(outcome.report().is_none());
    let expected = ExitCode::from(&CliError::InvalidArgument(
        "market Aave Ethereum Market on chain 1 has never committed a block: pass --block to name \
         the block to verify against"
            .to_string(),
    ));
    assert_eq!(outcome.exit_code, expected);
}

#[test]
fn verify_render_names_the_green_scope_itself() {
    let report = AaveReport::Verified {
        chain_id: 1,
        market_id: 7,
        market_name: "Aave Ethereum Market".to_string(),
        block_number: 21_000_000,
        positions: 12,
        stk_aave: 3,
        gho_discount: 2,
        divergences: Vec::new(),
    };
    let lines = report.render_lines();
    assert_eq!(lines.len(), 1, "GREEN is one line: {lines:?}");
    let line = &lines[0];
    for expected in [
        "Aave Ethereum Market",
        "chain 1",
        "id 7",
        "12 scaled-token position(s)",
        "3 stkAAVE balance(s)",
        "2 GHO discount(s)",
        "match chain truth at block 21000000",
    ] {
        assert!(
            line.contains(expected),
            "{expected:?} missing from {line:?}"
        );
    }
}

#[test]
fn verify_render_names_each_divergence() {
    let divergence = degenbot_aave::verify::VerificationDivergence::GhoDiscount {
        user_id: 4,
        user_address: Address::repeat_byte(0x11),
        token_address: Address::repeat_byte(0x22),
        block_number: 100,
        expected: 1,
        actual: 2,
    };
    let report = AaveReport::Verified {
        chain_id: 1,
        market_id: 7,
        market_name: "Aave Ethereum Market".to_string(),
        block_number: 100,
        positions: 1,
        stk_aave: 0,
        gho_discount: 1,
        divergences: vec![divergence],
    };
    let lines = report.render_lines();
    assert_eq!(lines.len(), 2, "the header plus one fact: {lines:?}");
    assert!(lines[0].contains("1 divergence(s)"), "{lines:?}");
    assert!(
        lines[1].contains("gho discount") && lines[1].contains("expected=1 actual=2"),
        "the fact is named exactly: {lines:?}"
    );
}

/// The arm is READ-ONLY: a seeded market plus an unreachable endpoint fails at
/// the chain binding, and the database it opened read-only keeps every row and
/// every committed cursor it held.
#[test]
fn verify_writes_nothing_even_when_the_chain_read_fails() {
    let dir = TempDir::new().unwrap();
    let db = write_db(dir.path());
    seed_market(&db, 1, "Aave Ethereum Market", true, Some(100));
    let before = market_rows_and_cursor(&db);
    let outcome = run_aave(
        AaveCommand::Verify {
            chain_id: 1,
            market_name: "Aave Ethereum Market".to_string(),
            block_number: Some(100),
        },
        &db,
        &env_with_rpc(),
    );
    assert_ne!(outcome.exit_code, ExitCode::Success);
    assert!(outcome.report().is_none());
    assert_eq!(
        market_rows_and_cursor(&db),
        before,
        "the verify arm never writes: the market row and its cursor survive the failed read"
    );
}

/// The market rows and the committed cursors a verify arm must leave untouched.
fn market_rows_and_cursor(path: &Path) -> (i64, Option<i64>) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM aave_v3_markets", [], |r| r.get(0))
        .unwrap();
    let cursor: Option<i64> = conn
        .query_row(
            "SELECT last_update_block FROM aave_v3_markets WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    (rows, cursor)
}
