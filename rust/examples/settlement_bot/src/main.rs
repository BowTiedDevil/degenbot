// The driver has no panic/unwrap surfaces; keep only the lint expectation
// the operator binary actually triggers (stdout diagnostics),
// mirroring rust/crates/facade/degenbot/examples/standalone_consumer.rs.
#![expect(
    clippy::print_stdout,
    reason = "standalone-driver binary whose boot/config/ledger diagnostics are read by the operator"
)]
#![expect(
    dead_code,
    reason = "the Gap-G3 pipeline modules ship the full driver stage surface (claims/retry/ledger               classification + the smoke-gated live registration arms); the default offline boot and               the #[cfg(test)] suite exercise different subsets of it"
)]

//! Rust-owned settlement-arbitrage bot — the pure-Rust parity twin of the
//! Python driver (`examples/eth_settlement_arbitrage_v2_v3_v4_rust.py` +
//! `src/degenbot/runner/*`).
//!
//! This binary is the end-to-end consumer-parity test of
//! `docs/architecture/rust-settlement-bot-parity.md`: it depends ONLY on
//! the umbrella `degenbot` crate (the `cargo add degenbot` experience), so
//! every surface the Python driver reaches but a Rust consumer cannot is a
//! compile wall here — recorded as a numbered gap in the ledger.
//!
//! Ledger rows 1–5 (CLI, driver config, RPC-URI cascade, DB path,
//! snapshot-load boot slice) are driven directly; rows 6–8 (the engine
//! handshake, the session event stream, and path registration) go through the
//! public `degenbot::EngineDriver` (ADR-050 as amended by ADR-093 / Gap G1):
//! `claim_consumer` (the one ordered stream plus its claim) → `connect` (the
//! handshake and first complete block) → `run(claim)` (the driver owns the
//! `S+1..W` auto-backfill) → `close` (the total, idempotent teardown). The
//! consume loop itself is the core's `SessionConsumer` (ADR-093 D6). The G3
//! registration pipeline is
//! driver-side; Gap G4's `consume`/`dispatch`/`submission` modules mirror rows
//! 15–18, and Gap G5's `session_watch` (the typed end-state verdict ranking
//! over the core session-end detection facts) and `operator_channel` (the
//! `--operator-socket` JSON-lines channel; row 19/20) cover the operator rows.
//! The live handshake is gated behind `SMOKE_RPC_URL` so the example
//! stays CI-runnable; without it (or with `--smoke-offline`) it stops after the
//! parity-ledger print. Once live registration completes the arm enters the
//! RSP-10 run-until-shutdown phase (`run_loop`,) — the
//! `BotRunner.run` main-loop shape: consumer + watch + operator channel stay
//! alive until SIGINT or the bounded `DEGENBOT_SMOKE_MAX_SECS` window, with
//! per-block heartbeats for observation runs. `--operator-inert` (with `--operator-socket`) is the
//! documented RPC-free operator-serve mode for the wire integration check.
//!
//! Parity sources (constants + error semantics mirrored byte-for-byte):
//!   - `src/degenbot/runner/cli.py`       — CLI flags
//!   - `src/degenbot/runner/config.py`    — `ArbitrageConfig.build`
//!   - `src/degenbot/runner/identity.py`  — deployment addresses, dry-run
//!     placeholders, and the published-key manifest this example mirrors
//!
//! The node-endpoint and database-path cascades are NOT mirrored here: they
//! resolve through `degenbot::config`'s capability-scoped resolvers over the
//! one operator file + environment (ADR-062), the same four-layer path the
//! console and the Python driver read.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use degenbot::core::address_utils::to_checksum_address_str;
use degenbot::core::fee_percentiles::{P10_INDEX, P50_INDEX, PRIORITY_FEE_PERCENTILES};
use degenbot::core::retry::RetryPolicy;

mod consume;
mod discovery;
mod dispatch;
mod live;
mod operator_channel;
mod permutation;
mod pipeline;
mod progress;
mod run_loop;
mod session_watch;
mod submission;
mod telemetry;

use crate::discovery::{build_graph, DiscoveryParams, NATIVE_CURRENCY};
use crate::permutation::parse_permutation_filter;
use crate::pipeline::run_offline;
use degenbot::pathfinding::PoolKind;

/// The settled arbitration chain for this driver (Ethereum mainnet),
/// mirroring `ArbitrageConfig.build(chain_id=1)`.
const CHAIN_ID: u64 = 1;

// ── Driver-config defaults (identity mirrored from runner/identity.py) ────

const FEE_HISTORY_WINDOW: u64 = 10;
const TARGET_PROFIT_RATIO: f64 = 1.25;
const BLOCKS_BEFORE_NONCE_EXPIRES: u64 = 5;
const MAX_SIMULATE_CONCURRENT: u64 = 50;
const AGE_DECAY_CONSTANT: f64 = 0.25;
const PATH_SUPPRESS_THRESHOLD: u64 = 10;
const PATH_SUPPRESS_RETRY_INTERVAL: u64 = 100;

/// `WETH_ADDRESS` (runner/identity.py) — Ethereum mainnet wrapped native.
const WETH_ADDRESS: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";

/// `UNISWAP_V4_POOL_MANAGER_ADDRESS` (runner/identity.py).
const UNISWAP_V4_POOL_MANAGER_ADDRESS: &str = "0x000000000004444c5dc75cB358380D2e3De08A90";

// Deployment identity is an independent parity mirror, not a core re-export:
// a `cargo add degenbot` consumer deploys its own executor, so the core does
// not own one deployment's defaults. The Python home is
// `src/degenbot/runner/identity.py`; a change there must change here to keep
// the parity twin faithful, and the Python side pins the mirror in
// `tests/arbitrage/test_published_operator_keys_single_home.py`. If this
// example stops being a parity twin, delete these defaults rather than extend
// the mirror.
const DEFAULT_EXECUTOR_ADDRESS: &str = "0x543C7eF4F2368a9411c94A055e7236E6Dc6f99D5";
const DEFAULT_INJECTED_ADDRESS: &str = "0x0D6d4c3cF3BD3b769De1821f2BE0d7d99913E4F1";
const DEFAULT_EXECUTOR_OWNER: &str = "0x9C56a29c7231974c269E24F9FB3c29203039089E";

/// Dry-run operator placeholders (runner/identity.py): Anvil account-0 — a
/// valid secp256k1 key that never signs; the not-yet-wired submit leaf (G4,
///) must keep the same never-sign guarantee.
const DRY_RUN_OPERATOR_PRIVATE_KEY: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const DRY_RUN_OPERATOR_ADDRESS: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

/// The private-key manifest the repository publishes, embedded from its one
/// declared home so the Rust parity example and the Python driver cannot
/// drift. Live mode refuses any key it names (`runner/identity.py`).
const PUBLISHED_OPERATOR_PRIVATE_KEYS: &str =
    include_str!("../../../../src/degenbot/runner/published_operator_private_keys.txt");

/// Whether `key` is one the repository publishes, compared without case.
///
/// The manifest is one 0x-prefixed key per line; blank lines and `#` comments
/// are ignored.
fn is_published_operator_private_key(key: &str) -> bool {
    PUBLISHED_OPERATOR_PRIVATE_KEYS.lines().any(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#') && line.eq_ignore_ascii_case(key)
    })
}

/// `degenbot.constants.ZERO_ADDRESS`.
const ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

// ── CLI (mirrors runner/cli.py::build_arbitrage_arg_parser) ───────────────

struct Cli {
    live: bool,
    permutation: Option<String>,
    /// `--node`, repeatable: one endpoint per transport, classified by the
    /// value's own scheme (ADR-062 D6).
    node: Vec<String>,
    operator_socket: Option<String>,
    operator_inert: bool,
    smoke_offline: bool,
}

