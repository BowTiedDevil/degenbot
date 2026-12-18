//! Driver-assembly tests: the boot registry parity across standalone and
//! hosted boot, the loop lifecycle table, the bid-economics policy pins, and
//! the quarantine rescue-routing folds.

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "test assertions fail loudly"
)]

use crate::backrun::{MevblockerBackrun, ObserveReason, SubmissionSlot, TxpoolBackrun};
use crate::frame_pipeline::predecessor_observe_reason;
use crate::gap_quarantine::{ParkedFrame, Quarantine, QuarantineDecision};
use crate::gap_quarantine_journal::{ParkRecord, QuarantineJournal};
use alloy::primitives::{Address, B256};
use degenbot_db::fixture::FixtureDb;
use degenbot_rpc::provider::{AlloyProvider, DEFAULT_MAX_RETRIES};
use degenbot_submission::dispatcher::Dispatcher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};

use super::driver_loop::{
    advance_priced_head, decode_predecessor, journal_reentry_outcome, nonce_lane_evidence,
    outcome_for, park_blocked_frame, pool_known_gap_for_tick, predecessor_hash,
    quarantine_journal_path, record_gap_park, reentry_outcome, route_failed_hydration,
    route_unhydratable_hydration, run_frame, FrameOutcome, GapParkMemo, LoopEnd, LoopShared,
    ReentryOutcome, FEED_PREFIX, MISSING_FEED,
};
use super::node_capability::NodeCapability;
use crate::frame_pipeline::{bid_submission_target, build_broadcast_relays};
use degenbot_substrate::driver_spawn::{DriverStart, DriverStopRefusal, StopLatch};

/// The active test window's `(decision, reason)` sink. The substrate port
/// installs once per process; this fixture hands each traced window its own
/// fresh sink under the trace slot, so assertions describe that window alone.
type FrameDecisionCapture = Arc<Mutex<Vec<(String, String)>>>;
static ACTIVE_FRAME_DECISIONS: Mutex<Option<FrameDecisionCapture>> = Mutex::new(None);
static FRAME_DECISION_PORT: Once = Once::new();

fn capture_frame_decision(decision: &str, reason: &str) {
    let sink = ACTIVE_FRAME_DECISIONS
        .lock()
        .expect("the active frame-decision sink is never poisoned")
        .clone();
    if let Some(sink) = sink {
        sink.lock()
            .expect("the frame-decision capture is never poisoned")
            .push((decision.to_string(), reason.to_string()));
    }
}

/// Install the frame-decision port once per process; each traced window then
/// routes the port's callback into its own fixture-owned sink.
fn install_frame_decision_capture() {
    FRAME_DECISION_PORT.call_once(|| {
        degenbot_substrate::telemetry_port::register(Some(
            degenbot_substrate::telemetry_port::PipelineInstruments {
                set_quarantined_pools: |_| {},
                observe_state_lock_wait: |_, _, _| {},
                observe_state_lock_hold: |_, _, _| {},
                count_log_received: || {},
                observe_log_decode: |_| {},
                count_log_decoded: || {},
                count_log_undecoded: || {},
                count_log_apply_missed: || {},
                observe_state_apply: |_| {},
                count_log_applied: || {},
                count_backrun_frame: capture_frame_decision,
            },
        ));
    });
}

fn counted(decision: &str, reason: ObserveReason) -> (String, String) {
    (decision.to_string(), reason.as_str().to_string())
}

/// The strategy boot product owns one DB-backed registry, and every concrete
/// ecosystem composition views those same facts. The fixture seeds the
/// canonical USDC/WETH V2 connector plus a V3 connector, pinning the order --
/// the V2 scan, then its V3 additions, then the ranker and frozen registry.
#[tokio::test]
async fn one_boot_product_shares_db_registry_graph_and_policy_facts() {
    use alloy::primitives::address;
    use degenbot_db::{V2PoolRowInput, V3PoolRowInput};
    use degenbot_substrate::pool_ingress::VerifyLevel;

    const USDC_WETH_V2: Address = address!("b4e16d0168e52d35cacd2c6185b44281ec28c9dc");
    const USDC_WETH_V3: Address = address!("8ad599c3a0ff1de082011efddc58f1908eb6e6d8");
    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("connectors.db");
    {
        let (db, _) = FixtureDb::open_for_writes(&db_path).expect("seed db");
        db.lock()
            .execute(
                "INSERT INTO exchanges (id, chain_id, name, active, \
                 factory, deployer) VALUES (1, 1, 'uniswap_v2', 1, \
                 '0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f', NULL)",
                (),
            )
            .expect("seed exchange");
        db.upsert_v2_pools(
            1,
            "uniswap_v2",
            1,
            10_000,
            &[V2PoolRowInput {
                address: USDC_WETH_V2,
                token0_address: USDC,
                token1_address: WETH,
                fee_token0: 300,
                fee_token1: 300,
                stable: None,
            }],
        )
        .expect("seed v2 connector");
        db.upsert_v3_pools(
            1,
            "uniswap_v3",
            1,
            1_000_000,
            &[V3PoolRowInput {
                address: USDC_WETH_V3,
                token0_address: USDC,
                token1_address: WETH,
                fee: 3_000,
                tick_spacing: 60,
            }],
        )
        .expect("seed v3 connector");
    }
    let provider = Arc::new(
        AlloyProvider::new("http://127.0.0.1:1", DEFAULT_MAX_RETRIES)
            .await
            .expect("provider builds without a node"),
    );
    let mut config = degenbot_config::BotConfig::default();
    config.strategy.mevblocker_backrun.verify_ticks = degenbot_config::VerifyTicks::Strict;
    config.strategy.txpool_backrun.verify_ticks = degenbot_config::VerifyTicks::Off;

    let resources = super::resolve_backrun_boot(
        Arc::new(config),
        db_path,
        super::BackrunNodeJoin {
            rpc_url: "http://127.0.0.1:1".to_string(),
            provider,
            chain_id: 1,
            capability: Arc::new(super::AnyRequestTransport),
        },
    )
    .await;
    let mevblocker = resources.strategy_boot(super::BackrunEcosystem::Mevblocker);
    let peer = resources.strategy_boot(super::BackrunEcosystem::Txpool);

    assert!(mevblocker.registry().is_registered_pool(&USDC_WETH_V2));
    assert!(mevblocker.registry().is_registered_pool(&USDC_WETH_V3));
    assert_eq!(mevblocker.registry().registered_pool_count(), 2);
    assert!(
        Arc::ptr_eq(mevblocker.registry(), peer.registry()),
        "both compositions consume the one frozen registry"
    );
    assert!(
        Arc::ptr_eq(
            mevblocker.connector_db().expect("held connector DB"),
            peer.connector_db().expect("held connector DB"),
        ),
        "the hosted facets never reopen the same DB"
    );
    assert!(mevblocker.dfs().is_some());
    assert!(peer.dfs().is_some());
    assert_eq!(mevblocker.verify_level(), VerifyLevel::Strict);
    assert_eq!(peer.verify_level(), VerifyLevel::Off);
}

/// A frame replays at its admission's anchor, and an anchor head that is not a
/// block number refuses: substituting the loop's head runs the frame against a
/// chain view the admission never saw.
#[test]
fn an_anchor_head_that_is_not_a_block_number_refuses() {
    use super::driver_loop::pinned_replay_head;

    assert_eq!(
        pinned_replay_head(21_000_000, None),
        Some(21_000_000),
        "pool-only work replays at the loop's head"
    );
    assert_eq!(
        pinned_replay_head(21_000_000, Some(20_999_000)),
        Some(20_999_000),
        "an admitted anchor outranks the loop's head"
    );
    assert_eq!(
        pinned_replay_head(21_000_000, Some(-1)),
        None,
        "a negative anchor head is not the loop's head"
    );
}

/// The stop latch is one write: a live loop's request arms the flag however
/// many times it is asked, and the loop's own shared state reads that one fact.
#[test]
fn a_stop_request_arms_the_one_latch_and_is_idempotent() {
    let stop = StopLatch::new();
    let shared = LoopShared::new(stop.clone());
    assert!(!shared.stop_requested());
    assert_eq!(stop.request(), Ok(()));
    assert_eq!(stop.request(), Ok(()));
    assert!(shared.stop_requested());
}

/// The terminal fact is written once: the first statement of how the loop
/// ended is the one the handle reports.
#[test]
fn the_loop_end_is_written_once_and_the_first_fact_wins() {
    let shared = LoopShared::new(StopLatch::new());
    assert_eq!(shared.ended(), None);
    shared.finish(LoopEnd::Completed);
    shared.finish(LoopEnd::Failed(String::from("late")));
    assert_eq!(shared.ended(), Some(LoopEnd::Completed));
}

/// The boot for the loop-end tests: a default facet over the offline chain,
/// its head subscription claimed from a fresh hub, and no declared Aave state.
async fn loop_end_boot(
    dry_run_jsonl: Option<std::path::PathBuf>,
) -> (
    crate::backrun_driver::BackrunStrategyBoot,
    degenbot_eventhub::Hub,
) {
    boot_with(
        crate::backrun_driver::BackrunEcosystem::Mevblocker,
        |config| config.logging.dry_run_jsonl = dry_run_jsonl,
    )
    .await
}

/// A method-dispatching HTTP node double for boot tests: chain binding, a
/// block number, and a full header carrying a real `baseFeePerGas`, so the
/// live pricing policy accepts the fixture head.
#[expect(clippy::too_many_lines)]
async fn boot_provider() -> Arc<AlloyProvider> {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    fn answer(request: &serde_json::Value) -> serde_json::Value {
        let id = request
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let method = request
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        match method {
            "eth_chainId" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": "0x1"}),
            "eth_blockNumber" => {
                serde_json::json!({"jsonrpc": "2.0", "id": id, "result": "0x1406f40"})
            }
            "eth_getBlockByNumber" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "number": "0x1406f40",
                    "hash": format!("0x{}", "11".repeat(32)),
                    "parentHash": format!("0x{}", "00".repeat(32)),
                    "sha3Uncles": format!("0x{}", "cc".repeat(32)),
                    "miner": format!("0x{}", "dd".repeat(20)),
                    "stateRoot": format!("0x{}", "ee".repeat(32)),
                    "transactionsRoot": format!("0x{}", "12".repeat(32)),
                    "receiptsRoot": format!("0x{}", "23".repeat(32)),
                    "logsBloom": format!("0x{}", "00".repeat(256)),
                    "difficulty": "0x0",
                    "gasLimit": "0x1c9c380",
                    "gasUsed": "0x5208",
                    "timestamp": "0x0",
                    "extraData": "0x",
                    "mixHash": format!("0x{}", "22".repeat(32)),
                    "nonce": "0x0000000000000000",
                    "baseFeePerGas": "0x3b9aca00",
                    "transactions": [],
                    "uncles": []
                }
            }),
            other => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32_000,
                    "message": format!("boot fixture node does not serve {other}")
                }
            }),
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback boot fixture listener");
    let addr = listener.local_addr().expect("the fixture listener address");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = Vec::new();
            let header_end = loop {
                let mut chunk = [0u8; 4096];
                let Ok(n) = stream.read(&mut chunk) else {
                    break None;
                };
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_length {
                let mut chunk = [0u8; 4096];
                let Ok(n) = stream.read(&mut chunk) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = &buf[header_end..(header_end + content_length).min(buf.len())];
            let request: serde_json::Value =
                serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
            let response = match &request {
                serde_json::Value::Array(batch) => {
                    serde_json::Value::Array(batch.iter().map(answer).collect())
                }
                single => answer(single),
            };
            let body = serde_json::to_string(&response).expect("a JSON-RPC response serializes");
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    let url = format!("http://{addr}");
    Arc::new(
        AlloyProvider::new(&url, DEFAULT_MAX_RETRIES)
            .await
            .expect("the loopback boot fixture provider builds"),
    )
}

/// The same offline boot for one caller-chosen ecosystem and facet edit, so a
/// boot-path test (the key-file panics) names its own facet row without a
/// second fixture.
async fn boot_with(
    ecosystem: crate::backrun_driver::BackrunEcosystem,
    edit: impl FnOnce(&mut degenbot_config::BotConfig),
) -> (
    crate::backrun_driver::BackrunStrategyBoot,
    degenbot_eventhub::Hub,
) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("connectors.db");
    degenbot_db::create_new_database(&db_path).expect("fresh database");
    let provider = boot_provider().await;
    let mut config = degenbot_config::BotConfig::default();
    edit(&mut config);
    let resources = crate::backrun_driver::resolve_backrun_boot(
        Arc::new(config),
        db_path,
        crate::backrun_driver::BackrunNodeJoin {
            rpc_url: String::from("http://offline.invalid"),
            provider: Arc::clone(&provider),
            chain_id: 1,
            capability: Arc::new(crate::backrun_driver::AnyRequestTransport),
        },
    )
    .await;
    let boot = resources.strategy_boot(ecosystem);
    let hub = degenbot_eventhub::Hub::new();
    (boot, hub)
}

/// The boot's key-file panic names the FACET row and the FILE it read: "the
/// facet's `key_file` readable" identified neither, so an operator running both
/// backrun facets had to guess which row to fix and which path was read. The
/// panic fires while the loop is still being composed — before the first node
/// read — so the offline fixture reaches it: this drives `start` itself for
/// BOTH facets, and the message a refused key exits the process with is the
/// assertion.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_key_file_panic_names_the_facet_and_the_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let absent = dir.path().join("absent.key");
    let notakey = dir.path().join("notakey.key");
    std::fs::write(&notakey, "nothex").expect("write the refused key");

    for (label, path, cause) in [
        ("unreadable", absent.clone(), "is unreadable"),
        ("not a key", notakey.clone(), "is not a secp256k1 key"),
    ] {
        for (ecosystem, row) in [
            (
                crate::backrun_driver::BackrunEcosystem::Mevblocker,
                "strategy.mevblocker_backrun.key_file",
            ),
            (
                crate::backrun_driver::BackrunEcosystem::Txpool,
                "strategy.txpool_backrun.key_file",
            ),
        ] {
            let named = path.clone();
            let (boot, hub) = boot_with(ecosystem, move |config| match ecosystem {
                crate::backrun_driver::BackrunEcosystem::Mevblocker => {
                    config.strategy.mevblocker_backrun.key_file = Some(named);
                }
                crate::backrun_driver::BackrunEcosystem::Txpool => {
                    config.strategy.txpool_backrun.key_file = Some(named);
                }
            })
            .await;
            // The driver's loop future is deliberately not `Send` (it parks a
            // local boxed future), so the boot runs on its own thread with its own
            // current-thread runtime and the join hands back the panic payload.
            let panicked = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a test runtime");
                runtime.block_on(async move {
                    let _ = crate::backrun_driver::BackrunDriver::start(
                        boot,
                        hub.subscribe_head(),
                        None,
                        loop_lane(),
                        None,
                        StopLatch::new(),
                    )
                    .await;
                });
            })
            .join()
            .expect_err("a refused key file is a fatal boot, never a running loop");
            let message = panicked
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panicked.downcast_ref::<&str>().copied())
                .expect("the panic carries a rendered message");
            assert!(
                message.contains(row),
                "a {label} key file: the panic names the {row} row the operator must fix: {message}"
            );
            assert!(
                message.contains(&path.display().to_string()),
                "a {label} key file: the panic names the file the boot read: {message}"
            );
            assert!(
                message.contains(cause),
                "a {label} key file: the panic carries the cause, so the operator need not guess: {message}"
            );
        }
    }
}

