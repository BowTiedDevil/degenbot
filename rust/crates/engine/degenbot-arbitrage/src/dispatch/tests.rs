use super::*;
use crate::BlockPriorityFees;
use alloy::primitives::{address, Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::client::ClientBuilder;
use alloy::transports::mock::{Asserter, MockTransport};
use degenbot_execution::{DeploymentId, HopInfo, PathInfo, V2HopInfo};
use degenbot_executor::composers::EncodeOptions;
use degenbot_rpc::provider::AlloyProvider;

use std::collections::HashSet;

use crate::cmd_executor::CmdExecutorBinding;
use crate::deployment::{SimulationBlock, SimulationDeployment};
use crate::{FailBuckets, SimFailure, SimResult};
use std::sync::{Arc, Mutex};

const OWNER: Address = address!("9c56a29c7231974c269e24f9fb3c29203039089e");
const EXECUTOR: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
pub(super) const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
const PM: Address = address!("000000000004444c5dc75cb358380d2e3de08a90");

pub(super) fn mock_provider(asserter: &Asserter) -> AlloyProvider {
    let client = ClientBuilder::default().transport(MockTransport::new(asserter.clone()), true);
    let dyn_provider = ProviderBuilder::new().connect_client(client).erased();
    AlloyProvider::from_provider(
        Arc::new(dyn_provider) as Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>
    )
}

/// The built-in `cmd_executor` binding every fan-out test injects.
fn binding() -> CmdExecutorBinding {
    CmdExecutorBinding::new(
        OWNER,
        EXECUTOR,
        WETH,
        PM,
        EncodeOptions {
            use_v4_batch: false,
            ..EncodeOptions::default()
        },
    )
}

/// The fan-out tests' one deployment identity.
pub(super) fn deployment_id() -> DeploymentId {
    DeploymentId::new(1)
}

/// The built-in deployment with `runtime` installed at the executor address
/// (the tests' declared code override).
#[expect(clippy::expect_used)] // the declared override names the executor
pub(super) fn deployment(runtime: Bytes) -> SimulationDeployment {
    binding()
        .injected(deployment_id(), EXECUTOR, runtime)
        .expect("the declared override names the executor")
}

pub(super) fn ctx<'a>(
    provider: &'a AlloyProvider,
    deployment: &'a SimulationDeployment,
) -> SimulateContext<'a> {
    ctx_anchored(provider, deployment, None)
}

/// The same block facts, naming the exact solve anchor the batch was solved
/// on — the shape the session's stage hands the fan-out.
pub(super) fn ctx_anchored<'a>(
    provider: &'a AlloyProvider,
    deployment: &'a SimulationDeployment,
    based_on: Option<degenbot_core::canonical_head::ChainAnchor>,
) -> SimulateContext<'a> {
    SimulateContext {
        block: SimulationBlock {
            provider,
            base_fee_next: 1_000_000_000u128, // 1 gwei
            current_block: 100,
            based_on,
            block_timestamp: 0,
            block_priority_fees: Some(BlockPriorityFees {
                block: 100,
                p10: U256::from(500_000_000u64),   // 0.5 gwei
                p50: U256::from(2_000_000_000u64), // 2 gwei
            }),
        },
        deployment,
    }
}

pub(super) fn two_v2_hops() -> PathInfo {
    PathInfo::new(vec![
        HopInfo::V2(V2HopInfo {
            pool_address: address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            token0_address: WETH,
            token1_address: address!("1111111111111111111111111111111111111111"),
            fee: 30,
            zfo: true,
        }),
        HopInfo::V2(V2HopInfo {
            pool_address: address!("cccccccccccccccccccccccccccccccccccccccc"),
            token0_address: address!("1111111111111111111111111111111111111111"),
            token1_address: WETH,
            fee: 30,
            zfo: true,
        }),
    ])
}

/// A single-hop V2 candidate routing through `pool` — for the divergence
/// skip test, which pre-flags one pool + asserts the candidate through it
/// is dropped while a candidate through a clean pool survives.
fn single_v2_hop(pool: Address) -> PathInfo {
    PathInfo::new(vec![HopInfo::V2(V2HopInfo {
        pool_address: pool,
        token0_address: WETH,
        token1_address: address!("1111111111111111111111111111111111111111"),
        fee: 30,
        zfo: true,
    })])
}

fn candidate_through_pool(path_id: u64, pool: Address) -> DispatchCandidate {
    DispatchCandidate {
        candidate_id: CandidateId::new(path_id, deployment_id()),
        optimal_input: 1_000_000_000_000_000_000u128,
        engine_profit: 1_000,
        steps: Box::new([SolveStep {
            output: 1_100_000_000_000_000_000u128,
            consumed_input: 1_100_000_000_000_000_000u128,
            state_nonce: 0,
        }]),
        solve_block: 100,
        path_info: single_v2_hop(pool),
        prepared: None,
    }
}