const USAGE: &str = "usage: settlement-bot [--live] [--permutation V2-V3-V4] \
[--node URL]... [--operator-socket PATH] [--operator-inert] [--smoke-offline]";

fn parse_cli(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli {
        live: false,
        permutation: None,
        node: Vec::new(),
        operator_socket: None,
        operator_inert: false,
        smoke_offline: false,
    };
    let mut i = 0;
    while i < args.len() {
        let (flag, inline_value) = match args[i].split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (args[i].as_str(), None),
        };
        let take_value = |i: &mut usize| -> Result<String, String> {
            if let Some(v) = inline_value {
                return Ok(v);
            }
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match flag {
            "--live" => cli.live = true,
            "--permutation" => cli.permutation = Some(take_value(&mut i)?),
            "--node" => cli.node.push(take_value(&mut i)?),
            "--operator-socket" => cli.operator_socket = Some(take_value(&mut i)?),
            "--operator-inert" => cli.operator_inert = true,
            "--smoke-offline" => cli.smoke_offline = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                return Err("help".to_string());
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
        i += 1;
    }
    Ok(cli)
}

// ── Driver config (mirrors runner/config.py::ArbitrageConfig) ─────────────

struct SettlementBotConfig {
    operator_address: String,
    operator_private_key: String,
    node_http: String,
    node_ws: String,
    executor_address: String,
    executor_owner: String,
    inject_executor_code: bool,
    injected_address: String,
    fee_history_window: u64,
    fee_percentiles: [u64; 2],
    target_profit_ratio: f64,
    blocks_before_nonce_expires: u64,
    age_decay_constant: f64,
    min_priority_fee_percentile: u64,
    max_priority_fee_percentile: u64,
    path_suppress_threshold: u64,
    path_suppress_retry_interval: u64,
    permutation_filter: Option<String>,
    verification_retry_policy: RetryPolicy,
    dry_run: bool,
    executor_runtime: Option<String>,
}

fn checksum_or_empty(addr: &str) -> Result<String, String> {
    if addr.is_empty() {
        return Ok(String::new());
    }
    to_checksum_address_str(addr).map_err(|e| format!("invalid address {addr}: {e}"))
}

/// The per-transport node overrides from the repeated `--node` flag.
///
/// One `--node` per transport; the value classifies itself (ADR-062 D6). The
/// request scope (ipc > ws > http) serves construction and tx IO, the
/// subscription scope (ipc > ws) serves the engine feed, and both read the same
/// loaded operator file + environment.
fn node_overrides(cli: &Cli) -> Result<degenbot::config::NodeOverrides, String> {
    let mut overrides = degenbot::config::NodeOverrides::new();
    for raw in &cli.node {
        let transport = degenbot::config::NodeTransport::classify(raw).ok_or_else(|| {
            format!(
                "{raw:?} names no node transport; pass an http(s)://, ws(s)://, or ipc:// \
                 URL or an absolute socket path"
            )
        })?;
        overrides = overrides.with_transport(transport, raw.clone());
    }
    Ok(overrides)
}

impl SettlementBotConfig {
    /// Mirror of `ArbitrageConfig.build(live=..., permutation=...)`: same
    /// defaults, same fail-fast error strings, same cascade order. Identity is
    /// read from the loaded `driver.*` keys — the declared home whose
    /// environment layer is the launch shell's `bot.env` export.
    fn build(cli: &Cli, loaded: &degenbot::config::LoadedConfig) -> Result<Self, String> {
        // ── Operator ──
        let driver = &loaded.config.driver;
        let mut operator_address =
            checksum_or_empty(driver.operator_address.as_deref().unwrap_or_default())?;
        let mut operator_private_key = driver.operator_private_key.clone().unwrap_or_default();
        if cli.live {
            if operator_address.is_empty() || operator_private_key.is_empty() {
                return Err(
                    "operator identity must be set for live mode: driver.operator_address \
                     and driver.operator_private_key (env OPERATOR_ADDRESS / \
                     OPERATOR_PRIVATE_KEY)"
                        .to_string(),
                );
            }
            if is_published_operator_private_key(&operator_private_key) {
                return Err(
                    "driver.operator_private_key (OPERATOR_PRIVATE_KEY) is a known \
                     placeholder (the dry-run throwaway or the all-zero scalar): refusing to \
                     run live with a key the repository publishes"
                        .to_string(),
                );
            }
        } else {
            if operator_address.is_empty() {
                operator_address = DRY_RUN_OPERATOR_ADDRESS.to_string();
            }
            if operator_private_key.is_empty() {
                operator_private_key = DRY_RUN_OPERATOR_PRIVATE_KEY.to_string();
            }
        }

        // ── Node URLs (ADR-062 capability-scoped cascade) ──
        let overrides = node_overrides(cli)?;
        let node_http = degenbot::config::resolve_node_request_uri(loaded, CHAIN_ID, &overrides)
            .map_err(|e| e.to_string())?;
        let node_ws = degenbot::config::resolve_node_subscription_uri(loaded, CHAIN_ID, &overrides)
            .map_err(|e| e.to_string())?;

        // ── Executor ──
        // A key the operator did not set falls back to this deployment's
        // constant above: the schema declares no default for one deployment's
        // addresses, so the fallback belongs to the driver applying it.
        let mut executor_address = checksum_or_empty(
            driver
                .executor_address
                .as_deref()
                .unwrap_or(DEFAULT_EXECUTOR_ADDRESS),
        )?;
        if executor_address == ZERO_ADDRESS {
            return Err(
                "driver.executor_address (EXECUTOR_CONTRACT_ADDRESS) is the zero address"
                    .to_string(),
            );
        }
        // The injection stance is a declared key; the retired bare name is
        // refused rather than re-admitted, mirroring the Python runner.
        if std::env::var_os("INJECT_EXECUTOR_CODE").is_some() {
            return Err(
                "INJECT_EXECUTOR_CODE is retired as an OS environment variable; set \
                 DEGENBOT_INJECT_EXECUTOR_CODE (typed key simulation.inject_executor_code)"
                    .to_string(),
            );
        }
        let inject_executor_code = loaded.config.simulation.inject_executor_code;
        let injected_address = checksum_or_empty(
            driver
                .injected_address
                .as_deref()
                .unwrap_or(DEFAULT_INJECTED_ADDRESS),
        )?;
        let executor_owner = checksum_or_empty(
            driver
                .executor_owner
                .as_deref()
                .unwrap_or(DEFAULT_EXECUTOR_OWNER),
        )?;
        if inject_executor_code {
            executor_address.clone_from(&injected_address);
        }
        let executor_runtime = driver
            .executor_runtime
            .as_ref()
            .map(|path| path.display().to_string());

        // The projection from the schema's declaration is the boundary: an
        // out-of-range knob in the operator file or its environment layer is
        // refused here, not at the first retry.
        let verification_retry_policy =
            degenbot::bot_core::retry_policy_from_config(&loaded.config.verify)?;

        Ok(Self {
            operator_address,
            operator_private_key,
            node_http: node_http.value,
            node_ws: node_ws.value,
            executor_address,
            executor_owner,
            inject_executor_code,
            injected_address,
            fee_history_window: FEE_HISTORY_WINDOW,
            fee_percentiles: PRIORITY_FEE_PERCENTILES,
            target_profit_ratio: TARGET_PROFIT_RATIO,
            blocks_before_nonce_expires: BLOCKS_BEFORE_NONCE_EXPIRES,
            age_decay_constant: AGE_DECAY_CONSTANT,
            min_priority_fee_percentile: PRIORITY_FEE_PERCENTILES[P10_INDEX],
            max_priority_fee_percentile: PRIORITY_FEE_PERCENTILES[P50_INDEX],
            path_suppress_threshold: PATH_SUPPRESS_THRESHOLD,
            path_suppress_retry_interval: PATH_SUPPRESS_RETRY_INTERVAL,
            permutation_filter: cli.permutation.clone(),
            verification_retry_policy,
            dry_run: !cli.live,
            executor_runtime,
        })
    }
}

// ── Parity ledger boot report ─────────────────────────────────────────────

/// Machine-checkable parity ledger rows for the boot report. The RSP-8
/// running gate  diffs these lines between the Python and Rust
/// drivers; `grep "^parity-ledger"` is the extraction contract.
fn print_parity_ledger(snapshot_seed_block: Option<u64>) {
    let s = snapshot_seed_block.map_or("None".to_string(), |s| s.to_string());
    #[rustfmt::skip]
    let rows: &[(&str, &str, &str)] = &[
        ("01-cli", "REACHABLE", "parse_cli (driver-local, mirrors runner/cli.py); one scheme-classified --node per transport (ADR-062 D6)"),
        ("02-driver-config", "DRIVER-POLICY", "build (mirrors runner/config.py)"),
        ("03-rpc-cascade", "REACHABLE", "degenbot::config::{resolve_node_request_uri,resolve_node_subscription_uri} (ADR-062 capability-scoped, file+env)"),
        ("04-db-path", "REACHABLE", "degenbot::config::resolve_database_path (+ offline.fixture_db typed key)"),
        ("05-snapshot-load", "REACHABLE", "HeldRead::open + Bot::load_snapshot_from_held_read"),
        ("06-engine-subscribe-resume", "REACHED-via-EngineDriver", "EngineDriver::connect (handshake + first complete block, stops before production) then run(claim), which owns the S+1..W auto-backfill via BlockPump::backfill_with_drain; close() is the total teardown"),
        ("07-result-batch-stream", "REACHED-via-EngineDriver", "EngineDriver::claim_consumer hands out ONE ordered SessionEvent stream (Block precedes that epoch's Batch) with its non-cloneable ConsumerClaim"),
        ("08-register-and-solve-path", "REACHED-via-EngineStages", "EngineStages::register_path / register_and_solve_path / set_path_cap (through the driver's stages() handle); the crawl reaches the same seam through Registration admission"),
        ("09-verify-lifecycles", "REACHABLE", "bot_core::{VerifyLifecycle, run_verify_lifecycle, run_registration_lifecycle} own the lifecycle with its at-most-once claim (an internal of the verify home, ZTEUTA); the outcome ledger is the core's (bot_core::registration_ledger, ZTEUTA); the bounded retry dance is the core's (bot_core::verification_retry); a driver reads its verify home with EngineDriver::verify()"),
        ("10-pool-construction", "REACHABLE", "probe_pool_type + build_v2/v3/v4/... (umbrella)"),
        ("11-discovery-db-enumeration", "REACHABLE", "degenbot::db::DegenbotDb::read_pool_chain + PoolChainReadSession::discovery_rows (degenbot-db::read_session; unobserved chain scope) + tests/discovery_read_parity.rs"),
        ("12-path-discovery-batching", "REACHABLE", "discovery.rs: graph build over G2 rows + batched lazy OwnedPathFinder (batch_size<=1 per-path; one cooperative async hop per batch)"),
        ("13-path-policy", "DRIVER-POLICY", "the RULE SET is the core's CrawlPathPolicy over the PathCompositionView pipeline.rs composes from the graph's hop facts (hop bounds 2/3); permutation.rs is the remaining driver-only input (the per-depth family filter); discovery admits every token as an intermediate hop"),
        ("14-in-process-sim", "REACHABLE", "simulate_in_process_with_db + SimulateContext"),
        ("15-dispatch-selection", "REACHABLE", "degenbot::batch_executor::BatchExecutor stage-1 assembly: typed AssemblyVerdict pre-sim policy (empty-hops / resolve-miss / payload-served / suppression / thin-margin / divergent-pool / fee-on-transfer); the batch-local payload-served set (derived per BatchWork from the payload rows) and the cross-block suppression registry (ExecutorConfig.suppression) stay DISTINCT policy inputs; dispatch.rs keeps only the seam extraction (raw_row/payload_row/batch_work)"),
        ("16-sim-fanout-submitter", "REACHABLE", "degenbot::batch_executor::SessionConsumer over BatchExecutor over degenbot::submission::SimSubmitPipeline: the consumer reads the session's ordered stream (the Block arm is the clock, the Batch arm the work), enqueues BatchWork (caps as plain counts) and drains the typed BatchOutcome record stream; bounded sim fan-out + single ordered FIFO submit lane + fail-loud raise_if_failed; consume.rs drains the records for display only"),
        ("17-fee-determination", "REACHABLE", "degenbot::arbitrage::compute_priority_fee + degenbot::rpc::{fetch_priority_fee_percentiles,provider::AlloyProvider::eth_fee_history} + degenbot::submission::fetch_fee_history + degenbot_core::eip_1559::next_base_fee"),
        ("18-live-submission", "REACHABLE", "degenbot::submission::{TxSigner,dispatch_and_submit,monitor_pending_transaction,Dispatcher,PathSuppression}; submission.rs dry-run seam never signs"),
        ("19-session-watch", "DRIVER-POLICY", "Session-end ranking is core-owned: degenbot::session_end::rank folds SessionEndObservation {SessionEndCause over EngineDriver::wait_session_end + the heartbeat stall watchdog, translated ConsumerOutcome, RegistrationOutcome} into SessionEndVerdict {PumpEnded,RegistrationFailed,WatchdogTripped} + RaiseSlot {Nothing,Registration,Consumer,SessionEnd}; session_watch.rs is the adapter (gather/retrieve/cancel-reap/render; watch-as-observer)"),
        ("20-operator-channel", "DRIVER-POLICY", "operator_channel.rs: tokio UnixListener JSON-lines add_path/discover/set+get_fleet_posture; fleet posture through degenbot::workers::posture::process_owner (reachable via the umbrella)"),
    ];
    for (row, status, note) in rows {
        println!("parity-ledger row={row} status={status} note={note}");
    }
    println!("parity-ledger snapshot-seed-block S={s}");
}

// ── main ──────────────────────────────────────────────────────────────────

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            // The Python driver logs + returns (exit 0) on config failure;
            // this driver deliberately returns failure so the RSP-8 gate can
            // fail loudly. Recorded divergence vs runner/config.py callers.
            println!("[degenbot-settlement-bot] ERROR: {msg}");
            ExitCode::FAILURE
        }
    }
}