/// A signing facet whose first on-chain nonce read fails refuses the boot.
/// Zero is not a neutral default: it claims the chain has consumed nothing, and
/// every lane stamped from it re-issues nonces already spent.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_operator_nonce_read_refuses_the_boot() {
    let dir = tempfile::tempdir().expect("temp dir");
    let key_path = dir.path().join("operator.key");
    std::fs::write(
        &key_path,
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    )
    .expect("write the operator key");
    let (boot, hub) = boot_with(
        crate::backrun_driver::BackrunEcosystem::Mevblocker,
        move |config| config.strategy.mevblocker_backrun.key_file = Some(key_path),
    )
    .await;

    let refused = crate::backrun_driver::BackrunDriver::start(
        boot,
        hub.subscribe_head(),
        None,
        loop_lane(),
        None,
        StopLatch::new(),
    )
    .await;

    let error = refused
        .err()
        .expect("a failed operator nonce read refuses the boot, never a lane at nonce zero");
    let message = error.to_string();
    assert!(
        message.contains("nonce"),
        "the refusal names the read that failed: {message}"
    );
}

/// A submission lane the loop-end boots can carry: nothing is ever stamped
/// through it, so the authority starts at nonce zero.
fn loop_lane() -> Arc<
    degenbot_substrate::nonce::NonceLane<degenbot_submission::submission_ledger::SubmissionLedger>,
> {
    use degenbot_submission::submission_ledger::SubmissionLedger;

    let authority = Arc::new(degenbot_substrate::nonce::NonceAuthority::new(0));
    Arc::new(authority.mint_lane(
        degenbot_substrate::nonce::StrategyId::new("loop-end"),
        Arc::new(SubmissionLedger::new()),
        degenbot_substrate::nonce::LanePolicy::default(),
    ))
}

/// A live arm that booted without the stream its source kind minted can never
/// serve a frame: the host reads that as a halt, never as a clean stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_loop_that_booted_without_its_feed_reports_failed() {
    let (boot, hub) = loop_end_boot(None).await;
    let handle = crate::backrun_driver::BackrunDriver::start(
        boot,
        hub.subscribe_head(),
        None,
        loop_lane(),
        None,
        StopLatch::new(),
    )
    .await
    .expect("the feed-free boot starts");

    assert_eq!(
        handle.wait().await,
        LoopEnd::Failed(String::from(MISSING_FEED)),
        "a feed-free boot is the loop's own wiring failure, not a clean stop"
    );
}

/// The host's exit vocabulary is total over the loop's ends: a stop request
/// and a finished capture are clean stops, a wiring failure is a halt that
/// carries its cause into the tombstone.
#[test]
fn the_loop_ends_reach_the_host_as_a_halt_or_a_clean_stop() {
    use super::driver_boot::driver_exit;
    use degenbot_substrate::driver_spawn::DriverExit;

    assert_eq!(
        driver_exit(LoopEnd::Requested),
        DriverExit::Stopped,
        "a requested stop leaves no tombstone"
    );
    assert_eq!(
        driver_exit(LoopEnd::Completed),
        DriverExit::Stopped,
        "a finished capture leaves no tombstone"
    );
    assert_eq!(
        driver_exit(LoopEnd::Failed(String::from(MISSING_FEED))),
        DriverExit::Halted(String::from(MISSING_FEED)),
        "a wiring failure becomes the tombstone detail"
    );
}

/// A dry-run over a capture finishes its work: the end is `Completed`, never
/// the `Requested` a stop request produces.
#[tokio::test(flavor = "multi_thread")]
async fn dry_run_completion_is_not_a_stop_request() {
    let dir = tempfile::tempdir().expect("temp dir");
    let capture = dir.path().join("frames.jsonl");
    std::fs::write(&capture, "").expect("an empty capture");
    let (boot, hub) = loop_end_boot(Some(capture)).await;
    let host_latch = StopLatch::new();
    let handle = crate::backrun_driver::BackrunDriver::start(
        boot,
        hub.subscribe_head(),
        None,
        loop_lane(),
        None,
        host_latch.clone(),
    )
    .await
    .expect("the dry-run boot starts");

    assert_eq!(handle.wait().await, LoopEnd::Completed);
    assert!(
        host_latch.ended(),
        "the loop's terminal write closes the latch its host holds"
    );
    assert_eq!(
        host_latch.request(),
        Err(DriverStopRefusal::AlreadyEnded),
        "a finished capture is a returned loop, so its latch refuses a stop"
    );
    assert!(!host_latch.requested());
}

/// A spawned loop stops on request: the host's latch is the one the loop
/// drains on, and the terminal fact names the request.
#[tokio::test(flavor = "multi_thread")]
async fn a_spawned_loop_stops_on_the_hosts_latch() {
    let (boot, hub) = loop_end_boot(None).await;
    let (_pump, stream) = degenbot_rpc::pending_tx_stream::PendingTxPump::mint(
        &hub,
        degenbot_rpc::pending_tx_stream::PendingTxFeedConfig::Txpool(
            degenbot_rpc::txpool_feed::TxpoolFeedConfig::defaults(),
        ),
    )
    .expect("one ring per source kind");
    let host_latch = StopLatch::new();
    let handle = crate::backrun_driver::BackrunDriver::start(
        boot,
        hub.subscribe_head(),
        None,
        loop_lane(),
        Some(stream),
        host_latch.clone(),
    )
    .await
    .expect("the live boot starts");

    host_latch.request().expect("the spawned loop is live");
    assert_eq!(handle.wait().await, LoopEnd::Requested);
    assert!(host_latch.requested());
    assert!(host_latch.ended());
}

/// The spawn factory carries the host's latch into the boot future it mints,
/// and a boot that never reaches a loop still closes it: a refused boot is a
/// returned lane, so its latch refuses a stop rather than arming a dead one.
#[tokio::test(flavor = "multi_thread")]
async fn the_spawn_factory_closes_the_latch_a_refused_boot_never_drains() {
    use degenbot_substrate::driver_spawn::DriverExit;

    let (boot, hub) = loop_end_boot(None).await;
    let host_latch = StopLatch::new();
    let spawn =
        crate::backrun_driver::backrun_spawn_factory(boot, hub.subscribe_head(), loop_lane(), None);
    let exit = spawn(DriverStart {
        lane: None,
        stop: host_latch.clone(),
    })
    .await;

    assert!(
        matches!(exit, DriverExit::Halted(_)),
        "the offline fixture DB holds no pools, so the boot refuses its connector index: {exit:?}"
    );
    assert!(
        host_latch.ended(),
        "the factory hands the host's latch to the boot future, which closes it on refusal"
    );
    assert_eq!(host_latch.request(), Err(DriverStopRefusal::AlreadyEnded));
    assert!(!host_latch.requested());
}

/// A V3 fork-layout probe that disagrees with the chain refuses the boot. Booting
/// healthy over a discovery lane the wrong table shut hides the failure behind an
/// empty registry.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_layout_probe_refusal_halts_the_host_and_names_the_chain() {
    use degenbot_substrate::driver_spawn::DriverExit;

    let resources = super::BackrunBootResources::unresolved(
        Arc::new(degenbot_config::BotConfig::default()),
        super::BackrunBootError::V3ForkLayout {
            chain_id: 8453,
            reason: String::from("the sampled pool's liquidity disagrees with the stored word"),
        },
    );
    let boot = resources.strategy_boot(super::BackrunEcosystem::Txpool);
    let hub = degenbot_eventhub::Hub::new();
    let spawn =
        crate::backrun_driver::backrun_spawn_factory(boot, hub.subscribe_head(), loop_lane(), None);

    let exit = spawn(DriverStart {
        lane: None,
        stop: StopLatch::new(),
    })
    .await;

    let DriverExit::Halted(detail) = exit else {
        panic!("a layout-probe refusal is a halt, never a running boot: {exit:?}");
    };
    assert!(
        detail.contains("8453"),
        "the halt names the chain whose fork table failed the probe: {detail}"
    );
    assert!(
        detail.contains("fork layout"),
        "the halt names the probe, not a generic boot failure: {detail}"
    );
}

#[tokio::test]
async fn broadcast_relays_are_private_first_with_read_provider_fallback() {
    let provider = Arc::new(
        AlloyProvider::new("http://node.local:8545", DEFAULT_MAX_RETRIES)
            .await
            .expect("lazy http provider"),
    );
    let mut cfg =
        MevblockerBackrun::from_config(&degenbot_config::BotConfig::default(), String::new())
            .into_config();
    assert!(
        build_broadcast_relays(&cfg, &provider)
            .await
            .expect("an unset private endpoint configures no relay")
            .is_empty(),
        "an unset private endpoint must leave the read-provider-only list"
    );
    cfg.submission = SubmissionSlot::Mevblocker {
        bundle_url: String::from("wss://searchers.mevblocker.io"),
        private_url: Some(String::from("http://private.local:8545")),
    };
    let relays = build_broadcast_relays(&cfg, &provider)
        .await
        .expect("both configured endpoints build");
    assert_eq!(relays.len(), 2, "private endpoint + read provider");
    assert_eq!(relays[0].rpc_url(), "http://private.local:8545");
    assert!(
        Arc::ptr_eq(&relays[1], &provider),
        "the read provider is the fallback relay"
    );
    assert!(
        !Arc::ptr_eq(&relays[0], &provider),
        "the private endpoint leads, so it is not the read provider"
    );
}

/// A configured relay that cannot be built refuses the fan-out. Dropping it
/// leaves the read provider as the only relay, so a private-broadcast facet
/// publishes to the public mempool while the frame keeps bidding.
#[tokio::test]
async fn a_relay_that_cannot_be_built_refuses_the_fan_out() {
    let provider = Arc::new(
        AlloyProvider::new("http://node.local:8545", DEFAULT_MAX_RETRIES)
            .await
            .expect("lazy http provider"),
    );
    let mut cfg =
        MevblockerBackrun::from_config(&degenbot_config::BotConfig::default(), String::new())
            .into_config();
    cfg.submission = SubmissionSlot::Mevblocker {
        bundle_url: String::from("wss://searchers.mevblocker.io"),
        private_url: Some(String::from("http://")),
    };

    let refused = build_broadcast_relays(&cfg, &provider).await;

    assert!(
        refused.is_err(),
        "an unbootable private endpoint must refuse the bid, not degrade it to a public broadcast"
    );
}

#[tokio::test]
async fn peer_slot_fans_out_public_relays_with_read_provider_fallback() {
    let provider = Arc::new(
        AlloyProvider::new("http://node.local:8545", DEFAULT_MAX_RETRIES)
            .await
            .expect("lazy http provider"),
    );
    let mut cfg = TxpoolBackrun::from_config(&degenbot_config::BotConfig::default(), String::new())
        .into_config();
    cfg.submission = SubmissionSlot::PublicFanOut {
        relays: vec![String::from("http://relay.one:8545")],
    };
    let relays = build_broadcast_relays(&cfg, &provider)
        .await
        .expect("both configured endpoints build");
    assert_eq!(relays.len(), 2, "public relay + read provider fallback");
    assert_eq!(relays[0].rpc_url(), "http://relay.one:8545");
    assert!(Arc::ptr_eq(&relays[1], &provider));
}

/// The submission-slot divergence the two per-ecosystem strategies exist to
/// express: the `MEVBlocker` slot leads with its private endpoint and anchors a
/// bundle; the peer slot names no private endpoint and fans out publicly.
#[test]
fn submission_slots_diverge_on_private_first_and_target() {
    use degenbot_submission::submit::SubmissionTarget;

    let mevblocker =
        MevblockerBackrun::from_config(&degenbot_config::BotConfig::default(), String::new())
            .into_config();
    let mut mevblocker = mevblocker;
    mevblocker.submission = SubmissionSlot::Mevblocker {
        bundle_url: String::from("wss://searchers.mevblocker.io"),
        private_url: Some(String::from("http://private.local:8545")),
    };
    assert_eq!(
        mevblocker
            .submission
            .raw_relay_urls()
            .first()
            .map(String::as_str),
        Some("http://private.local:8545"),
        "the MEVBlocker submit path names the private endpoint first"
    );
    assert!(mevblocker.submission.names_private_endpoint());
    let hash = B256::repeat_byte(0x11);
    assert!(matches!(
        bid_submission_target(&mevblocker, hash, 21_000_001, None),
        Some(SubmissionTarget::Bundle(_))
    ));

    let mut peer =
        TxpoolBackrun::from_config(&degenbot_config::BotConfig::default(), String::new())
            .into_config();
    peer.submission = SubmissionSlot::BuilderRelay {
        relays: vec![String::from("https://relay.flashbots.net")],
    };
    assert!(!peer.submission.names_private_endpoint());
    assert!(
        peer.submission.raw_relay_urls().is_empty(),
        "the builder-relay submit path names NO raw fan-out: the bundle POST is the submission"
    );
    // A frame without the target's raw signed bytes has no bundle: the
    // builder-relay slot refuses it (never a raw broadcast).
    assert!(bid_submission_target(&peer, hash, 21_000_001, None).is_none());
    let target_raw = alloy::primitives::Bytes::from(vec![0x02, 0xf8, 0x01]);
    assert!(matches!(
        bid_submission_target(&peer, hash, 21_000_001, Some(&target_raw)),
        Some(SubmissionTarget::BuilderRelay { .. })
    ));
}