pub(super) fn candidate(path_id: u64, opt_input: u128, profit: u128) -> DispatchCandidate {
    DispatchCandidate {
        candidate_id: CandidateId::new(path_id, deployment_id()),
        optimal_input: opt_input,
        engine_profit: profit,
        steps: Box::new([
            SolveStep {
                output: opt_input * 11 / 10,
                consumed_input: opt_input,
                state_nonce: 0,
            },
            SolveStep {
                output: opt_input * 121 / 100,
                consumed_input: opt_input * 11 / 10,
                state_nonce: 0,
            },
        ]),
        solve_block: 100,
        path_info: two_v2_hops(),
        prepared: None,
    }
}

fn access_list_response() -> serde_json::Value {
    serde_json::json!({"accessList": [], "gasUsed": "0x0"})
}

// ── the production axis chain (kwarg → intake → config) ────────

#[test]
#[expect(clippy::expect_used)] // in-range axes; a fail-closed panic is the test contract
fn erc6909_capture_axis_reaches_the_binding_and_mode2_config() {
    // A caller's `capture` axis must survive the production projection —
    // the injected deployment binding's encode policy is the ONE authority
    // (a candidate carries no second copy) — and pack `profit_mode=2` (the
    // on-chain ERC6909 WETH floor the profit assert runs under).
    let opts = EncodeOptions {
        capture: degenbot_executor::grammar_ledger::ProfitCapture::Erc6909,
        ..EncodeOptions::default()
    };
    let adapter = CmdExecutorBinding::new(OWNER, EXECUTOR, WETH, PM, opts).adapter();
    assert_eq!(
        adapter.binding().opts().capture,
        degenbot_executor::grammar_ledger::ProfitCapture::Erc6909,
        "the binding carries the caller's capture axis"
    );
    // → resolve_axes: `capture` is the sole profit-capture spelling.
    let (_, capture, _) = degenbot_executor::composers::resolve_axes(opts);
    assert!(
        matches!(
            capture,
            degenbot_executor::grammar_ledger::ProfitCapture::Erc6909
        ),
        "capture must resolve to the Erc6909 axis"
    );
    // → the axis-aware packed config: profit_mode=2 (Erc6909 WETH assert).
    let cfg =
        degenbot_executor::composers::config_for_options(opts, U256::ZERO).expect("axes in range");
    assert_eq!(
        cfg & U256::from(255u64),
        U256::from(2u64),
        "profit_mode must be 2 for Erc6909 capture"
    );
}

#[test]
#[expect(clippy::expect_used)] // in-range axes; a fail-closed panic is the test contract
fn custody_defaults_to_mode1_assert() {
    // Control: the default (no operator toggle) runs the ACTIVE
    // WETH+ETH profit assert, not the old profit_mode=0 fast path.
    let opts = EncodeOptions::default();
    let cfg =
        degenbot_executor::composers::config_for_options(opts, U256::ZERO).expect("axes in range");
    assert_eq!(
        cfg & U256::from(255u64),
        U256::from(1u64),
        "default capture must pack profit_mode=1 (active assert)"
    );
}

/// Per-candidate failure attribution keeps the deployment half: two
/// deployments failing the same path are two `[sim-fail]` records, not one
/// overwritten row.
#[test]
fn failure_records_keep_same_path_candidates_apart() {
    let mut buckets = FailBuckets::new();
    for deployment in [1_u64, 2] {
        buckets.record(
            CandidateId::new(7, DeploymentId::new(deployment)),
            "rpc-failed",
            None,
            alloy::primitives::Bytes::new(),
            1_000,
            vec![1_100],
        );
    }

    let failures = buckets.into_failures();
    assert_eq!(failures.len(), 2, "one record per candidate");
    let ids: HashSet<CandidateId> = failures.iter().map(|f| f.candidate_id).collect();
    assert_eq!(ids.len(), 2, "the records are distinct identities");
    assert!(ids.contains(&CandidateId::new(7, DeploymentId::new(1))));
    assert!(ids.contains(&CandidateId::new(7, DeploymentId::new(2))));
}

/// The dispatch floor has one home: `is_gas_profitable` is the single
/// comparison both dispatch arms use, and it flips exactly at
/// `MIN_PROFIT_NET`. Zero net is unprofitable; one wei (the constant) is
/// profitable.
#[test]
fn gas_profitability_boundary_is_the_core_floor() {
    assert!(!is_gas_profitable(U256::ZERO));
    assert!(!is_gas_profitable(U256::from(MIN_PROFIT_NET - 1)));
    assert!(is_gas_profitable(U256::from(MIN_PROFIT_NET)));
    assert!(is_gas_profitable(U256::from(MIN_PROFIT_NET) + U256::ONE));
}

// ── Tier 1: in-process serial branch ─────────────────────

// ── no BotState guard across provider I/O ──────────────────

/// A transport that signals when its first request is in flight and holds
/// that request open until the test releases it. The in-flight edge is the
/// observable barrier: a writer queued behind a held `BotState` guard parks
/// while the RPC is open, and a correctly released guard lets it finish BEFORE
/// the release — no wall-clock guess stands in for the sequencing.
#[derive(Debug, Clone)]
struct GatedTransport {
    inner: alloy::transports::BoxTransport,
    in_flight: std::sync::mpsc::SyncSender<()>,
    release: tokio::sync::watch::Receiver<bool>,
}