/// The boot's candidate-pool enumeration: the chain's typed discovery rows from
/// ONE unobserved chain session.
///
/// The door's closure cannot be spelled as a method path (the session's lifetime
/// is late-bound), so the closure states the call.
#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
              closure states the call instead"
)]
fn discovered_pools(
    db_path: &Path,
    chain_id: i64,
) -> Result<Vec<degenbot::db::discovery_read::DiscoveryPoolRow>, String> {
    let (db, _schema) = degenbot::db::DegenbotDb::open(db_path)
        .map_err(|e| format!("open discovery DB {}: {e}", db_path.display()))?;
    let scope = degenbot::db::read_session::PoolChainScope::chain(db_path, chain_id)
        .map_err(|e| format!("discovery scope on {}: {e}", db_path.display()))?;
    db.read_pool_chain(&scope, |session| session.discovery_rows())
        .map_err(|e| format!("discovery enumeration from {}: {e}", db_path.display()))
}

#[expect(
    clippy::too_many_lines,
    reason = "linear boot + ledger + EngineDriver handshake driver; splitting obscures the phase order"
)]
fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = parse_cli(&args)?;

    // One layered load (ADR-062 D1): the operator file + environment +
    // declared defaults. Every driver-domain resolver below, the installed
    // typed holder the strategy keys read, and the strategy-arm gate all read
    // THIS value, so the example cannot drift from the shared cascade.
    let loaded = degenbot::config::load_process_config()
        .map_err(|e| format!("load operator config: {e}"))?;

    // Strategy-arm gate (ADR-055): this driver is the settled-block arm.
    // An inactive settlement facet refuses in both stances, and an
    // activated per-ecosystem backrun facet must boot via its hosted
    // driver, not this runner; the loaded schema is the source.
    if let Some(msg) = strategy_arm_refusal(
        loaded.config.strategy.settlement.active,
        loaded.config.strategy.mevblocker_backrun.active,
        loaded.config.strategy.txpool_backrun.active,
    ) {
        return Err(msg);
    }

    // ── Telemetry boot prelude (Gap G6,) ──
    // The Python driver boots its subscriber / OTLP / metrics stack at `_ffi`
    // import; the standalone parity twin boots the same stack here, before any
    // driver diagnostic. Telemetry failure degrades loudly but never aborts the
    // boot (logging stays up, telemetry is optional — `telemetry` module docs).
    // The binding's `Drop` flushes + shuts the OTel provider and stops the
    // scrape server on every exit path (ADR-043 section 6).
    let _telemetry_boot = telemetry::init(&loaded);

    // Operator/executor identity is read from the loaded `driver.*` keys, whose
    // environment layer is the launch shell's bot.env export — the same cascade
    // `runner/config.py::ArbitrageConfig.build` reads on the Python side.
    if let Some(p) = &cli.permutation {
        println!("[startup] Permutation filter from CLI: {p}");
    }
    if cli.live {
        println!("\n*** LIVE MODE — BOT WILL SUBMIT REAL TRANSACTIONS ***\n");
    }

    let cfg = SettlementBotConfig::build(&cli, &loaded)?;
    // Full (secret-masked) config dump — this line IS the read of every
    // driver-config field, so nothing in the struct is dead state.
    println!(
        "[degenbot-settlement-bot] rust-owned settlement bot (dry_run={}) ready; \
        operator={} operator_key=set(len={}) http={} ws={}",
        cfg.dry_run,
        cfg.operator_address,
        cfg.operator_private_key.len(),
        cfg.node_http,
        cfg.node_ws,
    );
    degenbot::op_info!(domain = pump, dry_run = cfg.dry_run, "driver config ready");
    println!(
        "[config] executor={} owner={} inject_code={} injected={} executor_runtime={:?}",
        cfg.executor_address,
        cfg.executor_owner,
        cfg.inject_executor_code,
        cfg.injected_address,
        cfg.executor_runtime,
    );
    println!(
        "[config] fee_history_window={} fee_percentiles={:?} \
        target_profit_ratio={} nonce_expires_blocks={} sim_pipeline_concurrency={} \
        age_decay={} priority_fee_percentiles=[{},{}] path_suppress=[{},{}] \
        permutation={:?}",
        cfg.fee_history_window,
        cfg.fee_percentiles,
        cfg.target_profit_ratio,
        cfg.blocks_before_nonce_expires,
        // The fan-out cap is a declared verdict value now (the conversion
        // reads it), so the boot report prints the verdict's answer.
        loaded.config.simulation.pipeline_concurrency,
        cfg.age_decay_constant,
        cfg.min_priority_fee_percentile,
        cfg.max_priority_fee_percentile,
        cfg.path_suppress_threshold,
        cfg.path_suppress_retry_interval,
        cfg.permutation_filter,
    );
    println!(
        "[config] verification_retry: max_attempts={} base_delay={} max_delay={} jitter={}",
        cfg.verification_retry_policy.max_attempts,
        cfg.verification_retry_policy.base_delay,
        cfg.verification_retry_policy.max_delay,
        cfg.verification_retry_policy.jitter,
    );

    // ── Boot slice (ledger row 5): DB snapshot load → seed block S ──
    // The Python path loads the DB snapshot eagerly inside `Bot.__init__`
    // and stashes S on the shared state before the engine connects.
    // Database path (ADR-062 D1/D4): `--database` > `DEGENBOT_DB_PATH` >
    // `database.path` > the state-home default, all through the one loaded
    // config. The `offline.fixture_db` typed key (the old DEGENBOT_FIXTURE_DB
    // seam) stays available to the fixture tests as the explicit override.
    let fixture_db = loaded
        .config
        .offline
        .fixture_db
        .as_deref()
        .and_then(Path::to_str);
    let db_path = degenbot::config::resolve_database_path(&loaded, fixture_db).value;
    let (held, _schema) = degenbot::db::HeldRead::open(&db_path)
        .map_err(|e| format!("open the held read on {}: {e}", db_path.display()))?;
    let bot = degenbot::bot_core::Bot::new(CHAIN_ID);
    // The held read owns the one frozen cut; its typed seed door reads S inside
    // it, so the stamp and every later per-pool read describe one snapshot.
    bot.load_snapshot_from_held_read(&held, CHAIN_ID)
        .map_err(|e| format!("load_snapshot_from_held_read on {}: {e}", db_path.display()))?;
    let seed_block = bot
        .state_arc()
        .read_at(degenbot::substrate::state_lock::LockSite::Core)
        .snapshot_seed_block();
    println!(
        "[boot] snapshot loaded from {} (chain {CHAIN_ID}) → S={:?}",
        db_path.display(),
        seed_block
    );
    degenbot::op_info!(domain = state, seed_block = ?seed_block, "boot: snapshot loaded");

    // ── Candidate-pool discovery (ledger row 11): the read-only enumeration
    // `build_paths.py` performs over its SQLAlchemy ORM, now reachable through
    // the umbrella (Gap G2,).
    // The call is the compile-time proof that a `cargo add degenbot` consumer
    // reaches the typed chain-discovery door; the count is the runtime witness.
    // The observed session (`observe_pool_chain`) and the held cut
    // (`HeldRead::pool_construction_input`) both take chain evidence this
    // no-node boot does not have, so the enumeration states that with the
    // explicitly named unobserved session door (`read_pool_chain`), which reads
    // the same cut and reports that it observed nothing.
    // `DEGENBOT_DISCOVERY_CHAIN_ID` is a test seam (the `DEGENBOT_FIXTURE_DB`
    // precedent): the parity fixture is chain 8453 while the driver's settled
    // chain is 1. Defaults to CHAIN_ID (the Python driver reads the chain from
    // the DB/bot, not an env var).
    let discovery_chain: i64 = match std::env::var("DEGENBOT_DISCOVERY_CHAIN_ID") {
        Ok(raw) if !raw.is_empty() => raw
            .parse::<i64>()
            .map_err(|e| format!("DEGENBOT_DISCOVERY_CHAIN_ID: {e}"))?,
        _ => i64::try_from(CHAIN_ID).map_err(|e| format!("chain id: {e}"))?,
    };
    let discovered = discovered_pools(&db_path, discovery_chain)?;
    println!(
        "[boot] discovery enumerated {} candidate pools (chain {discovery_chain}, read-only)",
        discovered.len()
    );
    degenbot::op_info!(
        domain = path,
        candidates = discovered.len(),
        chain_id = discovery_chain,
        "boot: discovery enumerated"
    );

    // ── G3 pipeline (ledger rows 9 + 12 + 13,) ──
    // 1. Permutation filter → per-depth pool-kind filter + requested kinds.
    let perms: BTreeSet<String> = cfg
        .permutation_filter
        .iter()
        .cloned()
        .collect::<BTreeSet<String>>();
    let permutation = parse_permutation_filter(&perms)?;
    let (pool_type_per_depth, requested_kinds) = permutation.as_ref().map_or_else(
        || (None, vec![PoolKind::V2, PoolKind::V3, PoolKind::V4]),
        |filter| (Some(filter.per_depth.clone()), filter.pool_kinds.clone()),
    );

    // 2. Graph build from the SAME held discovery rows (snapshot discipline).
    //    `None` admits every token as an intermediate hop, mirroring the Python
    //    driver's discovery sweep.
    let built = build_graph(&discovered, &requested_kinds, None);
    println!(
        "[g3] graph built: {} nodes, {} candidate tokens, {} requested kinds {:?}",
        built.nodes.len(),
        built.candidate_tokens.len(),
        requested_kinds.len(),
        requested_kinds
    );
    degenbot::op_info!(
        domain = path,
        nodes = built.nodes.len(),
        candidate_tokens = built.candidate_tokens.len(),
        "boot: candidate graph built"
    );

    // 3. Start/end tokens (WETH + V4 native currency), resolved from the
    //    discovered token ids (mirrors `discovery_sweep`'s start/end lists).
    let weth_lower = WETH_ADDRESS.to_lowercase();
    let native_lower = NATIVE_CURRENCY.to_string();
    let mut boundary_tokens: Vec<u64> = Vec::new();
    for addr in [&weth_lower, &native_lower] {
        if let Some(id) = built.token_id_by_lower.get(addr) {
            if !boundary_tokens.contains(id) {
                boundary_tokens.push(*id);
            }
        }
    }

    // 4. Discovery params: min_depth 2 (find_paths default), max_depth 3
    //    (`discovery_sweep`), batch size from the typed config
    //    (`pathfinding.discovery_batch_size`, env DEGENBOT_DISCOVERY_BATCH_SIZE).
    let batch_size = degenbot::config::holder::config()
        .pathfinding
        .discovery_batch_size
        .max(1);
    let params = DiscoveryParams {
        start_tokens: boundary_tokens.clone(),
        end_tokens: boundary_tokens.clone(),
        min_depth: 2,
        max_depth: Some(3),
        pool_type_per_depth: pool_type_per_depth.clone(),
        batch_size,
    };

    // 5. The pre-registration gate is the core's policy: hop bounds pinned to
    //    the discovery floor/cap, duplicate-pool guard on. Discovery admits
    //    every token as an intermediate hop, mirroring the Python driver's
    //    discovery sweep.
    let policy = degenbot::bot::crawl::CrawlPathPolicy {
        hop_bounds: degenbot::bot::crawl::HopBounds {
            min: 2,
            max: Some(3),
        },
        ..degenbot::bot::crawl::CrawlPathPolicy::default()
    };
    let retry_policy = cfg.verification_retry_policy;
    // 6. Offline-dry run: enumeration → directions → policy → candidate counts.
    let report = degenbot::runtime::get_runtime().block_on(run_offline(
        &built,
        &params,
        &policy,
        &weth_lower,
        &weth_lower,
    ));
    println!(
        "[g3] offline-dry pipeline: candidates={} path_count={} skips={} policy_rejected={} \
         direction_errors={} v4_hops={} dup={} cap={} batch_size={}",
        report.candidates,
        report.path_count,
        report.skip_count,
        report.policy_rejected,
        report.direction_errors,
        report.v4_pool_count,
        report.dup_count,
        report.capped,
        batch_size,
    );
    degenbot::op_info!(
        domain = solver,
        candidates = report.candidates,
        path_count = report.path_count,
        "g3: offline-dry pipeline complete"
    );
    if !report.skip_reasons.is_empty() {
        let breakdown: Vec<String> = report
            .skip_reasons
            .iter()
            .map(|(reason, count)| format!("{reason}={count}"))
            .collect();
        println!("[g3] skip reasons: {}", breakdown.join(", "));
    }

    print_parity_ledger(seed_block);

    // ── G5 operator channel (ledger row 20,) ──
    // A documented inert mode: serve the operator Unix socket WITHOUT RPC so
    // the wire contract is exercisable offline (the live arm needs
    // `SMOKE_RPC_URL`; this is the CI/integration test surface). The default
    // offline boot below is untouched unless `--operator-inert` is passed.
    if cli.operator_inert {
        let Some(socket_path) = cli.operator_socket.clone() else {
            return Err("--operator-inert requires --operator-socket PATH".to_string());
        };
        let ops: std::sync::Arc<dyn operator_channel::PathOps> =
            std::sync::Arc::new(operator_channel::PipelinePathOps::new(
                &discovered,
                &requested_kinds,
                &params,
                policy.clone(),
                weth_lower.clone(),
                weth_lower.clone(),
            ));
        let runtime = degenbot::runtime::get_runtime();
        return runtime.block_on(async {
            let running = operator_channel::start_operator_server(Path::new(&socket_path), ops)?;
            println!(
                "[operator] inert channel listening on {socket_path} (no RPC; Ctrl-C to stop)"
            );
            tokio::signal::ctrl_c()
                .await
                .map_err(|e| format!("ctrl_c wait: {e}"))?;
            running.close().await;
            println!("[operator] operator channel closed; socket removed");
            Ok(())
        });
    }

    if cli.operator_socket.is_some() {
        println!(
            "[operator] --operator-socket accepted; served only in the live arm or with --operator-inert (offline boot exits as before)"
        );
    }

    // ── Engine handshake (ledger rows 6–8): the public Rust-native driver ──
    // Offline by default (CI-safe): with no `SMOKE_RPC_URL`, stop after the
    // ledger print. `SMOKE_RPC_URL` (a ws:// endpoint) opts into the live
    // ritual; `--smoke-offline` forces offline even when it is set.
    let smoke_rpc = std::env::var("SMOKE_RPC_URL").ok();
    if cli.smoke_offline || smoke_rpc.is_none() {
        println!(
            "[smoke-offline] engine handshake skipped: set SMOKE_RPC_URL='ws://...' to drive \
             claim_consumer → connect → run → close (--smoke-offline forces offline)"
        );
        return Ok(());
    }
    let ws = smoke_rpc.unwrap_or_else(|| cfg.node_ws.clone());
    let http = if cfg.node_http.is_empty() {
        ws.clone()
    } else {
        cfg.node_http.clone()
    };
    let bot = std::sync::Arc::new(bot);
    // Arc: the executor's path resolver shares the driver (its registry is
    // the one path_info projection the result batch's path ids name).
    let driver = std::sync::Arc::new(degenbot::EngineDriver::new(
        std::sync::Arc::clone(&bot),
        degenbot::config::holder::config_arc(),
    ));
    // Bind the registered-path budget from the loaded schema
    // (`pathfinding.max_registered_paths`, declared default 100 000; 0 =
    // uncapped) onto the engine registry BEFORE the crawl, mirroring
    // build_paths.py's `engine.set_path_cap(MAX_REGISTERED_PATHS or None)`.
    // The cap is an engine operation, so it is set at the stage seam the
    // registry lives behind (ADR-093 D3).
    let max_paths = progress::path_cap(loaded.config.pathfinding.max_registered_paths);
    driver.stages().set_path_cap(max_paths);
    println!("[registration] path cap = {max_paths:?} (pathfinding.max_registered_paths)");
    degenbot::op_info!(domain = path, path_cap = ?max_paths, "registration: path cap bound");
    // The session's ONE event hand-off: the ordered stream and the claim that
    // proves a consumer holds it travel together, and the consumer's own
    // `resume` consumes the claim (ADR-093 D5). A second claim is refused by
    // name. The stream is NOT demultiplexed: the consumer reads both arms (the
    // clock is the `Block` arm), so there is no bridge between the engine's one
    // stream and the loop that consumes it.
    let handoff = driver
        .claim_consumer()
        .map_err(|refusal| refusal.to_string())?;
    let runtime = degenbot::runtime::get_runtime();
    let outcome = runtime.block_on(async {
        // G4 : the session consumer runs concurrently with
        // the live registration arm; `driver.close()` below ends the session and
        // closes the stream so its pending `recv()` sees end-of-stream exactly
        // once, and the consumer's own exit closes again (idempotent, ADR-093 D6).
        // G5 : the consumer beats a session-watch heartbeat per
        // batch and the watch aborts it (`WatchdogTripped`) if the loop stalls.
        let heartbeat = degenbot::session_end::Heartbeat::new();
        // The shared progress view the run-loop heartbeat reads.
        let progress = degenbot::batch_executor::SessionProgress::new();

        // ── The core batch executor (ledger rows 15 + 16; the executor
        // cut-over) ── Value-configured ONCE: the driver injects the plain
        // caps, the policy values (the cross-block suppression registry
        // stays DISTINCT from the batch-local payload-served set the
        // executor derives from each batch's payload rows), and the relay
        // posture — never choreography code. The consumer's HeartbeatSink
        // drains the Batch outcome record stream it produces.
        let provider = degenbot::rpc::provider::AlloyProvider::for_chain(
            &http,
            CHAIN_ID,
            degenbot::rpc::provider::DEFAULT_MAX_RETRIES,
        )
        .await
        .map_err(|e| format!("live construction provider from {http}: {e}"))?;
        let (executor, dispatcher) =
            build_batch_executor(&cfg, &loaded, &provider, &bot, &driver).await?;
        // G5 row 20: the operator Unix-socket channel (`--operator-socket`).
        let operator = match cli.operator_socket.as_deref() {
            Some(path) => {
                let ops: std::sync::Arc<dyn operator_channel::PathOps> =
                    std::sync::Arc::new(operator_channel::PipelinePathOps::new(
                        &discovered,
                        &requested_kinds,
                        &params,
                        policy.clone(),
                        weth_lower.clone(),
                        weth_lower.clone(),
                    ));
                let running = operator_channel::start_operator_server(Path::new(path), ops)?;
                println!("[operator] listening on {path} (G5)");
                Some(running)
            }
            None => None,
        };
        // The V4 full-map verifier targets the `PoolManager` + `PoolId` from
        // the enumerated `pool_managers` rows. `StateView` remains optional
        // scalar/bootstrap configuration and is not a full-map target.
        let verify_state_view = live::resolve_verify_state_view(&discovered);
        match verify_state_view {
            Some(view) => {
                println!("[registration] V4 verify state view = {view:#x} (from pool_managers)");
                degenbot::op_info!(
                    domain = pump,
                    state_view = format!("{view:#x}"),
                    "registration: V4 verify state view bound"
                );
            }
            None => println!(
                "[registration] no V4 StateView in the enumeration; full-map verification \
                 will use the PoolManager target"
            ),
        }
        // The verify home's configuration is NOT a lifecycle argument
        // (ADR-093 D1): this adapter configures the home directly through its
        // `config()`/`configure()` door, then makes the move. Provider
        // construction is AWAITED here — nothing parks a nested `block_on`
        // inside the session runtime.
        let verify_provider = degenbot::bot_core::build_verify_provider(&http)
            .await
            .map_err(|e| format!("verify provider from {http}: {e}"))?;
        let verify = driver.verify();
        let mut verify_config = verify.config();
        verify_config.provider = Some(verify_provider);
        if let Some(view) = verify_state_view {
            verify_config.state_view = Some(view);
        }
        verify.configure(verify_config);
        let w = driver
            .connect(&ws)
            .await
            .map_err(|e| e.to_string())?
            .link_block;
        let phase_after_start = driver.current_phase();

        // ── The session consumer (ADR-093 D5/D6): the ONE consume loop ──
        // The consumer owns `run(claim)` — production cannot start without the
        // attached-consumer proof — and it owns the block clock, the batch work,
        // the ordered lane enqueue, the loud-abort rule, the stall feed, and the
        // session close. This driver keeps only the record drain and the report.
        let mut consumer = degenbot::batch_executor::SessionConsumer::new(
            std::sync::Arc::clone(&executor),
            degenbot::batch_executor::SessionClock::new(dispatcher),
            degenbot::batch_executor::ConsumerPolicy {
                // The driver's own `close` is this session's teardown, so a
                // natural stream end is the intended end.
                allow_quiet_end: true,
                heartbeat: Some(heartbeat.clone()),
                progress: progress.clone(),
            },
        );
        consumer
            .attach(handoff, std::sync::Arc::clone(&driver))
            .map_err(|refusal| refusal.error.detail)?;
        consumer
            .resume()
            .await
            .map_err(|failure| failure.error.detail)?;
        let phase_after_resume = driver.current_phase();
        let consumer_task = tokio::spawn(consume::run_session_consumer(
            consumer,
            std::sync::Arc::clone(&executor),
        ));
        let stall_after = std::time::Duration::from_millis(
            std::env::var("SETTLEMENT_STALL_WATCHDOG_MS")
                .ok()
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(120_000),
        );
        // The watch gathers the end facts and renders; the RANKING is the
        // core's pure fold (the translated consumer outcome rides
        // `live_consumer_outcome`), and the heartbeat it watches is the
        // consumer's own stream-activity feed.
        let watch_task = tokio::spawn(session_watch::supervise_consumer(
            consumer_task,
            heartbeat.clone(),
            stall_after,
            session_watch::live_consumer_outcome,
        ));

        // ── G3 live registration arm (gated by SMOKE_RPC_URL) ──
        // Per-candidate pool build through the core `ConstructionIo`, BotState
        // registration, the ADR-022 verify lifecycle under the tokio claim
        // table + retry dance, then `register_and_solve_path`.
        // Bound to the chain this example signs for: a live node on another
        // chain is refused before the crawl reads a single pool.
        let provider = degenbot::rpc::provider::AlloyProvider::for_chain(
            &http,
            CHAIN_ID,
            degenbot::rpc::provider::DEFAULT_MAX_RETRIES,
        )
        .await
        .map_err(|e| format!("live construction provider from {http}: {e}"))?;
        let (live_db, _live_schema) = degenbot::db::DegenbotDb::open(&db_path)
            .map_err(|e| format!("open live construction DB {}: {e}", db_path.display()))?;
        let live_metadata = degenbot::db::MetadataWriter::open(&db_path)
            .map_err(|e| format!("open live metadata writer {}: {e}", db_path.display()))?;
        let io = degenbot::bot_core::ConstructionIo::new(
            std::sync::Arc::new(degenbot::bot_core::DegenbotDbConstruction::new(
                std::sync::Arc::new(live_db),
                live_metadata,
            )),
            std::sync::Arc::new(degenbot::bot_core::AlloyRpcConstruction::new(provider)),
        );
        // The verify home's retry policy is a construction value: installed once
        // here rather than carried per candidate.
        let mut verify_config = driver.verify().config();
        verify_config.retry = retry_policy;
        driver.verify().configure(verify_config);
        // Registration admission: the ONE implementation of the stage order,
        // composed from this session's capability handles. The driver reaches it
        // as an adapter — it owns no admission rule of its own.
        let profit_token = degenbot::core::address_utils::parse_address(WETH_ADDRESS)
            .map_err(|e| format!("WETH address: {e}"))?;
        let admission = degenbot::bot::crawl::RegistrationAdmission::new(
            std::sync::Arc::clone(driver.bot()),
            std::sync::Arc::new(io),
            std::sync::Arc::clone(driver.stages()),
            std::sync::Arc::clone(driver.verify()),
            driver.verify().ledger(),
            std::sync::Arc::new(degenbot::bot::crawl::BuildFlights::new()),
            std::sync::Arc::new(degenbot::bot::crawl::AdmissionSettings {
                route: live::construction_route(&discovered),
                policy: degenbot::bot::crawl::CrawlPathPolicy::default(),
                oracle: None,
                profit_token,
                snapshot_block: None,
                state_block: None,
            }),
        );
        // The tick-map seam the live crawl seeds its maps through: one tracked
        // holder of the boot's frozen cut, so every candidate reads the same
        // snapshot block S was read from.
        let holder = held
            .acquire()
            .ok_or_else(|| "the boot's held read refused a holder".to_string())?;
        let tick_maps = degenbot::substrate::held_tick_maps::HeldTickMaps::new(holder);
        // The time-throttled registration-progress summary
        // (`pathfinding.reg_progress_secs`, declared default 30s) keeps the
        // crawl visible even when path_count never crosses a 1000-boundary.
        let progress_secs =
            progress::progress_interval(loaded.config.pathfinding.reg_progress_secs)?;
        let mut reg_progress = progress::ProgressCadence::new(progress_secs);
        let live_report = live::run_live(
            &admission,
            &built,
            &params,
            &policy,
            &weth_lower,
            &weth_lower,
            Some(&tick_maps),
            &mut reg_progress,
        )
        .await;
        println!(
            "[g3-live] build+verify+register: path_count={} skips={} engine_rejects={} \
             register_fails={} v4_hops={} dup={} cap={}",
            live_report.path_count,
            live_report.skip_count,
            live_report.engine_reject_count,
            live_report.register_fail_count,
            live_report.v4_pool_count,
            live_report.dup_count,
            live_report.capped,
        );
        degenbot::op_info!(
            domain = path,
            path_count = live_report.path_count,
            skips = live_report.skip_count,
            engine_rejects = live_report.engine_reject_count,
            register_fails = live_report.register_fail_count,
            "g3: live registration arm complete"
        );

        // ── RSP-10 run-until-shutdown phase  ──
        // Registration is done; mirror `BotRunner.run`'s main loop and hold
        // the session (consumer + watch + operator channel) open until SIGINT
        // or the env-gated bounded observation window. `run_live` ran first,
        // exactly as before — this phase starts after it and is anchored to
        // its own window, independent of how long registration took.
        let max_secs = std::env::var("DEGENBOT_SMOKE_MAX_SECS")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| {
                v.parse::<u64>()
                    .map_err(|_| format!("DEGENBOT_SMOKE_MAX_SECS must be an integer, got {v:?}"))
            })
            .transpose()?;
        let run_end = run_loop::run_session_loop(
            &run_loop::RunLoopConfig::new(max_secs),
            &progress,
            async {
                // SIGINT is the BotRunner Ctrl-C path; a handler-install
                // failure (no signal driver) must not abort the session, so
                // the result is deliberately discarded.
                let _ = tokio::signal::ctrl_c().await;
            },
            |hb| {
                println!(
                    "[session] heartbeat ticks={} batches_seen={} blocks_seen={} current_block={}",
                    hb.ticks, hb.batches_seen, hb.blocks_seen, hb.current_block
                );
                degenbot::op_info!(
                    domain = pump,
                    ticks = hb.ticks,
                    batches_seen = hb.batches_seen,
                    blocks_seen = hb.blocks_seen,
                    current_block = hb.current_block,
                    "session heartbeat"
                );
            },
        )
        .await;
        println!("[session] run loop ended: {run_end:?} (max_secs={max_secs:?})");
        degenbot::op_info!(domain = pump, end = ?run_end, "session run loop ended");
        Ok::<_, String>((
            watch_task,
            (w, phase_after_start, phase_after_resume),
            operator,
        ))
    })?;
    let (watch_task, (w, phase_after_start, phase_after_resume), operator) = outcome;
    // ADR-050 D6 teardown, centralized + unit-tested in `run_loop`: stop the
    // pump first (outside the block_on — its join parks on the shared
    // runtime; the result-channel close then lets the consumer observe the
    // single end-of-stream), then close the operator channel, then join the
    // session watch/consumer. The order is never reordered.
    let watch_outcome = run_loop::teardown_session(
        || {
            // `close` is async, total and idempotent; it reports what it tore
            // down. The adapter blocks at this boundary, never inside the core
            // runtime.
            let report = runtime.block_on(driver.close());
            println!(
                "[teardown] session closed from {} (pump {:?}, crawl {:?}, stream {:?})",
                report.from, report.pump, report.crawl, report.delivery
            );
            Ok(())
        },
        || {
            if let Some(operator) = operator {
                runtime.block_on(operator.close());
                println!("[operator] operator channel closed; socket removed");
            }
            Ok(())
        },
        || {
            runtime
                .block_on(watch_task)
                .map_err(|e| format!("session watch join: {e}"))?
                .map_err(|e| format!("session watch: {e}"))
        },
    )?;
    // G5 row 19: delivery routes on the core's ONE raise slot — at most one
    // failure raises, in exactly the slot the fold chose, and the verdict
    // never re-derives precedence here.
    match watch_outcome.slot {
        session_watch::RaiseSlot::Registration => {
            return Err(format!(
                "session watch: registration failed: {}",
                watch_outcome
                    .registration_error
                    .as_deref()
                    .unwrap_or("unknown registration error")
            ));
        }
        session_watch::RaiseSlot::SessionEnd => {
            return Err(session_watch::render_session_end_failure(
                watch_outcome.cause,
                watch_outcome.consumer_outcome,
            ));
        }
        // `Nothing` is the graceful stop; `Consumer` raises the consumer's
        // own failure through the retained output retrieved below.
        session_watch::RaiseSlot::Nothing | session_watch::RaiseSlot::Consumer => {}
    }
    let report = watch_outcome
        .consumer
        .ok_or_else(|| "session watch lost the consumer output".to_string())?
        .map_err(|e| format!("result consumer join: {e}"))?
        .map_err(|e| format!("result consumer: {e}"))?;
    let consumer_report = report.consumer;
    println!(
        "[g4] result consumer: batches={} blocks={} stale={} end_of_stream={} end={:?} teardown_from={:?}",
        consumer_report.batches,
        consumer_report.blocks,
        consumer_report.stale_batches,
        consumer_report.end_of_stream,
        consumer_report.end,
        report.teardown.from,
    );
    degenbot::op_info!(
        domain = pump,
        batches = consumer_report.batches,
        blocks = consumer_report.blocks,
        stale_batches = consumer_report.stale_batches,
        end_of_stream = consumer_report.end_of_stream,
        "result consumer report"
    );
    println!(
        "[engine] EngineDriver handshake OK: W={w} phase_after_start={phase_after_start:?} \
         phase_after_resume={phase_after_resume:?}"
    );
    degenbot::op_info!(
        domain = pump,
        w,
        phase_after_start = ?phase_after_start,
        phase_after_resume = ?phase_after_resume,
        "engine handshake complete"
    );
    Ok(())
}