#[test]
fn rescue_outcome_mapping_routes_transient_gap_and_terminal() {
    assert_eq!(
        reentry_outcome(FrameOutcome::ReplayUnavailable),
        ReentryOutcome::Transient
    );
    assert_eq!(
        reentry_outcome(FrameOutcome::ReplayFailed),
        ReentryOutcome::Transient
    );
    assert_eq!(
        reentry_outcome(FrameOutcome::GapPending),
        ReentryOutcome::Reparked
    );
    assert_eq!(
        reentry_outcome(FrameOutcome::SubmitBlocked),
        ReentryOutcome::Reparked,
        "a blocked bid re-parked the frame inside the pass, so the router adds nothing"
    );
    assert_eq!(reentry_outcome(FrameOutcome::Bid), ReentryOutcome::Terminal);
    assert_eq!(
        reentry_outcome(FrameOutcome::Terminal(ObserveReason::AlreadySettled)),
        ReentryOutcome::Terminal
    );
    assert_eq!(
        outcome_for(ObserveReason::ReplayUnavailable),
        FrameOutcome::ReplayUnavailable
    );
    assert_eq!(
        outcome_for(ObserveReason::ReplayFailed),
        FrameOutcome::ReplayFailed
    );
    assert_eq!(
        outcome_for(ObserveReason::GapPending),
        FrameOutcome::GapPending
    );
    assert_eq!(
        outcome_for(ObserveReason::AlreadySettled),
        FrameOutcome::Terminal(ObserveReason::AlreadySettled)
    );
}

/// The predecessor-vs-frame split: a predecessor's structural death owns
/// the pool-pred structural lane; every retryable predecessor class is
/// transient; only the FRAME's own malformed death is terminal.
#[test]
fn predecessor_failure_classes_route_by_evidence_not_by_death() {
    use degenbot_simulation::sim::frame_replay::ReplayFrameError;

    // Structurally unrunnable as fetched -> the structural lane (guarded
    // with content by the rescue arm).
    assert_eq!(
        predecessor_observe_reason(&ReplayFrameError::MalformedTransaction {
            raw: "bad shape".into(),
        }),
        ObserveReason::PredecessorMalformed
    );
    assert_eq!(
        outcome_for(ObserveReason::PredecessorMalformed),
        FrameOutcome::PredecessorMalformed
    );

    // RPC/validation class -> transient, no guard.
    assert_eq!(
        predecessor_observe_reason(&ReplayFrameError::Other {
            raw: "rpc timeout".into(),
        }),
        ObserveReason::PredecessorReplayFailed
    );
    assert_eq!(
        outcome_for(ObserveReason::PredecessorReplayFailed),
        FrameOutcome::ReplayFailed
    );
    assert_eq!(
        reentry_outcome(outcome_for(ObserveReason::PredecessorReplayFailed)),
        ReentryOutcome::Transient
    );

    // A predecessor that is itself ahead of the parent (a pool/RPC skew)
    // is also retryable, not structural.
    assert_eq!(
        predecessor_observe_reason(&ReplayFrameError::GapPending {
            claimed: 12,
            expected: 10,
        }),
        ObserveReason::PredecessorReplayFailed
    );

    // Mispriced-for-now (base fee rejected even after the disabled retry)
    // -> transient, no guard: the owner may replace it.
    assert_eq!(
        predecessor_observe_reason(&ReplayFrameError::Mispriced {
            raw: "base fee rejected after retry".into(),
        }),
        ObserveReason::PredecessorReplayFailed
    );
    assert_eq!(
        reentry_outcome(outcome_for(ObserveReason::MispricedTransaction)),
        ReentryOutcome::Transient
    );

    // The FRAME's own malformed death keeps chunk-A terminal semantics.
    let (reason, _) =
        crate::frame_pipeline::replay_observe_reason(&ReplayFrameError::MalformedTransaction {
            raw: "call gas cost exceeds the gas limit".into(),
        });
    assert_eq!(reason, ObserveReason::MalformedTransaction);
    assert_eq!(
        outcome_for(reason),
        FrameOutcome::Terminal(ObserveReason::MalformedTransaction)
    );
    assert_eq!(
        reentry_outcome(outcome_for(reason)),
        ReentryOutcome::Terminal
    );

    // A transient predecessor pass records NO guard: the identical rescue
    // re-fires on the next head.
    let mut q = Quarantine::new();
    let f = parked(77);
    q.push(f.clone());
    assert_eq!(
        q.poll_with_content(f.from(), f.expected_at_capture(), &[10, 11], &[])[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![10, 11]
        }
    );
    journal_reentry_outcome(&f, ReentryOutcome::Transient, &mut q, None);
    assert_eq!(
        q.poll_with_content(
            f.from(),
            f.expected_at_capture(),
            &[10, 11],
            &[(10, B256::repeat_byte(0x01)), (11, B256::repeat_byte(0x02))]
        )[0]
        .1,
        QuarantineDecision::Rescue {
            predecessors: vec![10, 11]
        },
        "a transient predecessor failure records no guard, so the rescue re-fires"
    );
}

/// A predecessor-malformed route records the guard WITH content, keeps the
/// frame parked and unresolved, suppresses the identical pool-pred rescue,
/// and re-arms on a same-nonce replacement.
#[test]
fn predecessor_malformed_parks_with_guard_content_and_rearms_on_replacement() {
    let journal = temp_journal("predecessor-malformed");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let mut q = Quarantine::new();
    let f = parked(76);
    let content = [B256::repeat_byte(0xa1), B256::repeat_byte(0xa2)];
    route_unhydratable_hydration(
        &f,
        &[10, 11],
        &content,
        "malformed_predecessor",
        &mut q,
        Some(&mut journal),
    );
    assert!(
        q.is_tracked(f.hash()),
        "the frame stays parked (un-resolved)"
    );
    assert_eq!(
        resolve_count(&path),
        0,
        "no resolve on predecessor evidence"
    );

    let unchanged = [(10, content[0]), (11, content[1])];
    assert_eq!(
        q.poll_with_content(f.from(), 10, &[10, 11], &unchanged)[0].1,
        QuarantineDecision::StillWaiting {
            unknown: vec![10, 11]
        },
        "identical content is suppressed"
    );

    let replaced = [(10, B256::repeat_byte(0xb1)), (11, content[1])];
    assert_eq!(
        q.poll_with_content(f.from(), 10, &[10, 11], &replaced)[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![10, 11]
        },
        "a replaced predecessor re-arms"
    );
}

/// A hashless (or zero-hash) node tx object is a broken shape: no hash is
/// lifted, so no `B256::ZERO` can ever enter guard content.
#[test]
fn hashless_predecessor_never_enters_guard_content() {
    assert_eq!(predecessor_hash(&serde_json::json!({})), None);
    assert_eq!(
        predecessor_hash(&serde_json::json!({"hash": "nothex"})),
        None
    );
    assert_eq!(
        predecessor_hash(&serde_json::json!({
            "hash": "0x0000000000000000000000000000000000000000000000000000000000000000"
        })),
        None
    );
    let usable = predecessor_hash(&serde_json::json!({
        "hash": "0x00000000000000000000000000000000000000000000000000000000000000ab"
    }))
    .expect("usable hash");
    assert!(!usable.is_zero());
}

/// One prefix rule at the hydration doors: a node field that carries a second
/// `0x` is not a quantity and refuses. A `0x0x14` spelling must never hydrate
/// as nonce 20, and a `0x0x`-spelled `hash` must never become the predecessor's
/// content identity.
#[test]
fn a_second_prefix_is_not_a_predecessor_field() {
    for spelling in ["0x0x", "0x0X", "0X0x", "0X0X"] {
        let hash =
            format!("{spelling}00000000000000000000000000000000000000000000000000000000000000ab");
        assert_eq!(
            predecessor_hash(&serde_json::json!({ "hash": hash })),
            None,
            "{hash} must not enter guard content"
        );
    }

    let doubled_input = serde_json::json!({
        "to": "0x0000000000000000000000000000000000000001",
        "value": "0x0",
        "input": "0x0xdeadbeef",
        "gas": "0x5208",
        "maxFeePerGas": "0x1",
        "maxPriorityFeePerGas": "0x1",
        "nonce": "0xa",
    });
    assert!(
        decode_predecessor(Address::ZERO, 10, &doubled_input).is_err(),
        "0x0x calldata is not the predecessor's input"
    );

    for (key, doubled) in [
        ("value", "0x0x0"),
        ("gas", "0x0x5208"),
        ("maxFeePerGas", "0x0x1"),
        ("maxPriorityFeePerGas", "0x0x1"),
        ("nonce", "0x0xa"),
    ] {
        let mut field = serde_json::json!({
            "to": "0x0000000000000000000000000000000000000001",
            "value": "0x0",
            "input": "0x",
            "gas": "0x5208",
            "maxFeePerGas": "0x1",
            "maxPriorityFeePerGas": "0x1",
            "nonce": "0xa",
        });
        field[key] = serde_json::json!(doubled);
        assert!(
            decode_predecessor(Address::ZERO, 10, &field).is_err(),
            "{key} {doubled} is not a quantity and must not hydrate"
        );
    }
}