impl tower::Service<alloy_json_rpc::RequestPacket> for GatedTransport {
    type Response = alloy_json_rpc::ResponsePacket;
    type Error = alloy::transports::TransportError;
    type Future = alloy::transports::TransportFut<'static>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        tower::Service::<alloy_json_rpc::RequestPacket>::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, req: alloy_json_rpc::RequestPacket) -> Self::Future {
        let mut inner = self.inner.clone();
        let in_flight = self.in_flight.clone();
        let mut release = self.release.clone();
        Box::pin(async move {
            let _ = in_flight.try_send(());
            while !*release.borrow() {
                if release.changed().await.is_err() {
                    break;
                }
            }
            inner.call(req).await
        })
    }
}

/// The fan-out must NOT hold the `BotState` read guard across provider
/// I/O: the anchor is snapshotted under a SHORT read, so a writer queued
/// while the per-block handle build or the serial sim loop is mid-RPC
/// proceeds instead of parking for the whole transport delay.
#[test]
#[expect(clippy::expect_used)]
fn fanout_does_not_hold_the_botstate_guard_across_provider_io() {
    use alloy::transports::Transport;
    // `BlockingAsyncDb::new` needs an ambient multi-threaded runtime; the
    // delaying transport needs its reactor for the sleep.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("multi-thread runtime");

    // Empty Asserter queue: every RPC errors after the gate opens. The
    // barrier is the transport's in-flight signal, not a delay.
    let asserter = Asserter::new();
    let (in_flight_tx, in_flight_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let client = alloy::rpc::client::ClientBuilder::default().transport(
        GatedTransport {
            inner: MockTransport::new(asserter).boxed(),
            in_flight: in_flight_tx,
            release: release_rx,
        },
        true,
    );
    let dyn_provider = ProviderBuilder::new().connect_client(client).erased();
    let provider = AlloyProvider::from_provider(
        Arc::new(dyn_provider) as Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>
    );

    let suppression = Arc::new(Mutex::new(PathSuppression::new()));
    let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
    let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
    let warm = degenbot_simulation::WarmCodeCacheInner::shared_default();
    let bot_state = Arc::new(StateLock::new(BotState::new()));
    let writer_state = Arc::clone(&bot_state);

    // The fan-out runs on its own thread inside the runtime.
    let sim_thread = std::thread::spawn(move || {
        let cands = vec![
            candidate(40, 1_000_000_000_000_000_000u128, 1_000),
            candidate(41, 1_000_000_000_000_000_000u128, 1_000),
        ];
        let deployment = deployment(Bytes::from_static(&[0xfe]));
        rt.block_on(async {
            dispatch_test_leaf(
                cands,
                &ctx(&provider, &deployment),
                &suppression,
                100,
                0,
                &pool_divergence,
                &fot_registry,
                Some(bot_state),
                Some(warm),
            )
        })
    });

    // Wait for the fan-out's first provider request to be genuinely in
    // flight (the observable barrier), then queue a BotState writer while the
    // request is held open. A guard mistakenly held across provider I/O parks
    // the writer until release; a correctly released guard lets it finish
    // first. The timeout is a deadlock guard, not an ordering assertion.
    in_flight_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the fan-out issued a provider request");
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        let _guard = writer_state.write_at(degenbot_substrate::state_lock::LockSite::Sim); // must not park behind the fan-out's read
        tx.send(()).expect("report writer completion");
    });
    let writer_finished_before_release =
        rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok();
    // Always release the held RPC so the fan-out thread can join even when
    // the assertion below fails.
    let _ = release_tx.send(true);
    let outcome = sim_thread.join().expect("fan-out thread");
    // The sim itself still fails cleanly (empty Asserter queue):
    // every candidate tallies rpc-failed, no exceptions.
    assert_eq!(outcome.exception_count, 0);
    writer.join().expect("writer thread");
    assert!(
        writer_finished_before_release,
        "BotState writer parked while the fan-out's provider I/O was in flight — the read guard is held across provider I/O"
    );
}

/// A method-keyed scripted transport serving empty accounts (zero
/// balance, zero nonce, no code, zero storage) — enough for the
/// INVALID-executor fixture, whose execute() reverts before any pool
/// read. Serves either read pattern (an apply that pre-fetches WETH/PM
/// accounts; the evm2 apply does not).
#[expect(clippy::expect_used)] // test-only scripted transport (static values always encode)
mod empty_transport {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::client::RpcClient;
    use alloy::rpc::json_rpc::{
        ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
    };
    use alloy::transports::{TransportError, TransportFut};
    use serde_json::value::{to_raw_value, RawValue};

    pub fn provider() -> AlloyProvider {
        let client = RpcClient::new(EmptyTransport, true);
        let root: RootProvider = RootProvider::new(client);
        AlloyProvider::from_provider(
            Arc::new(root) as Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>
        )
    }

    #[derive(Clone, Copy)]
    struct EmptyTransport;

    fn success(value: &str) -> ResponsePayload {
        let raw: Box<RawValue> =
            to_raw_value(&serde_json::Value::String(value.into())).expect("valid JSON string");
        ResponsePayload::Success(raw)
    }