/// The arms the driver refuses. This driver IS the settled-block arm, so:
/// an inactive `strategy.settlement.active` refuses in both stances (the
/// parity twin of the hosted runner's stance-independent posture gate), and
/// an activated pending-transaction facet belongs to its own binary or the
/// hosted process, not this runner.
/// Build the session-static core batch executor from the resolved verdict —
/// the value-configured construction (ledger rows 15 + 16): the policy values
/// convert from `loaded.config` through the core's ONE typed boundary
/// (`ExecutorConfig::from_verdict`, which owns every default and clamp — the
/// driver keeps no twin floor or cap), and the runtime carries the injected
/// handles the verdict cannot name. The choreography itself (assembly
/// policy, sim fan-out, ordered submit) is core-owned
/// (`degenbot::batch_executor::BatchExecutor`).
async fn build_batch_executor(
    cfg: &SettlementBotConfig,
    loaded: &degenbot::config::LoadedConfig,
    provider: &degenbot::rpc::provider::AlloyProvider,
    bot: &std::sync::Arc<degenbot::bot_core::Bot>,
    driver: &std::sync::Arc<degenbot::EngineDriver>,
) -> Result<
    (
        std::sync::Arc<degenbot::batch_executor::BatchExecutor>,
        std::sync::Arc<std::sync::Mutex<degenbot::submission::Dispatcher>>,
    ),
    String,