#[test]
fn nonce_lane_failure_is_no_evidence_never_max() {
    // A failed read is no evidence: it must not fabricate u64::MAX
    // consumption for every tracked frame of the sender; the caller skips the
    // tick and every frame holds.
    assert!(nonce_lane_evidence::<()>(Err(())).is_none());
    assert!(
        nonce_lane_evidence::<()>(Ok(serde_json::json!(
            "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        )))
        .is_none(),
        "a nonce too wide for u64 is no evidence, never a saturated one"
    );
    assert_eq!(
        nonce_lane_evidence::<()>(Ok(serde_json::json!("0x7444"))),
        Some(29_764)
    );
}

/// A failed pending-lane read is NO pool evidence: the gap degrades to
/// empty, but the tick still runs the latest-lane classification and a
/// mined frontier rescues with an empty prefix.
#[test]
fn failed_pending_read_degrades_to_empty_gap_and_frontier_still_rescues() {
    let mut q = Quarantine::new();
    let f = parked(71);
    q.push(f.clone());
    let gap = pool_known_gap_for_tick(&q, f.from(), f.claimed_nonce(), None);
    assert!(
        gap.is_empty(),
        "a failed pending read yields no pool evidence"
    );
    let out = q.poll(f.from(), f.claimed_nonce(), &gap);
    assert_eq!(
        out[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![]
        },
        "the mined frontier is unaffected by the pending-lane failure"
    );
    assert!(q.is_empty());
}

/// A predecessor miss or decode failure hydrates nothing and routes the
/// rescue as transient: through the journal fold the original frame is
/// re-parked and no resolve is written.
#[test]
fn predecessor_hydration_failure_routes_transient_through_the_fold() {
    assert!(decode_predecessor(Address::ZERO, 10, &serde_json::Value::Null).is_err());
    assert!(decode_predecessor(Address::ZERO, 10, &serde_json::json!({"to": null})).is_err());
    let good = serde_json::json!({
        "to": "0x0000000000000000000000000000000000000001",
        "value": "0x0",
        "input": "0x",
        "gas": "0x5208",
        "maxFeePerGas": "0x1",
        "maxPriorityFeePerGas": "0x1",
        "nonce": "0xa",
    });
    let decoded = decode_predecessor(Address::ZERO, 10, &good).expect("valid predecessor");
    assert_eq!(decoded.nonce, 10);
    assert_eq!(decoded.gas_limit, 21_000);

    let journal = temp_journal("hydration-failure");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let mut q = Quarantine::new();
    let f = parked(72);
    route_failed_hydration(&f, &mut q, Some(&mut journal));
    assert!(q.is_tracked(f.hash()));
    assert_eq!(resolve_count(&path), 0, "a transient writes no resolve");
}

/// The empty-body family at the predecessor value door: `"value": ""` (and
/// the other empty spellings) refuse instead of hydrating a replayed
/// predecessor as value 0 — ruint reads "" as zero in every radix.
#[test]
fn the_predecessor_value_door_refuses_empty_bodies_in_every_spelling() {
    // The door never trimmed the wire text, so a padded spelling refuses too —
    // it did before the strict reader landed and must again.
    for value in ["", "  ", "0x", "0X", " 0x0 ", " 0 "] {
        let frame = serde_json::json!({
            "to": "0x0000000000000000000000000000000000000001",
            "value": value,
            "input": "0x",
            "gas": "0x5208",
            "maxFeePerGas": "0x1",
            "maxPriorityFeePerGas": "0x1",
            "nonce": "0xa",
        });
        assert!(
            decode_predecessor(Address::ZERO, 10, &frame).is_err(),
            "value {value:?} must refuse an empty body"
        );
    }
}

/// A type-0 (legacy) predecessor envelope carries `gasPrice` instead of the
/// EIP-1559 fee pair; the decode accepts it for both fee fields.
#[test]
fn legacy_type_zero_predecessor_decodes_via_gas_price() {
    let legacy = serde_json::json!({
        "to": "0x0000000000000000000000000000000000000001",
        "value": "0x0",
        "input": "0x",
        "gas": "0x5208",
        "gasPrice": "0x3b9aca00",
        "nonce": "0xa",
        "type": "0x0",
    });
    let decoded = decode_predecessor(Address::ZERO, 10, &legacy).expect("legacy envelope");
    assert_eq!(decoded.max_fee_per_gas, 1_000_000_000);
    assert_eq!(decoded.max_priority_fee_per_gas, 1_000_000_000);
}

/// An RPC-error (or null) hydration failure records no guard: the next tick
/// re-fires the identical rescue instead of sticking the frame.
#[test]
fn transient_hydration_failure_records_no_guard_and_retries() {
    let mut q = Quarantine::new();
    let f = parked(73);
    q.push(f.clone());
    assert_eq!(
        q.poll(f.from(), 10, &[10, 11])[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![10, 11]
        }
    );
    route_failed_hydration(&f, &mut q, None);
    assert_eq!(
        q.poll(f.from(), 10, &[10, 11])[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![10, 11]
        },
        "no guard was recorded, so the rescue retries"
    );
}

/// A structural decode failure suppresses the failed pool-pred list once,
/// while the frame still re-enters through the empty mined-frontier rescue.
#[test]
fn unhydratable_predecessor_suppresses_pool_pred_and_keeps_the_frontier() {
    let mut q = Quarantine::new();
    let f = parked(74);
    q.push(f.clone());
    assert_eq!(
        q.poll(f.from(), 10, &[10, 11])[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![10, 11]
        }
    );
    let content = [B256::repeat_byte(0xa1), B256::repeat_byte(0xa2)];
    route_unhydratable_hydration(&f, &[10, 11], &content, "unparseable value", &mut q, None);
    assert_eq!(
        q.poll_with_content(
            f.from(),
            10,
            &[10, 11],
            &[(10, content[0]), (11, content[1])]
        )[0]
        .1,
        QuarantineDecision::StillWaiting {
            unknown: vec![10, 11]
        },
        "the failed pool-pred list is suppressed while its content is unchanged"
    );
    // Head reaches the claim: the mined frontier needs no predecessors.
    assert_eq!(
        q.poll(f.from(), 12, &[])[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![]
        },
        "the empty mined-frontier rescue is a different evidence class"
    );
    assert!(q.is_empty());
}

/// Two consecutive identical `(hash, boundary)` re-parks write exactly one
/// journal line; the fold still shows the frame parked.
#[test]
fn consecutive_identical_gap_parks_write_one_journal_line() {
    let journal = temp_journal("gap-dedup");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let f = parked(75);
    let record = ParkRecord::new(
        &f.complete().expect("complete park").to_event(),
        f.expected_at_capture(),
        1,
    );
    let mut memo: GapParkMemo = None;
    assert!(record_gap_park(
        Some(&mut journal),
        &record,
        f.hash(),
        f.expected_at_capture(),
        &mut memo,
    ));
    assert!(
        !record_gap_park(
            Some(&mut journal),
            &record,
            f.hash(),
            f.expected_at_capture(),
            &mut memo,
        ),
        "a consecutive identical re-park is folded"
    );
    assert_eq!(park_line_count(&path), 1, "exactly one park line");
    let read = crate::gap_quarantine_journal::read_pending(&path).expect("read");
    assert_eq!(
        read.pending.len(),
        1,
        "the fold still shows the frame parked"
    );
}

struct TempJournal {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl TempJournal {
    fn path(&self) -> std::path::PathBuf {
        self.path.clone()
    }
}

impl Drop for TempJournal {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn temp_journal(tag: &str) -> TempJournal {
    let dir = std::env::temp_dir().join(format!(
        "degenbot-knobs-reentry-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join(crate::gap_quarantine_journal::JOURNAL_FILE_NAME);
    TempJournal { dir, path }
}

fn journal_kind_count(path: &std::path::Path, kind: &str) -> usize {
    std::fs::read_to_string(path).map_or(0, |raw| {
        raw.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["kind"].as_str() == Some(kind))
            .count()
    })
}

fn park_line_count(path: &std::path::Path) -> usize {
    journal_kind_count(path, "park")
}

fn resolve_count(path: &std::path::Path) -> usize {
    journal_kind_count(path, "resolve")
}

fn parked(hash_byte: u8) -> ParkedFrame {
    use alloy::primitives::{Address, Bytes, B256, U256};
    let mut raw = [0u8; 32];
    raw[0] = hash_byte;
    ParkedFrame::from_event(
        &degenbot_eventhub::PendingTx {
            chain_id: 1,
            from: Address::with_last_byte(7),
            to: None,
            value: U256::ZERO,
            data: Bytes::new(),
            gas: 300_000,
            max_fee_per_gas: 514_684_409,
            max_priority_fee_per_gas: 1_000_000_000,
            nonce: 12,
            hash: B256::from(raw),
            access_list: serde_json::json!([]),
            tx_type: 2,
            received_unix_ms: 1_700_000_000_000,
            raw_signed_tx: None,
        },
        10,
    )
}

/// P1: a transient re-entry failure re-parks the ORIGINAL frame and writes
/// no resolve, so the boot fold reloads it alive.
#[test]
fn transient_reentry_failure_reparks_and_leaves_no_resolve() {
    let journal = temp_journal("transient");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let mut q = Quarantine::new();
    let f = parked(61);
    journal_reentry_outcome(&f, ReentryOutcome::Transient, &mut q, Some(&mut journal));

    assert!(
        q.is_tracked(f.hash()),
        "the original frame is back in quarantine"
    );
    assert_eq!(
        resolve_count(&path),
        0,
        "a transient failure writes no resolve"
    );
}

/// P2: a gap-pending re-entry already re-parked the frame and wrote the
/// fresh park; the router adds no resolve and no duplicate.
#[test]
fn gap_pending_reentry_does_not_resolve_or_duplicate() {
    let journal = temp_journal("gap-pending");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let mut q = Quarantine::new();
    let f = parked(62);
    journal_reentry_outcome(&f, ReentryOutcome::Reparked, &mut q, Some(&mut journal));

    assert_eq!(q.len(), 0, "run_frame already re-parked; no duplicate");
    assert_eq!(resolve_count(&path), 0, "the fresh park is its own truth");
}

/// P2b: a blocked bid re-parked the frame and wrote its park inside the pass;
/// the router neither resolves it nor pushes a duplicate.
#[test]
fn blocked_reentry_does_not_resolve_or_duplicate() {
    let journal = temp_journal("blocked");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let mut q = Quarantine::new();
    let f = parked(65);
    journal_reentry_outcome(&f, ReentryOutcome::Reparked, &mut q, Some(&mut journal));

    assert_eq!(q.len(), 0, "the pass already re-parked; no duplicate");
    assert_eq!(
        resolve_count(&path),
        0,
        "a blocked bid never resolves the frame"
    );
}

/// A blocked bid parks at the frame's own nonce — a zero-width gap, because the
/// frame reached the submit stage at the frontier. The park is durable and
/// journal-deduped, the next frontier pass re-enters it with no predecessor
/// prefix, and a head that passed the claim reports the consumption for the
/// caller's classification.
#[test]
fn a_blocked_bid_parks_at_the_frontier_and_reenters_on_the_next_pass() {
    let journal = temp_journal("blocked-park");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let mut q = Quarantine::new();
    let f = parked(66);
    let ev = f.complete().expect("complete park").to_event();
    let mut memo: GapParkMemo = None;

    assert_eq!(
        park_blocked_frame(&ev, &mut q, Some(&mut journal), &mut memo),
        1,
        "the blocked frame is parked exactly once"
    );
    assert!(
        q.is_tracked(f.hash()),
        "a blocked bid is tracked, never resolved"
    );
    assert_eq!(park_line_count(&path), 1, "the park is durable");
    assert_eq!(resolve_count(&path), 0, "a blocked bid writes no resolve");

    let read = crate::gap_quarantine_journal::read_pending(&path).expect("read");
    assert_eq!(read.pending.len(), 1, "a restart resumes the blocked frame");
    assert_eq!(
        read.pending[0].expected_nonce, read.pending[0].claimed_nonce,
        "the park boundary is the frame's own nonce: it reached the frontier"
    );

    // The next frontier pass re-enters: no gap, so no predecessor prefix.
    assert_eq!(
        q.poll(f.from(), ev.nonce, &[])[0].1,
        QuarantineDecision::Rescue {
            predecessors: vec![]
        },
        "the blocked frame re-enters on the next frontier pass"
    );
    assert!(q.is_empty(), "the re-entered frame leaves the FSM");

    // Blocked again: the identical (hash, boundary) park is folded, so a
    // persistently blocked frame writes one park line, not one per head.
    assert_eq!(
        park_blocked_frame(&ev, &mut q, Some(&mut journal), &mut memo),
        1,
        "the re-entered frame is parked once more, not duplicated"
    );
    assert_eq!(
        park_line_count(&path),
        1,
        "the repeat park is journal-deduped"
    );

    // A head that passed the claim is chain evidence: the caller classifies the
    // consumption (the landed target's own receipt).
    assert_eq!(
        q.poll(f.from(), ev.nonce + 1, &[])[0].1,
        QuarantineDecision::NonceConsumed
    );
}

/// P3: a terminal re-entry writes exactly one resolve and never re-parks.
#[test]
fn terminal_reentry_writes_exactly_one_resolve() {
    let journal = temp_journal("terminal");
    let path = journal.path();
    let mut journal = QuarantineJournal::open(&path).expect("open");
    let mut q = Quarantine::new();
    let f = parked(63);
    journal_reentry_outcome(&f, ReentryOutcome::Terminal, &mut q, Some(&mut journal));

    assert_eq!(q.len(), 0, "a terminal outcome never re-parks");
    assert_eq!(resolve_count(&path), 1, "exactly one resolve");
}

/// A hosted lane's journal lands under its namespace; the standalone
/// single-strategy knobs keeps the process-global root (strict parity).
#[test]
fn lane_root_scopes_the_quarantine_journal() {
    let lane = std::path::PathBuf::from("/test-fixture/state/backrun");
    let hosted = quarantine_journal_path(Some(&lane)).expect("lane journal path");
    assert_eq!(
        hosted,
        lane.join(crate::gap_quarantine_journal::JOURNAL_FILE_NAME)
    );

    let global = quarantine_journal_path(None).expect("global journal path");
    assert!(
        global.ends_with(crate::gap_quarantine_journal::JOURNAL_FILE_NAME),
        "the unscoped path keeps the process-global journal file"
    );
    assert!(
        !global.starts_with(&lane),
        "an unscoped driver never writes into a lane namespace"
    );
}

/// An operator file naming chain 8453 with per-chain endpoint tables for both
/// chains: the shape a multi-chain host's operator writes.
const SESSION_8453_FILE: &str = concat!(
    "[session]\n",
    "chain_id = 8453\n",
    "\n",
    "[nodes.endpoints]\n",
    "1 = [\"ws://127.0.0.1:1\", \"http://127.0.0.1:1\"]\n",
    "8453 = [\"ws://127.0.0.1:8453\", \"http://127.0.0.1:8453\"]\n",
);

/// The same lists with no named chain: endpoints without a chain are
/// unselectable, because each list is keyed by chain id.
const NO_CHAIN_FILE: &str = concat!(
    "[nodes.endpoints]\n",
    "1 = [\"ws://127.0.0.1:1\", \"http://127.0.0.1:1\"]\n",
    "8453 = [\"ws://127.0.0.1:8453\", \"http://127.0.0.1:8453\"]\n",
);

/// The chain-1-only list: a host whose operator file still names mainnet
/// while its database was built for another chain.
const CHAIN_1_ENDPOINTS_FILE: &str = concat!(
    "[session]\n",
    "chain_id = 8453\n",
    "\n",
    "[nodes.endpoints]\n",
    "1 = [\"ws://127.0.0.1:1\", \"http://127.0.0.1:1\"]\n",
);

/// The operator file loaded over no environment, so a test reads exactly the
/// layers it wrote.
fn layers_from(dir: &std::path::Path, body: &str) -> degenbot_config::LoadedConfig {
    let path = dir.join("config.toml");
    std::fs::write(&path, body).expect("write the operator file");
    degenbot_config::BotConfigLoader::new()
        .without_env()
        .with_config_path(&path)
        .load()
        .expect("the operator file loads")
}

/// The node join names the chain it resolved for, and the head feed reads that
/// same value: a 8453 session reaches the 8453 endpoints of both scopes while
/// the chain-1 entries sit right beside them in the same file.
#[tokio::test]

async fn the_node_join_names_the_session_chain_it_resolved() {
    let dir = tempfile::tempdir().expect("temp dir");

    let loaded = layers_from(dir.path(), SESSION_8453_FILE);

    let join =
        super::resolve_backrun_node_join(&loaded, None, Arc::new(RecordingCapability::default()))
            .await
            .expect("the 8453 join resolves");

    assert_eq!(join.chain_id, 8453, "the join carries its resolved chain");

    // The request scope takes the most preferred feed-capable transport it

    // accepts, which here is the ws entry; what the assertion pins is that it

    // is chain 8453's entry and not the chain-1 row beside it in the same table.

    assert_eq!(
        join.rpc_url, "ws://127.0.0.1:8453",
        "the request scope reads the 8453 entry"
    );

    assert_eq!(
        crate::backrun_driver::driver_boot::head_ws_url(&loaded, join.chain_id).as_deref(),
        Some("ws://127.0.0.1:8453"),
        "the head feed reads the same chain's subscription entry"
    );
}

/// An explicit argument outranks the file layer, and the endpoints are then
/// read from the chain that argument named.
#[tokio::test]

async fn an_explicit_chain_argument_outranks_the_file_layer() {
    let dir = tempfile::tempdir().expect("temp dir");

    let loaded = layers_from(dir.path(), SESSION_8453_FILE);

    let join = super::resolve_backrun_node_join(
        &loaded,
        Some("1"),
        Arc::new(RecordingCapability::default()),
    )
    .await
    .expect("the chain-1 join resolves");

    assert_eq!(join.chain_id, 1);

    assert_eq!(
        join.rpc_url, "ws://127.0.0.1:1",
        "the override names the chain read from the table"
    );
}

/// A boot that cannot name its chain is a typed refusal. There is no
/// mainnet-shaped default to fall into, because every downstream artifact (the
/// endpoint tables, the connector index) is keyed by chain.
#[tokio::test]

async fn a_boot_that_cannot_name_its_chain_refuses() {
    let dir = tempfile::tempdir().expect("temp dir");

    let loaded = layers_from(dir.path(), NO_CHAIN_FILE);

    let error =
        super::resolve_backrun_node_join(&loaded, None, Arc::new(RecordingCapability::default()))
            .await
            .err()
            .expect("an unnamed chain never yields a join");

    assert!(
        matches!(error, super::BackrunBootError::SessionChain(_)),
        "the refusal is the chain, not the endpoint: {error:?}"
    );
}

/// A named chain with no endpoint for it is a refusal whose message names the
/// chain the boot needed — not a quiet fall-through to another chain's entry.
#[tokio::test]

async fn an_unresolved_endpoint_names_the_chain_the_boot_needed() {
    let dir = tempfile::tempdir().expect("temp dir");

    let loaded = layers_from(dir.path(), CHAIN_1_ENDPOINTS_FILE);

    let error =
        super::resolve_backrun_node_join(&loaded, None, Arc::new(RecordingCapability::default()))
            .await
            .err()
            .expect("8453 has no endpoint in a chain-1-only file");

    let message = error.to_string();

    assert!(
        message.contains("8453"),
        "the message names the chain it needed: {message}"
    );

    assert!(
        !message.contains("127.0.0.1:1"),
        "the refusal never points at another chain's endpoint: {message}"
    );
}

/// A Base session over a Base-built database loads the Base rows: the registry
/// the driver runs on is the configured chain's, at the same shape the
/// mainnet boot produced.
#[tokio::test]

async fn a_configured_chain_loads_its_own_connector_rows() {
    use alloy::primitives::address;

    const USDC_WETH_V2: alloy::primitives::Address =
        address!("b4e16d0168e52d35cacd2c6185b44281ec28c9dc");

    const USDC: alloy::primitives::Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

    const WETH: alloy::primitives::Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    let dir = tempfile::tempdir().expect("temp dir");

    let db_path = dir.path().join("connectors.db");

    seed_v2_connector(&db_path, 8453, USDC_WETH_V2, USDC, WETH);

    let resources = super::resolve_backrun_boot(
        Arc::new(degenbot_config::BotConfig::default()),
        db_path,
        join_for_chain(8453).await,
    )
    .await;

    assert!(
        resources.boot_error().is_none(),
        "a database built for the configured chain is not a refusal: {:?}",
        resources.boot_error()
    );

    let strategy = resources.strategy_boot(super::BackrunEcosystem::Txpool);

    assert!(
        strategy.registry().is_registered_pool(&USDC_WETH_V2),
        "the 8453 row is the row the driver serves"
    );

    assert_eq!(strategy.registry().registered_pool_count(), 1);
}

/// A session's connector index is keyed by its own chain: a 8453 session
/// pointed at a database that holds only chain-1 rows must refuse and NAME
/// 8453. Reading chain 1's rows here is a silent, well-formed, wrong-chain boot.
#[tokio::test]

async fn a_foreign_chain_database_refuses_and_names_the_chain() {
    use alloy::primitives::address;

    const USDC_WETH_V2: alloy::primitives::Address =
        address!("b4e16d0168e52d35cacd2c6185b44281ec28c9dc");

    const USDC: alloy::primitives::Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

    const WETH: alloy::primitives::Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    let dir = tempfile::tempdir().expect("temp dir");

    let db_path = dir.path().join("connectors.db");

    seed_v2_connector(&db_path, 1, USDC_WETH_V2, USDC, WETH);

    let resources = super::resolve_backrun_boot(
        Arc::new(degenbot_config::BotConfig::default()),
        db_path,
        join_for_chain(8453).await,
    )
    .await;

    let error = resources
        .boot_error()
        .expect("chain-1 rows are not a Base session's connector index")
        .clone();

    let message = error.to_string();

    assert!(
        message.contains("8453"),
        "the refusal names the chain it needed: {message}"
    );

    assert!(
        matches!(error, super::BackrunBootError::ConnectorIndex { .. }),
        "an empty index for the configured chain is the refusal: {error:?}"
    );

    let strategy = resources.strategy_boot(super::BackrunEcosystem::Txpool);

    assert!(
        !strategy.registry().is_registered_pool(&USDC_WETH_V2),
        "another chain's rows never enter the registry"
    );

    assert_eq!(strategy.registry().registered_pool_count(), 0);
}

/// A provider that dials nothing, over a join that names `chain_id`.
async fn join_for_chain(chain_id: u64) -> super::BackrunNodeJoin {
    super::BackrunNodeJoin {
        rpc_url: "http://127.0.0.1:1".to_string(),

        provider: Arc::new(
            AlloyProvider::new("http://127.0.0.1:1", DEFAULT_MAX_RETRIES)
                .await
                .expect("provider builds without a node"),
        ),

        chain_id,
        capability: Arc::new(super::AnyRequestTransport),
    }
}

/// One canonical USDC/WETH V2 connector under the exchange that chain's rows
/// name, written through the same schema the discovery writer uses.
fn seed_v2_connector(
    db_path: &std::path::Path,
    chain_id: i64,
    pool: alloy::primitives::Address,
    token0: alloy::primitives::Address,
    token1: alloy::primitives::Address,
) {
    let (db, _) = FixtureDb::open_for_writes(db_path).expect("seed db");

    db.lock()

        .execute("INSERT INTO exchanges (id, chain_id, name, active, factory, deployer) VALUES (1, ?1, 'uniswap_v2', 1, '0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f', NULL)", (chain_id,))
        .expect("seed exchange");

    db.upsert_v2_pools(
        chain_id,
        "uniswap_v2",
        1,
        10_000,
        &[degenbot_db::V2PoolRowInput {
            address: pool,
            token0_address: token0,
            token1_address: token1,
            fee_token0: 300,
            fee_token1: 300,
            stable: None,
        }],
    )
    .expect("seed v2 connector");
}

/// A node that answers `eth_chainId` with `served_chain_id` and nothing else,
/// so a join over it exercises the boot's chain binding without a live node.
fn join_over_node(chain_id: u64, served_chain_id: u64) -> super::BackrunNodeJoin {
    use alloy::network::Ethereum;
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::mock::{Asserter, MockTransport};

    // Generous pool: the boot's own read count is not the fixture contract, and
    // a second guard or retry must not exhaust the mock transport.
    const CHAIN_ID_READ_POOL: usize = 64;
    let asserter = Asserter::new();
    for _ in 0..CHAIN_ID_READ_POOL {
        asserter.push_success(&format!("0x{served_chain_id:x}"));
    }
    let client = ClientBuilder::default().transport(MockTransport::new(asserter), true);
    let inner = ProviderBuilder::new().connect_client(client).erased();
    super::BackrunNodeJoin {
        rpc_url: format!("http://node.local:{served_chain_id}"),
        provider: Arc::new(AlloyProvider::from_provider(
            Arc::new(inner) as Arc<dyn Provider<Ethereum>>
        )),
        chain_id,
        capability: Arc::new(super::AnyRequestTransport),
    }
}

/// A boot whose endpoint serves a different chain than the join named is a
/// typed refusal that names BOTH chain ids. The boot compares against
/// `join.chain_id` — the chain it already resolved — so the guard and the boot
/// can never disagree about which chain this session is.
#[tokio::test]
async fn a_node_serving_another_chain_refuses_the_boot_and_names_both() {
    let dir = tempfile::tempdir().expect("temp dir");

    let resources = super::resolve_backrun_boot(
        Arc::new(degenbot_config::BotConfig::default()),
        dir.path().join("connectors.db"),
        join_over_node(1, 8453),
    )
    .await;

    let error = resources
        .boot_error()
        .expect("a node serving another chain never boots")
        .clone();

    assert!(
        matches!(error, super::BackrunBootError::ChainMismatch { .. }),
        "a wrong-chain endpoint is the chain refusal, not a connector-index one: {error:?}"
    );

    let message = error.to_string();
    assert!(
        message.contains('1') && message.contains("8453"),
        "the refusal names the resolved chain and the served one: {message}"
    );

    let strategy = resources.strategy_boot(super::BackrunEcosystem::Txpool);
    assert_eq!(
        strategy.registry().registered_pool_count(),
        0,
        "a refused boot opens no lane"
    );
}

/// The matching node boots: the guard refuses a disagreement, not a working
/// endpoint.
#[tokio::test]
async fn a_node_serving_the_resolved_chain_boots() {
    let dir = tempfile::tempdir().expect("temp dir");

    let resources = super::resolve_backrun_boot(
        Arc::new(degenbot_config::BotConfig::default()),
        dir.path().join("connectors.db"),
        join_over_node(8453, 8453),
    )
    .await;

    assert!(
        resources.boot_error().is_none(),
        "an endpoint that serves the boot's chain is not a refusal: {:?}",
        resources.boot_error()
    );
}

// ── The injected node capability ─────────────────────────────────────────
//
// The boot resolves WHICH endpoint (chain + scope); the caller injects WHO
// dials it. These tests read both halves: what the scope chose, and whether
// the consumer that asked for it can actually reach a socket.

/// A dialer that answers every endpoint with a transport it never opens, and
/// records what it was asked for. A resolution test reads the endpoint the
/// scope chose without a node behind it.
#[derive(Default)]
struct RecordingCapability {
    asked: std::sync::Mutex<Vec<String>>,
}

impl RecordingCapability {
    fn asked(&self) -> Vec<String> {
        self.asked
            .lock()
            .expect("the recording lock is not poisoned")
            .clone()
    }
}

impl super::node_capability::NodeCapability for RecordingCapability {
    fn request_provider(
        &self,
        endpoint: &str,
        _chain_id: u64,
    ) -> super::node_capability::RequestProviderFuture<'_> {
        self.asked
            .lock()
            .expect("the recording lock is not poisoned")
            .push(endpoint.to_string());
        Box::pin(async move {
            use alloy::network::Ethereum;
            use alloy::providers::{Provider, ProviderBuilder};
            use alloy::rpc::client::ClientBuilder;
            use alloy::transports::mock::{Asserter, MockTransport};

            let client =
                ClientBuilder::default().transport(MockTransport::new(Asserter::new()), true);
            let inner = ProviderBuilder::new().connect_client(client).erased();
            Ok(Arc::new(AlloyProvider::from_provider(
                Arc::new(inner) as Arc<dyn Provider<Ethereum>>
            )))
        })
    }
}

/// An IPC node on a real unix socket: it answers `eth_chainId` and
/// `eth_callMany` and nothing else. A mock transport would prove nothing
/// here, because the transport is the subject.
fn ipc_node(dir: &std::path::Path, chain_id: u64) -> std::path::PathBuf {
    let served = format!("0x{chain_id:x}");
    let (path, _log) = crate::test_support::recording_ipc_node(dir, move |method, _params| {
        let result = match method {
            "eth_chainId" => serde_json::json!(served.as_str()),
            "eth_callMany" => serde_json::json!([{"success": true, "returnData": "0x"}]),
            _ => serde_json::Value::Null,
        };
        Ok(result)
    });
    path
}

/// The `eth_callMany` request the driver's sim gate sends, built by the same
/// composer the gate uses.
fn eth_call_many_probe() -> serde_json::Value {
    degenbot_submission::bundle::eth_call_many_bundle_sim_params(
        &[alloy::rpc::types::eth::TransactionRequest::default()
            .to(alloy::primitives::Address::ZERO)
            .input(alloy::rpc::types::eth::TransactionInput {
                input: None,
                data: Some(alloy::primitives::Bytes::new()),
            })],
        alloy::eips::BlockId::Number(alloy::eips::BlockNumberOrTag::Latest),
    )
}

/// What one socket endpoint produces for the two consumers that need it: the
/// chain the join's provider read back over the socket, and the sim
/// `eth_callMany` answer served by the client the same injected capability
/// built.
async fn join_and_sim_over(dir: &std::path::Path, endpoint: &str) -> (u64, serde_json::Value) {
    let body =
        format!("[session]\nchain_id = 31337\n\n[nodes.endpoints]\n31337 = [\"{endpoint}\"]\n");
    let loaded = layers_from(dir, &body);

    let join =
        super::resolve_backrun_node_join(&loaded, None, Arc::new(super::AnyRequestTransport))
            .await
            .expect("a socket path resolves a node join");

    assert_eq!(
        join.chain_id, 31337,
        "the join carries the chain its endpoint was resolved for"
    );
    assert_eq!(
        join.rpc_url, endpoint,
        "the join reports the endpoint as written"
    );

    let served = join
        .provider
        .get_chain_id()
        .await
        .expect("the join's provider answers which chain the node serves");

    let sim = join
        .capability
        .request_provider(&join.rpc_url, join.chain_id)
        .await
        .expect("the sim endpoint dials the same socket the join did");

    let result = sim
        .make_request("eth_callMany", eth_call_many_probe())
        .await
        .expect("the socket serves eth_callMany");

    (served, result)
}

/// The `ipc://` spelling of a local node reaches the driver: the node join's
/// provider reads the node's chain over the socket, and the sim client built
/// from the same endpoint serves the frame-sim request.
#[tokio::test]
async fn an_ipc_scheme_join_and_its_sim_client_reach_the_local_node() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = ipc_node(dir.path(), 31337);

    let (served, result) =
        join_and_sim_over(dir.path(), &format!("ipc://{}", socket.display())).await;

    assert_eq!(
        served, 31337,
        "the join's provider reached the node over the socket"
    );
    assert_eq!(
        result[0]["success"],
        serde_json::json!(true),
        "the sim client served eth_callMany over the socket: {result}"
    );
}

/// A bare socket path is the same transport: an operator who wrote the path
/// without the scheme gets the same join and the same sim client.
#[tokio::test]
async fn a_bare_socket_path_join_and_its_sim_client_reach_the_local_node() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = ipc_node(dir.path(), 31337);

    let (served, result) = join_and_sim_over(dir.path(), &socket.display().to_string()).await;

    assert_eq!(
        served, 31337,
        "the join's provider reached the node over the socket"
    );
    assert_eq!(
        result[0]["success"],
        serde_json::json!(true),
        "the sim client served eth_callMany over the socket: {result}"
    );
}

/// The boot hands the capability exactly the endpoint the request scope chose
/// — the transport is the caller's decision, the endpoint is the boot's.
#[tokio::test]
async fn the_boot_dials_exactly_the_endpoint_the_request_scope_chose() {
    let dir = tempfile::tempdir().expect("temp dir");
    let loaded = layers_from(dir.path(), SESSION_8453_FILE);
    let capability = Arc::new(RecordingCapability::default());

    let join = super::resolve_backrun_node_join(&loaded, None, capability.clone())
        .await
        .expect("the 8453 join resolves");

    assert_eq!(
        capability.asked(),
        vec!["ws://127.0.0.1:8453".to_string()],
        "the capability is asked for the resolved endpoint, and nothing else"
    );
    assert_eq!(join.rpc_url, "ws://127.0.0.1:8453");
}

/// A file whose only entry for the session chain is an HTTP endpoint. A
/// request consumer can use it; a feed cannot.
const HTTP_ONLY_FEED_FILE: &str = concat!(
    "[session]\n",
    "chain_id = 8453\n",
    "\n",
    "[nodes.endpoints]\n",
    "8453 = [\"http://127.0.0.1:8453\"]\n",
);

/// The head feed reads the SUBSCRIPTION scope, and the operator's http entry
/// is not one: the request scope accepts the same file's http entry, so the
/// contrast is the capability, not a missing endpoint.
#[test]
fn the_head_feed_never_downgrades_to_the_http_entry() {
    let dir = tempfile::tempdir().expect("temp dir");
    let loaded = layers_from(dir.path(), HTTP_ONLY_FEED_FILE);

    assert_eq!(
        degenbot_config::resolve_node_request_uri(
            &loaded,
            8453,
            &degenbot_config::NodeOverrides::new(),
        )
        .expect("a request consumer accepts the http entry")
        .value,
        "http://127.0.0.1:8453",
        "the file does serve requests"
    );

    assert_eq!(
        super::driver_boot::head_ws_url(&loaded, 8453),
        None,
        "an http entry never becomes the head feed; the driver polls instead"
    );

    let error = degenbot_config::resolve_node_subscription_uri(
        &loaded,
        8453,
        &degenbot_config::NodeOverrides::new(),
    )
    .expect_err("an http endpoint is not a feed");

    let message = error.to_string();
    assert!(
        message.contains("ipc") && message.contains("ws"),
        "the refusal names the two transports a feed accepts: {message}"
    );
}

/// An `ipc` entry the config layer accepts and the transport classifies as a
/// socket, but whose path has no listener: an absolute path under the temp
/// directory. The config table is a naming layer and the transport is a dialing
/// one; the dial fails, and the boot surfaces that failure as a typed refusal
/// naming the endpoint rather than a panic.
#[tokio::test]
async fn an_undialable_join_endpoint_is_a_typed_refusal() {
    let dir = tempfile::tempdir().expect("temp dir");
    let endpoint = dir.path().join("node.ipc");
    let body = format!(
        "[session]\nchain_id = 31337\n\n[nodes.endpoints]\n31337 = [\"{}\"]\n",
        endpoint.display()
    );
    let loaded = layers_from(dir.path(), &body);

    let error =
        super::resolve_backrun_node_join(&loaded, None, Arc::new(super::AnyRequestTransport))
            .await
            .err()
            .expect("a socket path with no listener never yields a join");

    assert!(
        matches!(error, super::BackrunBootError::NodeJoin(_)),
        "the refusal is the endpoint: {error:?}"
    );
    let rendered = endpoint.display().to_string();
    assert!(
        error.to_string().contains(&rendered),
        "the refusal names the endpoint it could not dial: {error}"
    );
}

#[tokio::test]
async fn an_undialable_sim_endpoint_is_a_typed_refusal() {
    let error = super::AnyRequestTransport
        .request_provider("sim.local/fast", 1)
        .await
        .err()
        .expect("a schemeless sim endpoint never yields a client");

    assert!(
        error.contains("sim.local/fast"),
        "the refusal names the sim endpoint it could not dial: {error}"
    );
}

// ── The wallet gas-price policy ─────────────────────────────────────────
//
// The bid's wallet cost prices NOTHING on a failed read: transport
// refusals and absent blocks propagate through the driver's error channel,
// and only a block the chain proves pre-EIP-1559 prices at the explicit
// legacy policy. Every failure class is producible from a scripted
// reader, never a live node.

use super::driver_policy::{
    head_evidence, initial_priced_head, priced_head_at, priced_head_for_head, wallet_gas_cost,
    BaseFeeAnswer, BlockFeeFuture, BlockFeeReader, HeadEvidence, LEGACY_NEXT_BASE_FEE_WEI,
};
use crate::frame_pipeline::PricedHead;
use degenbot_eventhub::{ChainAnchor, Head, HeadMetadata};

fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(
        1,
        number,
        B256::with_last_byte(0xaa),
        B256::with_last_byte(0xbb),
    )
    .expect("the fixture head names its chain, its hash, and its parent")
}

fn head_at(number: u64) -> Head {
    Head::new(anchor(number), None)
}

/// A scripted block/fee reader: each read answers from a canned result and
/// records the block number the fee read was asked for, so a test can prove
/// which head the policy priced without a live HTTP service.
struct FakeFeeReader {
    head: Result<u64, String>,
    fee: Result<BaseFeeAnswer, String>,
    asked: std::sync::Mutex<Option<u64>>,
}

impl FakeFeeReader {
    fn new(head: Result<u64, String>, fee: Result<BaseFeeAnswer, String>) -> Self {
        Self {
            head,
            fee,
            asked: std::sync::Mutex::new(None),
        }
    }

    fn asked(&self) -> Option<u64> {
        *self
            .asked
            .lock()
            .expect("the scripted lock is not poisoned")
    }
}

impl BlockFeeReader for FakeFeeReader {
    fn head_number(&self) -> BlockFeeFuture<'_, Result<u64, String>> {
        let head = self.head.clone();
        Box::pin(async move { head })
    }

    fn base_fee_wei(&self, block: u64) -> BlockFeeFuture<'_, Result<BaseFeeAnswer, String>> {
        *self
            .asked
            .lock()
            .expect("the scripted lock is not poisoned") = Some(block);
        let fee = self.fee.clone();
        Box::pin(async move { fee })
    }
}