    impl tower::Service<RequestPacket> for EmptyTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            Box::pin(async move {
                let respond = |req: &SerializedRequest| -> Response {
                    let payload = match req.method() {
                        "eth_getBalance" | "eth_getTransactionCount" => success("0x0"),
                        "eth_getCode" => success("0x"),
                        "eth_getStorageAt" => success(&format!("0x{:064x}", 0)),
                        other => {
                            return Response {
                                id: req.id().clone(),
                                payload: ResponsePayload::Failure(ErrorPayload {
                                    code: -32601,
                                    message: format!("method not found: {other}").into(),
                                    data: None,
                                }),
                            };
                        }
                    };
                    Response {
                        id: req.id().clone(),
                        payload,
                    }
                };
                Ok(match req {
                    RequestPacket::Single(r) => ResponsePacket::Single(respond(&r)),
                    RequestPacket::Batch(rs) => {
                        ResponsePacket::Batch(rs.iter().map(respond).collect())
                    }
                })
            })
        }
    }
}

/// A scripted transport that serves empty accounts/storage (like
/// [`empty_transport`]) AND records the storage **batch** packets it is
/// dispatched — the prefetch lane's observable wire signature. The sim's own
/// slot reads arrive as single requests, so a batch of `eth_getStorageAt`
/// members is the lane and nothing else.
#[expect(clippy::expect_used)] // test-only scripted transport
mod prefetch_transport {
    use super::*;
    use alloy::primitives::B256;
    use alloy::providers::RootProvider;
    use alloy::rpc::client::RpcClient;
    use alloy::rpc::json_rpc::{
        ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload, SerializedRequest,
    };
    use alloy::transports::{TransportError, TransportFut};
    use serde_json::value::{to_raw_value, RawValue};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// The lane's wire signature: dispatched storage-batch packets and the
    /// total members they carried, plus the chain's current canonical block
    /// hash and any identity read a caller still makes.
    #[derive(Clone, Default)]
    pub struct Recorder {
        pub storage_batches: Arc<AtomicU64>,
        pub storage_members: Arc<AtomicU64>,
        block_reads: Arc<AtomicU64>,
        head_hash: Arc<Mutex<B256>>,
    }

    impl Recorder {
        pub fn storage_batches(&self) -> u64 {
            self.storage_batches.load(Ordering::Relaxed)
        }

        pub fn storage_members(&self) -> u64 {
            self.storage_members.load(Ordering::Relaxed)
        }

        /// Any anchor-identity read dispatched (`eth_getBlockByNumber`);
        /// a fan-out names its own solve anchor and dispatches none.
        pub fn block_reads(&self) -> u64 {
            self.block_reads.load(Ordering::Relaxed)
        }

        /// Rewrite history at the current height: the same block number, a
        /// different canonical block.
        pub fn reorg_at_same_height(&self, hash: B256) {
            *self.head_hash.lock().expect("recorder mutex") = hash;
        }

        fn head_hash(&self) -> B256 {
            *self.head_hash.lock().expect("recorder mutex")
        }
    }

    #[derive(Clone)]
    struct RecordingTransport {
        recorder: Recorder,
    }

    pub fn provider(recorder: &Recorder) -> AlloyProvider {
        let client = RpcClient::new(
            RecordingTransport {
                recorder: recorder.clone(),
            },
            true,
        );
        let root: RootProvider = RootProvider::new(client);
        AlloyProvider::from_provider(
            Arc::new(root) as Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>
        )
    }

    fn success(value: &str) -> ResponsePayload {
        let raw: Box<RawValue> =
            to_raw_value(&serde_json::Value::String(value.into())).expect("valid JSON string");
        ResponsePayload::Success(raw)
    }

    fn success_json(value: &serde_json::Value) -> ResponsePayload {
        let raw: Box<RawValue> = to_raw_value(value).expect("valid JSON value");
        ResponsePayload::Success(raw)
    }

    impl tower::Service<RequestPacket> for RecordingTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let recorder = self.recorder.clone();
            Box::pin(async move {
                let respond = |req: &SerializedRequest| -> Response {
                    let payload = match req.method() {
                        "eth_getBalance" | "eth_getTransactionCount" => success("0x0"),
                        "eth_getCode" => success("0x"),
                        "eth_getStorageAt" => success(&format!("0x{:064x}", 0)),
                        // The anchor's IDENTITY: this chain's current
                        // canonical block hash (the reorg test switches it).
                        "eth_getBlockByNumber" => {
                            recorder.block_reads.fetch_add(1, Ordering::Relaxed);
                            success_json(&serde_json::json!({
                                "hash": recorder.head_hash()
                            }))
                        }
                        other => {
                            return Response {
                                id: req.id().clone(),
                                payload: ResponsePayload::Failure(ErrorPayload {
                                    code: -32601,
                                    message: format!("method not found: {other}").into(),
                                    data: None,
                                }),
                            };
                        }
                    };
                    Response {
                        id: req.id().clone(),
                        payload,
                    }
                };
                Ok(match req {
                    RequestPacket::Single(r) => ResponsePacket::Single(respond(&r)),
                    RequestPacket::Batch(rs) => {
                        if rs.iter().all(|r| r.method() == "eth_getStorageAt") {
                            recorder.storage_batches.fetch_add(1, Ordering::Relaxed);
                            recorder
                                .storage_members
                                .fetch_add(rs.len() as u64, Ordering::Relaxed);
                        }
                        ResponsePacket::Batch(rs.iter().map(respond).collect())
                    }
                })
            })
        }
    }
}