> {
    use degenbot::batch_executor::{ExecutorConfig, ExecutorRuntime};

    let executor_address = degenbot::core::address_utils::parse_address(&cfg.executor_address)
        .map_err(|e| format!("executor address {}: {e}", cfg.executor_address))?;
    let weth_address = degenbot::core::address_utils::parse_address(WETH_ADDRESS)
        .map_err(|e| format!("WETH address {WETH_ADDRESS}: {e}"))?;
    let executor_owner = degenbot::core::address_utils::parse_address(&cfg.executor_owner)
        .map_err(|e| format!("executor owner {}: {e}", cfg.executor_owner))?;
    // The executor runtime bytecode the sim injects: `EXECUTOR_RUNTIME` (a hex
    // blob) when set, empty otherwise (the sim then runs against the
    // on-chain contract — live-only, and `inject_code_guard` refuses
    // submission while the injected stance is on).
    let runtime_bytecode = match &cfg.executor_runtime {
        Some(hex) => alloy::primitives::Bytes::from(
            degenbot::core::hex_utils::decode_hex(hex)
                .map_err(|e| format!("EXECUTOR_RUNTIME: {e}"))?,
        ),
        None => alloy::primitives::Bytes::new(),
    };
    // The session's ONE dispatcher: the consumer's block clock drives it and
    // the executor's submit leaf reads it, so both hold this same value.
    let dispatcher = std::sync::Arc::new(std::sync::Mutex::new(
        degenbot::submission::Dispatcher::for_block(0),
    ));
    let config = ExecutorConfig::from_verdict(
        &loaded.config,
        ExecutorRuntime {
            // The driver's own per-batch cap (a plain count) — the fan-out
            // bound itself comes from the verdict's declared
            // `simulation.pipeline_concurrency`, so both drivers size it the
            // same way, and the thin-margin floor, the encode axis, and the
            // inject guards convert inside the boundary.
            max_candidates: usize::try_from(MAX_SIMULATE_CONCURRENT).unwrap_or(usize::MAX),
            use_v4_batch: false,
            probe_capital: degenbot::batch_executor::ProbeCapital::Production,
            dry_run: cfg.dry_run,
            resolver: std::sync::Arc::new(dispatch::StagesResolver {
                stages: std::sync::Arc::clone(driver.stages()),
            }),
            // The cross-block suppression registry is its OWN policy value —
            // never merged with the batch-local payload-served set the executor
            // derives from each `BatchWork`'s payload rows.
            suppression: std::sync::Arc::new(std::sync::Mutex::new(
                degenbot::submission::PathSuppression::new(),
            )),
            divergence: std::sync::Arc::new(std::sync::Mutex::new(
                degenbot::arbitrage::PoolDivergence::new(),
            )),
            fot: std::sync::Arc::new(std::sync::Mutex::new(
                degenbot::arbitrage::FeeOnTransferRegistry::new(),
            )),
            provider: std::sync::Arc::new(provider.clone()),
            binding: degenbot::arbitrage::CmdExecutorBinding::new(
                executor_owner,
                executor_address,
                weth_address,
                degenbot::core::address_utils::parse_address(UNISWAP_V4_POOL_MANAGER_ADDRESS)
                    .map_err(|e| format!("V4 PoolManager address: {e}"))?,
                degenbot::cmd_executor::composers::EncodeOptions::default(),
            ),
            // This runner composes ONE execution deployment (the built-in
            // settlement one); a heterogeneous session registers more.
            additional_deployments: Vec::new(),
            target_selection: degenbot::arbitrage::TargetSelection::FirstCompatible,
            injected_address: cfg
                .inject_executor_code
                .then(|| degenbot::core::address_utils::parse_address(&cfg.injected_address))
                .transpose()
                .map_err(|e| format!("injected executor address: {e}"))?,
            runtime_bytecode,
            bot_state: Some(bot.state_arc()),
            // No separate warm-code cache in this driver: the sim's cold-miss
            // fallback DB (the provider) serves the reads.
            warm_cache: None,
            dispatcher: std::sync::Arc::clone(&dispatcher),
            signer: std::sync::Arc::new(
                degenbot::submission::TxSigner::from_key_hex(&cfg.operator_private_key, CHAIN_ID)
                    .map_err(|e| format!("operator signer: {e}"))?,
            ),
            probe: std::sync::Arc::new(dispatch::ProviderReceiptProbe {
                provider: std::sync::Arc::new(provider.clone()),
            }),
            nonce_lane: std::sync::Arc::new(
                std::sync::Arc::new(degenbot::substrate::nonce::NonceAuthority::new(0)).mint_lane(
                    "settlement",
                    std::sync::Arc::new(degenbot::submission::SubmissionLedger::new()),
                    degenbot::substrate::nonce::LanePolicy::default(),
                ),
            ),
            extra_broadcast: Vec::new(),
            target: degenbot::submission::SubmissionTarget::Public,
        },
    )
    .map_err(|error| format!("session execution deployments: {error}"))?;
    Ok((
        // Structural OFF (`warm_cache: None`): the fallible constructor's
        // startup BAL capability probe is never reached, and its refusal would
        // be a startup error anyway.
        std::sync::Arc::new(
            degenbot::batch_executor::BatchExecutor::new(config)
                .await
                .map_err(|error| format!("batch executor construction: {error}"))?,
        ),
        dispatcher,
    ))
}