/// The pricing inputs every expected value below is hand-computed from:
/// `bundle_gas_est` `300_000` at `priority_fee_gwei` 2.
fn pricing_cfg() -> crate::backrun::BackrunConfig {
    crate::backrun::BackrunConfig {
        feed_url: String::new(),
        rpc_url: String::from("http://mock-node.local"),
        key_file: None,
        bid_mode: true,
        budget_wei: alloy::primitives::U256::from(1_000_000_000_000_000_000u64),
        max_bundle_wei: alloy::primitives::U256::from(1_000_000_000_000_000_000u64),
        stop_file: std::path::PathBuf::from("/nonexistent/degenbot-stop"),
        dry_run: false,
        bribe_bips: 0,
        bundle_gas_est: 300_000,
        gas_floor_wei: 0,
        verify_ticks: degenbot_substrate::pool_ingress::VerifyLevel::default(),
        priority_fee_gwei: 2,
        sim_url: None,
        rank_evidence: false,
        connectors: 8,
        cycle_max_hops: 4,
        fixture_head: None,
        executor: String::from("0x00000000000000000000000000000000000000e1"),
        operator: String::from("0x00000000000000000000000000000000000000e0"),
        dry_run_jsonl: None,
        submission: SubmissionSlot::PublicFanOut { relays: Vec::new() },
        aave_markets: Vec::new(),
    }
}