/// The fan-out's prefetch lane, observed on the wire: ONE storage batch at
/// the fan-out's anchor carrying the batch's derivable slot set, and no
/// second batch when the next fan-out at the SAME anchor finds the memo
/// warm. The two fan-outs' outcomes are identical — the lane changes the
/// reads, never the verdict.
#[expect(clippy::expect_used)] // test-only: runtime build + thread join
#[expect(clippy::too_many_lines)] // the three fan-outs' wire observations read top-down
#[test]
fn the_fanout_prefetches_the_anchors_slot_set_once() {
    use prefetch_transport::Recorder;

    let recorder = Recorder::default();
    let provider = prefetch_transport::provider(&recorder);
    let suppression = Arc::new(Mutex::new(PathSuppression::new()));
    let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
    let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
    let bot_state = Arc::new(StateLock::new(BotState::new()));
    let warm = degenbot_simulation::WarmCodeCacheInner::shared_default();

    // Prime the session's capture-learned hot-slot store the way a
    // completed capture at the previous anchor would: a drift word the path
    // cannot derive, under a pool the batch's paths NAME. It must ride the
    // SAME batch as the derivation — never a second round trip — and a
    // learned word under an address no path names must stay out.
    let learned_pool: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let drift_slot = U256::from(0x1234u64);
    let stranger = Address::new([0x5e; 20]);
    {
        let cache = warm.read();
        let hot = cache.hot_slots();
        hot.record(100, learned_pool, drift_slot);
        hot.record(100, stranger, U256::from(0x77u64));
    }

    let cands = vec![
        candidate(70, 1_000_000_000_000_000_000u128, 1_000),
        candidate(71, 1_000_000_000_000_000_000u128, 1_000),
    ];
    // The same candidates one block later: `sim_block` (the fan-out's read
    // anchor) moves with the batch's promoted solve block.
    let moved = cands
        .iter()
        .map(|candidate| {
            let mut moved = candidate.clone();
            moved.solve_block = 101;
            moved
        })
        .collect::<Vec<_>>();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    let (
        first,
        first_batches,
        first_members,
        second_batches,
        moved_run,
        moved_batches,
        moved_members,
    ) = std::thread::spawn(move || {
        rt.block_on(async {
            let deployment = deployment(Bytes::from_static(&[0xfe])); // INVALID
            let first = dispatch_test_leaf(
                cands.clone(),
                &ctx(&provider, &deployment),
                &suppression,
                100,
                0,
                &pool_divergence,
                &fot_registry,
                Some(Arc::clone(&bot_state)),
                Some(Arc::clone(&warm)),
            );
            let first_batches = recorder.storage_batches();
            let first_members = recorder.storage_members();
            let _second = dispatch_test_leaf(
                cands,
                &ctx(&provider, &deployment),
                &suppression,
                100,
                0,
                &pool_divergence,
                &fot_registry,
                Some(Arc::clone(&bot_state)),
                Some(Arc::clone(&warm)),
            );
            let second_batches = recorder.storage_batches();
            let moved_run = dispatch_test_leaf(
                moved,
                &ctx(&provider, &deployment),
                &suppression,
                101,
                0,
                &pool_divergence,
                &fot_registry,
                Some(bot_state),
                Some(warm),
            );
            let moved_batches = recorder.storage_batches() - second_batches;
            let moved_members = recorder.storage_members() - first_members;
            (
                first,
                first_batches,
                first_members,
                second_batches,
                moved_run,
                moved_batches,
                moved_members,
            )
        })
    })
    .join()
    .expect("fan-out thread");

    // The batch's two candidates both route the same two V2 pools: three
    // path words per pool plus the executor's three fixed slots, plus the
    // ONE learned word under a pool the paths name (the stranger's word
    // stays out of the batch).
    assert_eq!(
        first_batches, 1,
        "the fan-out pays exactly ONE storage batch before candidate #1"
    );
    assert_eq!(
        first_members, 12,
        "the batch carries 2 pools x 3 words + 2 pool WETH balances + 3 executor slots \
             + the ONE learned drift word — derivation and learned set in one packet"
    );
    assert_eq!(
        second_batches, first_batches,
        "a fan-out at the SAME anchor finds the memo warm and dispatches no batch"
    );

    // The anchor moves: the memo retires, and the learned set (still inside
    // its decay window) rides the moved anchor's ONE batch too.
    assert_eq!(
        moved_batches, 1,
        "the moved anchor dispatches ONE batch (never one per lane)"
    );
    assert_eq!(
        moved_members, 12,
        "the moved anchor's batch is the derivation plus the same learned hot set"
    );

    // Verdict identity at the dispatch seam: prefetch changes the reads,
    // never the outcome.
    assert_eq!(first.candidate_count, moved_run.candidate_count);
    assert_eq!(first.fail_count, moved_run.fail_count);
    assert_eq!(first.exception_count, moved_run.exception_count);
    assert_eq!(
        first.gas_profitable.len() + first.gas_unprofitable.len(),
        moved_run.gas_profitable.len() + moved_run.gas_unprofitable.len()
    );
    assert_eq!(
        first.fail_buckets.get("halt"),
        moved_run.fail_buckets.get("halt")
    );
    assert_eq!(first.fail_buckets.get("halt"), 2);
}