fn strategy_arm_refusal(
    settlement_active: bool,
    mevblocker_active: bool,
    peer_active: bool,
) -> Option<String> {
    if !settlement_active {
        return Some(
            "an inactive settlement facet (strategy.settlement.active = false): this driver is the settled-block arm; activate it first (degenbot strategy activate settlement)".to_string(),
        );
    }
    (mevblocker_active || peer_active).then(|| {
        "an activated backrun facet (strategy.mevblocker_backrun / strategy.txpool_backrun): this driver is the settled-block arm; the backrun arms boot as hosted drivers".to_string()
    })
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "the arm-refusal fixture must fail loudly if the gate stops refusing"
)]
mod arm_gate_tests {
    use super::strategy_arm_refusal;

    #[test]
    fn active_settlement_with_no_backruns_boots() {
        assert!(strategy_arm_refusal(true, false, false).is_none());
    }

    #[test]
    fn inactive_settlement_refuses_the_settled_arm() {
        // The parity twin of the hosted runner: the driver IS the settled-block
        // arm, so a deactivated settlement facet refuses in BOTH stances,
        // naming the activation remedy the hosted runner names.
        let msg = strategy_arm_refusal(false, false, false)
            .expect("an inactive settlement facet must refuse");
        assert!(msg.contains("strategy.settlement.active"));
        assert!(msg.contains("degenbot strategy activate settlement"));
    }

    #[test]
    fn mevblocker_arm_refuses_on_the_settlement_driver() {
        let msg = strategy_arm_refusal(true, true, false).expect("mevblocker must refuse");
        assert!(msg.contains("strategy.mevblocker_backrun"));
    }

    #[test]
    fn peer_arm_refuses_on_the_settlement_driver() {
        let msg = strategy_arm_refusal(true, false, true).expect("peer must refuse");
        assert!(msg.contains("strategy.txpool_backrun"));
    }
}