/// A failed block read prices NOTHING: no priced head exists, so no bid can
/// carry a fee the chain never proved.
#[tokio::test]
async fn a_failed_block_read_never_prices_a_bid() {
    let reader = FakeFeeReader::new(Ok(7), Err(String::from("rpc timeout")));

    let priced = priced_head_at(&reader, 7, HeadEvidence::Unread).await;
    let error = priced.expect_err("a refused read prices nothing");

    assert!(
        matches!(error, super::BackrunBootError::WalletGasPriceTransport(_)),
        "a transport refusal is its own class, not a missing block: {error:?}"
    );
    assert!(
        error.to_string().contains("rpc timeout"),
        "the refusal carries the transport's own message: {error}"
    );
}

/// A missing block prices nothing and is never priced as block zero: the
/// refusal names the number the node did not have.
#[tokio::test]
async fn missing_block_is_no_price_never_block_zero() {
    let reader = FakeFeeReader::new(Ok(7), Ok(BaseFeeAnswer::MissingBlock));

    let priced = priced_head_at(&reader, 7, HeadEvidence::Unread).await;
    let error = priced.expect_err("a block the node does not have prices nothing");

    assert_eq!(
        error,
        super::BackrunBootError::WalletGasPriceMissingBlock(7)
    );
}

/// A block whose header carries no base fee is refused by name, never priced
/// at the invented 30-gwei legacy constant.
#[tokio::test]
async fn an_absent_base_fee_block_is_refused_not_priced_at_legacy() {
    let reader = FakeFeeReader::new(Ok(7), Ok(BaseFeeAnswer::MissingBaseFee));

    let error = priced_head_at(&reader, 7, HeadEvidence::Unread)
        .await
        .expect_err("a header with no base fee prices nothing");
    assert_eq!(
        error,
        super::BackrunBootError::WalletGasPriceMissingBaseFee(7)
    );
}

/// The bid's `base_fee_next` is the priced head's own value: one `*12/10`
/// derivation stands between the block read and the fee the submission sizes
/// `maxFeePerGas` from.
#[tokio::test]
async fn the_bid_carries_the_priced_next_base_fee() {
    let cfg = pricing_cfg();
    let reader = FakeFeeReader::new(Ok(42), Ok(BaseFeeAnswer::Fee(10_000_000_000)));

    let priced = priced_head_at(&reader, 42, HeadEvidence::Unread)
        .await
        .expect("a fresh base fee prices");

    assert_eq!(priced.number, 42, "the price names the head it read");
    assert_eq!(
        priced.base_fee_next, 12_000_000_000,
        "one *12/10 derivation: 10 gwei x 1.2"
    );
    assert_eq!(
        wallet_gas_cost(priced, &cfg),
        4_200_000_000_000_000,
        "300_000 gas x (12 gwei next base fee + 2 gwei priority)"
    );
    assert_eq!(reader.asked(), Some(42), "the price rides the head it read");
}

/// The boot's price rides the head the node reports, never block zero.
#[tokio::test]
async fn the_boot_prices_the_head_it_fetched() {
    let cfg = pricing_cfg();
    let reader = FakeFeeReader::new(Ok(42), Ok(BaseFeeAnswer::Fee(10_000_000_000)));

    let priced = initial_priced_head(&reader)
        .await
        .expect("a fresh base fee prices");

    assert_eq!(
        priced,
        PricedHead {
            number: 42,
            base_fee_next: 12_000_000_000,
        }
    );
    assert_eq!(wallet_gas_cost(priced, &cfg), 4_200_000_000_000_000);
    assert_eq!(
        reader.asked(),
        Some(42),
        "the fee read rides the fetched head"
    );
}

/// A failed head read is no head: the initial price propagates the refusal
/// and prices nothing, rather than pricing block zero.
#[tokio::test]
async fn head_read_failure_is_no_price_never_block_zero() {
    let reader = FakeFeeReader::new(
        Err(String::from("connection refused")),
        Ok(BaseFeeAnswer::Fee(10_000_000_000)),
    );

    let priced = initial_priced_head(&reader).await;
    let error = priced.expect_err("a head that never arrived prices nothing");

    assert!(
        matches!(error, super::BackrunBootError::WalletGasPriceTransport(_)),
        "the head read fails at the transport: {error:?}"
    );
    assert!(
        error.to_string().contains("connection refused"),
        "the refusal carries the transport's own message: {error}"
    );
    assert_eq!(
        reader.asked(),
        None,
        "no fee read rides a head that never arrived"
    );
}

// ── The head-advance price gate ─────────────────────────────────────────

/// A failed refresh at a head prices NOTHING at it: the head stays
/// unhandled, so no compose or frame pass at that head can ride the
/// previous cost and no state claims a head the gate could not price was
/// handled.
#[tokio::test]
async fn a_head_with_a_transport_failure_is_skipped_not_priced() {
    let cfg = pricing_cfg();
    let reader = FakeFeeReader::new(Ok(42), Err(String::from("rpc timeout")));
    let gate = AtomicU64::new(777);
    let dispatcher = Mutex::new(Dispatcher::for_block(5));
    let mut cursor = 5;

    let head = head_at(42);
    let advanced = advance_priced_head(&reader, &head, &cfg, &gate, &dispatcher, &mut cursor).await;
    let error = advanced.expect_err("a refused refresh never handles the head");

    assert!(
        matches!(error, super::BackrunBootError::WalletGasPriceTransport(_)),
        "the refusal is the transport's own class: {error:?}"
    );
    assert_eq!(
        dispatcher
            .lock()
            .expect("the test lock is not poisoned")
            .current_block(),
        5,
        "the dispatcher never claims a head the gate could not price"
    );
    assert_eq!(cursor, 5, "the loop cursor never claims that head");
    assert_eq!(
        gate.load(Ordering::Relaxed),
        777,
        "the compose gate is never committed a price the refresh did not prove"
    );
}

/// A fresh refresh keeps normal head processing: the gate commits the
/// freshly derived cost and the head becomes handled.
#[tokio::test]
async fn a_fresh_gas_price_refresh_advances_the_head_and_the_gate() {
    let cfg = pricing_cfg();
    let reader = FakeFeeReader::new(Ok(42), Ok(BaseFeeAnswer::Fee(10_000_000_000)));
    let gate = AtomicU64::new(777);
    let dispatcher = Mutex::new(Dispatcher::for_block(5));
    let mut cursor = 5;

    let head = head_at(42);
    let advanced = advance_priced_head(&reader, &head, &cfg, &gate, &dispatcher, &mut cursor).await;
    let priced = advanced.expect("a fresh price handles the head");
    assert_eq!(
        priced,
        PricedHead {
            number: 42,
            base_fee_next: 12_000_000_000,
        },
        "the handled head hands back the one price the bid carries"
    );

    assert_eq!(
        gate.load(Ordering::Relaxed),
        4_200_000_000_000_000,
        "the gate commits the fresh cost: 300_000 gas x (10 gwei x 1.2 + 2 gwei)"
    );
    assert_eq!(
        dispatcher
            .lock()
            .expect("the test lock is not poisoned")
            .current_block(),
        42
    );
    assert_eq!(cursor, 42);
}

/// A full header prices its own base fee: the wallet cost uses the header's fee
/// through the SAME `*12/10` next-base-fee derivation, and the fee reader is
/// never asked — no redundant block read rides a head that already proved it.
#[tokio::test]
async fn a_full_head_prices_at_one_point_two_times_the_header_fee_without_a_refetch() {
    let cfg = pricing_cfg();
    let reader = FakeFeeReader::new(Ok(42), Err(String::from("must not read")));
    let head = Head::new(
        anchor(42),
        Some(HeadMetadata {
            timestamp: 0,
            base_fee_per_gas: Some(10_000_000_000),
            gas_used: 0,
            gas_limit: 0,
        }),
    );

    let priced = priced_head_for_head(&reader, &head)
        .await
        .expect("a full header prices from its own metadata");

    assert_eq!(priced.base_fee_next, 12_000_000_000);
    assert_eq!(
        wallet_gas_cost(priced, &cfg),
        4_200_000_000_000_000,
        "300_000 gas x (12 gwei next base fee + 2 gwei priority)"
    );
    assert_eq!(
        reader.asked(),
        None,
        "a full header's fee needs no block read"
    );
}