/// The reorg fence, observed on the wire: a same-height reorg — the anchor
/// number unchanged, the block hash replaced — retires the anchor's memo,
/// so the fan-out reading the replacement pays its own cold chain instead of
/// being served the abandoned block's words. Between two fan-outs at one
/// block (number AND hash) the memo still shares exactly as before. The
/// identity is the WORK ITEM's solve anchor: the fan-out re-reads nothing.
#[expect(clippy::expect_used)] // test-only: runtime build + thread join
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the reorg fence's three fan-outs and their wire evidence read best as one pass"
)]
fn a_same_height_reorg_retires_the_anchors_storage_memo() {
    use alloy::primitives::B256;
    use prefetch_transport::Recorder;

    let recorder = Recorder::default();
    // The block every fan-out pins: one height, one canonical hash.
    recorder.reorg_at_same_height(B256::new([0xa1; 32]));
    let provider = prefetch_transport::provider(&recorder);
    let branch = |hash: [u8; 32]| {
        degenbot_core::canonical_head::ChainAnchor::new(
            1,
            100,
            B256::new(hash),
            B256::new([0xa0; 32]),
        )
        .expect("the fixture anchor names its whole identity")
    };
    let abandoned = branch([0xa1; 32]);
    let replacement = branch([0xb2; 32]);
    let suppression = Arc::new(Mutex::new(PathSuppression::new()));
    let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
    let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
    let bot_state = Arc::new(StateLock::new(BotState::new()));
    let warm = degenbot_simulation::WarmCodeCacheInner::shared_default();

    let cands = vec![
        candidate(80, 1_000_000_000_000_000_000u128, 1_000),
        candidate(81, 1_000_000_000_000_000_000u128, 1_000),
    ];

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");

    let (first_members, shared_batches, reorg_batches, reorg_members, reads, reorg_run) =
        std::thread::spawn(move || {
            rt.block_on(async {
                let deployment = deployment(Bytes::from_static(&[0xfe])); // INVALID

                let _first = dispatch_test_leaf(
                    cands.clone(),
                    &ctx_anchored(&provider, &deployment, Some(abandoned)),
                    &suppression,
                    100,
                    0,
                    &pool_divergence,
                    &fot_registry,
                    Some(Arc::clone(&bot_state)),
                    Some(Arc::clone(&warm)),
                );
                let first_members = recorder.storage_members();
                let first_batches = recorder.storage_batches();

                // Same height, same block: the installed memo serves, so the
                // fan-out dispatches no batch at all.
                let _second = dispatch_test_leaf(
                    cands.clone(),
                    &ctx_anchored(&provider, &deployment, Some(abandoned)),
                    &suppression,
                    100,
                    0,
                    &pool_divergence,
                    &fot_registry,
                    Some(Arc::clone(&bot_state)),
                    Some(Arc::clone(&warm)),
                );
                let shared_batches = recorder.storage_batches() - first_batches;

                // Same height, DIFFERENT block: a reorg the anchor number
                // alone cannot see.
                recorder.reorg_at_same_height(B256::new([0xb2; 32]));
                let reorg_run = dispatch_test_leaf(
                    cands,
                    &ctx_anchored(&provider, &deployment, Some(replacement)),
                    &suppression,
                    100,
                    0,
                    &pool_divergence,
                    &fot_registry,
                    Some(bot_state),
                    Some(warm),
                );
                let reorg_batches = recorder.storage_batches() - first_batches - shared_batches;
                let reorg_members = recorder.storage_members() - first_members;

                (
                    first_members,
                    shared_batches,
                    reorg_batches,
                    reorg_members,
                    recorder.block_reads(),
                    reorg_run,
                )
            })
        })
        .join()
        .expect("fan-out thread");

    assert_eq!(
        shared_batches, 0,
        "same number + same hash shares the memo: the second fan-out dispatches no batch"
    );
    assert_eq!(
        reorg_batches, 1,
        "the replacement block is a different anchor — the memo retires and the \
             fan-out pays its own cold chain"
    );
    assert_eq!(
        reorg_members, first_members,
        "the replacement's batch carries the same derived + learned set the abandoned \
             block's did"
    );
    assert_eq!(
        reads, 0,
        "no fan-out resolves an identity: the work item's solve anchor names the block"
    );

    // Verdict identity across the fence: the fence changes which memo serves
    // the reads, never the fan-out's outcome.
    assert_eq!(reorg_run.candidate_count, 2);
    assert_eq!(reorg_run.fail_buckets.get("halt"), 2);
}

/// The end-to-end engine parity run (ADR-089): the full dispatch fan-out
/// over a scripted provider with the INVALID-executor fixture — the evm2
/// fan-out is unconditional post-cutover; the fixed expectations ARE the
/// parity gate.
#[expect(clippy::expect_used)] // test-only: runtime build + thread join
#[test]
fn dispatch_end_to_end_revert_fixture_matches_fixed_expectations() {
    let provider = empty_transport::provider();
    let suppression = Arc::new(Mutex::new(PathSuppression::new()));
    let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
    let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
    let bot_state = Arc::new(StateLock::new(BotState::new()));

    let cands = vec![
        candidate(40, 1_000_000_000_000_000_000u128, 1_000),
        candidate(41, 1_000_000_000_000_000_000u128, 1_000),
    ];

    // The handle build needs a multi-thread runtime (the blocking
    // adapters); the sync dispatch runs inside `block_on` on a worker.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    let sim_thread = std::thread::spawn(move || {
        let deployment = deployment(Bytes::from_static(&[0xfe])); // INVALID
        rt.block_on(async {
            dispatch_test_leaf(
                cands,
                &ctx(&provider, &deployment),
                &suppression,
                100,
                0,
                &pool_divergence,
                &fot_registry,
                Some(bot_state),
                None,
            )
        })
    });
    let outcome = sim_thread.join().expect("fan-out thread");

    assert_eq!(outcome.candidate_count, 2);
    assert_eq!(outcome.fail_count, 2);
    assert_eq!(outcome.exception_count, 0);
    assert_eq!(
        outcome.gas_profitable.len() + outcome.gas_unprofitable.len(),
        0,
        "the INVALID executor yields no profitable path"
    );
    // Both candidates: execute() halts on 0xfe → the "halt" bucket with
    // deep frame attribution on whichever engine ran.
    assert_eq!(outcome.fail_buckets.get("halt"), 2);
    assert_eq!(outcome.failures.len(), 2);
    for failure in &outcome.failures {
        assert_eq!(failure.bucket, "halt");
        assert_eq!(
            failure.fail_index,
            Some(0),
            "the execute() call is the sequence's only step"
        );
        let frame = failure
            .reverting_frame
            .as_ref()
            .expect("deep frame attribution");
        assert_eq!(frame.depth, 1);
        assert_eq!(frame.target, EXECUTOR);
        assert_eq!(frame.label, "halt");
    }
}

/// Tier 1 refusal: when the per-block EVM handle cannot be built (no ambient
/// multi-threaded tokio runtime for the async DB bridge), the fan-out returns
/// ONE typed `DispatchRefusal::SimulationHandle` — never a batch of synthetic
/// per-candidate `rpc-failed` failures.
#[expect(clippy::expect_used)] // test-only: the handle-build refusal is the asserted outcome
#[test]
fn dispatch_in_process_refuses_the_batch_when_the_handle_build_fails() {
    let asserter = Asserter::new();
    // sentinel — never consumed (build fails before any sim runs).
    asserter.push_success(&access_list_response());
    let provider = mock_provider(&asserter);
    let suppression = Arc::new(Mutex::new(PathSuppression::new()));
    let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
    let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
    let bot_state = Arc::new(StateLock::new(BotState::new()));

    let cands = vec![
        candidate(40, 1_000_000_000_000_000_000u128, 1_000),
        candidate(41, 1_000_000_000_000_000_000u128, 1_000),
    ];
    let deployment = deployment(Bytes::from_static(&[0xfe])); // INVALID
    let error = crate::dispatch_profitable_results(
        cands,
        &ctx(&provider, &deployment),
        &suppression,
        100,
        0,
        &pool_divergence,
        &fot_registry,
        Some(bot_state),
        Some(degenbot_simulation::WarmCodeCacheInner::shared_default()),
    )
    .expect_err("a handle-build refusal fails the whole fan-out");
    assert!(
        matches!(error, crate::DispatchRefusal::SimulationHandle { .. }),
        "expected the typed handle refusal, got {error:?}"
    );
    assert!(
        !asserter.read_q().is_empty(),
        "no RPC was dispatched and the sentinel is untouched"
    );
}

// ── Pool divergence skip + feedback ────────────────