/// A full header that carries no base fee refuses rather than pricing at the
/// legacy constant, still with no extra read.
#[tokio::test]
async fn a_head_without_a_base_fee_refuses_the_price() {
    let reader = FakeFeeReader::new(Ok(42), Err(String::from("must not read")));
    let head = Head::new(
        anchor(42),
        Some(HeadMetadata {
            timestamp: 0,
            base_fee_per_gas: None,
            gas_used: 0,
            gas_limit: 0,
        }),
    );

    let error = priced_head_for_head(&reader, &head)
        .await
        .expect_err("a fee-less header prices nothing");
    assert_eq!(
        error,
        super::BackrunBootError::WalletGasPriceMissingBaseFee(42)
    );
    assert_eq!(
        reader.asked(),
        None,
        "the header's own fee-less evidence needs no read"
    );
    assert_eq!(
        head_evidence(head.metadata()),
        HeadEvidence::Observed(BaseFeeAnswer::MissingBaseFee)
    );
}

/// A number-only head proves nothing about its fee, so the policy reads the
/// block: the polled clock keeps the fee reader.
#[tokio::test]
async fn a_number_only_head_falls_back_to_the_fee_reader() {
    let cfg = pricing_cfg();
    let reader = FakeFeeReader::new(Ok(42), Ok(BaseFeeAnswer::Fee(10_000_000_000)));
    let head = head_at(42);

    let priced = priced_head_for_head(&reader, &head)
        .await
        .expect("a number-only head prices through the reader");

    assert_eq!(priced.base_fee_next, 12_000_000_000);
    assert_eq!(wallet_gas_cost(priced, &cfg), 4_200_000_000_000_000);
    assert_eq!(
        reader.asked(),
        Some(42),
        "a number-only head falls back to the block read"
    );
    assert_eq!(head_evidence(head.metadata()), HeadEvidence::Unread);
}

/// A closed clock paces without advancing: the loop's head step returns no
/// head after one wait, so no dispatcher, cursor, or gate moves. Paused clock:
/// the pacing wait is virtual, so the assertion is the loop's own arithmetic —
/// exactly one `HEAD_WATCH_WAIT`, which is neither a spin nor a second wait.
#[tokio::test(start_paused = true)]
async fn a_closed_backrun_clock_paces_without_advancing() {
    use degenbot_eventhub::Hub;

    let hub = Hub::new();
    let publisher = hub
        .claim_head_source()
        .expect("the fresh clock is unclaimed");
    drop(publisher);
    let mut head = hub.subscribe_head();

    let started = tokio::time::Instant::now();
    let observed = super::driver_loop::await_head_advance(&mut head).await;

    assert!(observed.is_none(), "a closed clock advances nothing");
    assert_eq!(
        started.elapsed(),
        super::driver_loop::HEAD_WATCH_WAIT,
        "the closed clock paces one wait instead of spinning"
    );
}

// ─────────── Aave work admission at the real seams ───────────

/// The activation where work actually crosses it: the driver boot's
/// startup admission (`DriverHandle::start` over a facet that declares Aave
/// market DB state through its `aave_markets` config key) and the frame's work
/// admission (`run_frame`, which keeps the admitted pin and anchors the work
/// unit on it). A pool-only facet declares nothing and its frames run
/// unchanged.
mod aave_admission {
    use super::*;
    use crate::backrun_strategy::BackrunStrategy;
    use crate::execution_context::ExecutionContext;
    use crate::frame_pipeline::{build_block_handle, PipelineConfig};
    use crate::market_context::MarketContext;
    use alloy::primitives::{address, U256};
    use degenbot_db::{
        create_new_database, DegenbotDb, Lifecycle, Mode, ProjectionId, ProjectionWriterGuard,
        RunRegistry, RunStart, StatusUpdate,
    };
    use degenbot_eventhub::{Hub, PendingTx};
    use degenbot_submission::submission_ledger::SubmissionLedger;
    use degenbot_substrate::nonce::{LanePolicy, NonceAuthority, NonceLane, StrategyId};
    use degenbot_substrate::SimAnchorState;

    const MARKET: i64 = 5;
    const CHAIN_HEAD: u64 = 21_000_000;

    fn now_ms() -> i64 {
        i64::try_from(degenbot_core::time::unix_ms()).unwrap_or(i64::MAX)
    }

    /// The offline chain the arms judge against: one pinned head, no network,
    /// every observation and replay read answered from this same view.
    fn offline() -> Arc<AlloyProvider> {
        use degenbot_rpc::offline::OfflineProvider;
        Arc::new(
            OfflineProvider::from_json_str(
                &serde_json::json!({
                    "chain_id": 1u64,
                    "block_number": CHAIN_HEAD,
                    "timestamp": 0u64,
                    "calls": {},
                    "code": {},
                })
                .to_string(),
            )
            .expect("valid offline JSON")
            .as_alloy_provider(),
        )
    }

    fn market_scope(path: &std::path::Path) -> ProjectionId {
        ProjectionId::aave_market(path, MARKET).expect("a market scope")
    }

    /// The continuous updater the gate must observe.
    struct Updater {
        fixture: FixtureDb,
        _guard: ProjectionWriterGuard,
        registry: RunRegistry,
        run: degenbot_db::StartedRun,
    }

    impl Updater {
        fn following(path: &std::path::Path, cursor: i64) -> Self {
            let scope = market_scope(path);
            let guard =
                ProjectionWriterGuard::acquire(path, std::slice::from_ref(&scope)).expect("fence");
            let (fixture, _state) = FixtureDb::open_for_writes(path).expect("fixture handle");
            let registry = RunRegistry::new(path).expect("run registry");
            let run = {
                let mut conn = fixture.lock();
                registry
                    .start(
                        &mut conn,
                        &guard,
                        RunStart {
                            mode: Mode::Continuous,
                            target_spec: None,
                            family: None,
                            pending_action_resolved: false,
                            now_ms: now_ms(),
                        },
                    )
                    .expect("start the run")
            };
            let mut updater = Self {
                fixture,
                _guard: guard,
                registry,
                run,
            };
            updater.record(Lifecycle::Following, cursor);
            updater
        }

        fn record(&mut self, lifecycle: Lifecycle, cursor: i64) {
            let mut conn = self.fixture.lock();
            self.registry
                .record_status(
                    &mut conn,
                    &self.run,
                    StatusUpdate {
                        lifecycle: Some(lifecycle),
                        cursor: Some(cursor),
                        observed_head: Some(cursor),
                        ..StatusUpdate::default()
                    },
                    now_ms(),
                )
                .expect("record the status");
        }
    }

    /// The process-global trace slot. `frame_pipeline` resolves the config
    /// holder's `logging.trace_jsonl` PER EVENT, so a second traced window
    /// running concurrently reinstalls the path mid-window and redirects the
    /// first window's events into its own capture. One owner at a time: the
    /// guard is acquired before the reinstall and held through drive and read.
    static TRACE_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Restores the previous process config when the traced window closes and
    /// detaches the window's private frame-decision sink.
    struct TracedConfigGuard {
        _slot: tokio::sync::MutexGuard<'static, ()>,
        previous: Arc<degenbot_config::BotConfig>,
        decisions: FrameDecisionCapture,
    }

    impl TracedConfigGuard {
        fn decisions(&self) -> Vec<(String, String)> {
            self.decisions
                .lock()
                .expect("the frame-decision capture is never poisoned")
                .clone()
        }
    }

    impl Drop for TracedConfigGuard {
        fn drop(&mut self) {
            *ACTIVE_FRAME_DECISIONS
                .lock()
                .expect("the active frame-decision sink is never poisoned") = None;
            let _ = degenbot_config::holder::reinstall_for_tests(Arc::clone(&self.previous));
        }
    }

    /// The capture the arms assert over: one self-installed trace file per
    /// test, with events keyed by the frame's hash and one private
    /// frame-decision sink. Owns [`TRACE_SLOT`] for the caller's full traced
    /// window and restores the prior config on drop.
    async fn traced(name: &str) -> (TracedConfigGuard, std::path::PathBuf) {
        let slot = TRACE_SLOT.lock().await;
        let previous = Arc::clone(degenbot_config::holder::config_arc());
        let path = std::env::temp_dir().join(format!("m26b-{name}-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut boot = degenbot_config::BotConfig::default();
        boot.logging.trace_jsonl = Some(path.clone());
        let _ = degenbot_config::holder::reinstall_for_tests(Arc::new(boot));
        install_frame_decision_capture();
        let decisions: FrameDecisionCapture = Arc::new(Mutex::new(Vec::new()));
        *ACTIVE_FRAME_DECISIONS
            .lock()
            .expect("the active frame-decision sink is never poisoned") =
            Some(Arc::clone(&decisions));
        (
            TracedConfigGuard {
                _slot: slot,
                previous,
                decisions,
            },
            path,
        )
    }

    fn frame_events(path: &std::path::Path, ev: &PendingTx) -> Vec<serde_json::Value> {
        let expected = ev.hash.to_string();
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| {
                event["hash"].as_str() == Some(expected.as_str())
                    || event["tx"]
                        .as_str()
                        .is_some_and(|tx| tx.eq_ignore_ascii_case(&expected))
            })
            .collect()
    }

    fn frame(hash_byte: u8) -> PendingTx {
        PendingTx {
            chain_id: 1,
            from: Address::repeat_byte(0x11),
            to: Some(Address::repeat_byte(0x22)),
            value: U256::ZERO,
            data: alloy::primitives::Bytes::new(),
            gas: 100_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 1,
            nonce: 0,
            hash: B256::repeat_byte(hash_byte),
            access_list: serde_json::json!([]),
            tx_type: 2,
            received_unix_ms: 0,
            raw_signed_tx: None,
        }
    }

    fn lane() -> Arc<NonceLane<SubmissionLedger>> {
        let authority = Arc::new(NonceAuthority::new(0));
        Arc::new(authority.mint_lane(
            StrategyId::new("aave-arm"),
            Arc::new(SubmissionLedger::new()),
            LanePolicy::default(),
        ))
    }

    /// Drive ONE frame through the real `run_frame` seam. `replay: false`
    /// hands the pass no replay handle at all, so a refused pass can prove it
    /// ended before any pipeline stage touched state.
    async fn drive_frame(
        rt: &mut MarketContext,
        provider: &Arc<AlloyProvider>,
        head: u64,
        ev: &PendingTx,
        replay: bool,
    ) -> FrameOutcome {
        let execution =
            ExecutionContext::ethereum(address!("0x30b28ed8aa581fbc0191c3b532b0697773070e97"));
        let mut strategy = BackrunStrategy::new(execution);
        let knobs =
            MevblockerBackrun::from_config(&degenbot_config::BotConfig::default(), String::new())
                .into_config();
        let pl = PipelineConfig {
            execution,
            owner: address!("0x5c603b8a137a40426e0ddfa981ec10c245af080e"),
            bribe_bips: 0,
            wallet_gas_cost_wei: Arc::new(AtomicU64::new(0)),
            gas_floor_wei: U256::ZERO,
            fixture_mode: false,
        };
        let anchor_state = SimAnchorState::default();
        let mut handle = if replay {
            Some(
                build_block_handle(
                    provider,
                    CHAIN_HEAD,
                    LEGACY_NEXT_BASE_FEE_WEI,
                    &execution,
                    &rt.warm_cache,
                    &anchor_state,
                )
                .await
                .expect("the replay handle builds over the offline chain"),
            )
        } else {
            None
        };
        // This harness carries no money path (its wallet cost is zero): the
        // passes it drives end at the work-admission seam.
        let priced = crate::frame_pipeline::PricedHead {
            number: head,
            base_fee_next: 0,
        };
        let mut spent = U256::ZERO;
        let dispatcher = Arc::new(Mutex::new(Dispatcher::for_block(head)));
        let nonce_lane = lane();
        let gap_probe = crate::gap_probe::GapProbe::new(Arc::clone(provider));
        let mut quarantine = Quarantine::new();
        let mut memo: GapParkMemo = None;
        run_frame(
            ev,
            FEED_PREFIX,
            rt,
            &mut strategy,
            provider,
            provider,
            &knobs,
            &pl,
            &mut handle,
            head,
            priced,
            &mut spent,
            &dispatcher,
            &nonce_lane,
            None,
            &gap_probe,
            &mut quarantine,
            None,
            &mut memo,
        )
        .await
    }

    /// The startup composition at its real caller: `DriverHandle::start` over
    /// a boot product whose facet declared its `aave_markets`, with no
    /// continuous updater behind it. The boot refuses typed and actionable
    /// before any driver starts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_declared_startup_without_a_healthy_updater_refuses_at_the_driver_boot() {
        use degenbot_db::V2PoolRowInput;

        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("connectors.db");
        {
            let (db, _) = FixtureDb::open_for_writes(&db_path).expect("seed db");
            db.lock()
                .execute(
                    "INSERT INTO exchanges (id, chain_id, name, active, \
                     factory, deployer) VALUES (1, 1, 'uniswap_v2', 1, \
                     '0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f', NULL)",
                    (),
                )
                .expect("seed exchange");
            db.upsert_v2_pools(
                1,
                "uniswap_v2",
                1,
                10_000,
                &[V2PoolRowInput {
                    address: Address::repeat_byte(0xb1),
                    token0_address: Address::repeat_byte(0xa1),
                    token1_address: Address::repeat_byte(0xa2),
                    fee_token0: 300,
                    fee_token1: 300,
                    stable: None,
                }],
            )
            .expect("seed v2 connector");
        }
        let mut config = degenbot_config::BotConfig::default();
        config.strategy.mevblocker_backrun.aave_markets = Some(String::from("5"));
        let provider = offline();
        let resources = crate::backrun_driver::resolve_backrun_boot(
            Arc::new(config),
            db_path,
            crate::backrun_driver::BackrunNodeJoin {
                rpc_url: String::from("http://offline.invalid"),
                provider: Arc::clone(&provider),
                chain_id: 1,
                capability: Arc::new(crate::backrun_driver::AnyRequestTransport),
            },
        )
        .await;
        let boot = resources.strategy_boot(crate::backrun_driver::BackrunEcosystem::Mevblocker);
        let hub = Hub::new();
        let head_source = hub.subscribe_head();

        let refused = crate::backrun_driver::BackrunDriver::start(
            boot,
            head_source,
            None,
            lane(),
            None,
            StopLatch::new(),
        )
        .await;
        let error = refused
            .err()
            .expect("no continuous updater admits the declared markets");
        assert!(
            matches!(
                error,
                crate::backrun_driver::BackrunBootError::AaveAdmission(_)
            ),
            "the startup refusal is its own typed boot class: {error:?}"
        );
        assert!(
            error.to_string().contains("cannot start"),
            "the refusal is actionable: {error}"
        );
    }