/// The admission skip drops a candidate routing through a pool flagged
/// `SolverCalc` within the decay window, while a candidate through a
/// clean pool survives to sim. `divergent_dropped` counts the drop +
/// `PoolDivergence::total_divergent_dropped` bumps the lifetime tally.
/// Uses the build-fails sim path (no real sim needed — the skip is
/// pre-sim, so the dropped candidate never reaches the fan-out).
#[expect(clippy::expect_used)] // test-only: runtime build
#[test]
fn dispatch_skips_candidates_through_divergent_pools() {
    // Pre-flag pool A as divergent this block.
    const POOL_A: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const POOL_B: Address = address!("dddddddddddddddddddddddddddddddddddddddd");
    let asserter = Asserter::new();
    asserter.push_success(&access_list_response());
    let provider = mock_provider(&asserter);
    let suppression = Arc::new(Mutex::new(PathSuppression::new()));
    let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
    let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
    let bot_state = Arc::new(StateLock::new(BotState::new()));

    pool_divergence
        .lock()
        .unwrap()
        .record_divergence(crate::PoolDivergenceKey::V2(POOL_A), 100);

    let cands = vec![
        candidate_through_pool(50, POOL_A), // divergent → dropped pre-sim
        candidate_through_pool(51, POOL_B), // clean → reaches sim
    ];
    let deployment = deployment(Bytes::from_static(&[0xfe])); // INVALID
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    let outcome = rt.block_on(async {
        dispatch_test_leaf(
            cands,
            &ctx(&provider, &deployment),
            &suppression,
            100,
            0,
            &pool_divergence,
            &fot_registry,
            Some(bot_state),
            Some(degenbot_simulation::WarmCodeCacheInner::shared_default()),
        )
    });

    // The divergent candidate dropped pre-sim; the clean one reached sim.
    assert_eq!(outcome.divergent_dropped, 1, "divergent candidate dropped");
    assert_eq!(
        outcome.candidate_count, 1,
        "only the clean candidate simmed"
    );
    assert_eq!(outcome.fail_count + outcome.exception_count, 1);
    // The lifetime tally bumped once.
    assert_eq!(
        pool_divergence.lock().unwrap().total_divergent_dropped(),
        1,
        "record_dropped bumped the lifetime tally"
    );
    // The dropped candidate's path_id is NOT in the failures (it never
    // simulated).
    let simmed_ids: Vec<u64> = outcome
        .failures
        .iter()
        .map(|f| f.candidate_id.path_id())
        .collect();
    assert!(simmed_ids.contains(&51), "clean candidate simmed");
    assert!(
        !simmed_ids.contains(&50),
        "divergent candidate never simmed"
    );
}

/// [`record_divergence_feedback`] does NOT record divergence for non-`SolverCalc`
/// failures. The build-fails path tallies `rpc-failed` (empty
/// `captured_swaps` → `is_solver_calc_failure` is false), so the memo stays
/// empty after the fan-out — the next block's skip is unaffected.
#[expect(clippy::expect_used)] // test-only: runtime build
#[test]
fn dispatch_feedback_skips_non_solvercalc_failures() {
    let asserter = Asserter::new();
    asserter.push_success(&access_list_response());
    let provider = mock_provider(&asserter);
    let suppression = Arc::new(Mutex::new(PathSuppression::new()));
    let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));
    let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
    let bot_state = Arc::new(StateLock::new(BotState::new()));

    let cands = vec![candidate_through_pool(
        60,
        address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"),
    )];
    let deployment = deployment(Bytes::from_static(&[0xfe])); // INVALID
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    let outcome = rt.block_on(async {
        dispatch_test_leaf(
            cands,
            &ctx(&provider, &deployment),
            &suppression,
            100,
            0,
            &pool_divergence,
            &fot_registry,
            Some(bot_state),
            Some(degenbot_simulation::WarmCodeCacheInner::shared_default()),
        )
    });

    // The failed sim carries no captured_swaps → not SolverCalc → no feedback.
    assert_eq!(outcome.fail_count + outcome.exception_count, 1);
    // The memo is unchanged — no pools flagged.
    assert!(
        pool_divergence
            .lock()
            .unwrap()
            .divergent_pools(100)
            .is_empty(),
        "non-SolverCalc failures must not record divergence"
    );
}
// ── the phase fixtures: one row per phase-visible input ───────────────

pub(super) fn simulated_result(path_id: u64, net: u128, passed: bool) -> SimResult {
    SimResult {
        candidate_id: CandidateId::new(path_id, deployment_id()),
        gross_profit: U256::from(net),
        net_profit: U256::from(net),
        gas_used: 0,
        priority_fee: 0,
        base_fee_next: 0,
        passed,
        execute_calldata: Bytes::new(),
        value: U256::ZERO,
        access_list: None,
        captured_swaps: Vec::new(),
        hop_count: 1,
    }
}

pub(super) fn captured_swap(amount0: i128, amount1: i128) -> crate::CapturedSwap {
    crate::CapturedSwap {
        emitter: Address::repeat_byte(0x42),
        family: degenbot_simulation::SwapFamily::V2,
        amount0: alloy::primitives::I256::try_from(amount0).unwrap(),
        amount1: alloy::primitives::I256::try_from(amount1).unwrap(),
        state: degenbot_simulation::PostSwapState::AmountsOnly,
    }
}

pub(super) fn solver_calc_failure(
    path_id: u64,
    captured_swaps: Vec<crate::CapturedSwap>,
    hop_outputs: Vec<u128>,
) -> SimFailure {
    SimFailure {
        candidate_id: CandidateId::new(path_id, deployment_id()),
        bucket: "0x SolverCalc".to_string(),
        fail_index: Some(0),
        revert_data: Bytes::new(),
        reverting_frame: None,
        captured_swaps,
        log_hook_firings: None,
        reverted_swaps: None,
        optimal_input: Some(1_000),
        hop_outputs: Some(hop_outputs),
        call_trace: None,
        zero_capital: None,
    }
}