    /// A gated frame whose market has no healthy updater ends its pass at the
    /// work-admission seam — before any pipeline stage reads state.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_gated_unhealthy_frame_ends_aave_work_refused_before_pipeline_state_reads() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("aave.db");
        create_new_database(&path).expect("fresh database");
        let db = Arc::new(
            DegenbotDb::open(&path)
                .map(|(db, _)| db)
                .expect("read handle"),
        );
        let provider = offline();
        let (trace_guard, trace) = traced("unhealthy").await;
        let ev = frame(0x11);

        let declared = vec![String::from("5")];
        let refused = crate::aave_state::compose_boot_gate(&declared, Some(&db), &provider)
            .await
            .err()
            .expect("no run record refuses the startup admission");
        assert!(
            matches!(refused, crate::aave_state::AaveBootRefusal::Startup(_)),
            "the refusal is the startup admission's own typed category: {refused:?}"
        );
        assert!(
            refused.to_string().contains("cannot start"),
            "actionable: {refused}"
        );

        // The runtime a declared facet carries: the gate reached past startup,
        // and the FRAME seam is what blocks the work.
        let gate = crate::aave_state::AaveStateGate::new(
            Arc::clone(&db),
            crate::aave_state::AaveStateDependency::new([market_scope(&path)]).expect("one market"),
        );
        let mut rt = MarketContext::new(
            1,
            None,
            crate::strategy_kit::StrategyKit::resolve(
                None,
                None,
                None,
                None,
                degenbot_substrate::pool_ingress::VerifyLevel::default(),
                None,
            ),
            8,
            4,
        )
        .with_aave_gate(Some(Arc::new(gate)));
        let outcome = Box::pin(drive_frame(&mut rt, &provider, 7, &ev, false)).await;

        assert_eq!(
            outcome,
            FrameOutcome::Terminal(ObserveReason::AaveWorkRefused),
            "the frame's pass ends at the work-admission seam"
        );
        let events = frame_events(&trace, &ev);
        assert!(
            events
                .iter()
                .any(|event| event["kind"] == "aave_work_refused"),
            "the refusal is the strategy-visible event: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| event["kind"] == "frame" || event["kind"] == "stages"),
            "no pipeline stage ran or read state before the refusal: {events:?}"
        );
        let decisions = trace_guard.decisions();
        assert_eq!(
            decisions,
            vec![counted("observe", ObserveReason::AaveWorkRefused)],
            "the refusal is the window's one frame-funnel bucket: {decisions:?}"
        );
    }

    /// A frame whose gas reads zero is a decode-stage reject, and it leaves
    /// through the same frame funnel as every other exit: one counter bucket.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_zero_gas_frame_exits_through_the_frame_funnel() {
        let provider = offline();
        let (trace_guard, trace) = traced("zero-gas").await;
        let mut ev = frame(0x44);
        ev.gas = 0;
        let mut rt = MarketContext::new(
            1,
            None,
            crate::strategy_kit::StrategyKit::resolve(
                None,
                None,
                None,
                None,
                degenbot_substrate::pool_ingress::VerifyLevel::default(),
                None,
            ),
            8,
            4,
        );
        let outcome = Box::pin(drive_frame(&mut rt, &provider, 7, &ev, false)).await;

        assert_eq!(
            outcome,
            FrameOutcome::Terminal(ObserveReason::MalformedTransaction),
            "the zero-gas reject is the malformed-transaction class"
        );
        let events = frame_events(&trace, &ev);
        assert!(
            events
                .iter()
                .any(|event| event["kind"] == "malformed_transaction" && event["zero_gas"] == true),
            "the reject states its own class and the measured gas: {events:?}"
        );
        let decisions = trace_guard.decisions();
        assert_eq!(
            decisions,
            vec![counted("observe", ObserveReason::MalformedTransaction)],
            "the reject is the window's one frame-funnel bucket: {decisions:?}"
        );
    }

    /// Each traced fixture owns its own frame-decision sink: a second window
    /// never sees the first window's buckets, so assertions are exact window
    /// claims rather than process-history presence claims.
    #[tokio::test(flavor = "multi_thread")]
    async fn frame_decision_windows_are_isolated_per_traced_fixture() {
        let (first_guard, _first_path) = traced("decision-first").await;
        let pipeline = degenbot_substrate::telemetry_port::pipeline().expect("capture installed");
        pipeline.count_backrun_frame("observe", "first");
        assert_eq!(
            first_guard.decisions(),
            vec![(String::from("observe"), String::from("first"))]
        );
        drop(first_guard);

        let (second_guard, _second_path) = traced("decision-second").await;
        pipeline.count_backrun_frame("observe", "second");
        assert_eq!(
            second_guard.decisions(),
            vec![(String::from("observe"), String::from("second"))],
            "the second window sees only its own frame decisions"
        );
    }

    /// A gated frame with a healthy continuous updater runs through on its
    /// OWN admitted pin: the work unit's anchor is the pin's chain head and
    /// its snapshot facts, never the loop's separate head.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_gated_healthy_frame_runs_through_on_its_admitted_pin() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("aave.db");
        create_new_database(&path).expect("fresh database");
        let db = Arc::new(
            DegenbotDb::open(&path)
                .map(|(db, _)| db)
                .expect("read handle"),
        );
        let provider = offline();
        let (_trace_slot, trace) = traced("healthy").await;
        let ev = frame(0x22);

        let chain_head = i64::try_from(provider.get_block_number().await.expect("offline head"))
            .expect("head fits i64");
        let _updater = Updater::following(&path, chain_head);
        let declared = vec![String::from("5")];
        let gate = crate::aave_state::compose_boot_gate(&declared, Some(&db), &provider)
            .await
            .expect("following + live admits at startup");
        let mut rt = MarketContext::new(
            1,
            None,
            crate::strategy_kit::StrategyKit::resolve(
                None,
                None,
                None,
                None,
                degenbot_substrate::pool_ingress::VerifyLevel::default(),
                None,
            ),
            8,
            4,
        )
        .with_aave_gate(gate);
        let outcome = Box::pin(drive_frame(&mut rt, &provider, 7, &ev, true)).await;

        assert!(
            !matches!(
                outcome,
                FrameOutcome::Terminal(ObserveReason::AaveWorkRefused)
            ),
            "the admitted frame runs through: {outcome:?}"
        );
        let events = frame_events(&trace, &ev);
        let stages = events
            .iter()
            .find(|event| event["kind"] == "stages")
            .expect("the frame ran through the pipeline");
        let pinned_head = stages["aave"]["chain_head"].as_i64().expect("pin anchor");
        assert_eq!(
            stages["head"].as_i64(),
            Some(pinned_head),
            "the work unit anchors on its admitted pin, not the loop head: {stages}"
        );
        assert_eq!(
            pinned_head, chain_head,
            "the pin's anchor is the admission's exact observation: {stages}"
        );
        assert_eq!(
            stages["aave"]["snapshot_blocks"][0].as_i64(),
            Some(chain_head),
            "the frame carries the admitted market snapshot facts: {stages}"
        );
    }

    /// A pool-only frame — a context that declared nothing — admits nothing
    /// and runs exactly as it always has: the loop's own head, no pin.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_ungated_pool_only_frame_is_unchanged() {
        let provider = offline();
        let (_trace_slot, trace) = traced("ungated").await;
        let ev = frame(0x33);
        let mut rt = MarketContext::new(
            1,
            None,
            crate::strategy_kit::StrategyKit::resolve(
                None,
                None,
                None,
                None,
                degenbot_substrate::pool_ingress::VerifyLevel::default(),
                None,
            ),
            8,
            4,
        );
        assert!(
            rt.aave_gate().is_none(),
            "nothing declared, nothing imposed"
        );

        let outcome = Box::pin(drive_frame(&mut rt, &provider, 7, &ev, true)).await;
        assert!(
            !matches!(
                outcome,
                FrameOutcome::Terminal(ObserveReason::AaveWorkRefused)
            ),
            "an ungated frame never meets the Aave seam: {outcome:?}"
        );
        let events = frame_events(&trace, &ev);
        let stages = events
            .iter()
            .find(|event| event["kind"] == "stages")
            .expect("the frame ran through the pipeline");
        assert_eq!(
            stages["head"].as_i64(),
            Some(7),
            "the loop's own head anchors pool-only work: {stages}"
        );
        assert!(
            stages["aave"].is_null(),
            "no pin is carried for work that declared nothing: {stages}"
        );
    }

    /// One capture line per frame is the frame's whole fact set: the writer
    /// emits it and the loader reads it back. A frame's access list and its
    /// signed wire bytes are facts the vocabulary carries
    /// (`PendingTx::access_list`, `PendingTx::raw_signed_tx`) and the loader has
    /// a documented rule for each, so both must survive that round trip. The
    /// writer emitted neither key, so a captured frame reloaded as a frame with
    /// no access list and no wire bytes — a present fact silently replaced by an
    /// absence, and the builder-relay arm left asking for target bytes the
    /// capture had already dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_frame_carries_its_access_list_and_signed_bytes_through_the_loader() {
        let provider = offline();
        let (_trace_slot, trace) = traced("roundtrip").await;
        let mut ev = frame(0x55);
        let access_list = serde_json::json!([{
            "address": "0x30b28ed8aa581fbc0191c3b532b0697773070e97",
            "storageKeys": [
                "0x0000000000000000000000000000000000000000000000000000000000000001",
            ],
        }]);
        let signed = alloy::primitives::Bytes::from(vec![0x02, 0xf8, 0x72, 0x01]);
        ev.access_list = access_list.clone();
        ev.raw_signed_tx = Some(signed.clone());
        let mut rt = MarketContext::new(
            1,
            None,
            crate::strategy_kit::StrategyKit::resolve(
                None,
                None,
                None,
                None,
                degenbot_substrate::pool_ingress::VerifyLevel::default(),
                None,
            ),
            8,
            4,
        );

        let outcome = Box::pin(drive_frame(&mut rt, &provider, 7, &ev, true)).await;
        assert!(
            !matches!(
                outcome,
                FrameOutcome::Terminal(ObserveReason::AaveWorkRefused)
            ),
            "an ungated frame never meets the Aave seam: {outcome:?}"
        );
        let captured = frame_events(&trace, &ev)
            .into_iter()
            .find(|event| event["kind"] == "frame")
            .expect("the frame's own capture line is written");
        let reloaded = crate::frame_pipeline::parse_frame_line(&captured.to_string(), 0)
            .expect("the captured frame reloads");
        assert_eq!(
            reloaded.access_list, access_list,
            "the captured access list survives the round trip verbatim: {captured}"
        );
        assert_eq!(
            reloaded.raw_signed_tx,
            Some(signed),
            "the captured signed bytes survive the round trip: {captured}"
        );

        // The loader's drop rule holds on the round trip's own line: the same
        // captured frame with a mangled spelling describes no transaction, so a
        // loader that kept the identity would replay a frame the capture never
        // stated.
        let with_raw = |spelling: serde_json::Value| {
            let mut line = captured.clone();
            line["raw_signed_tx"] = spelling;
            line.to_string()
        };
        for spelling in [
            serde_json::json!("0x0x02f872"),
            serde_json::json!("0x02f87"),
            serde_json::json!("0x"),
        ] {
            assert!(
                crate::frame_pipeline::parse_frame_line(&with_raw(spelling.clone()), 0).is_none(),
                "raw_signed_tx {spelling} is present-but-unreadable on the captured line"
            );
        }
        let mut with_list = captured;
        with_list["access_list"] = serde_json::json!("0xdead");
        assert!(
            crate::frame_pipeline::parse_frame_line(&with_list.to_string(), 0).is_none(),
            "an access list's readable shape is a JSON array, on the captured line too"
        );
    }

    /// The trace-slot ownership mechanism the traced windows stand on:
    /// concurrent windows must serialize on one process-global slot. A window
    /// spans install, scattered emissions, and read — exactly like a traced
    /// frame drive — so an unsynchronized sibling can reinstall the holder's
    /// `logging.trace_jsonl` mid-window and redirect the tail of the
    /// window's events into its own capture.
    #[tokio::test(flavor = "multi_thread")]
    async fn traced_windows_serialize_on_the_process_global_trace_slot() {
        for round in 0..8 {
            let windows: Vec<_> = ["a", "b"]
                .into_iter()
                .map(|arm| {
                    tokio::spawn(async move {
                        let (_slot, path) = traced(&format!("slot-{arm}-{round}")).await;
                        for step in 0..4 {
                            crate::frame_pipeline::trace_jsonl(
                                "slot_probe",
                                serde_json::json!({ "tx": format!("{arm}-marker-{round}-{step}") }),
                            );
                            tokio::task::yield_now().await;
                        }
                        path
                    })
                })
                .collect();
            let mut paths = Vec::new();
            for window in windows {
                paths.push(window.await.expect("traced window completes"));
            }
            for (arm, path) in ["a", "b"].into_iter().zip(&paths) {
                assert_eq!(
                    probe_markers(path),
                    (0..4)
                        .map(|step| format!("{arm}-marker-{round}-{step}"))
                        .collect::<Vec<_>>(),
                    "round {round}: window {arm} owns exactly its own capture"
                );
            }
        }
    }

    fn probe_markers(path: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["kind"] == "slot_probe")
            .filter_map(|event| event["tx"].as_str().map(str::to_owned))
            .collect()
    }
}
