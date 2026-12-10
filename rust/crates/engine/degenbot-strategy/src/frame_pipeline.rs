//! The frame pipeline : pending-tx frame → frame-replay seam →
//! journal-pool extraction → workspace admission → discovery fan → solve →
//! compose → `eth_callMany` gate → bid decision.
//!
//! # Cache ownership split (the task's hook, resolved here)
//!
//! Two lifetimes meet per frame and must NOT be conflated:
//!
//! - **The strategy runtime** ([`MarketContext`]) survives frames: the
//!   DB-backed connector index, the token id/address joins, the cross-block
//!   warm-code cache owner, and the per-block replay handle live here.
//!   These caches are process-scoped, exactly like the frame stream they
//!   serve — a per-frame refill of the token joins would re-pay a DB query
//!   per pool per frame and forfeit the index's memoized depth rankings.
//! - **The planning workspace scope** dies per frame: [`BackrunSolver`]
//!   wraps a fresh [`degenbot_substrate::planning::Workspace`] per
//!   frame; replayed pool state, declared paths, and workspace pool ids
//!   never outlive the frame that staged them. Nothing the scope mutates
//!   is visible to the next frame — the next frame re-admits from its own
//!   replay (stale post-target state is structurally impossible to reuse).
//!
//! # Calldata-free frames
//!
//! The touched set + journalled words decide everything; call bytes are never
//! decoded. A frame evaluated end-to-end here is actionable by construction,
//! so the downstream `decide()` stage gates on bid economics alone — and
//! carries TRUTHFUL observe reasons via
//! [`FrameArtifacts::product`]: `replay_failed`, `reverted`,
//! `v4_unsupported`, and `no_candidate` are distinct and mutually exclusive.
//!
//! # Connector admission state source
//!
//! Connector pools are read through the SAME layered chain view the frames
//! replay over ([`ScratchEvm`] — its read-caches answer; cold misses count
//! in the shared RPC counter); a V2 view miss falls back to raw RPC
//! (`getReserves`), and a V3 cold hop reads `slot0`/`liquidity` over RPC with
//! its tick map staged by the ingress (`Db → Chain`). Nothing is fabricated:
//! a zero/failed read skips or falls back, never guesses.
//!
//! # Envelope floor and the bid ladder (single bribe site)
//!
//! Profit `P` (wei) is the exact solver delta over the frame's REPLAYED
//! post-states, WETH-closed for every quote — never an analytic post-target
//! estimate. Two economic gates hang off `P` and they must not double-count
//! each other's term:
//!
//! 1. **Envelope floor** `F = gas_units × b_next`: the gas a landed bundle
//!    costs at the projected next-block base fee `b_next`. The per-block
//!    replay handle ([`build_block_handle`]) projects `b_next` as the
//!    EIP-1559 100%-full-block worst case, `parent_basefee × 12 / 10`; the
//!    operator's gas budget is denominated at that projected fee and rides
//!    [`PipelineConfig::gas_floor_wei`]. [`BackrunSolver::evaluate`] gates
//!    on `P`'s rigorous upper bound (the solver's profit-envelope gate)
//!    BEFORE the bribe: a candidate must clear its gas cost from true
//!    profit. The residual we keep after the bribe (`P − B`, the 2% of the
//!    98% ladder) funds nothing further — the executor's non-zero
//!    check-mode seatbelts the landed tx's worst case to gas.
//! 2. **Wallet economics + bid ladder** — the wallet funds ONLY the gas:
//!    the on-chain bribe is drawn from flash proceeds (the executor's
//!    config word takes `bribe_bips` of the TRUE profit delta to
//!    `block.coinbase`) and the residue parks in executor custody.
//!    [`net_bid`] sizes the bribe from the surplus over the gas burn
//!    (`gross − gas×1.05`, capped by the `bribe_bips` ceiling and the
//!    per-bundle cap) and rejects candidates whose gross cannot cover the
//!    gas; the recomposed config word speaks the SAME bips (one share
//!    decision), and [`decide`] only caps the bid against the
//!    budget/bundle ceilings.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::anchored_dfs::NON_WETH_CYCLE;
use crate::backrun::{gate_mined_target, BackrunConfig, ObserveReason};
use crate::backrun_engine::BackrunSolver;
use crate::backrun_engine::PathReject;
use crate::backrun_strategy::SolveStats;
use alloy::primitives::{Address, Bytes, B256, U256};
use degenbot_core::errors::ProviderError;
use degenbot_eventhub::PendingTx;
use degenbot_execution::{CandidateId, DeploymentId};
use degenbot_pools::ConcentratedLiquiditySlotLayout;
use degenbot_rpc::provider::{is_unsupported_method, AlloyProvider, DEFAULT_MAX_RETRIES};
use degenbot_simulation::sim::evm2::handle::Evm2BlockSimHandle;
use degenbot_simulation::sim::evm2::warm_code_cache::WarmCodeCacheInner;
use degenbot_simulation::sim::frame_replay::{ReplayFrameError, ReplayableTx, SequenceReplayError};
use degenbot_simulation::sim::journal_pools::{
    extract_pool_post_states, PoolFamily, PoolPostKind, PoolPostState, TypedPoolPost,
    V4PoolDescriptor, V4PoolSet,
};
use degenbot_simulation::sim::ReadAnchor;
use degenbot_simulation::{RunVerdict, SimulationOverrideParams};
use degenbot_submission::dispatcher::Dispatcher;
use degenbot_submission::monitor::ReceiptProbe;
use degenbot_submission::signer::TxSigner;
use degenbot_submission::submission_ledger::SubmissionLedger;
use degenbot_submission::submit::{
    dispatch_and_submit, BundleTarget, SkipReason, SubmissionTarget, SubmitCandidate,
    SubmitOutcome, SubmitRecord,
};
use degenbot_substrate::connector_index::V2ConnectorIndex;
use degenbot_substrate::nonce::NonceLane;
use degenbot_substrate::SimAnchorOracle;
use hashbrown::HashMap as HbMap;
use parking_lot::Mutex as ParkingMutex;
use parking_lot::RwLock;

use crate::execution_context::ExecutionContext;
use crate::pending_tx::{FrameContext, GateInput, PendingTxReaction};

pub use crate::market_context::MarketContext;

// ─────────────────────────────────────────────────────────────────────────
// Offline-review capture (moved verbatim from the bin: capture failures
// never disturb the hot loop).
// ─────────────────────────────────────────────────────────────────────────

/// Append one JSON line to the offline-review capture
/// (`logging.trace_jsonl`, best-effort).
pub fn trace_jsonl(kind: &str, mut v: serde_json::Value) {
    // The typed `logging.trace_jsonl` key wins; absent, the capture defaults
    // to the session's `trace.jsonl` installed at boot (see degenbot-runs).
    let Some(path) = degenbot_runs::configured_trace_jsonl_path() else {
        return;
    };
    let mut line = serde_json::json!({
        "ts_unix_ms": degenbot_core::time::unix_ms(),
        "kind": kind,
    });
    if let (Some(dst), Some(src)) = (line.as_object_mut(), v.as_object_mut()) {
        for (k, val) in std::mem::take(src) {
            dst.insert(k, val);
        }
    }
    degenbot_runs::append_trace_line(&path, &line.to_string());
}

fn now_unix_ms() -> u64 {
    degenbot_core::time::unix_ms()
}

// ─────────────────────────────────────────────────────────────────────────
// Driver-owned stage instrumentation
// ─────────────────────────────────────────────────────────────────────────

/// One typed instrumentation event a strategy stage reported. Stages append
/// domain facts to the frame's [`StageTrace`]; this module renders them to
/// the offline-review capture, so no strategy code touches the capture.
#[derive(Debug)]
pub enum StageEvent {
    /// An admission skip: the pool and the sub-step that refused it.
    ExtractSkip { pool: Address, stage: &'static str },
    /// A V3 anchor entering the staged window (before its ingress admission).
    AnchorStage { pool: Address },
    /// A V3 anchor's staged tick evidence (after its ingress admission).
    AnchorTicks {
        pool: Address,
        layout: ConcentratedLiquiditySlotLayout,
        spacing: i32,
        tick: i32,
        liquidity: u128,
        crossed: usize,
    },
    /// A discovery hop reusing a pool this frame already admitted.
    HopReuse {
        pool: Address,
        workspace_pool_id: u64,
    },
    /// A discovery hop's admission step refused: the pool, the sub-step, and
    /// the detail.
    HopFail {
        pool: Address,
        stage: String,
        detail: String,
    },
    /// A discovery hop whose pool family the arm cannot type.
    UnsupportedHop { pool_id: u64, kind: String },
    /// The discovery counters behind the frame's `discover` event.
    Discover(DiscoverTrace),
    /// The evaluate stage's solve evidence.
    Solve(SolveTrace),
    /// The composer declined to encode (the decline's stable label).
    ComposeDecline { reason: &'static str },
    /// The wallet gate refused the net-of-gas bid.
    NetGateRefusal {
        gross_profit_wei: u128,
        wallet_gas_cost_wei: u128,
    },
}

/// The discovery counters the `discover` event publishes.
#[derive(Debug)]
pub struct DiscoverTrace {
    pub connectors: usize,
    pub dfs_cycles: usize,
    pub dfs_chains: usize,
    pub unsupported_hop: usize,
    pub affected: usize,
    pub non_weth_cycles: usize,
    pub non_base_quote_dropped: bool,
    pub cycle_max_hops: usize,
    pub touched_pools: usize,
    pub cycles_with_multi_touched: usize,
}

/// The evaluate stage's solve evidence: the aggregate stats plus the
/// per-chain touched-leg counts, aligned with the stats' chains.
#[derive(Debug)]
pub struct SolveTrace {
    pub stats: SolveStats,
    pub touched_legs: Vec<usize>,
}

/// The stage-evidence buffer one frame's stages append to. The frame module
/// renders (and drains) it after each stage, so the capture carries the
/// events in stage order with no strategy-owned emission.
#[derive(Debug, Default)]
pub struct StageTrace {
    events: Vec<StageEvent>,
}

impl StageTrace {
    /// Append one typed stage event.
    pub fn push(&mut self, event: StageEvent) {
        self.events.push(event);
    }

    /// Render the buffered events to the offline-review capture, stamping
    /// each with the frame's trace identity, then drain the buffer.
    pub fn render(&mut self, trace_tx: &str) {
        for event in self.events.drain(..) {
            match event {
                StageEvent::ExtractSkip { pool, stage } => trace_jsonl(
                    "extract_skip",
                    serde_json::json!({
                        "tx": trace_tx,
                        "pool": format!("0x{}", alloy::hex::encode(pool)),
                        "stage": stage,
                    }),
                ),
                StageEvent::AnchorStage { pool } => trace_jsonl(
                    "anchor_stage",
                    serde_json::json!({
                        "tx": trace_tx,
                        "pool": format!("0x{}", alloy::hex::encode(pool)),
                        "stage": "window-enter",
                    }),
                ),
                StageEvent::AnchorTicks {
                    pool,
                    layout,
                    spacing,
                    tick,
                    liquidity,
                    crossed,
                } => trace_jsonl(
                    "anchor_ticks",
                    serde_json::json!({
                        "tx": trace_tx,
                        "pool": format!("0x{}", alloy::hex::encode(pool)),
                        "layout": format!("{layout:?}"),
                        "spacing": spacing,
                        "tick": tick,
                        "liquidity": liquidity.to_string(),
                        "crossed": crossed,
                        "source": "ingress",
                    }),
                ),
                StageEvent::HopReuse {
                    pool,
                    workspace_pool_id,
                } => trace_jsonl(
                    "hop_reuse",
                    serde_json::json!({
                        "tx": trace_tx,
                        "pool": format!("0x{}", alloy::hex::encode(pool)),
                        "workspace_pool_id": workspace_pool_id,
                    }),
                ),
                StageEvent::HopFail {
                    pool,
                    stage,
                    detail,
                } => trace_jsonl(
                    "admit_hop_fail",
                    serde_json::json!({
                        "tx": trace_tx,
                        "pool": format!("0x{}", alloy::hex::encode(pool)),
                        "stage": stage,
                        "detail": detail,
                    }),
                ),
                StageEvent::UnsupportedHop { pool_id, kind } => trace_jsonl(
                    "unsupported_hop",
                    serde_json::json!({
                        "tx": trace_tx,
                        "pool_id": pool_id,
                        "kind": kind,
                    }),
                ),
                StageEvent::Discover(trace) => {
                    trace_jsonl("discover", discover_trace_payload(trace_tx, &trace));
                }
                StageEvent::Solve(trace) => {
                    trace_jsonl("solve", solve_trace_payload(trace_tx, &trace));
                }
                StageEvent::ComposeDecline { reason } => trace_jsonl(
                    "composed",
                    serde_json::json!({
                        "tx": trace_tx,
                        "composed": false,
                        "reason": reason,
                    }),
                ),
                StageEvent::NetGateRefusal {
                    gross_profit_wei,
                    wallet_gas_cost_wei,
                } => trace_jsonl(
                    "composed",
                    serde_json::json!({
                        "tx": trace_tx,
                        "composed": false,
                        "reason": ObserveReason::NetAfterGasUnprofitable.as_str(),
                        "gross_profit_wei": gross_profit_wei,
                        "wallet_gas_cost_wei": wallet_gas_cost_wei,
                    }),
                ),
            }
        }
    }
}

/// The `discover` JSONL payload built from the frame's discovery counters.
/// The offline harness asserts this boundary because the stage itself needs
/// the production scratch stack.
#[must_use]
pub fn discover_trace_payload(trace_tx: &str, t: &DiscoverTrace) -> serde_json::Value {
    serde_json::json!({
        "tx": trace_tx,
        "connectors": t.connectors,
        "cycles_proposed": t.dfs_cycles,
        "dfs_cycles": t.dfs_cycles,
        "dfs_chains": t.dfs_chains,
        "unsupported_hop": t.unsupported_hop,
        "affected": t.affected,
        "non_weth_cycles": t.non_weth_cycles,
        "cycle_reject": NON_WETH_CYCLE,
        "non_base_quote_dropped": t.non_base_quote_dropped,
        "cycle_max_hops": t.cycle_max_hops,
        "touched_pools": t.touched_pools,
        "cycles_with_multi_touched": t.cycles_with_multi_touched,
    })
}

/// The `solve` JSONL payload: the per-chain outcomes behind the aggregate
/// stats, with the touched-leg counts the discovery stage reported.
fn solve_trace_payload(trace_tx: &str, t: &SolveTrace) -> serde_json::Value {
    serde_json::json!({
        "tx": trace_tx,
        "chains": t
            .stats
            .chains
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let deficit_reasons = match &c.reject {
                    Some(PathReject::UnusablePoolState { reasons, .. }) => {
                        (!reasons.is_empty()).then(|| reasons.clone())
                    }
                    _ => None,
                };
                serde_json::json!({
                "pools": c
                    .pools
                    .iter()
                    .map(|a| format!("0x{}", alloy::hex::encode(a)))
                    .collect::<Vec<_>>(),
                "touched_legs": t.touched_legs.get(i).copied().unwrap_or(0),
                "evaluated": c.evaluated,
                "profit_wei": c.profit_wei.map(|p| p.to_string()),
                "reject": c.reject.as_ref().map(PathReject::label),
                "reject_deficits": match &c.reject {
                    Some(PathReject::UnusablePoolState { deficits, .. }) => Some(deficits),
                    _ => None,
                },
                "reject_deficit_reasons": deficit_reasons,
                "reject_deficit_pools": match &c.reject {
                    Some(PathReject::UnusablePoolState { pools, .. }) => {
                        (!pools.is_empty()).then(|| pools.clone())
                    }
                    _ => None,
                },
                })
            })
            .collect::<Vec<_>>(),
        "best": t.stats.best.is_some(),
        "best_profit_wei": t.stats.best.as_ref().map(|b| b.profit.to_string()),
        "dfs_declared": t.stats.dfs_declared,
        "dfs_evaluated": t.stats.dfs_evaluated,
        "non_base_quote_dropped": t.stats.non_base_quote_dropped,
    })
}

// ─────────────────────────────────────────────────────────────────────────

/// The backrun lane's one execution deployment identity.
///
/// This lane composes ONE deployment (its [`ExecutionContext`]), so the lane
/// names that deployment here, once, and every candidate it submits carries the
/// identity (ADR-098 D4). A lane that fans out across several deployments names
/// each of them at its own composition boundary.
const BACKRUN_DEPLOYMENT_ID: DeploymentId = DeploymentId::new(1);

/// The per-frame strategy configuration the bin owns (session deployment,
/// owner identity, and economics).
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// The boot-owned execution deployment shared with the strategy adapter
    /// and per-block frame simulation.
    pub execution: ExecutionContext,
    pub owner: Address,
    /// The builder's bribe share of TRUE profit (bips of `10_000`) — the
    /// COMPETITIVENESS CEILING; the wallet gate can compose lower bips.
    pub bribe_bips: u16,
    /// The wallet's gas burn for one composed bundle (`gas_estimate x
    /// effective_gas_price`, wei) — what the wallet actually pays per bid
    /// (the on-chain bribe is drawn from flash proceeds). The bin refreshes
    /// it on head advances; the compose gate reads it atomically. Stable
    /// atomics top out at u64: saturating far above any real gas burn
    /// (`u64::MAX` wei = 18.4 ETH of gas for one bundle).
    pub wallet_gas_cost_wei: Arc<std::sync::atomic::AtomicU64>,
    /// The gas floor the envelope gate evaluates at (wei).
    pub gas_floor_wei: U256,
    /// Offline fixture mode: the run replays captured frames against a
    /// pinned historical head, so the live `eth_callMany` sim gate (which
    /// evaluates at `latest`) would diverge. Set on the dry-run path when a
    /// fixture head is pinned; the sim stage then records
    /// `sim_skipped_fixture_mode` and never composes a bid-able artifact.
    pub fixture_mode: bool,
}

impl PipelineConfig {
    /// The wallet's current gas burn for one composed bundle (wei).
    #[must_use]
    pub fn wallet_gas_cost(&self) -> u128 {
        u128::from(
            self.wallet_gas_cost_wei
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}

/// The one next-block base fee this lane bids at, with the head that proved
/// it.
///
/// Produced only by the driver's head-advance price gate, which is total over
/// every read outcome: a fresh fee, a block the chain proves pre-EIP-1559, or a
/// typed refusal. A bid's `SubmitCandidate::base_fee_next` is this value and
/// nothing else, so a fee that was never proven prices no bid.
///
/// The frame's bundle sim prices its simulated leg at the same value, so the
/// gate's validity check and the bid's `maxFeePerGas` read one price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PricedHead {
    /// The head number the price was proven at.
    pub number: u64,
    /// The base fee the NEXT block prices at (wei per gas).
    pub base_fee_next: u128,
}

pub use crate::pending_tx::FrameProduct;

/// A bid's wallet economics, carried to the bin's submit path so
/// `SubmitCandidate` reports gross/net/gas HONESTLY (the struct's own doc
/// contract; the arm used to fill both profit fields with the bid and
/// a hardcoded 300k gas).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BidEconomics {
    /// The solved gross on-chain profit (wei).
    pub gross_profit_wei: u128,
    /// The wallet's gas estimate for this bundle (wei).
    pub wallet_gas_cost_wei: u128,
    /// The bips the recomposed config word speaks.
    pub bribe_bips: u16,
}

/// Per-stage wall times (µs) of one processed frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StageTimings {
    pub replay_us: u64,
    pub extract_us: u64,
    pub admit_us: u64,
    pub discover_us: u64,
    pub solve_us: u64,
    pub compose_us: u64,
    pub sim_us: u64,
}

impl StageTimings {
    /// The JSONL `stages` payload.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "replay_us": self.replay_us,
            "extract_us": self.extract_us,
            "admit_us": self.admit_us,
            "discover_us": self.discover_us,
            "solve_us": self.solve_us,
            "compose_us": self.compose_us,
            "sim_us": self.sim_us,
        })
    }
}

/// Everything the bin needs after one frame: the product the frame owns (with
/// a TRUTHFUL observe reason or its own park payload) and the stage timings for
/// the JSONL trace.
#[derive(Debug, Clone)]
pub struct FrameArtifacts {
    /// The one outcome arm, with every field it carries.
    pub product: FrameProduct,
    pub stages: StageTimings,
}

impl FrameArtifacts {
    fn observed(reason: ObserveReason, stages: StageTimings) -> Self {
        // The frame never composed a bid-able artifact: observe it with the
        // reason the STAGE produced, never a generic sim-gate label.
        Self {
            product: FrameProduct::Observed { reason },
            stages,
        }
    }

    /// The frame died at the replay seam: a gap carries its claim and expected
    /// nonce (the park and the probe read this one fact), any other failure is
    /// an observation.
    fn from_replay_failure(
        reason: ObserveReason,
        stages: StageTimings,
        replay_frame_error: Option<&ReplayFrameError>,
    ) -> Self {
        let product = match replay_frame_error {
            Some(ReplayFrameError::GapPending { claimed, expected }) => FrameProduct::Parked {
                reason,
                claim: *claimed,
                expected: *expected,
            },
            _ => FrameProduct::Observed { reason },
        };
        Self { product, stages }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Per-block replay handle
// ─────────────────────────────────────────────────────────────────────────

/// Build the per-block frame-replay handle pinning `head` under the boot-owned
/// execution deployment: the scratch stack reads the head's own exact anchor
/// (the hash of the header this fetch already returned, so no second identity
/// read is paid) and its frames run in the NEXT block's env. State overrides are the ZERO set — a foreign frame must
/// execute against chain state, not the strategy's simulated funding.
/// `base_fee_next` is the driver's PROVEN next base fee
/// (`PricedHead::base_fee_next`, the one value the bid's `maxFeePerGas` and the
/// simulated leg both read). It is threaded in, never derived here: the pricing
/// policy prices a pre-EIP-1559 block at the explicit legacy fee, and a header
/// that proves nothing refuses before this point, so a replay can never stand in
/// a zero base fee the bid would not pay.
/// `oracle` is the sim DB's membership/observation view — the boot
/// [`RouteRegistry`](degenbot_substrate::RouteRegistry) (the driver
/// carries no engine state, so the divergence observer is inert) or a
/// state-less [`NoSimAnchor`](degenbot_substrate::NoSimAnchor) when the
/// registry load failed; the shared `warm_cache` carries the cross-block
/// bytecode/account caches across handle rebuilds.
/// `None` when the head block fetch or the handle build fails (no ambient
/// multi-threaded runtime for `BlockingAsyncDb` included).
pub async fn build_block_handle<'a>(
    provider: &'a AlloyProvider,
    head: u64,
    base_fee_next: u128,
    execution: &ExecutionContext,
    warm_cache: &Arc<RwLock<WarmCodeCacheInner>>,
    oracle: &'a dyn SimAnchorOracle,
) -> Option<Evm2BlockSimHandle<'a>> {
    let block = provider.get_block(head).await.ok().flatten()?;
    let timestamp = block.header.timestamp;
    let override_params = SimulationOverrideParams {
        owner: Address::ZERO,
        code: None,
        settlement: Some(degenbot_simulation::SettlementWarmup {
            weth_address: execution.weth(),
            pool_manager_address: Some(execution.pool_manager()),
            slots: degenbot_executor::WarmupSlots {
                weth_balance: U256::ZERO,
                erc6909_weth: U256::ZERO,
                erc6909_native: U256::ZERO,
            },
        }),
        ..Default::default()
    };
    Evm2BlockSimHandle::build(
        provider,
        base_fee_next,
        ReadAnchor::identified(head, block.header.hash),
        timestamp,
        &override_params,
        oracle,
        warm_cache,
        None,
        false,
        None,
        degenbot_simulation::sim::evm2::jit::shared_runner(),
    )
}

// ─────────────────────────────────────────────────────────────────────────
// Dry-run fixture loader (captured-frame JSONL)
// ─────────────────────────────────────────────────────────────────────────

/// Load dry-run fixture frames from a JSONL capture (the `/tmp/mb_trace.jsonl`
/// conventions: either the trace wrapper object carrying the verbatim feed
/// event fields, or the bare event). Malformed lines are SKIPPED — the
/// capture is best-effort by contract and a dry-run must process the rest.
///
/// # Field semantics
///
/// One rule governs every field: an ABSENT key (or an explicit JSON `null`) is
/// the capture's documented omission and takes the default in the table below,
/// while a PRESENT value must READ — every unreadable spelling of one, the
/// empty string included, drops the whole line instead of quietly replaying the
/// omission. Granularity is the LINE, not the field: a capture line is one
/// transaction claim, so a claim with any unreadable field describes no
/// transaction and is never replayed under a half-read identity.
///
/// | field | absent / `null` | empty string | present but unreadable |
/// | --- | --- | --- | --- |
/// | `chain_id` | `1` | drops the line | drops the line |
/// | `from` | drops the line — a frame with no sender has no replay | drops the line | drops the line |
/// | `to` | contract creation (`None`) | drops the line | drops the line |
/// | `value` | `0` | drops the line | drops the line |
/// | `data` | empty calldata | EMPTY CALLDATA — readable: a plain transfer | drops the line |
/// | `gas` | `120_000` | drops the line | drops the line |
/// | `max_fee_per_gas` | `0` | drops the line | drops the line |
/// | `max_priority_fee_per_gas` | `0` | drops the line | drops the line |
/// | `nonce` | `0` | drops the line | drops the line |
/// | `hash` | drops the line — a frame with no identity has no replay | drops the line | drops the line |
/// | `access_list` | JSON `null` (the wire feeds' own default) | drops the line | drops the line — its readable shape is a JSON array |
/// | `tx_type` | `2` | drops the line | drops the line |
/// | `received_unix_ms` | the loader's own stamp | drops the line | drops the line |
/// | `raw_signed_tx` | `None` — the unsigned `MEVBlocker` source | drops the line — the guard over the feeds' zero-byte rule below | drops the line |
///
/// The `gas` and `tx_type` defaults are the LOADER's own, for a hand-authored
/// line from an era that omitted them: BOTH wired feeds (`degenbot_rpc`'s
/// txpool and `MEVBlocker` backrun feeds) REFUSE a frame whose wire states no
/// gas limit or no EIP-2718 type, by count, exactly as they refuse a frame with
/// no chain statement. A captured frame therefore always states both, so a gas
/// limit the wire never sent can no longer reach the replay corpus as a zero.
///
/// Quantities read as a JSON unsigned integer or a decimal / single-`0x` string;
/// the byte fields (`data`, `raw_signed_tx`) and `hash` hold the workspace's
/// one prefix rule ([`degenbot_core::hex_utils::strip_hex_prefix`]) and an even
/// digit count.
///
/// The two fee fields are `u128` and are written as single-`0x` hex strings, the
/// same spelling as `value`: a JSON number cannot carry a price above
/// `u64::MAX` (`serde_json`'s `u128` serializer has no numeric representation and
/// the capture would panic inside `run_frame`), and the loader reads the string
/// into the frame's own `u128` domain rather than refusing a price the frame
/// can hold.
#[must_use]
pub fn load_fixture_frames(path: &std::path::Path) -> Vec<PendingTx> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let now = now_unix_ms();
    text.lines()
        .filter_map(|l| parse_frame_line(l, now))
        .collect()
}

/// A capture quantity: an unsigned JSON integer, or a string in decimal or
/// `0x`/`0X` hex form. The capture mixes encodings across eras, and every one
/// of them must read to the same value — or a corpus line silently loses its
/// gas price, value, or nonce at replay.
fn quantity(value: &serde_json::Value) -> Option<U256> {
    match value {
        serde_json::Value::Number(n) => n.as_u64().map(U256::from),
        serde_json::Value::String(s) => {
            // One prefix rule: `0x`/`0X` spells hex, and a second prefix is a
            // quantity in NO radix. Both arms read through the family's one
            // home, and the capture field is read verbatim (no trim): a
            // digit-free body — `""`, `"0x"`, `"_"` — refuses, because ruint
            // answers zero for it and a replayed zero gas price, value or nonce
            // is a different frame.
            if s.starts_with("0x") || s.starts_with("0X") {
                degenbot_core::hex_utils::parse_hex_body::<U256>(s).ok()
            } else {
                degenbot_core::hex_utils::parse_decimal_body::<U256>(s).ok()
            }
        }
        _ => None,
    }
}

/// One capture byte field under the workspace's one prefix rule
/// ([`degenbot_core::hex_utils::strip_hex_prefix`]): at most one `0x`/`0X`, a
/// second refused. The digit count must be even — the shared decoder's
/// leading-zero padding would otherwise replay a DIFFERENT calldata than the
/// line carries.
fn capture_hex_bytes(text: &str) -> Option<Vec<u8>> {
    let body = degenbot_core::hex_utils::strip_hex_prefix(text).ok()?;
    if body.len() % 2 != 0 {
        return None;
    }
    alloy::hex::decode(body).ok()
}

/// One capture `bytes32` identity field under that same rule. The field is
/// required: a frame with no hash has no identity to replay under.
fn capture_hash(text: &str) -> Option<B256> {
    let body = degenbot_core::hex_utils::strip_hex_prefix(text).ok()?;
    body.parse::<B256>().ok()
}

pub(crate) fn parse_frame_line(line: &str, now: u64) -> Option<PendingTx> {
    let obj = serde_json::from_str::<serde_json::Value>(line)
        .ok()?
        .take_object()?;
    let string_field = |k: &str| {
        obj.get(k)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
    };
    // An ABSENT (or null) quantity is the capture era's omission and keeps the
    // loader's documented default; a PRESENT one must read. `and_then(quantity)
    // .unwrap_or(default)` collapsed the two, so the `0x0x…` spelling the one
    // prefix rule refuses came back as the default — value 0, gas 120_000,
    // nonce 0 — and a mangled line replayed as a transaction it never described.
    let quantity_field = |k: &str, default: U256| -> Option<U256> {
        match obj.get(k) {
            None | Some(serde_json::Value::Null) => Some(default),
            Some(value) => quantity(value),
        }
    };
    let u64_field = |k: &str, default: u64| -> Option<u64> {
        u64::try_from(quantity_field(k, U256::from(default))?).ok()
    };
    // The fee fields' own width: a price above `u64::MAX` is a value the frame
    // can HOLD (both are `u128`), so the loader reads it through `U256` and
    // refuses only what exceeds the field, not what exceeds a wire `u64`.
    let u128_field = |k: &str, default: u128| -> Option<u128> {
        u128::try_from(quantity_field(k, U256::from(default))?).ok()
    };
    // One capture address field under the same absent/present split the
    // quantity and `data` fields use: an ABSENT (or null) field is the
    // capture's documented omission, and a PRESENT one must read. The EMPTY
    // STRING is present and names no account, so it is unreadable, not absent —
    // folding it into the omission would spell a contract creation the capture
    // never stated. `string_field(k).and_then(|s| s.parse().ok())` collapsed
    // the two, so a `0x0x…`- or garbage-spelled `to` came back as `None` —
    // contract creation — and the line replayed as a transaction it never
    // described (and simulated as a call to the zero address).
    let address_field = |k: &str| -> Option<Option<Address>> {
        match obj.get(k) {
            None | Some(serde_json::Value::Null) => Some(None),
            Some(serde_json::Value::String(s)) => Some(Some(s.parse().ok()?)),
            Some(_) => None,
        }
    };
    // One capture bytes field under the same absent/present split: an ABSENT
    // (or null, or empty) `data` is a plain transfer — empty calldata is a fact
    // about the line — while a PRESENT one must decode as hex. `string_field`
    // answered `None` for a present NON-STRING (number, bool, array, object),
    // and the absence arm turned that into empty calldata: a mangled line
    // replayed as a plain transfer wearing the captured identity.
    let data = match obj.get("data") {
        None | Some(serde_json::Value::Null) => Bytes::new(),
        Some(serde_json::Value::String(s)) if s.is_empty() => Bytes::new(),
        Some(serde_json::Value::String(s)) => Bytes::from(capture_hex_bytes(s)?),
        Some(_) => return None,
    };
    // The capture's access list and signed wire bytes are FACTS the frame
    // vocabulary carries (`PendingTx::access_list`, `PendingTx::raw_signed_tx`).
    // Both were hardcoded to the omission, so a capture that carried either
    // replayed as a frame with no access list and no wire bytes — a present fact
    // silently replaced by an absence, and the builder-relay arm left asking for
    // target bytes the loader had already dropped. They keep the loader's one
    // absent/present split: absent (or null) is the documented omission, a
    // readable value is preserved as delivered, and any OTHER present spelling
    // drops the line. An access list's readable shape is a JSON array — the shape
    // the frame vocabulary's own consumer decodes — and the empty string is not
    // one. Wire bytes defer to the feeds' ONE rule for the zero-byte spellings:
    // `""` and `"0x"` ARE the unsigned omission, whose home is the feeds'
    // shared `raw_wire_bytes` (`degenbot_rpc`'s `feed_pump`), and the feeds fold
    // them to `None` before a frame is ever captured. This arm is therefore a
    // hand-authored GUARD, not a second reading of that fact: the capture's
    // write half spells the omission as absent, so no producer writes zero bytes
    // here and such a spelling can only be hand-authored or foreign-written —
    // reinterpreting it as "unsigned" would launder a line no feed produced, so
    // it drops instead.
    let access_list = match obj.get("access_list") {
        None | Some(serde_json::Value::Null) => serde_json::Value::Null,
        Some(value) if value.is_array() => value.clone(),
        Some(_) => return None,
    };
    let raw_signed_tx = match obj.get("raw_signed_tx") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => match capture_hex_bytes(s) {
            Some(bytes) if !bytes.is_empty() => Some(Bytes::from(bytes)),
            _ => return None,
        },
        Some(_) => return None,
    };
    Some(PendingTx {
        chain_id: u64_field("chain_id", 1)?,
        // A frame with no sender has no replay: an absent `from` is malformed.
        from: address_field("from")??,
        // `to` keeps its three states: absent (no key, or null) = contract
        // creation (a documented fact), readable = the call target, anything
        // else present — the empty string included — = dropped.
        to: address_field("to")?,
        value: quantity_field("value", U256::ZERO)?,
        data,
        gas: u64_field("gas", 120_000)?,
        max_fee_per_gas: u128_field("max_fee_per_gas", 0)?,
        max_priority_fee_per_gas: u128_field("max_priority_fee_per_gas", 0)?,
        nonce: u64_field("nonce", 0)?,
        // The workspace's one prefix rule, not `trim_start_matches`: a `0x0x…`
        // spelling is not the hash it resembles, and a line that carries one —
        // or no hash at all — is malformed, so the loader drops it rather than
        // replaying it under a zero identity no node ever returned.
        hash: capture_hash(string_field("hash")?)?,
        access_list,
        // A tx type wider than its byte is a malformed line, not tx type 2.
        tx_type: u8::try_from(u64_field("tx_type", 2)?).ok()?,
        received_unix_ms: u64_field("received_unix_ms", now)?,
        raw_signed_tx,
    })
}

/// Take the object out of a JSON value (a one-line serde helper the loader
/// uses to accept both the trace-wrapper shape and the bare event shape).
trait TakeObject {
    fn take_object(self) -> Option<serde_json::Map<String, serde_json::Value>>;
}

impl TakeObject for serde_json::Value {
    fn take_object(self) -> Option<serde_json::Map<String, serde_json::Value>> {
        match self {
            serde_json::Value::Object(m) => Some(m),
            _ => None,
        }
    }
}

/// The write half of the capture pair — the line [`parse_frame_line`] reads
/// back. Every field the loader's table names belongs here, so a fact the frame
/// vocabulary carries cannot be dropped between the feed and the capture: a
/// capture missing a key reloads as a frame the wire never delivered.
pub(crate) fn frame_trace_payload(ev: &PendingTx) -> serde_json::Value {
    serde_json::json!({
        "hash": ev.hash.to_string(),
        "chain_id": ev.chain_id,
        "from": format!("0x{}", alloy::hex::encode(ev.from)),
        "to": ev.to.map(|a| format!("0x{}", alloy::hex::encode(a))),
        "value": format!("0x{:x}", ev.value),
        "data": format!("0x{}", alloy::hex::encode(&ev.data)),
        "gas": ev.gas,
        // The two `u128` fees, spelled like `value`: a JSON number above
        // `u64::MAX` has no serde_json representation and the `json!` macro's
        // `unwrap` would panic the hot loop on a frame a node can deliver.
        "max_fee_per_gas": format!("0x{:x}", ev.max_fee_per_gas),
        "max_priority_fee_per_gas": format!("0x{:x}", ev.max_priority_fee_per_gas),
        "nonce": ev.nonce,
        "access_list": ev.access_list,
        "tx_type": ev.tx_type,
        "received_unix_ms": ev.received_unix_ms,
        "raw_signed_tx": ev
            .raw_signed_tx
            .as_ref()
            .map(|bytes| format!("0x{}", alloy::hex::encode(bytes))),
    })
}

// ─────────────────────────────────────────────────────────────────────────
// Descriptors + extraction trace
// ─────────────────────────────────────────────────────────────────────────

/// The descriptor projection of one frame's touched set: the supported-family
/// map the journal extractor consumes, whether the `PoolManager` was touched,
/// and the touched addresses whose DB family this arm cannot type.
#[derive(Debug, Default)]
pub struct FrameDescriptors {
    /// Supported-family descriptors, from the connector index only.
    pub by_address: HbMap<Address, PoolFamily>,
    /// Whether the authoritative or a roster-known V4 `PoolManager` named a
    /// touched account.
    pub hit_v4: bool,
    /// Touched addresses present in the DB under an unsupported family, with
    /// the `kind` discriminator. Excluded from `by_address` on purpose —
    /// extraction must never guess a decode — but carried so the frame
    /// observes `family-unsupported` instead of an unexplained no-candidate.
    pub unsupported: Vec<(Address, String)>,
}

/// Project the frame's touched set into the pool-descriptor map the journal
/// extractor consumes: EVERY descriptor comes from the connector index (the
/// tracked-pool registry) — V2 pair / V3 pool / the session context's
/// authoritative V4 `PoolManager` and every manager with roster edges
/// (descriptors exist so `v4_unsupported` is OBSERVABLE, never guessable).
/// A touched address whose DB family the arm cannot type yields no descriptor
/// but is returned in [`FrameDescriptors::unsupported`] so it observes loudly.
#[must_use]
pub fn build_descriptors(
    index: Option<&V2ConnectorIndex>,
    touched: &[(Address, Vec<U256>)],
    execution: &ExecutionContext,
) -> FrameDescriptors {
    let mut out = FrameDescriptors::default();
    for (addr, _) in touched {
        let manager_edges = index.map(|idx| idx.v4_edges_for_manager(*addr));
        let is_manager = *addr == execution.pool_manager()
            || manager_edges
                .as_ref()
                .is_some_and(|edges| !edges.is_empty());
        if is_manager {
            out.hit_v4 = true;
            // The index's live V4 roster populates the per-manager descriptor
            // set; a manager with no roster edges keeps the empty set, so
            // extraction stays explicitly Unsupported (see `V4PoolSet`).
            let pools = manager_edges
                .unwrap_or_default()
                .into_iter()
                .map(|edge| V4PoolDescriptor {
                    pool_id: edge.pool_hash,
                    tick_spacing: edge.tick_spacing,
                })
                .collect();
            out.by_address.insert(
                *addr,
                PoolFamily::V4PoolManager {
                    pools: V4PoolSet::new(pools),
                },
            );
            continue;
        }
        let Some(idx) = index else { continue };
        if idx.edge_by_address(*addr).is_some() {
            out.by_address.insert(*addr, PoolFamily::V2Pair);
            continue;
        }
        if let Some(e3) = idx.v3_edge_by_address(*addr) {
            out.by_address.insert(
                *addr,
                PoolFamily::V3 {
                    // The edge carries the fork layout: a Pancake
                    // pool replayed with Uniswap slots stages a garbage map
                    // and every anchored chain dies sequence_unavailable.
                    layout: e3.layout,
                    tick_spacing: e3.tick_spacing,
                    // The pre-tx hint is unknown to the pipeline; the
                    // journal's own slot0 carries the only anchor.
                    current_tick_hint: None,
                },
            );
            continue;
        }
        if let Some(kind) = idx.unsupported_kind(*addr) {
            out.unsupported.push((*addr, kind.to_string()));
        }
    }
    out
}

/// One digest field: an OBSERVED value rides an explicit tag and its width; an
/// UNOBSERVED half rides the absent tag alone, so it can never hash as a zero.
///
/// The width rides a `U256`, which no `usize` can overflow, so a length is
/// always the length of the bytes that follow it.
fn push_field(buf: &mut Vec<u8>, observed: Option<Vec<u8>>) {
    match observed {
        Some(bytes) => {
            buf.push(1);
            buf.extend_from_slice(&U256::from(bytes.len()).to_be_bytes::<32>());
            buf.extend_from_slice(&bytes);
        }
        None => buf.push(0),
    }
}

/// A stable short digest of one extracted post-state (the JSONL `extract`
/// event's per-family evidence). Every scalar field is marked observed or not:
/// a half the frame never touched cannot collide with a genuinely zero half.
#[must_use]
pub fn state_digest(state: &PoolPostState) -> String {
    use alloy::primitives::keccak256;
    let mut buf = Vec::with_capacity(64 + 4 * 32);
    buf.extend_from_slice(state.address.as_slice());
    match &state.kind {
        PoolPostKind::Unsupported => buf.extend_from_slice(&[0xFF]),
        PoolPostKind::Typed(TypedPoolPost::V2 { reserves }) => {
            buf.extend_from_slice(&[0x02]);
            buf.extend_from_slice(&U256::from(reserves.reserve0).to_be_bytes::<32>());
            buf.extend_from_slice(&U256::from(reserves.reserve1).to_be_bytes::<32>());
        }
        PoolPostKind::Typed(TypedPoolPost::V3 {
            sqrt_price_x96,
            tick,
            liquidity,
            touched_ticks,
        }) => {
            buf.extend_from_slice(&[0x03]);
            push_field(
                &mut buf,
                sqrt_price_x96.map(|p| p.to_be_bytes::<32>().to_vec()),
            );
            push_field(&mut buf, tick.map(|t| i64::from(t).to_be_bytes().to_vec()));
            push_field(&mut buf, liquidity.map(|l| l.to_be_bytes().to_vec()));
            buf.extend_from_slice(&U256::from(touched_ticks.len()).to_be_bytes::<32>());
            for t in touched_ticks {
                buf.extend_from_slice(&i64::from(t.tick).to_be_bytes());
                buf.extend_from_slice(&t.liquidity_net.to_be_bytes());
            }
        }
        PoolPostKind::Typed(TypedPoolPost::V4 {
            pool_id,
            sqrt_price_x96,
            tick,
            liquidity,
            touched_ticks,
        }) => {
            buf.extend_from_slice(&[0x04]);
            buf.extend_from_slice(pool_id.as_slice());
            push_field(
                &mut buf,
                sqrt_price_x96.map(|p| p.to_be_bytes::<32>().to_vec()),
            );
            push_field(&mut buf, tick.map(|t| i64::from(t).to_be_bytes().to_vec()));
            push_field(&mut buf, liquidity.map(|l| l.to_be_bytes().to_vec()));
            buf.extend_from_slice(&U256::from(touched_ticks.len()).to_be_bytes::<32>());
            for t in touched_ticks {
                buf.extend_from_slice(&i64::from(t.tick).to_be_bytes());
                buf.extend_from_slice(&t.liquidity_net.to_be_bytes());
            }
        }
    }
    let h = keccak256(&buf);
    format!("0x{}", alloy::hex::encode(&h.as_slice()[..8]))
}

/// The JSONL-family label of a descriptor — the registry's kebab family tag,
/// so the extract detail spells a family exactly as the rest of the core does.
#[must_use]
pub fn family_label(family: &PoolFamily) -> &'static str {
    use degenbot_pools::RegisteredPoolFamily;

    match family {
        PoolFamily::V2Pair => RegisteredPoolFamily::V2.tag(),
        PoolFamily::V3 { .. } => RegisteredPoolFamily::V3.tag(),
        PoolFamily::V4PoolManager { .. } => RegisteredPoolFamily::V4.tag(),
    }
}

/// The terminal observe reason for a frame that surfaced no tracked pool
/// state. An unsupported DB family outranks the V4 manager (naming the
/// untracked family is the more specific cause), which outranks a genuine
/// no-candidate. The kind string rides the extract JSONL detail, never the
/// closed metric reason label.
#[must_use]
pub fn empty_frame_observe_reason(descriptors: &FrameDescriptors) -> ObserveReason {
    if !descriptors.unsupported.is_empty() {
        ObserveReason::FamilyUnsupported
    } else if descriptors.hit_v4 {
        ObserveReason::V4Unsupported
    } else {
        ObserveReason::NoCandidate
    }
}

/// The `eth_callMany` bundle envelope: where the bundle object sits in
/// `params[0]`.
///
/// The disagreement is a parsing fact, not a policy one: the blocker relay's
/// searcher docs put the bundle at `params[0]`, while mev-geth lineage nodes
/// (reth included) parse `params[0]` as a list of blocks. reth answers the
/// object shape `-32602` ("invalid type: map, expected a sequence") —
/// measured on the dev node, not assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BundleSimShape {
    /// `params[0] = { transactions: [...] }` — the searcher docs' shape.
    DocObject,
    /// `params[0] = [{ transactions: [...] }]` — the mev-geth block list.
    MevGethList,
}

impl BundleSimShape {
    /// The documented object shape leads; the mev-geth list is a fallback
    /// licensed ONLY by a typed shape refusal. A doc-compliant endpoint then
    /// never sees a wasted probe, and a reth node pays exactly one refused probe
    /// on its first frame — never one per candidate.
    const PROBE_ORDER: [Self; 2] = [Self::DocObject, Self::MevGethList];

    /// The trace label this envelope is reported by: the refusal evidence a
    /// dropped candidate names.
    const fn label(self) -> &'static str {
        match self {
            Self::DocObject => "doc_object",
            Self::MevGethList => "mev_geth_list",
        }
    }

    /// The envelope the probe order tries after this one, or `None` when this
    /// one is the last: the probe cursor `Refused` carries.
    fn successor(self) -> Option<Self> {
        let index = Self::PROBE_ORDER.iter().position(|probe| *probe == self)?;
        Self::PROBE_ORDER.get(index + 1).copied()
    }

    /// The JSON-RPC `params` for this envelope. The bundle object and the state
    /// context come from the submission crate's bundle-sim builder — the one
    /// authority for both wire facts — so the list shape only re-wraps the
    /// object it already built.
    fn params(self, transactions: &[serde_json::Value], state_block: &str) -> serde_json::Value {
        let mut params =
            degenbot_submission::bundle::eth_call_many_bundle_sim_params(transactions, state_block);
        if self == Self::MevGethList {
            if let Some(bundle) = params.get_mut(0) {
                *bundle = serde_json::Value::Array(vec![bundle.clone()]);
            }
        }
        params
    }
}

/// What ONE `eth_callMany` attempt concluded — about the candidate and about the
/// envelope it travelled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BundleSimAnswer {
    /// The envelope parsed, every leg of the bundle executed, and at least one
    /// leg reported an outcome marker — an empty or unrelated answer is no pass.
    Passed,
    /// The envelope parsed and the bundle failed: a leg's result carries a
    /// revert report, or the node reported the failure at method level. The
    /// SHAPE is proven, so it is memoized even though the candidate dies.
    Reverted,
    /// The node refused the ENVELOPE: it does not serve the METHOD
    /// ([`is_unsupported_method`], the rpc seam's typed verdict) or it parsed
    /// the envelope and refused its PARAMS (`-32602`). The only answer that
    /// licenses another shape.
    ShapeRefused,
    /// The endpoint could not answer: a transport failure, an unrelated RPC
    /// error, or a `result` that is no bundle verdict at all. NOT shape
    /// evidence, so nothing is memoized and no fallback probe is spent.
    Unusable,
}

/// EIP-1474's invalid-params disposition: the endpoint parsed this envelope and
/// refused the params it carried. Not a METHOD fact — the typed
/// `MethodAbsence` classifier reads it as per-request — so the envelope
/// question states it here, beside the method verdict it composes with.
const INVALID_PARAMS_CODE: i64 = -32602;

/// The failure keys the documented answers use: the mev-geth per-call `error`
/// (an EMPTY string on success) and the bundle-transaction `revertReason` (with
/// its `snake_case` spelling). Matched by KEY at any depth, because the answers
/// nest differently — reth returns blocks → calls → result objects, the searcher
/// docs return a block map carrying `calls` — so one structural walk reads both.
const LEG_FAILURE_KEYS: [&str; 3] = ["error", "revertReason", "revert_reason"];

/// Does a failure-keyed field carry a report? `null` and the empty string are
/// the shapes' "no error" spellings; anything else is a report.
fn reports_failure(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::String(reason) => !reason.is_empty(),
        _ => true,
    }
}

/// Is this field a leg-OUTCOME marker — evidence that a leg ran and reported —
/// as opposed to a failure report? reth's per-call `value`, the searcher docs'
/// `returnData` (presence only: its bytes are never read), and the `null`/empty
/// spellings of the failure keys all say a leg produced a result.
fn is_leg_marker(key: &str, value: &serde_json::Value) -> bool {
    match key {
        "value" | "returnData" => !value.is_null(),
        _ => LEG_FAILURE_KEYS.contains(&key) && !reports_failure(value),
    }
}

/// Does the answer carry at least one leg-outcome marker anywhere? Without one a
/// container reports no verdict at all: an empty object, an empty array, or a
/// result of unrelated fields must never read as a pass.
fn any_leg_marker(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().any(any_leg_marker),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(key, value)| is_leg_marker(key, value) || any_leg_marker(value)),
        _ => false,
    }
}

/// Read a successful JSON-RPC `result` as the bundle's verdict.
///
/// Read STRUCTURALLY: the failure keys decide, and `returnData` is consulted for
/// PRESENCE only — it carries the legs' return bytes, so a payload that happens
/// to spell "error" (or an endpoint echoing the word in a field) is ordinary
/// data, never a failure report. Nothing here searches serialized text.
///
/// A pass needs positive evidence: at least one leg-outcome marker (see
/// [`is_leg_marker`]). A container with none — empty, or only unrelated fields —
/// carries no verdict and is [`BundleSimAnswer::Unusable`], so an unreadable
/// answer can never admit a candidate.
fn classify_result(result: &serde_json::Value) -> BundleSimAnswer {
    fn any_failure(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Array(items) => items.iter().any(any_failure),
            serde_json::Value::Object(map) => map.iter().any(|(key, value)| {
                (LEG_FAILURE_KEYS.contains(&key.as_str()) && reports_failure(value))
                    || any_failure(value)
            }),
            _ => false,
        }
    }

    if !matches!(
        result,
        serde_json::Value::Array(_) | serde_json::Value::Object(_)
    ) {
        // A null/scalar `result` is an endpoint that answered nothing: no
        // evidence about the bundle and none about the envelope.
        return BundleSimAnswer::Unusable;
    }
    if any_failure(result) {
        BundleSimAnswer::Reverted
    } else if any_leg_marker(result) {
        BundleSimAnswer::Passed
    } else {
        // No leg reported anything: no bundle verdict and no envelope evidence.
        BundleSimAnswer::Unusable
    }
}

/// Which question one `eth_callMany` attempt answers. The SAME `-32602` means
/// two different things depending on it: while the envelope is being
/// negotiated the params ARE the envelope, so a refusal is shape evidence; on
/// an envelope the endpoint already proved the params are this candidate's, so
/// a refusal settles nothing about the endpoint and must not latch the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptScope {
    /// The attempt exists to settle (or re-settle) the endpoint's envelope.
    Negotiation,
    /// The candidate rides a shape the endpoint already proved.
    Candidate,
}

/// Read a FAILED `eth_callMany` request: an envelope refusal is the only
/// negotiation evidence, an EVM revert is the bundle's verdict (the envelope
/// parsed far enough to execute it), and every other failure is the endpoint
/// failing.
///
/// The method half is NOT a second classifier: it is the rpc seam's typed
/// verdict ([`is_unsupported_method`] over `MethodAbsence`), so this crate
/// cannot drift from the rest of the workspace about what a node means when it
/// says it does not serve a method. The params half stays here because it is the
/// envelope's own question: `-32602` says the params this shape carried were
/// refused, which the typed method classifier deliberately reads as per-request
/// — so it is shape evidence only under [`AttemptScope::Negotiation`].
fn classify_error(error: &ProviderError, scope: AttemptScope) -> BundleSimAnswer {
    match error {
        ProviderError::RpcError { code, .. } if *code == INVALID_PARAMS_CODE => match scope {
            AttemptScope::Negotiation => BundleSimAnswer::ShapeRefused,
            AttemptScope::Candidate => BundleSimAnswer::Unusable,
        },
        _ if is_unsupported_method(error) => BundleSimAnswer::ShapeRefused,
        ProviderError::ExecutionReverted { .. } => BundleSimAnswer::Reverted,
        _ => BundleSimAnswer::Unusable,
    }
}

/// What one endpoint has proven about its `eth_callMany` envelope.
///
/// Refusal is EVIDENCE and it persists: `skip` used to carry it as a transient
/// call parameter, so an endpoint that refused both envelopes was re-probed on
/// every later candidate. `last_attempt` is the furthest refusal in probe
/// order, which is all a probe cursor needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Envelope {
    /// No attempt has settled the endpoint.
    Unnegotiated,
    /// This envelope executed a bundle: the only one this endpoint is asked.
    Proven(BundleSimShape),
    /// Refusal evidence: every envelope up to `last_attempt` was refused.
    Refused { last_attempt: BundleSimShape },
}

impl Envelope {
    /// The envelope to send now, or `None` when the endpoint refused every one.
    fn attempt(self) -> Option<BundleSimShape> {
        match self {
            Self::Unnegotiated => BundleSimShape::PROBE_ORDER.first().copied(),
            Self::Proven(shape) => Some(shape),
            Self::Refused { last_attempt } => last_attempt.successor(),
        }
    }

    /// Fold one attempt's answer into the endpoint's envelope state. ONE door:
    /// a probe and a candidate's own attempt land here alike, so no caller can
    /// invent a state the endpoint never proved.
    fn apply_answer(self, shape: BundleSimShape, answer: BundleSimAnswer) -> Self {
        match answer {
            BundleSimAnswer::Passed | BundleSimAnswer::Reverted => Self::Proven(shape),
            BundleSimAnswer::ShapeRefused => Self::Refused {
                last_attempt: shape,
            },
            // The endpoint failed: no evidence about the envelope, so the state
            // it holds stands (a refused envelope is never laundered into one).
            BundleSimAnswer::Unusable => self,
        }
    }
}

/// One endpoint's envelope negotiation state.
struct EndpointShape {
    envelope: ParkingMutex<Envelope>,
    /// Single-flight: one prober per endpoint. The permit serializes PROBES,
    /// never cache reads — the envelope lock is released before a request is
    /// awaited — so a slow endpoint stalls only the frames already waiting for
    /// its verdict, and concurrent first frames cannot each send a probe pair.
    probe: tokio::sync::Mutex<()>,
}

impl Default for EndpointShape {
    fn default() -> Self {
        Self {
            envelope: ParkingMutex::new(Envelope::Unnegotiated),
            probe: tokio::sync::Mutex::new(()),
        }
    }
}

impl EndpointShape {
    fn envelope(&self) -> Envelope {
        *self.envelope.lock()
    }

    /// Send one attempt in `shape` and fold its answer into the state: the
    /// endpoint's evidence and this attempt's verdict are the same write.
    async fn attempt(
        &self,
        provider: &AlloyProvider,
        shape: BundleSimShape,
        transactions: &[serde_json::Value],
        scope: AttemptScope,
    ) -> BundleSimAnswer {
        let answer = send_bundle_sim(provider, shape, transactions, scope).await;
        *self.envelope.lock() = self.envelope().apply_answer(shape, answer);
        answer
    }
}

/// The process-scoped endpoint-capability memo: which bundle envelope each
/// `eth_callMany` endpoint accepts.
///
/// Scope and identity: the frame path reaches the gate holding only the sim
/// provider (there is no capability handle to thread through the driver), and
/// the boot resolves ONE endpoint string per consumer, so the provider's
/// `rpc_url()` is the identity the memo keys. Two spellings of one node
/// negotiate twice — one duplicated probe, never a wrong verdict. The map is
/// bounded by the process's endpoint set, so it needs no eviction.
#[derive(Default)]
struct BundleSimCaps {
    endpoints: ParkingMutex<HashMap<String, Arc<EndpointShape>>>,
}

impl BundleSimCaps {
    /// The one memo the frame path reaches without threading a handle.
    fn shared() -> &'static Self {
        static SHARED: std::sync::OnceLock<BundleSimCaps> = std::sync::OnceLock::new();
        SHARED.get_or_init(Self::default)
    }

    fn endpoint(&self, endpoint: &str) -> Arc<EndpointShape> {
        let mut endpoints = self.endpoints.lock();
        Arc::clone(
            endpoints
                .entry(endpoint.to_string())
                .or_insert_with(|| Arc::new(EndpointShape::default())),
        )
    }
}

/// The target-then-backrun call objects the sim executes atomically. A head-only
/// sim of the backrun alone asks the wrong question: a legitimate backrun's
/// profit exists ONLY after the target lands.
fn sim_transactions(
    ev: &PendingTx,
    exec: Address,
    owner: Address,
    cd: &Bytes,
    base_fee_next: u128,
) -> Vec<serde_json::Value> {
    let mut target_call = serde_json::json!({
        "from": format!("0x{}", alloy::hex::encode(ev.from)),
        "data": format!("0x{}", alloy::hex::encode(&ev.data)),
        "value": format!("0x{:x}", ev.value),
        "gas": format!("0x{:x}", ev.gas.max(120_000)),
        "gasPrice": format!("0x{:x}", ev.max_fee_per_gas.max(1)),
    });
    // The target leg asks the FRAME's question, so a targetless frame is a
    // contract creation — a call object spells that by omitting `to`.
    // `unwrap_or_default()` sent the zero address instead: a call to an account
    // no frame ever named, which the node answers under a different rule than
    // the creation the frame actually is.
    if let Some(to) = ev.to {
        target_call["to"] = serde_json::json!(format!("0x{}", alloy::hex::encode(to)));
    }
    let backrun_call =
        degenbot_submission::bundle::backrun_sim_call(owner, exec, cd, 900_000, base_fee_next);
    vec![target_call, backrun_call]
}

/// One `eth_callMany` attempt in one envelope.
async fn send_bundle_sim(
    provider: &AlloyProvider,
    shape: BundleSimShape,
    transactions: &[serde_json::Value],
    scope: AttemptScope,
) -> BundleSimAnswer {
    match provider
        .make_request("eth_callMany", shape.params(transactions, "latest"))
        .await
    {
        Ok(result) => classify_result(&result),
        Err(error) => classify_error(&error, scope),
    }
}

/// Probe this endpoint's remaining envelopes until one answers with more than
/// a shape refusal. Refusals settled by a caller ahead of this one are re-read
/// under the permit, so a waiting frame spends at most one request on that
/// verdict; an endpoint that refused every envelope spends none.
async fn negotiate_envelope(
    endpoint: &EndpointShape,
    provider: &AlloyProvider,
    transactions: &[serde_json::Value],
) -> bool {
    let _flight = endpoint.probe.lock().await;
    loop {
        let Some(shape) = endpoint.envelope().attempt() else {
            trace_jsonl(
                "sim_refused",
                serde_json::json!({
                    "endpoint": provider.rpc_url(),
                    "refused": BundleSimShape::PROBE_ORDER
                        .iter()
                        .map(|probe| probe.label())
                        .collect::<Vec<_>>(),
                }),
            );
            return false;
        };
        match endpoint
            .attempt(provider, shape, transactions, AttemptScope::Negotiation)
            .await
        {
            BundleSimAnswer::Passed => return true,
            BundleSimAnswer::Reverted | BundleSimAnswer::Unusable => return false,
            BundleSimAnswer::ShapeRefused => {}
        }
    }
}

/// Does `[target, backrun]` survive as one bundle? (read/sim only.)
///
/// The gate holds one envelope state per endpoint: a proven envelope costs ONE
/// request per candidate, a refused pair costs none, and a shape refusal is the
/// only answer that buys another probe. A bundle revert is the candidate's
/// verdict and an endpoint failure is the endpoint's; neither reads as "the
/// bundle reverted", and neither is re-probed.
///
/// The simulated leg prices at `base_fee_next`, the same proven value the bid's
/// `maxFeePerGas` derives from: the node checks a call object's `gasPrice`
/// against the block's base fee, so a sim priced at a constant drops every
/// candidate on a head the constant does not clear.
pub async fn simulate_candidate(
    sim_provider: &AlloyProvider,
    ev: &PendingTx,
    exec: Address,
    owner: Address,
    cd: &Bytes,
    base_fee_next: u128,
) -> bool {
    let transactions = sim_transactions(ev, exec, owner, cd, base_fee_next);
    let endpoint = BundleSimCaps::shared().endpoint(sim_provider.rpc_url());

    // The proven path: ONE request per candidate, no permit.
    if let Envelope::Proven(shape) = endpoint.envelope() {
        match endpoint
            .attempt(sim_provider, shape, &transactions, AttemptScope::Candidate)
            .await
        {
            BundleSimAnswer::Passed => return true,
            BundleSimAnswer::Reverted | BundleSimAnswer::Unusable => return false,
            // The endpoint refused an envelope it proved before, so the state is
            // now that refusal (an operator repointed the url, the tier
            // changed): the remaining envelope is the only one left to ask.
            BundleSimAnswer::ShapeRefused => {}
        }
    }
    negotiate_envelope(&endpoint, sim_provider, &transactions).await
}

// ─────────────────────────────────────────────────────────────────────────
// The frame's submit ordering (dispatch consumption owned by the frame)
// ─────────────────────────────────────────────────────────────────────────

/// The frame's receipt probe: one receipt read over the provider the driver
/// signs against. The submit ordering's liveness evidence, and the monitor's
/// landed check.
struct FrameProbe {
    provider: Arc<AlloyProvider>,
}

impl ReceiptProbe for FrameProbe {
    fn receipt_found(
        &self,
        tx_hash: B256,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = degenbot_submission::SubmissionResult<bool>>
                + Send
                + '_,
        >,
    > {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let rec = provider
                .get_transaction_receipt(&tx_hash.to_string())
                .await
                .map_err(|e| degenbot_submission::SubmissionError::MonitorProbe(format!("{e}")))?;
            Ok(rec.is_some())
        })
    }
}

/// The submit surfaces one decided frame's dispatch consumes: the node join
/// every probe and relay rides, the typed channel pair, and the signer when
/// bid mode loaded one. Grouped so the frame module owns the whole submit
/// ordering.
pub struct FrameSubmit<'a> {
    /// The node the driver signs against (the probe's provider and the raw
    /// fan-out's public fallback relay).
    pub provider: &'a Arc<AlloyProvider>,
    pub dispatcher: &'a Arc<Mutex<Dispatcher>>,
    pub nonce_lane: &'a Arc<NonceLane<SubmissionLedger>>,
    pub signer: Option<&'a TxSigner>,
}

/// What one frame's submit ordering concluded, as the driver routes on it.
///
/// A bid is terminal only once its bytes reached a channel. A bid the nonce
/// authority blocked never left the process: the candidate is blocked, not
/// dead, so it rides [`Self::SubmitBlocked`] into the frame's park and its next
/// frontier pass re-solves and re-signs against a freshly stamped nonce.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameDispatch {
    /// The pass concluded with this product.
    Decided(FrameProduct),
    /// The lane declined the nonce stamp: the bid waits for the slot.
    SubmitBlocked,
}

/// Whether a submit batch's records hold a bid blocked by nonce CONTENTION.
///
/// Nonce contention is the one class that parks. A batch that stops on a
/// declined stamp records [`SkipReason::NonceContended`] against the candidate
/// in hand AND every candidate behind it, so a blocked bid is visible whether
/// it reached its own stamp stage or sat in the aborted batch's tail. Every
/// other skip is final by its own logic: a broadcast the node refused is the
/// delivery classifier's verdict (a nonce policy, not the bid's life), a claimed
/// pool belongs to another path, and the mode guards are operator choices. A
/// candidate the batch submitted was never blocked.
#[must_use]
pub fn nonce_blocked(outcome: &SubmitOutcome) -> bool {
    outcome.records.iter().any(|record| match record {
        SubmitRecord::Submitted { .. } => false,
        SubmitRecord::Skipped { reason, .. } => match reason {
            SkipReason::NonceContended => true,
            SkipReason::PoolsClaimed
            | SkipReason::DryRun
            | SkipReason::InjectCode
            | SkipReason::BroadcastFailed(_) => false,
        },
    })
}

/// The frame's submit ordering: liveness probe on the target → the
/// mined-target gate → the candidate build → channel dispatch → spent
/// accounting. The bid prices at `priced`, the head-advance gate's proven
/// next base fee: this arm reads no block of its own, so a price the gate
/// refused cannot reappear here. A mined target can never be backrun — observe
/// `already_settled`. A probe failure carries no positive evidence, so it
/// never kills the bid; the `MEVBlocker` bundle's block anchoring is the
/// final backstop. Returns the post-gate verdict the driver routes on: a bid the
/// nonce authority's stamp refused is [`FrameDispatch::SubmitBlocked`], not a
/// decision, because that candidate is blocked rather than dead.
///
/// # Panics
///
/// The candidate's path id takes the first 8 bytes of the frame hash — an
/// infallible split (`expect` pins the invariant).
#[expect(
    clippy::too_many_arguments,
    reason = "the eight inputs are the frame's caller-owned set; a bundle struct would reshape the published seam for a metric"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the submit ordering reads top-to-bottom"
)]
pub async fn dispatch_frame(
    cfg: &BackrunConfig,
    pl: &PipelineConfig,
    ev: &PendingTx,
    head: u64,
    priced: PricedHead,
    artifacts: FrameArtifacts,
    submit: FrameSubmit<'_>,
    spent: &mut U256,
) -> FrameDispatch {
    let provider = submit.provider;
    let target_mined = if matches!(artifacts.product, FrameProduct::Bidding { .. }) {
        FrameProbe {
            provider: Arc::clone(provider),
        }
        .receipt_found(ev.hash)
        .await
        .unwrap_or(false)
    } else {
        false
    };
    if target_mined {
        trace_jsonl(
            "bid_gate",
            serde_json::json!({
                "tx": ev.hash.to_string(),
                "target_mined": true,
                "reason": ObserveReason::AlreadySettled.as_str(),
            }),
        );
    }
    let product = gate_mined_target(artifacts.product, target_mined);
    match product.clone() {
        FrameProduct::Bidding {
            calldata,
            economics,
            requested_bid: _,
            bid_wei,
        } => {
            let Some(s) = submit.signer else {
                tracing::warn!("bid decided without a signer loaded - skipping");
                return FrameDispatch::Decided(product);
            };
            let base_fee_next = priced.base_fee_next;
            let priority_fee: u128 = priority_fee_wei(cfg);
            // Honest economics per `SubmitCandidate`'s own contract: gross
            // is the solved profit, net subtracts the wallet's gas burn,
            // gas_used is the estimate (never a placeholder).
            let gross_profit = U256::from(economics.gross_profit_wei);
            let net_profit = U256::from(
                economics
                    .gross_profit_wei
                    .saturating_sub(economics.wallet_gas_cost_wei),
            );
            let candidate = SubmitCandidate {
                #[expect(
                    clippy::expect_used,
                    reason = "a frame hash is 32 bytes; the first 8 always split into u64"
                )]
                candidate_id: CandidateId::new(
                    u64::from_be_bytes(ev.hash.0[0..8].try_into().expect("8 bytes")),
                    BACKRUN_DEPLOYMENT_ID,
                ),
                gross_profit,
                net_profit,
                gas_used: cfg.bundle_gas_est,
                priority_fee,
                base_fee_next,
                execute_calldata: calldata,
                // A backrun transaction funds nothing: the pending target pays
                // its own gas and the backrun call sends no native value.
                value: U256::ZERO,
                execution_target: pl.execution.executor(),
                access_list: None,
                path_pools: HashSet::new(),
            };
            // The submission slot decides both the target and the raw
            // fan-out: the MEVBlocker arm anchors a bundle and leads the
            // fan-out with its private endpoint, the builder-relay arm
            // bundles the target's verbatim signed bytes, and the legacy
            // public arm fans the signed bytes out. The reaction machinery
            // above is identical for every arm.
            let broadcast_relays = match build_broadcast_relays(cfg, provider).await {
                Ok(relays) => relays,
                Err(refusal) => {
                    tracing::warn!(
                        tx = %ev.hash,
                        %refusal,
                        "raw broadcast relay unavailable - refusing the bid"
                    );
                    return FrameDispatch::Decided(product);
                }
            };
            let Some(target) =
                bid_submission_target(cfg, ev.hash, head + 1, ev.raw_signed_tx.as_ref())
            else {
                tracing::warn!(
                    tx = %ev.hash,
                    "builder-relay slot without the target raw signed bytes - refusing"
                );
                return FrameDispatch::Decided(product);
            };
            match dispatch_and_submit(
                vec![candidate],
                submit.dispatcher,
                provider,
                s,
                Arc::new(FrameProbe {
                    provider: Arc::clone(provider),
                }),
                submit.nonce_lane,
                head,
                cfg.dry_run,
                false,
                &broadcast_relays,
                target,
            )
            .await
            {
                Ok(outcome) => {
                    if outcome.submitted_count() > 0 {
                        // The wallet's true outflow per dispatched bid is
                        // the GAS (the bribe comes from flash proceeds); the
                        // budget tracks what the bank can actually lose.
                        *spent += U256::from(economics.wallet_gas_cost_wei);
                    }
                    if nonce_blocked(&outcome) {
                        // The candidate never reached a channel: the lane
                        // declined its nonce stamp. Nothing was signed, and the
                        // bytes a retry would carry embed the contended nonce,
                        // so the frame parks for a fresh solve and a fresh
                        // signature instead of holding stale bytes.
                        trace_jsonl(
                            "submit_blocked",
                            serde_json::json!({
                                "tx": ev.hash.to_string(),
                                "bid_wei": bid_wei.to_string(),
                                "reason": "nonce_contended",
                            }),
                        );
                        tracing::info!(
                            tx = %ev.hash,
                            bid_wei = %bid_wei,
                            "bid blocked on nonce contention - frame parks for the next frontier pass"
                        );
                        return FrameDispatch::SubmitBlocked;
                    }
                    tracing::info!(
                        tx = %ev.hash,
                        target = %ev.hash,
                        bid_wei = %bid_wei,
                        submitted = outcome.submitted_count(),
                        skipped = outcome.skipped_count(),
                        "bid dispatched"
                    );
                }
                Err(e) => tracing::warn!(tx = %ev.hash, error = %e, "bid dispatch failed"),
            }
            FrameDispatch::Decided(product)
        }
        other @ FrameProduct::Observed { reason } => {
            tracing::info!(tx = %ev.hash, reason = reason.as_str(), "observe");
            FrameDispatch::Decided(other)
        }
        other @ FrameProduct::Parked { reason, .. } => {
            tracing::info!(tx = %ev.hash, reason = reason.as_str(), "parked");
            FrameDispatch::Decided(other)
        }
        other @ FrameProduct::Dropped { reason } => {
            tracing::debug!(tx = %ev.hash, reason = reason.as_str(), "drop");
            FrameDispatch::Decided(other)
        }
    }
}

/// The operator's priority fee converted from the facet's gwei to wei.
#[must_use]
pub fn priority_fee_wei(cfg: &BackrunConfig) -> u128 {
    u128::from(cfg.priority_fee_gwei).saturating_mul(1_000_000_000u128)
}

/// The raw-broadcast relay list for the private-broadcast arm, private-first.
///
/// Empty when the `MEVBlocker` slot's private endpoint is unset: the submit leaf then
/// broadcasts to the read provider alone. When set, the configured private
/// endpoint leads and the read provider follows, so the private path is tried
/// first and the public provider is the fallback relay.
///
/// # Errors
///
/// A configured endpoint that cannot be built refuses the list. Dropping that
/// endpoint would leave the read provider as the sole relay, so a
/// private-broadcast facet would publish its bid to the public mempool while the
/// frame kept bidding.
pub async fn build_broadcast_relays(
    cfg: &BackrunConfig,
    provider: &Arc<AlloyProvider>,
) -> Result<Vec<Arc<AlloyProvider>>, String> {
    let urls = cfg.submission.raw_relay_urls();
    if urls.is_empty() {
        return Ok(Vec::new());
    }
    let mut relays = Vec::new();
    for url in &urls {
        match AlloyProvider::new(url, DEFAULT_MAX_RETRIES).await {
            Ok(relay) => relays.push(Arc::new(relay)),
            Err(error) => {
                tracing::error!(%error, url, "raw broadcast relay build failed - fan-out refused");
                return Err(format!(
                    "the raw broadcast relay {url} cannot be built: {error}"
                ));
            }
        }
    }
    // The read provider is the public fallback relay on every raw fan-out.
    relays.push(Arc::clone(provider));
    Ok(relays)
}

/// The bid's submission target, bound by the composition's slot: the
/// `MEVBlocker` arm anchors a bundle on its searcher WebSocket, the
/// builder-relay arm bundles the target's verbatim signed bytes with the
/// signed backrun, and the legacy public arm fans the signed bytes out.
///
/// `Some(None)` semantics are folded into the `Option` return: a
/// builder-relay slot whose frame lacks the target's raw signed bytes has no
/// bundle to send (the caller logs a quiet skip — it is never broadcast raw,
/// which would leak the backrun without its target).
#[must_use]
pub fn bid_submission_target(
    cfg: &BackrunConfig,
    target_tx_hash: B256,
    block_number: u64,
    target_raw: Option<&alloy::primitives::Bytes>,
) -> Option<SubmissionTarget> {
    match &cfg.submission {
        crate::backrun::SubmissionSlot::Mevblocker { bundle_url, .. } => {
            Some(SubmissionTarget::Bundle(BundleTarget {
                stream_url: bundle_url.clone(),
                target_tx_hash,
                block_number,
            }))
        }
        crate::backrun::SubmissionSlot::BuilderRelay { relays } => {
            Some(SubmissionTarget::BuilderRelay {
                relays: relays.clone(),
                target_raw: target_raw?.clone(),
                block_number,
            })
        }
        crate::backrun::SubmissionSlot::PublicFanOut { .. } => Some(SubmissionTarget::Public),
    }
}

// ─────────────────────────────────────────────────────────────────────────
// The frame pipeline (one feed frame, end to end)
// ─────────────────────────────────────────────────────────────────────────

/// Map a typed replay failure to the truthful observe reason + the JSONL
/// evidence the trace carries. Single source for the histogram split.
#[must_use]
pub fn replay_observe_reason(e: &ReplayFrameError) -> (ObserveReason, serde_json::Value) {
    match e {
        ReplayFrameError::GapPending { claimed, expected } => (
            ObserveReason::GapPending,
            serde_json::json!({"claimed_nonce": claimed, "expected_nonce": expected}),
        ),
        ReplayFrameError::AlreadySettled { frame, parent } => (
            ObserveReason::AlreadySettled,
            serde_json::json!({"frame_nonce": frame, "parent_nonce": parent}),
        ),
        ReplayFrameError::MalformedTransaction { raw } => (
            ObserveReason::MalformedTransaction,
            serde_json::json!({"detail": raw}),
        ),
        ReplayFrameError::Mispriced { raw } => (
            ObserveReason::MispricedTransaction,
            serde_json::json!({"detail": raw}),
        ),
        ReplayFrameError::Other { .. } => (ObserveReason::ReplayFailed, serde_json::json!({})),
    }
}

/// Map a predecessor-sourced sequence failure to the rescue router's observe
/// reason. A structurally unrunnable predecessor (`MalformedTransaction` as
/// fetched at this shape) goes to the structural pool-pred lane; every
/// retryable class — RPC/validation (`Other`), mispricing, gap, stale nonce —
/// is transient (retried next head, never a permanent guard).
#[must_use]
pub fn predecessor_observe_reason(e: &ReplayFrameError) -> ObserveReason {
    match e {
        ReplayFrameError::MalformedTransaction { .. } => ObserveReason::PredecessorMalformed,
        ReplayFrameError::GapPending { .. }
        | ReplayFrameError::AlreadySettled { .. }
        | ReplayFrameError::Mispriced { .. }
        | ReplayFrameError::Other { .. } => ObserveReason::PredecessorReplayFailed,
    }
}

/// Process ONE feed frame: replay → extract → admit → discover → evaluate →
/// compose → sim gate → decision. The bin drives this per drained event and
/// owns dispatch/submit; the returned [`FrameArtifacts::product`] carries the
/// truthful observe reason when nothing composed and the park's own payload
/// when the frame died on a nonce gap.
///
/// The feed path replays against the head state with an empty predecessor
/// prefix — [`process_frame_with_prefix`] is the rescue path that executes a
/// hydrated unmined queue first.
///
/// `handle` may be `None` when the per-block replay stack failed to build
/// (no ambient multi-threaded runtime, RPC outage) — the frame observes
/// `replay_unavailable` rather than being classified or silently dropped.
#[expect(
    clippy::too_many_arguments,
    reason = "the frame takes the runtime surfaces it needs"
)]
pub async fn process_frame<S: PendingTxReaction>(
    strategy: &mut S,
    ctx: &mut MarketContext,
    provider: &AlloyProvider,
    sim_provider: &AlloyProvider,
    knobs: &BackrunConfig,
    pl: &PipelineConfig,
    handle: &mut Option<Evm2BlockSimHandle<'_>>,
    ev: &PendingTx,
    head: u64,
    priced: PricedHead,
    spent: U256,
) -> FrameArtifacts {
    process_frame_with_prefix(
        strategy,
        ctx,
        provider,
        sim_provider,
        knobs,
        pl,
        handle,
        ev,
        &[],
        head,
        priced,
        spent,
        None,
    )
    .await
}

/// As [`process_frame`], with a hydrated unmined predecessor prefix. A
/// non-empty prefix runs each predecessor through the frame-replay pipeline
/// first (committing its settled state into a local overlay), so the frame
/// replays over the end state of its fake-mined ancestors; an empty prefix is
/// exactly [`process_frame`]'s feed path.
#[expect(clippy::too_many_lines, reason = "one frame reads top-to-bottom")]
#[expect(
    clippy::too_many_arguments,
    reason = "the frame takes the runtime surfaces it needs"
)]
pub async fn process_frame_with_prefix<S: PendingTxReaction>(
    strategy: &mut S,
    ctx: &mut MarketContext,
    provider: &AlloyProvider,
    sim_provider: &AlloyProvider,
    knobs: &BackrunConfig,
    pl: &PipelineConfig,
    handle: &mut Option<Evm2BlockSimHandle<'_>>,
    ev: &PendingTx,
    prefix: &[ReplayableTx],
    head: u64,
    priced: PricedHead,
    spent: U256,
    aave_state: Option<&crate::aave_state::PinnedAaveState>,
) -> FrameArtifacts {
    let tx_hex = format!("0x{}", alloy::hex::encode(ev.hash));
    let mut stages = StageTimings::default();

    // ── stage: replay (the classifier never participates) ────────────────
    let Some(handle_ref) = handle.as_mut() else {
        return FrameArtifacts::observed(ObserveReason::ReplayUnavailable, stages);
    };
    let Some(scratch) = handle_ref.scratch_evm() else {
        return FrameArtifacts::observed(ObserveReason::ReplayUnavailable, stages);
    };
    let t = Instant::now();
    let replayable = ReplayableTx {
        from: ev.from,
        to: ev.to,
        value: ev.value,
        data: ev.data.clone(),
        gas_limit: ev.gas,
        max_fee_per_gas: ev.max_fee_per_gas,
        max_priority_fee_per_gas: ev.max_priority_fee_per_gas,
        nonce: ev.nonce,
    };
    let replayed = if prefix.is_empty() {
        scratch
            .replay(&replayable)
            .map(|outcome| (outcome, Vec::new()))
            .map_err(SequenceReplayError::Frame)
    } else {
        scratch
            .replay_sequence(prefix, &replayable)
            .map(|sequence| (sequence.frame, sequence.predecessors))
    };
    let (outcome, predecessor_statuses) = match replayed {
        Ok(replayed) => replayed,
        Err(e) => {
            stages.replay_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
            // A predecessor's failure is never the frame's: the frame never
            // ran, so its quarantine life cannot be resolved on this evidence
            // (no parked product, hence no inline park). The observe
            // reason carries the class the rescue router owns.
            let (reason, mut evidence, frame_error) = match &e {
                SequenceReplayError::Frame(frame_error) => {
                    let (reason, extra) = replay_observe_reason(frame_error);
                    (reason, extra, Some(frame_error.clone()))
                }
                SequenceReplayError::Predecessor { nonce, source } => (
                    predecessor_observe_reason(source),
                    serde_json::json!({
                        "predecessor_nonce": nonce,
                        "detail": source.to_string(),
                    }),
                    None,
                ),
            };
            evidence["error"] = serde_json::Value::String(e.to_string());
            let mut payload = serde_json::json!({"tx": tx_hex, "prefix_len": prefix.len()});
            if let (Some(dst), Some(src)) = (payload.as_object_mut(), evidence.as_object_mut()) {
                dst.append(src);
            }
            payload["observe_reason"] = serde_json::Value::String(reason.as_str().to_string());
            trace_jsonl("replay", payload);
            return FrameArtifacts::from_replay_failure(reason, stages, frame_error.as_ref());
        }
    };
    stages.replay_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    trace_jsonl(
        "replay",
        serde_json::json!({
            "tx": tx_hex,
            "wall_us": u64::try_from(outcome.wall.as_micros()).unwrap_or(u64::MAX),
            "rpc_reads": outcome.rpc_reads,
            "touched": outcome.touched.len(),
            "prefix_len": prefix.len(),
            "predecessor_statuses": predecessor_statuses
                .iter()
                .map(|status| status.label())
                .collect::<Vec<_>>(),
            "base_fee": match outcome.base_fee_source {
                degenbot_simulation::sim::frame_replay::BaseFeeSource::Projected => "projected",
                degenbot_simulation::sim::frame_replay::BaseFeeSource::DisabledFallback => "disabled_fallback",
            },
            "status": match outcome.status {
                RunVerdict::Success => "success",
                RunVerdict::Reverted => "reverted",
                RunVerdict::Halted => "halted",
            },
        }),
    );
    if !matches!(outcome.status, RunVerdict::Success) {
        return FrameArtifacts::observed(ObserveReason::Reverted, stages);
    }

    // ── stage: extract (journal post-states; descriptors from the index) ──
    let t = Instant::now();
    let descriptors = build_descriptors(ctx.index(), &outcome.touched, &pl.execution);
    if !descriptors.unsupported.is_empty() {
        // Loud, and legible alongside the closed `family-unsupported` reason:
        // the kind string never becomes a metric label, so it is named here
        // and in the extract JSONL detail.
        tracing::info!(
            tx = %tx_hex,
            kinds = ?descriptors
                .unsupported
                .iter()
                .map(|(_, kind)| kind.as_str())
                .collect::<Vec<_>>(),
            "frame touched an unsupported pool family"
        );
    }
    let extracted = extract_pool_post_states(&outcome, &descriptors.by_address);
    stages.extract_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    let all_unsupported = !extracted.is_empty()
        && extracted
            .iter()
            .all(|s| matches!(s.kind, PoolPostKind::Unsupported));
    // A mixed frame carries typed state AND an unadmitted V4 half: count it in
    // the frame evidence so the drop is legible alongside the per-state
    // `extract_skip` witness `admit_extracted` emits.
    let v4_half_unobserved = if all_unsupported {
        0
    } else {
        extracted
            .iter()
            .filter(|s| matches!(s.kind, PoolPostKind::Unsupported))
            .count()
    };
    trace_jsonl(
        "extract",
        serde_json::json!({
            "tx": tx_hex,
            "families": extracted
                .iter()
                .map(|s| family_label(&s.family))
                .collect::<Vec<_>>(),
            "digests": extracted.iter().map(state_digest).collect::<Vec<_>>(),
            "v4_half_unobserved": v4_half_unobserved,
            // The kind string rides the JSONL detail: the Prometheus reason
            // label is the closed `family-unsupported` bucket.
            "unsupported_families": descriptors
                .unsupported
                .iter()
                .map(|(addr, kind)| serde_json::json!({
                    "address": format!("0x{}", alloy::hex::encode(addr)),
                    "kind": kind,
                }))
                .collect::<Vec<_>>(),
        }),
    );
    if all_unsupported || extracted.is_empty() {
        return FrameArtifacts::observed(empty_frame_observe_reason(&descriptors), stages);
    }

    // The frame's stage context: the per-driver config and per-frame identity
    // every stage reads, plus the evidence buffer the stages append to and
    // this module renders after each stage — no strategy code touches the
    // offline-review capture.
    let mut stage_trace = StageTrace::default();
    let mut cx = FrameContext {
        pl,
        knobs,
        head,
        aave_state,
        trace_tx: &tx_hex,
        trace: &mut stage_trace,
    };

    // ── stage: admission (fresh scope; replayed state verbatim) ──────────
    let t = Instant::now();
    let mut solver = BackrunSolver::new();
    let affected = strategy
        .admit(&mut cx, &*ctx, &mut solver, &extracted)
        .await;
    stages.admit_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    cx.trace.render(&tx_hex);
    if S::affected_is_empty(&affected) {
        return FrameArtifacts::observed(ObserveReason::NoCandidate, stages);
    }

    // ── stage: discovery (per-frame; strategy-owned) ─────────────────────
    let t = Instant::now();
    let intents = strategy
        .discover(&mut cx, &*ctx, &mut solver, scratch, provider, &affected)
        .await;
    stages.discover_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    cx.trace.render(&tx_hex);

    // ── stage: evaluate (envelope-gated; strategy-owned) ─────────────────
    let t = Instant::now();
    let evaluated = strategy.evaluate(&mut cx, &mut solver, intents);
    stages.solve_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    cx.trace.render(&tx_hex);

    // ── stage: compose (strategy-owned; the driver sims the result) ──────
    let t = Instant::now();
    let composed = strategy.compose(&mut cx, &evaluated);
    stages.compose_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    cx.trace.render(&tx_hex);

    // ── stage: the driver-owned bundle sim gate ──────────────────────────
    let mut sim_ok = false;
    if let Some(c) = composed.as_ref() {
        if pl.fixture_mode {
            stages.sim_us = 0;
            trace_jsonl(
                "sim",
                serde_json::json!({
                    "tx": tx_hex,
                    "status": "skipped",
                    "reason": ObserveReason::SimSkippedFixtureMode.as_str(),
                }),
            );
        } else {
            let t = Instant::now();
            sim_ok = simulate_candidate(
                sim_provider,
                ev,
                pl.execution.executor(),
                pl.owner,
                &c.sim_calldata,
                priced.base_fee_next,
            )
            .await;
            stages.sim_us = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
            trace_jsonl(
                "composed",
                serde_json::json!({
                    "tx": tx_hex,
                    // u128 wei values exceed serde_json's numeric range -
                    // string them (same as the solve event's profit field).
                    "profit": c.profit_wei.to_string(),
                    "input": c.optimal_input_wei.to_string(),
                    "calldata": format!("0x{}", alloy::hex::encode(&c.sim_calldata)),
                    "sim": if sim_ok { "passed" } else { "failed" },
                }),
            );
        }
    }

    // ── stage: decide (strategy-owned; carries the truthful observe) ─────
    let gate = GateInput {
        evaluated: &evaluated,
        composed: composed.as_ref(),
        sim_ok,
        spent,
    };
    let decided = strategy.decide(&mut cx, &gate);
    cx.trace.render(&tx_hex);
    FrameArtifacts {
        product: decided,
        stages,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        frame_trace_payload, parse_frame_line, FrameArtifacts, FrameProduct, StageTimings,
    };
    use crate::backrun::ObserveReason;
    use crate::backrun_strategy::net_bid;
    use degenbot_simulation::sim::frame_replay::ReplayFrameError;

    /// The digit-free family at the capture quantity door: the empty check above
    /// the parse catches `""` and `"0x"`, but ruint also SKIPS `_` separators and
    /// answers its initial zero — so a capture spelling `"_"` or `"0x_"` must
    /// refuse instead of replaying a gas price, value or nonce of zero.
    #[test]
    fn the_capture_quantity_door_refuses_digit_free_bodies_in_every_spelling() {
        for text in ["", "0x", "0X", "_", "__", "0x_", "0x__"] {
            assert!(
                super::quantity(&serde_json::Value::String(text.to_string())).is_none(),
                "capture quantity {text:?} must refuse a digit-free body"
            );
        }
        // The pinned readable cases: both radix spellings the door accepts.
        assert_eq!(
            super::quantity(&serde_json::Value::String("0x10".to_string())),
            Some(U256::from(16u8))
        );
        assert_eq!(
            super::quantity(&serde_json::Value::String("10".to_string())),
            Some(U256::from(10u8))
        );
        assert_eq!(
            super::quantity(&serde_json::Value::String("0x0".to_string())),
            Some(U256::ZERO)
        );
    }

    /// An observed frame carries the reason and nothing else: the arm has no bid
    /// payload to leave half-filled, so an observer can never be mistaken for a
    /// bid.
    #[test]
    fn an_observed_frame_carries_no_bid_payload() {
        let artifacts =
            FrameArtifacts::observed(ObserveReason::NoCandidate, StageTimings::default());
        assert_eq!(
            artifacts.product,
            FrameProduct::Observed {
                reason: ObserveReason::NoCandidate
            }
        );
    }

    /// The park owns its claim and expected nonce, minted once at the replay
    /// seam: the park decision and the gap probe read that one fact.
    #[test]
    fn a_parked_frame_carries_its_claim_and_expected() {
        let error = ReplayFrameError::GapPending {
            claimed: 12,
            expected: 10,
        };
        let artifacts = FrameArtifacts::from_replay_failure(
            ObserveReason::GapPending,
            StageTimings::default(),
            Some(&error),
        );
        assert_eq!(
            artifacts.product,
            FrameProduct::Parked {
                reason: ObserveReason::GapPending,
                claim: 12,
                expected: 10,
            }
        );
    }

    /// One capture line in the committed corpus's shape: a frame event with its
    /// identity (`hash`), sender, target, gas and nonce. Fields the test omits
    /// stay absent, exactly as a real capture line can.
    fn capture_line(hash: &str, data: Option<&str>) -> String {
        let mut obj = serde_json::json!({
            "chain_id": 1,
            "from": "0x5c603b8a137a40426e0ddfa981ec10c245af080e",
            "to": "0x30b28ed8aa581fbc0191c3b532b0697773070e97",
            "gas": 120_000,
            "nonce": 3,
            "hash": hash,
        });
        if let Some(data) = data {
            obj["data"] = serde_json::json!(data);
        }
        obj.to_string()
    }

    const CLEAN_HASH: &str = "0x9e66dcbc05cf6731b6b43394f2e53769e3481e0b0d67d984b0cd969c181c155a";

    /// The dry-run loader is a PRODUCTION door: it reads an operator's captured
    /// JSONL and replays it as frames. A `hash` that carries a second prefix is
    /// not that hash, so the line is malformed — dropped by the loader's
    /// documented contract, never replayed under an identity no node returns.
    #[test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    fn a_second_prefix_on_the_capture_hash_loads_no_frame() {
        for spelling in ["0x0x", "0x0X", "0X0x", "0X0X"] {
            let hash = format!("{spelling}{}", &CLEAN_HASH[2..]);
            assert!(
                parse_frame_line(&capture_line(&hash, Some("0xdead")), 0).is_none(),
                "{hash} is not a frame identity and must not load"
            );
        }
        let clean = parse_frame_line(&capture_line(CLEAN_HASH, Some("0xdead")), 0)
            .expect("the canonical spelling loads");
        assert_eq!(format!("{:?}", clean.hash), CLEAN_HASH);
    }

    /// The capture's calldata is the frame's whole meaning: a doubled prefix
    /// once decoded to NOTHING (the `.ok()` swallowed the error and defaulted
    /// the field), so a mangled line replayed as a call with empty calldata —
    /// a different transaction wearing the captured identity.
    #[test]
    #[expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test fixtures fail loudly"
    )]
    fn a_malformed_capture_data_field_loads_no_frame() {
        assert!(
            parse_frame_line(&capture_line(CLEAN_HASH, Some("0x0xc04b8d59")), 0).is_none(),
            "a doubled prefix is not calldata"
        );
        assert!(
            parse_frame_line(&capture_line(CLEAN_HASH, Some("0xzz")), 0).is_none(),
            "non-hex is not calldata"
        );
        assert!(
            parse_frame_line(&capture_line(CLEAN_HASH, Some("0xc04b8")), 0).is_none(),
            "an odd digit count is not calldata"
        );
        let clean = parse_frame_line(&capture_line(CLEAN_HASH, Some("0xc04b8d59")), 0)
            .expect("the canonical calldata loads");
        assert_eq!(clean.data.as_ref(), [0xc0, 0x4b, 0x8d, 0x59].as_slice());

        // A PRESENT `data` of any other JSON type is present-but-unreadable, not
        // an absence: `string_field` answered `None` for a number, bool, array
        // or object, and the loader's absence arm turned that into empty
        // calldata — a plain transfer wearing the captured identity.
        let with_data = |value: serde_json::Value| {
            let mut line: serde_json::Value =
                serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xc04b8d59"))).unwrap();
            line["data"] = value;
            line.to_string()
        };
        for value in [
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!([0xc0, 0x4b, 0x8d, 0x59]),
            serde_json::json!({"0x": "c04b8d59"}),
        ] {
            assert!(
                parse_frame_line(&with_data(value.clone()), 0).is_none(),
                "data {value} is not calldata; the line is skipped, never replayed as a transfer"
            );
        }

        // An ABSENT or null `data`, and the empty-string spelling, are a plain
        // transfer: empty calldata is a fact about the capture line.
        for absent in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!("")),
        ] {
            let line = match absent.clone() {
                None => capture_line(CLEAN_HASH, None),
                Some(value) => with_data(value),
            };
            let transfer = parse_frame_line(&line, 0)
                .expect("a data-less line is a plain transfer, not malformed");
            assert!(transfer.data.is_empty(), "no calldata: {absent:?}");
        }
    }

    /// The `to` field has three states and each one replays as a DIFFERENT
    /// transaction: an ABSENT target (no key, or JSON null) is the capture's
    /// contract creation (a documented fact about the line), a readable one is
    /// the call target, and a PRESENT-but-unreadable one is a malformed line.
    /// The EMPTY STRING is that last kind: it is a present spelling that names
    /// no account, so the line drops rather than replaying as a creation no
    /// capture ever stated. `address_field`'s `and_then(|s| s.parse().ok())`
    /// collapsed unreadable spellings into the creation arm, so a `0x0x…`- or
    /// garbage-spelled target replayed as a CREATION under the captured
    /// identity — and simulated as a call to the zero address.
    #[test]
    #[expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test fixtures fail loudly"
    )]
    fn a_present_but_unreadable_to_field_drops_the_line() {
        let target = "0x30b28ed8aa581fbc0191c3b532b0697773070e97";
        let with_to = |value: serde_json::Value| {
            let mut line: serde_json::Value =
                serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xdead"))).unwrap();
            line["to"] = value;
            line.to_string()
        };
        for spelling in [
            format!("0x{target}"),
            format!("0x0X{}", &target[2..]),
            String::from("0xzz"),
            String::from("0x30b2"),
            target[..target.len() - 1].to_string(),
            // The empty string is a PRESENT spelling of no address, not the
            // absence of a target: a creation is spelled by dropping the key.
            String::new(),
        ] {
            assert!(
                parse_frame_line(&with_to(serde_json::json!(spelling)), 0).is_none(),
                "to {spelling:?} is not an address; the line is skipped, never replayed as a creation"
            );
        }
        assert!(
            parse_frame_line(&with_to(serde_json::json!(1234)), 0).is_none(),
            "a numeric `to` is present-but-unreadable, not a creation"
        );

        // An ABSENT target — no key at all, or an explicit JSON null — is a
        // contract creation: the documented fact, never a default.
        for absent in [None, Some(serde_json::Value::Null)] {
            let line = match absent.clone() {
                None => {
                    let mut line: serde_json::Value =
                        serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xdead"))).unwrap();
                    line.as_object_mut().unwrap().remove("to");
                    line.to_string()
                }
                Some(value) => with_to(value),
            };
            let frame = parse_frame_line(&line, 0).expect("an absent target is a creation");
            assert_eq!(frame.to, None, "no target: {absent:?}");
            assert_eq!(
                frame.from,
                "0x5c603b8a137a40426e0ddfa981ec10c245af080e"
                    .parse::<Address>()
                    .unwrap(),
                "the sender is untouched by the target's absence"
            );
        }

        // The canonical spelling lands the target verbatim.
        let frame = parse_frame_line(&with_to(serde_json::json!(target)), 0)
            .expect("the canonical `to` loads");
        assert_eq!(frame.to, Some(target.parse().unwrap()));
    }

    /// A capture's `access_list` and `raw_signed_tx` are FACTS the line carries,
    /// and the frame vocabulary declares them (`PendingTx`): the loader answered
    /// `Value::Null` / `None` for every line, so a capture that carried either
    /// replayed as a frame with no access list and no wire bytes — and the
    /// builder-relay arm then asked for a target's verbatim bytes the loader had
    /// already discarded. The split is the loader's one absent/present rule:
    /// ABSENT (or JSON null) keeps the documented omission, a READABLE value is
    /// preserved verbatim, and any other present spelling — the empty string
    /// included — drops the line rather than replaying an omission it never had.
    #[test]
    #[expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test fixtures fail loudly"
    )]
    fn a_present_access_list_and_raw_signed_tx_survive_the_loader() {
        let with_field = |key: &str, value: serde_json::Value| {
            let mut line: serde_json::Value =
                serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xdead"))).unwrap();
            line[key] = value;
            line.to_string()
        };
        let without_field = |key: &str| {
            let mut line: serde_json::Value =
                serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xdead"))).unwrap();
            line.as_object_mut().unwrap().remove(key);
            line.to_string()
        };

        // ABSENT and an explicit null are the capture's documented omission: the
        // wire feed itself defaults `accessList` to null and the MEVBlocker
        // stream reveals no signed bytes.
        for line in [
            without_field("access_list"),
            with_field("access_list", serde_json::Value::Null),
        ] {
            let frame = parse_frame_line(&line, 0).expect("an absent list is the omission");
            assert_eq!(frame.access_list, serde_json::Value::Null);
        }
        for line in [
            without_field("raw_signed_tx"),
            with_field("raw_signed_tx", serde_json::Value::Null),
        ] {
            let frame = parse_frame_line(&line, 0).expect("absent wire bytes are the omission");
            assert_eq!(frame.raw_signed_tx, None);
        }

        // A PRESENT list is preserved as delivered — the empty list included,
        // because "the frame carried no entries" is a fact, not an absence.
        for list in [
            serde_json::json!([]),
            serde_json::json!([{
                "address": "0x30b28ed8aa581fbc0191c3b532b0697773070e97",
                "storageKeys": ["0x00"],
            }]),
        ] {
            let frame = parse_frame_line(&with_field("access_list", list.clone()), 0)
                .expect("a present list reads");
            assert_eq!(frame.access_list, list, "the list lands verbatim");
        }

        // A PRESENT wire encoding is the target's bytes, under the loader's one
        // prefix rule.
        let frame = parse_frame_line(
            &with_field("raw_signed_tx", serde_json::json!("0x02f872")),
            0,
        )
        .expect("present wire bytes read");
        assert_eq!(
            frame.raw_signed_tx,
            Some(Bytes::from(vec![0x02, 0xf8, 0x72]))
        );

        // Everything else present is a malformed line: an access list is a JSON
        // array (the shape the frame vocabulary's own consumer decodes) and wire
        // bytes are even-length hex, so no other spelling may load.
        for (key, spelling) in [
            ("access_list", serde_json::json!("")),
            ("access_list", serde_json::json!("0xdead")),
            ("access_list", serde_json::json!(1234)),
            ("access_list", serde_json::json!({})),
            ("access_list", serde_json::json!(true)),
            ("raw_signed_tx", serde_json::json!("")),
            ("raw_signed_tx", serde_json::json!("0x")),
            ("raw_signed_tx", serde_json::json!("0x0x02f872")),
            ("raw_signed_tx", serde_json::json!("0x02f87")),
            ("raw_signed_tx", serde_json::json!(1234)),
            ("raw_signed_tx", serde_json::json!({})),
        ] {
            assert!(
                parse_frame_line(&with_field(key, spelling.clone()), 0).is_none(),
                "{key} {spelling} is present-but-unreadable; the line is skipped"
            );
        }
    }

    /// Both fee fields are `u128` in the frame vocabulary, and a node can
    /// deliver a price above `u64::MAX` (the txpool feed reads the caps straight
    /// off the wire, unchecked). Written as a JSON number a price that large
    /// reaches `serde_json`'s `u128` serializer, which has no numeric
    /// representation for it: the capture PANICS inside `run_frame`, on a live
    /// frame, contradicting the capture's best-effort contract. Both fields are
    /// therefore spelled as `0x` hex strings (like `value`), and the loader
    /// reads them into the full `u128` domain instead of through the `u64` door
    /// that would refuse the same price.
    #[test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    fn a_fee_above_u64_max_round_trips_without_a_panic() {
        for (max_fee, max_priority) in [
            (u128::from(u64::MAX) + 1, u128::from(u64::MAX)),
            (u128::MAX, u128::MAX - 1),
        ] {
            let driven = PendingTx {
                max_fee_per_gas: max_fee,
                max_priority_fee_per_gas: max_priority,
                ..sim_frame()
            };
            let line = frame_trace_payload(&driven).to_string();
            let reloaded =
                parse_frame_line(&line, 0).expect("a fee the frame can hold must reload");
            assert_eq!(
                reloaded.max_fee_per_gas, max_fee,
                "the max fee lands verbatim"
            );
            assert_eq!(
                reloaded.max_priority_fee_per_gas, max_priority,
                "the priority fee lands verbatim"
            );
        }

        // The spelling is a `0x` hex string, not a JSON number: the number is
        // exactly what cannot carry the price.
        let payload = frame_trace_payload(&sim_frame());
        for key in ["max_fee_per_gas", "max_priority_fee_per_gas"] {
            assert!(
                payload[key].as_str().is_some_and(|s| s.starts_with("0x")),
                "{key} is spelled as a 0x hex string: {}",
                payload[key]
            );
        }
    }

    /// A frame whose every field differs from the loader's documented default,
    /// so the round-trip below can see a key the writer dropped.
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn non_default_frame() -> PendingTx {
        PendingTx {
            chain_id: 5,
            from: "0x5c603b8a137a40426e0ddfa981ec10c245af080e"
                .parse::<Address>()
                .expect("a sender"),
            to: Some(
                "0x30b28ed8aa581fbc0191c3b532b0697773070e97"
                    .parse::<Address>()
                    .expect("a target"),
            ),
            value: U256::from(5_u64),
            data: Bytes::from(vec![0xde, 0xad, 0xbe, 0xef]),
            gas: 210_000,
            max_fee_per_gas: 1_000_000_007,
            max_priority_fee_per_gas: 250_000_003,
            nonce: 7,
            hash: CLEAN_HASH.parse::<B256>().expect("a frame identity"),
            access_list: serde_json::json!([{
                "address": "0x30b28ed8aa581fbc0191c3b532b0697773070e97",
                "storageKeys": ["0x00"],
            }]),
            tx_type: 3,
            received_unix_ms: 12_345,
            raw_signed_tx: Some(Bytes::from(vec![0x02, 0xf8, 0x72])),
        }
    }

    /// The capture pair is symmetric across EVERY field the frame vocabulary
    /// carries — all fourteen, not just the two the loader once hardcoded. The
    /// driven frame's values differ from every loader default, so a key the
    /// writer drops (or the loader ignores) changes the reloaded frame: the
    /// earlier test drove values that coincided with those defaults, which is
    /// why dropping any of the other twelve keys left the suite green.
    #[test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    fn the_capture_pair_round_trips_every_field_at_non_default_values() {
        /// The loader's stamp for an absent `received_unix_ms`, deliberately not
        /// the driven value so dropping the key is observable.
        const LOADER_STAMP: u64 = 999_999;

        let driven = non_default_frame();

        // Exhaustive destructuring: a new `PendingTx` field breaks this test
        // instead of being silently absent from both halves of the capture.
        let PendingTx {
            chain_id,
            from,
            to,
            value,
            data,
            gas,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            nonce,
            hash,
            access_list,
            tx_type,
            received_unix_ms,
            raw_signed_tx,
        } = driven.clone();

        // Every driven value differs from the loader's documented default, so
        // the equality below is only reachable by carrying the value.
        assert_ne!(chain_id, 1, "the loader's chain_id default");
        assert_ne!(to, None, "the loader's absent-`to` default");
        assert_ne!(value, U256::ZERO, "the loader's value default");
        assert!(!data.is_empty(), "the loader's empty-calldata default");
        assert_ne!(gas, 120_000, "the loader's gas default");
        assert_ne!(max_fee_per_gas, 0, "the loader's max-fee default");
        assert_ne!(
            max_priority_fee_per_gas, 0,
            "the loader's priority-fee default"
        );
        assert_ne!(nonce, 0, "the loader's nonce default");
        assert_ne!(
            access_list,
            serde_json::Value::Null,
            "the loader's access-list default"
        );
        assert_ne!(tx_type, 2, "the loader's tx-type default");
        assert_ne!(received_unix_ms, LOADER_STAMP, "the loader's own stamp");
        assert_ne!(raw_signed_tx, None, "the loader's unsigned default");

        let payload = frame_trace_payload(&driven);
        let keys: std::collections::BTreeSet<&str> = payload
            .as_object()
            .expect("the payload is one JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from([
                "hash",
                "chain_id",
                "from",
                "to",
                "value",
                "data",
                "gas",
                "max_fee_per_gas",
                "max_priority_fee_per_gas",
                "nonce",
                "access_list",
                "tx_type",
                "received_unix_ms",
                "raw_signed_tx",
            ]),
            "the writer carries exactly the frame's own fields"
        );

        let reloaded = parse_frame_line(&payload.to_string(), LOADER_STAMP)
            .expect("a capture line the writer produced reloads");
        assert_eq!(
            reloaded, driven,
            "the capture pair is symmetric field for field"
        );
        // Named per field, so a future drift says which fact moved.
        assert_eq!(reloaded.chain_id, chain_id);
        assert_eq!(reloaded.from, from);
        assert_eq!(reloaded.to, to);
        assert_eq!(reloaded.value, value);
        assert_eq!(reloaded.data, data);
        assert_eq!(reloaded.gas, gas);
        assert_eq!(reloaded.max_fee_per_gas, max_fee_per_gas);
        assert_eq!(reloaded.max_priority_fee_per_gas, max_priority_fee_per_gas);
        assert_eq!(reloaded.nonce, nonce);
        assert_eq!(reloaded.hash, hash);
        assert_eq!(reloaded.access_list, access_list);
        assert_eq!(reloaded.tx_type, tx_type);
        assert_eq!(reloaded.received_unix_ms, received_unix_ms);
        assert_eq!(reloaded.raw_signed_tx, raw_signed_tx);

        // Every key is load-bearing: dropping exactly one from the line must
        // change the frame the loader answers with.
        for key in &keys {
            let mut stripped: serde_json::Value = payload.clone();
            stripped
                .as_object_mut()
                .expect("the payload is one JSON object")
                .remove(*key);
            let reloaded = parse_frame_line(&stripped.to_string(), LOADER_STAMP);
            assert!(
                reloaded.as_ref() != Some(&driven),
                "dropping `{key}` from the capture line must be observable"
            );
        }
    }

    /// The feeds' emitted domain and the capture loader's accepted domain are
    /// ONE domain, proven end to end instead of by inspection: a wire body goes
    /// through the REAL feed arm (`degenbot_rpc`'s txpool and `MEVBlocker`
    /// parsers, reached through that crate's `test-utils` seam), then through
    /// the capture writer, then back through the loader. Every field the wire
    /// stated must arrive, and the frame a feed emitted must be the frame the
    /// replay corpus reloads.
    #[test]
    #[expect(
        clippy::expect_used,
        clippy::too_many_lines,
        reason = "test assertions fail loudly, and the one test states every field of both feeds so a divergence names its fact"
    )]
    fn a_wire_frame_from_both_feeds_round_trips_through_the_capture_pair() {
        /// The loader's stamp for an absent `received_unix_ms`, deliberately not
        /// the captured one so a dropped key stays observable.
        const LOADER_STAMP: u64 = 999_999;
        const WIRE_HASH: &str =
            "0x9e66dcbc05cf6731b6b43394f2e53769e3481e0b0d67d984b0cd969c181c155a";
        const SENDER: &str = "0x5c603b8a137a40426e0ddfa981ec10c245af080e";
        const TARGET: &str = "0x30b28ed8aa581fbc0191c3b532b0697773070e97";

        let capture = |ev: &degenbot_eventhub::PendingTx| {
            parse_frame_line(&frame_trace_payload(ev).to_string(), LOADER_STAMP)
                .expect("a frame a feed emitted reloads from its own capture line")
        };
        let wire_hash = WIRE_HASH
            .parse::<alloy::primitives::B256>()
            .expect("a wire identity");

        // The node's `eth_getTransactionByHash` body: the 1559 shape the txpool
        // arm fetches, spelled the way the node spells it.
        let txpool_wire = serde_json::json!({
            "chainId": "0x1",
            "from": SENDER,
            "to": TARGET,
            "value": "0x1a",
            "input": "0xdeadbeef",
            "gas": "0x33450",
            "maxFeePerGas": "0x5f5e100",
            "maxPriorityFeePerGas": "0x3b9aca00",
            "nonce": "0x2a",
            "type": "0x2",
            "accessList": [{ "address": TARGET, "storageKeys": ["0x00"] }],
            "raw": "0x02f872",
        });
        let (emitted, rejects) =
            degenbot_rpc::txpool_feed::probe_wire_parse(&txpool_wire, wire_hash, 1);
        assert_eq!(rejects, 0, "a fully stated body is no parse reject");
        let emitted = emitted.expect("the txpool arm emits a frame for a fully stated body");
        // What the wire STATED, one field at a time.
        assert_eq!(emitted.chain_id, 1);
        assert_eq!(
            emitted.from,
            SENDER
                .parse::<alloy::primitives::Address>()
                .expect("a sender")
        );
        assert_eq!(
            emitted.to,
            Some(
                TARGET
                    .parse::<alloy::primitives::Address>()
                    .expect("a target")
            )
        );
        assert_eq!(emitted.value, alloy::primitives::U256::from(0x1a));
        assert_eq!(emitted.data.as_ref(), [0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(emitted.gas, 0x3_3450, "the gas limit the wire stated");
        assert_eq!(emitted.max_fee_per_gas, 0x05f5_e100);
        assert_eq!(emitted.max_priority_fee_per_gas, 0x3b9a_ca00);
        assert_eq!(emitted.nonce, 0x2a);
        assert_eq!(emitted.tx_type, 2);
        assert_eq!(emitted.hash, wire_hash);
        assert_eq!(emitted.access_list, txpool_wire["accessList"]);
        assert_eq!(
            emitted.raw_signed_tx,
            Some(alloy::primitives::Bytes::from(vec![0x02, 0xf8, 0x72]))
        );
        assert_eq!(
            capture(&emitted),
            emitted,
            "the capture pair carries the txpool frame whole"
        );

        // The legacy fee shape the txpool feed keeps: a body that states no cap
        // at all prices from `gasPrice`, filling both — and that derivation
        // survives the capture pair like the wire's own numbers do.
        let mut legacy_wire = txpool_wire.clone();
        let legacy = legacy_wire
            .as_object_mut()
            .expect("the wire body is one JSON object");
        legacy.remove("maxFeePerGas");
        legacy.remove("maxPriorityFeePerGas");
        legacy.insert("gasPrice".into(), serde_json::json!("0x77359400"));
        legacy.insert("type".into(), serde_json::json!("0x0"));
        let (emitted, rejects) =
            degenbot_rpc::txpool_feed::probe_wire_parse(&legacy_wire, wire_hash, 1);
        assert_eq!(
            rejects, 0,
            "the legacy shape is a frame, not a parse reject"
        );
        let emitted = emitted.expect("a legacy body prices from gasPrice");
        assert_eq!(emitted.max_fee_per_gas, 0x7735_9400);
        assert_eq!(emitted.max_priority_fee_per_gas, 0x7735_9400);
        assert_eq!(emitted.tx_type, 0);
        assert_eq!(
            capture(&emitted),
            emitted,
            "the derived fee pair round trips whole"
        );

        // The searcher stream's `mevblocker_partialPendingTransactions` result:
        // unsigned (`raw` absent), `data`-spelled, with its own statement of
        // every field.
        let backrun_wire = serde_json::json!({
            "chainId": "0x1",
            "from": "0x4444444444444444444444444444444444444444",
            "to": "0x5555555555555555555555555555555555555555",
            "hash": WIRE_HASH,
            "data": "0xc0ffee",
            "value": "0x5",
            "gas": "0x5208",
            "maxFeePerGas": "0x77359400",
            "maxPriorityFeePerGas": "0x1",
            "nonce": "0x7",
            "type": "0x2",
            "accessList": [],
        });
        let (emitted, rejects) =
            degenbot_rpc::backrun_feed::probe_wire_parse_event(&backrun_wire, 1);
        assert_eq!(rejects, 0, "a fully stated result is no parse reject");
        let emitted = emitted.expect("the backrun arm emits a frame for a fully stated result");
        assert_eq!(emitted.chain_id, 1);
        assert_eq!(emitted.value, alloy::primitives::U256::from(5));
        assert_eq!(emitted.data.as_ref(), [0xc0, 0xff, 0xee]);
        assert_eq!(emitted.gas, 0x5208, "the gas limit the wire stated");
        assert_eq!(emitted.max_fee_per_gas, 0x7735_9400);
        assert_eq!(emitted.max_priority_fee_per_gas, 1);
        assert_eq!(emitted.nonce, 7);
        assert_eq!(emitted.tx_type, 2);
        assert_eq!(emitted.hash, wire_hash);
        assert_eq!(emitted.access_list, serde_json::json!([]));
        assert_eq!(
            emitted.raw_signed_tx, None,
            "the searcher stream is unsigned"
        );
        assert_eq!(
            capture(&emitted),
            emitted,
            "the capture pair carries the searcher frame whole"
        );

        // The edge the loader's own `gas`/`tx_type` defaults must never see: a
        // wire that states no gas limit is refused by BOTH feeds, so no capture
        // line can carry the fabricated zero the defaults would otherwise mask.
        let mut no_gas = txpool_wire.clone();
        no_gas
            .as_object_mut()
            .expect("the wire body is one JSON object")
            .remove("gas");
        let (refused, rejects) = degenbot_rpc::txpool_feed::probe_wire_parse(&no_gas, wire_hash, 1);
        assert!(
            refused.is_none(),
            "the txpool arm refuses a body with no gas limit"
        );
        assert_eq!(rejects, 1);
        let mut no_gas = backrun_wire.clone();
        no_gas
            .as_object_mut()
            .expect("the wire body is one JSON object")
            .remove("gas");
        let (refused, rejects) = degenbot_rpc::backrun_feed::probe_wire_parse_event(&no_gas, 1);
        assert!(
            refused.is_none(),
            "the backrun arm refuses a result with no gas limit"
        );
        assert_eq!(rejects, 1);
    }

    /// The sim's target leg asks the frame's own question: a targetless frame is
    /// a CONTRACT CREATION, which a call object spells by omitting `to`.
    /// `ev.to.unwrap_or_default()` sent the zero address instead, so the node was
    /// asked to call an account no frame ever named.
    #[test]
    fn the_sim_target_leg_omits_to_for_a_contract_creation() {
        let leg_target = |ev: &super::PendingTx| {
            super::sim_transactions(
                ev,
                Address::repeat_byte(0x44),
                Address::repeat_byte(0x55),
                &Bytes::from(vec![0x01, 0x02]),
                1,
            )[0]
            .get("to")
            .cloned()
        };
        let mut ev = sim_frame();
        assert_eq!(
            leg_target(&ev),
            Some(serde_json::json!(
                "0x2222222222222222222222222222222222222222"
            )),
            "a frame with a target asks for that target"
        );
        ev.to = None;
        assert_eq!(leg_target(&ev), None, "a creation asks for no target");
    }

    /// A PRESENT but unreadable quantity is a malformed line, not the loader's
    /// default. `and_then(quantity).unwrap_or(default)` collapsed the two: the
    /// `0x0x…` spelling the one prefix rule refuses came back as the DEFAULT —
    /// value 0, gas `120_000`, nonce 0 — so a mangled line replayed as a
    /// transaction it never described.
    #[test]
    #[expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test fixtures fail loudly"
    )]
    fn a_present_but_unreadable_quantity_drops_the_line() {
        for (key, spelling) in [
            ("value", "0x0x14"),
            ("gas", "0x0x5208"),
            ("max_fee_per_gas", "0x0x1"),
            ("max_priority_fee_per_gas", "0x0x1"),
            ("nonce", "0x0xa"),
            ("chain_id", "0x0x1"),
            ("tx_type", "0x0x2"),
            ("received_unix_ms", "0x0x1"),
        ] {
            let mut line: serde_json::Value =
                serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xdead"))).unwrap();
            line[key] = serde_json::json!(spelling);
            assert!(
                parse_frame_line(&line.to_string(), 0).is_none(),
                "{key} {spelling} is not a quantity; the line is skipped, never defaulted"
            );
        }

        // A value the frame cannot carry is the same class: a tx type wider than
        // its byte, and a quantity wider than the u64 the field holds.
        for (key, value) in [
            ("tx_type", serde_json::json!(300)),
            ("nonce", serde_json::json!("18446744073709551616")),
        ] {
            let mut line: serde_json::Value =
                serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xdead"))).unwrap();
            line[key] = serde_json::json!(value);
            assert!(
                parse_frame_line(&line.to_string(), 0).is_none(),
                "{key} {value} does not fit the frame's field"
            );
        }

        // An ABSENT field is the capture era's omission, and keeps the loader's
        // documented default.
        let mut bare: serde_json::Value =
            serde_json::from_str(&capture_line(CLEAN_HASH, Some("0xdead"))).unwrap();
        for key in ["gas", "nonce", "chain_id", "tx_type"] {
            bare.as_object_mut().unwrap().remove(key);
        }
        let frame = parse_frame_line(&bare.to_string(), 7).expect("a bare line loads");
        assert_eq!(frame.gas, 120_000);
        assert_eq!(frame.nonce, 0);
        assert_eq!(frame.chain_id, 1);
        assert_eq!(frame.tx_type, 2);
        assert_eq!(frame.received_unix_ms, 7);
    }

    /// Canonicalizing the fixture costs the committed corpus nothing: every line
    /// of the archived capture carries one prefix and loads under the strict
    /// rule. A loader that needs the tolerance would report fewer frames here.
    #[test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    fn every_committed_capture_line_loads_under_the_one_prefix_rule() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/frame_replay_capture.jsonl");
        let text = std::fs::read_to_string(&path).expect("the committed capture is readable");
        let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
        let frames = super::load_fixture_frames(&path);
        assert_eq!(
            frames.len(),
            lines,
            "the strict rule drops no committed line ({lines} lines)"
        );
        assert!(lines >= 2, "the corpus carries the archived frames");
        for frame in &frames {
            assert_ne!(
                frame.hash,
                alloy::primitives::B256::ZERO,
                "no zero identity"
            );
            assert!(
                !frame.data.is_empty(),
                "every archived frame carries calldata"
            );
            assert!(
                frame.to.is_some(),
                "every archived frame names its target: the strict `to` rule costs the corpus nothing"
            );
        }
    }

    /// The park's nonce pair is one fact: the park decision and the gap probe
    /// read it through the same accessor, so the two can never derive it
    /// differently.
    #[test]
    fn gap_pending_parks_and_probes_from_one_fact() {
        let parked = FrameProduct::Parked {
            reason: ObserveReason::GapPending,
            claim: 12,
            expected: 10,
        };
        assert_eq!(parked.park_payload(), Some((12, 10)));
        for observed in [
            FrameProduct::Observed {
                reason: ObserveReason::GapPending,
            },
            FrameProduct::Dropped {
                reason: ObserveReason::KillSwitch,
            },
            FrameProduct::Bidding {
                calldata: alloy::primitives::Bytes::from(vec![0x01]),
                economics: super::BidEconomics {
                    gross_profit_wei: 1,
                    wallet_gas_cost_wei: 0,
                    bribe_bips: 0,
                },
                requested_bid: alloy::primitives::U256::from(1),
                bid_wei: alloy::primitives::U256::from(1),
            },
        ] {
            assert_eq!(
                observed.park_payload(),
                None,
                "only the parked arm carries a park payload: {observed:?}"
            );
        }
    }

    /// A non-gap replay failure is an observation, never a park: only the gap
    /// class carries a nonce to wait for.
    #[test]
    fn a_non_gap_replay_failure_never_parks() {
        let error = ReplayFrameError::MalformedTransaction {
            raw: String::from("0x"),
        };
        let artifacts = FrameArtifacts::from_replay_failure(
            ObserveReason::MalformedTransaction,
            StageTimings::default(),
            Some(&error),
        );
        assert_eq!(
            artifacts.product,
            FrameProduct::Observed {
                reason: ObserveReason::MalformedTransaction
            }
        );
    }

    /// The capture mixes quantity encodings across eras — JSON numbers,
    /// decimal strings, and `0x` strings — and every one must read to the
    /// same value, or a corpus line silently loses its gas price, value, or
    /// nonce at replay.
    #[test]
    #[expect(clippy::expect_used, reason = "literals are the spec")]
    fn fixture_loader_reads_every_quantity_encoding() {
        let frame = parse_frame_line(
            r#"{"chain_id":"1","data":"0x13d79a0b","from":"0x5ed864e8f37dcb4f79c5172a815d1b3a9147eaab","gas":"0x16e360","hash":"0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","kind":"frame","max_fee_per_gas":"597019390","max_priority_fee_per_gas":26001402,"nonce":"27976","to":"0x9008d19f58aabd9ed0d60971565aa8510560ab41","tx_type":"2","value":202798883305400}"#,
            1_790_000_000_000,
        )
        .expect("the mixed-encoding line parses");
        assert_eq!(frame.gas, 1_500_000, "hex-string gas");
        assert_eq!(frame.nonce, 27_976, "decimal-string nonce");
        assert_eq!(frame.max_fee_per_gas, 597_019_390, "decimal-string max fee");
        assert_eq!(frame.max_priority_fee_per_gas, 26_001_402);
        assert_eq!(frame.tx_type, 2, "hex-string tx type");
        assert_eq!(
            frame.value,
            U256::from(202_798_883_305_400u64),
            "JSON-number value"
        );

        let with_value = |value: &str| {
            format!(
                r#"{{"data":"0x13d79a0b","from":"0x5ed864e8f37dcb4f79c5172a815d1b3a9147eaab","gas":21000,"hash":"0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","nonce":7,"to":"0x9008d19f58aabd9ed0d60971565aa8510560ab41","value":{value}}}"#
            )
        };
        for value in ["12345", "\"12345\"", "\"0x3039\""] {
            let frame = parse_frame_line(&with_value(value), 0).expect("a value encoding parses");
            assert_eq!(frame.value, U256::from(12_345u64), "value encoding {value}");
        }
    }

    /// The live defect, pinned: the first two landed bids tendered a ~110
    /// gwei gross while the receipts show the wallet burning ~527 gwei of
    /// gas (tx 0xd41a1c35 / 0x8603039d). Gross below gas must never bid.
    #[test]
    fn net_bid_rejects_gross_below_wallet_gas() {
        let receipt_gas_cost = 248_213u128 * 2_125_376_207u128;
        assert!(net_bid(110_065_920_704, receipt_gas_cost, 9_800, u128::MAX).is_none());
        // Even a generous gross of exactly the keep threshold does not bid.
        assert!(net_bid(receipt_gas_cost, receipt_gas_cost, 9_800, u128::MAX).is_none());
    }

    #[test]
    #[expect(clippy::expect_used, reason = "literals are the spec")]
    fn net_bid_sizes_bribe_from_wallet_surplus() {
        let gas_cost = 600_000_000_000u128; // 600 gwei of wallet gas
                                            // Gross 10x the gas burn: the bribe takes everything above the
                                            // keep (gas + 5%), so the wallet recovers custody worth ~5% of
                                            // nothing and the builder gets the rest.
        let nb = net_bid(6_000_000_000_000, gas_cost, 9_800, u128::MAX).expect("viable");
        // keep = 630 gwei (gas + 5%), bid takes the remaining 5_370 gwei.
        assert_eq!(nb.bribe_bips, 8_950);
        assert_eq!(
            nb.bid_wei,
            alloy::primitives::U256::from(5_370_000_000_000u128)
        );
        assert_eq!(
            nb.keep_wei,
            alloy::primitives::U256::from(630_000_000_000u128)
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "literals are the spec")]
    fn net_bid_caps_bips_at_competitiveness_ceiling() {
        // Gross far above gas: without the 9800 bips ceiling the bribe
        // would consume everything; the ceiling keeps 2% in custody.
        let nb =
            net_bid(1_000_000_000_000_000_000, 1_000_000_000, 9_800, u128::MAX).expect("viable");
        assert_eq!(nb.bribe_bips, 9_800);
        assert_eq!(
            nb.keep_wei,
            alloy::primitives::U256::from(20_000_000_000_000_000u128)
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "literals are the spec")]
    fn net_bid_caps_bid_at_bundle_cap() {
        let nb = net_bid(
            1_000_000_000_000_000_000,
            1_000_000_000,
            10_000,
            500_000_000_000_000,
        )
        .expect("viable at 10000 bips");
        // Floor to U256 arithmetic: bid_wei must never exceed the cap.
        assert!(nb.bid_wei <= alloy::primitives::U256::from(500_000_000_000_000u128));
    }

    /// The extract JSONL `families` array speaks the bare family name, so the
    /// V4 manager arm reads `v4` alongside `v2`/`v3` — not a manager-specific
    /// tag that would fork the offline-review vocabulary.
    #[test]
    fn family_label_names_the_v4_family_as_v4() {
        use super::{family_label, PoolFamily, V4PoolSet};

        let family = PoolFamily::V4PoolManager {
            pools: V4PoolSet::new(Vec::new()),
        };
        assert_eq!(family_label(&family), "v4");
    }

    // ── The `eth_callMany` bundle gate ──────────────────────────────────
    //
    // `simulate_candidate` is the only place backrun candidates pass or
    // fail, and its failure mode is silent: an endpoint that implements
    // neither envelope drops every candidate with no log. These tests drive
    // the function against a scripted JSON-RPC node on a real unix socket --
    // the same transport approach as `backrun_driver::tests::ipc_node` --
    // and assert on the request shapes the provider actually sent.

    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    use alloy::primitives::{Address, Bytes, B256, U256};
    use degenbot_eventhub::PendingTx;
    use degenbot_rpc::provider::{AlloyProvider, DEFAULT_MAX_RETRIES};

    use super::simulate_candidate;

    /// The `params` of every request the scripted node received.
    type RequestLog = Arc<Mutex<Vec<serde_json::Value>>>;

    /// A JSON-RPC endpoint on a real unix socket. It records the `params` of
    /// every request and answers `eth_callMany` through `reply`. `Ok` is the
    /// JSON-RPC `result`, `Err` is `(code, message)`.
    ///
    /// Follows `backrun_driver::tests::ipc_node`: the IPC client frames bare
    /// JSON values with no delimiter, so each buffer is parsed as soon as it
    /// holds one complete value. A mock transport would prove nothing here
    /// because the emitted request shape is the subject, so the requests are
    /// read off a socket.
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    fn recording_ipc_node(
        dir: &std::path::Path,
        reply: impl Fn(&serde_json::Value) -> Result<serde_json::Value, (i64, String)>
            + Send
            + Sync
            + 'static,
    ) -> (std::path::PathBuf, RequestLog) {
        let path = dir.join("node.ipc");
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind the IPC socket");
        let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
        let reply = Arc::new(reply);
        let thread_log = Arc::clone(&log);
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let log = Arc::clone(&thread_log);
                let reply = Arc::clone(&reply);
                std::thread::spawn(move || {
                    let mut pending = String::new();
                    let mut chunk = [0_u8; 4096];
                    loop {
                        let Ok(read) = stream.read(&mut chunk) else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        pending.push_str(&String::from_utf8_lossy(&chunk[..read]));
                        loop {
                            let Ok(request) =
                                serde_json::from_str::<serde_json::Value>(pending.trim())
                            else {
                                break;
                            };
                            pending.clear();
                            let id = request
                                .get("id")
                                .cloned()
                                .unwrap_or(serde_json::Value::Null);
                            let params = request
                                .get("params")
                                .cloned()
                                .unwrap_or(serde_json::Value::Null);
                            log.lock()
                                .expect("the recording lock is not poisoned")
                                .push(params.clone());
                            let response = match reply(&params) {
                                Ok(result) => {
                                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
                                }
                                Err((code, message)) => serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {"code": code, "message": message},
                                }),
                            };
                            if write!(stream, "{response}").is_err() || stream.flush().is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (path, log)
    }

    /// The searcher-doc shape: `params[0]` is the bundle object.
    fn is_doc_shape(params: &serde_json::Value) -> bool {
        params
            .get(0)
            .and_then(|p0| p0.get("transactions"))
            .is_some_and(serde_json::Value::is_array)
    }

    /// The mev-geth shape reth parses: `params[0]` is a LIST whose first
    /// element is the bundle object.
    fn is_mev_geth_shape(params: &serde_json::Value) -> bool {
        params
            .get(0)
            .and_then(serde_json::Value::as_array)
            .and_then(|blocks| blocks.first())
            .and_then(|block| block.get("transactions"))
            .is_some_and(serde_json::Value::is_array)
    }

    /// A minimal frame: the gate reads only `from`/`to`/`data`/`value`/`gas`/
    /// `max_fee_per_gas`.
    fn sim_frame() -> PendingTx {
        PendingTx {
            chain_id: 1,
            from: Address::repeat_byte(0x11),
            to: Some(Address::repeat_byte(0x22)),
            value: U256::from(1_u64),
            data: Bytes::from(vec![0xaa, 0xbb]),
            gas: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            nonce: 7,
            hash: B256::repeat_byte(0x33),
            access_list: serde_json::json!([]),
            tx_type: 2,
            received_unix_ms: 0,
            raw_signed_tx: None,
        }
    }

    /// One scripted endpoint plus its provider, reusable across candidates: the
    /// envelope memo is per endpoint, so a second candidate must ride the same
    /// provider to prove the memo is what spares it a probe.
    #[expect(clippy::expect_used, reason = "test fixtures fail loudly")]
    async fn gate_fixture(
        dir: &std::path::Path,
        reply: impl Fn(&serde_json::Value) -> Result<serde_json::Value, (i64, String)>
            + Send
            + Sync
            + 'static,
    ) -> (AlloyProvider, RequestLog) {
        let (path, log) = recording_ipc_node(dir, reply);
        let provider =
            AlloyProvider::new(&format!("ipc://{}", path.display()), DEFAULT_MAX_RETRIES)
                .await
                .expect("a scripted socket builds a provider");
        (provider, log)
    }

    /// The proven next base fee the gate tests price their sim leg at.
    const SIM_BASE_FEE_WEI: u128 = 12_000_000_000;

    /// One gate call, one candidate.
    async fn gate(provider: &AlloyProvider) -> bool {
        simulate_candidate(
            provider,
            &sim_frame(),
            Address::repeat_byte(0x44),
            Address::repeat_byte(0x55),
            &Bytes::from(vec![0x01, 0x02]),
            SIM_BASE_FEE_WEI,
        )
        .await
    }

    /// The params of every request the fixture node received.
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    fn sent(log: &RequestLog) -> Vec<serde_json::Value> {
        log.lock()
            .expect("the recording lock is not poisoned")
            .clone()
    }

    /// Drive the gate once against a fresh scripted endpoint and return whether
    /// it admitted the bundle plus the exact request params it sent.
    async fn run_gate(
        dir: &std::path::Path,
        reply: impl Fn(&serde_json::Value) -> Result<serde_json::Value, (i64, String)>
            + Send
            + Sync
            + 'static,
    ) -> (bool, Vec<serde_json::Value>) {
        let (provider, log) = gate_fixture(dir, reply).await;
        let admitted = gate(&provider).await;
        (admitted, sent(&log))
    }

    /// The fallback is what makes reth work: an endpoint that rejects the
    /// searcher-doc shape with -32602 and accepts the mev-geth block-list
    /// shape admits the bundle. Both requests must have been sent, and the
    /// second must be the mev-geth shape.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn the_mev_geth_fallback_admits_where_the_doc_shape_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (admitted, requests) = run_gate(dir.path(), |params| {
            if is_doc_shape(params) {
                Err((-32602, "invalid type: map, expected a sequence".to_string()))
            } else {
                Ok(serde_json::json!([{"success": true, "returnData": "0x"}]))
            }
        })
        .await;

        assert!(
            admitted,
            "reth admits the bundle through the mev-geth fallback: {requests:?}"
        );
        assert_eq!(
            requests.len(),
            2,
            "the doc shape was tried first, then the fallback: {requests:?}"
        );
        assert!(
            is_doc_shape(&requests[0]),
            "the first attempt is the searcher-doc shape: {:?}",
            requests[0]
        );
        assert!(
            is_mev_geth_shape(&requests[1]),
            "the second attempt wraps the bundle in the mev-geth blocks list: {:?}",
            requests[1]
        );
    }

    /// Fail closed, loudly in the assertion: an endpoint that implements
    /// neither envelope (`-32601 Method not found`, as anvil v1.7.1 answers)
    /// drops the candidate. The gate returns `false` rather than assuming the
    /// bundle reverted; both shapes must have been attempted.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_node_without_the_sim_method_fails_closed_after_both_shapes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (admitted, requests) = run_gate(dir.path(), |_params| {
            Err((-32601, "Method not found".to_string()))
        })
        .await;

        assert!(
            !admitted,
            "DELIBERATE, not a bug: an endpoint that implements neither \
             eth_callMany shape must drop the candidate -- the gate fails \
             closed instead of misreading a method-missing error as a revert \
             (this is the anvil v1.7.1 case)"
        );
        assert_eq!(
            requests.len(),
            2,
            "both shapes were attempted before the gate gave up: {requests:?}"
        );
        assert!(
            is_doc_shape(&requests[0]) && is_mev_geth_shape(&requests[1]),
            "the two attempts are the doc shape then the mev-geth shape: {requests:?}"
        );
    }

    /// Refusal is evidence that persists: an endpoint that refused both
    /// envelopes is not re-probed on the next candidate, and the refusal is
    /// reported rather than only implied by a dropped candidate.
    #[tokio::test]
    async fn both_shapes_refused_is_stored_and_not_reprobed() {
        let dir = tempfile::tempdir();
        assert!(dir.is_ok(), "temp dir");
        let Ok(dir) = dir else { return };
        let (provider, log) = gate_fixture(dir.path(), |_params| {
            Err((-32601, "Method not found".to_string()))
        })
        .await;

        assert!(!gate(&provider).await, "the first candidate is dropped");
        assert_eq!(
            sent(&log).len(),
            2,
            "the first candidate pays the one probe pair: {:?}",
            sent(&log)
        );

        assert!(
            !gate(&provider).await,
            "a later candidate is dropped on the stored refusal"
        );
        assert_eq!(
            sent(&log).len(),
            2,
            "the stored refusal spends no second probe pair: {:?}",
            sent(&log)
        );
    }

    /// A params refusal on an envelope the endpoint already proved is THIS
    /// candidate's failure, never evidence about the shape: the endpoint keeps
    /// serving the memoized envelope, so one malformed candidate cannot switch the
    /// bundle-sim gate off for the life of the process.
    #[tokio::test]
    async fn a_candidate_params_refusal_never_latches_the_envelope() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir();
        assert!(dir.is_ok(), "temp dir");
        let Ok(dir) = dir else { return };
        let refused = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&refused);
        let (provider, log) = gate_fixture(dir.path(), move |params| {
            if !is_doc_shape(params) {
                return Err((-32602, "invalid type: sequence, expected a map".to_string()));
            }
            if flag.load(Ordering::Relaxed) {
                return Err((-32602, "invalid type: integer, expected a bool".to_string()));
            }
            Ok(serde_json::json!([[{"value": "0x"}]]))
        })
        .await;

        assert!(
            gate(&provider).await,
            "the doc shape admits the first candidate"
        );
        refused.store(true, Ordering::Relaxed);
        assert!(
            !gate(&provider).await,
            "the refused candidate is its own verdict"
        );
        refused.store(false, Ordering::Relaxed);
        assert!(
            gate(&provider).await,
            "a later candidate is not latched out by one request's invalid params"
        );

        let requests = sent(&log);
        assert_eq!(
            requests.len(),
            3,
            "one request per candidate and no fallback probe spent: {requests:?}"
        );
        assert!(
            requests.iter().all(is_doc_shape),
            "the endpoint's proven envelope is the only one asked: {requests:?}"
        );
    }

    /// An endpoint failure proves nothing about the envelope: it is never
    /// laundered into refusal evidence, so the next candidate still negotiates.
    #[tokio::test]
    async fn unusable_is_not_stored_as_a_refusal() {
        let dir = tempfile::tempdir();
        assert!(dir.is_ok(), "temp dir");
        let Ok(dir) = dir else { return };
        let (provider, log) = gate_fixture(dir.path(), |_params| {
            Err((-32000, "node overloaded".to_string()))
        })
        .await;

        assert!(!gate(&provider).await);
        assert_eq!(
            sent(&log).len(),
            1,
            "an unusable answer spends one request and no fallback: {:?}",
            sent(&log)
        );
        assert!(!gate(&provider).await);
        assert_eq!(
            sent(&log).len(),
            2,
            "the endpoint's failure is retried, never stored as a refusal: {:?}",
            sent(&log)
        );
    }

    /// Order is pinned: a doc-shape endpoint that accepts on the first
    /// attempt must receive EXACTLY ONE request, so a future "always try
    /// both" change cannot double sim traffic.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_doc_shape_endpoint_is_asked_exactly_once() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (admitted, requests) = run_gate(dir.path(), |_params| {
            Ok(serde_json::json!([{"success": true, "returnData": "0x"}]))
        })
        .await;

        assert!(admitted, "the doc shape admits the bundle: {requests:?}");
        assert_eq!(
            requests.len(),
            1,
            "a first-attempt success must stop the loop, not re-send the bundle: {requests:?}"
        );
        assert!(
            is_doc_shape(&requests[0]),
            "the single request is the doc shape: {:?}",
            requests[0]
        );
    }

    /// A shape error is not a revert, and a revert is not success. The doc
    /// shape is rejected with -32602 (a shape error, as reth answers) and the
    /// mev-geth shape returns a well-formed REVERT result: the gate must
    /// return `false`. This is a distinct branch from the method-missing
    /// case -- attempt two returns `Ok`, so a change that treated any parsed
    /// response as a pass would ship green there but fail here.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_shape_error_is_not_a_revert_and_a_revert_is_not_success() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (admitted, requests) = run_gate(dir.path(), |params| {
            if is_doc_shape(params) {
                Err((-32602, "invalid type: map, expected a sequence".to_string()))
            } else {
                Ok(serde_json::json!([
                    {"success": false, "error": "execution reverted", "returnData": "0x"}
                ]))
            }
        })
        .await;

        assert!(
            !admitted,
            "a reverted bundle never passes the gate: {requests:?}"
        );
        assert_eq!(
            requests.len(),
            2,
            "the doc shape was rejected, then the fallback served the revert: {requests:?}"
        );
        assert!(
            is_mev_geth_shape(&requests[1]),
            "the revert came back on the mev-geth shape, distinct from the \
             method-missing case: {:?}",
            requests[1]
        );
    }

    // ── the typed negotiation: envelope, answer, memo ───────────────────
    //
    // After negotiation the gate's contract is: one request per candidate, in
    // the shape this endpoint proved it parses; a bundle revert is the
    // candidate's own verdict; and only a SHAPE refusal is worth another
    // envelope. The classifier cases drive the reader with no I/O; the socket
    // cases pin what actually goes on the wire, across calls.

    use super::{classify_error, classify_result, AttemptScope, BundleSimAnswer, BundleSimShape};

    /// Each envelope is its own documented wire form, built from the submission
    /// crate's one bundle-sim params authority.
    #[test]
    fn each_envelope_carries_its_documented_shape() {
        let txs = vec![serde_json::json!({"from": "0x0000000000000000000000000000000000000001"})];

        let doc = BundleSimShape::DocObject.params(&txs, "latest");
        let list = BundleSimShape::MevGethList.params(&txs, "latest");

        assert!(
            is_doc_shape(&doc),
            "the object shape leads with the bundle: {doc}"
        );
        assert!(
            is_mev_geth_shape(&list),
            "the list shape wraps the bundle in a blocks list: {list}"
        );
        assert!(
            !is_mev_geth_shape(&doc),
            "the object shape is not a blocks list: {doc}"
        );
        assert!(
            !is_doc_shape(&list),
            "the list shape is not the bare bundle object: {list}"
        );
        assert_eq!(
            doc[1], list[1],
            "both envelopes carry the same state context"
        );
    }

    /// A block the chain proves pre-EIP-1559 prices the frame replay at the
    /// explicit legacy next base fee, never a zero the bid would not pay: the
    /// value threaded into the handle is the value the simulated leg charges, so
    /// the node's base-fee check reads one price for the sim and the bid.
    #[test]
    fn the_replay_prices_a_legacy_block_at_the_proven_legacy_fee() {
        let ev = sim_frame();
        let priced = super::PricedHead {
            number: 1,
            base_fee_next: 30_000_000_000,
        };
        let transactions = super::sim_transactions(
            &ev,
            Address::repeat_byte(0x44),
            Address::repeat_byte(0x55),
            &Bytes::from(vec![0x01, 0x02]),
            priced.base_fee_next,
        );
        let leg_price = transactions[1]["gasPrice"].as_str().and_then(|price| {
            degenbot_core::hex_utils::strip_hex_prefix(price)
                .ok()
                .and_then(|body| u128::from_str_radix(body, 16).ok())
        });
        assert_eq!(
            leg_price,
            Some(30_000_000_000),
            "the replay pays the proven legacy base fee, never zero: {:?}",
            transactions[1]["gasPrice"]
        );
    }

    /// The simulated leg prices at the frame's proven next base fee — the same
    /// value the bid's `maxFeePerGas` derives from — so the node's base-fee check
    /// reads one price whether it is judging the sim or the bid, and no constant
    /// decides whether a candidate can be simulated at all.
    #[test]
    fn the_simulated_leg_prices_at_the_proven_base_fee() {
        let ev = sim_frame();
        let transactions = super::sim_transactions(
            &ev,
            Address::repeat_byte(0x44),
            Address::repeat_byte(0x55),
            &Bytes::from(vec![0x01, 0x02]),
            77_000_000_000,
        );

        let leg_price = transactions[1]["gasPrice"].as_str().and_then(|price| {
            degenbot_core::hex_utils::strip_hex_prefix(price)
                .ok()
                .and_then(|body| u128::from_str_radix(body, 16).ok())
        });
        assert_eq!(
            leg_price,
            Some(77_000_000_000),
            "the simulated leg prices at the proven base fee: {:?}",
            transactions[1]["gasPrice"]
        );
        let target_price = format!("0x{:x}", ev.max_fee_per_gas.max(1));
        assert_eq!(
            transactions[0]["gasPrice"].as_str(),
            Some(target_price.as_str()),
            "the target leg keeps the frame's own fee, untouched"
        );
    }

    /// Success is read structurally: `returnData` carries data, and an EMPTY
    /// `error` (mev-geth's success spelling) is not a report. The rule this
    /// replaces — serialize the whole response and look for the word "error" —
    /// called every one of these a failure.
    #[test]
    fn a_successful_bundle_reads_as_a_pass_whatever_its_data_spells() {
        // reth's measured success shape: blocks → calls → the leg's value only.
        assert_eq!(
            classify_result(&serde_json::json!([[{"value": "0x"}]])),
            BundleSimAnswer::Passed
        );
        // `returnData` hex spelling "error", a decoded echo of the word, an
        // empty `error` string and a null `revertReason`: all ordinary data.
        assert_eq!(
            classify_result(&serde_json::json!([{
                "calls": [
                    {"returnData": "0x6572726f72", "error": ""},
                    {"returnData": "execution succeeded, no error", "revertReason": null},
                ]
            }])),
            BundleSimAnswer::Passed
        );
        // A null result is not a bundle verdict, so it is no evidence at all.
        assert_eq!(
            classify_result(&serde_json::Value::Null),
            BundleSimAnswer::Unusable
        );
    }

    /// A container that reports no leg outcome is no verdict: an empty object,
    /// an empty array, a container of unrelated fields, or a leg list that is
    /// itself empty. Reading these as a pass would keep a false positive alive
    /// under structural parsing precisely where the shape is unreadable.
    #[test]
    fn an_empty_or_unrelated_result_carries_no_verdict() {
        for result in [
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!([{"calls": []}]),
            serde_json::json!({"0x1": {"calls": []}}),
            serde_json::json!({"stateBlockNumber": 1, "totalGasUsed": 21000}),
            serde_json::json!([[{"gasUsed": 21000, "status": "0x1"}]]),
        ] {
            assert_eq!(
                classify_result(&result),
                BundleSimAnswer::Unusable,
                "no leg outcome is reported here: {result}"
            );
        }
    }

    /// A leg that reports failure is the bundle reverting, at either documented
    /// nesting (reth's block list, the searcher docs' `calls`).
    #[test]
    fn a_reported_leg_failure_is_the_bundle_reverting() {
        // reth's measured revert shape.
        assert_eq!(
            classify_result(&serde_json::json!([[{"error": "execution reverted"}]])),
            BundleSimAnswer::Reverted
        );
        assert_eq!(
            classify_result(&serde_json::json!({
                "0x1": {"calls": [{"revertReason": "ERC20: transfer amount exceeds balance"}]}
            })),
            BundleSimAnswer::Reverted
        );
        assert_eq!(
            classify_result(&serde_json::json!([{"calls": [{"error": {"code": -32000}}]}])),
            BundleSimAnswer::Reverted,
            "an object-valued error field is still a report"
        );
    }

    /// Only the two shape codes license another envelope. A method-level EVM
    /// revert is the bundle's verdict (the envelope parsed far enough to run
    /// it), and a transport or unrelated RPC failure is the endpoint failing —
    /// never shape evidence.
    #[test]
    fn only_a_shape_refusal_licenses_another_envelope() {
        use degenbot_core::errors::ProviderError;

        let rpc = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };

        assert_eq!(
            classify_error(&rpc(-32601, "Method not found"), AttemptScope::Negotiation),
            BundleSimAnswer::ShapeRefused,
            "a method-missing endpoint is the negotiation candidate"
        );
        assert_eq!(
            classify_error(&rpc(-32602, "Invalid params"), AttemptScope::Negotiation),
            BundleSimAnswer::ShapeRefused,
            "reth's answer to the object shape"
        );
        assert_eq!(
            classify_error(&rpc(-32602, "Invalid params"), AttemptScope::Candidate),
            BundleSimAnswer::Unusable,
            "on a PROVEN envelope the params are this request's, so the shape stands"
        );
        assert_eq!(
            classify_error(&rpc(-32601, "Method not found"), AttemptScope::Candidate),
            BundleSimAnswer::ShapeRefused,
            "the method verdict is the endpoint's own, whichever question asked it"
        );
        assert_eq!(
            classify_error(
                &ProviderError::ExecutionReverted {
                    code: -32000,
                    message: "execution reverted".to_string(),
                },
                AttemptScope::Candidate
            ),
            BundleSimAnswer::Reverted,
            "a method-level revert is the bundle's failure, not a shape refusal"
        );
        assert_eq!(
            classify_error(&rpc(-32000, "nonce too low"), AttemptScope::Negotiation),
            BundleSimAnswer::Unusable
        );
        assert_eq!(
            classify_error(
                &ProviderError::Timeout {
                    message: "timed out".to_string(),
                },
                AttemptScope::Negotiation
            ),
            BundleSimAnswer::Unusable
        );
    }

    /// The cells the CONVERGENCE moved, pinned: the envelope question now reads
    /// the rpc seam's typed verdict, so a refusal that says the method itself is
    /// absent is shape evidence even when its code is not `-32601` — EIP-1474's
    /// `-32004` method-not-supported, and a code with no protocol disposition
    /// whose message names the method as missing. The request dispositions stay
    /// closed: `-32603` naming a missing method is that REQUEST's failure, never
    /// evidence about the envelope.
    #[test]
    fn the_envelope_question_reads_the_typed_method_verdict() {
        use degenbot_core::errors::ProviderError;

        let rpc = |code: i64, message: &str| ProviderError::RpcError {
            code,
            message: message.to_string(),
        };

        assert_eq!(
            classify_error(
                &rpc(-32004, "method not supported"),
                AttemptScope::Negotiation
            ),
            BundleSimAnswer::ShapeRefused,
            "EIP-1474's method-not-supported is the same refusal as method-not-found"
        );
        assert_eq!(
            classify_error(
                &rpc(-32000, "the method eth_callMany does not exist"),
                AttemptScope::Negotiation
            ),
            BundleSimAnswer::ShapeRefused,
            "a code with no disposition whose message names the method as missing              is the typed fallback's own reading, not a second classifier's"
        );
        assert_eq!(
            classify_error(
                &rpc(
                    -32603,
                    "internal error: the method eth_callMany does not exist"
                ),
                AttemptScope::Negotiation
            ),
            BundleSimAnswer::Unusable,
            "a request disposition is that request's failure, never envelope evidence"
        );
    }

    /// The negotiated doc shape costs ONE request per candidate: the second
    /// frame neither re-probes nor falls back.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_negotiated_doc_shape_costs_one_request_per_candidate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (provider, log) = gate_fixture(dir.path(), |_params| {
            Ok(serde_json::json!([[{"value": "0x"}]]))
        })
        .await;

        assert!(gate(&provider).await, "the first candidate passes");
        assert!(gate(&provider).await, "the second candidate passes");

        let requests = sent(&log);
        assert_eq!(requests.len(), 2, "one request per candidate: {requests:?}");
        assert!(
            requests.iter().all(is_doc_shape),
            "the doc shape is the memoized one: {requests:?}"
        );
    }

    /// reth: the object shape is refused once, then every candidate rides the
    /// list shape the endpoint proved it parses.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_reth_endpoint_is_probed_once_then_served_the_list_shape() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (provider, log) = gate_fixture(dir.path(), |params| {
            if is_doc_shape(params) {
                Err((-32602, "invalid type: map, expected a sequence".to_string()))
            } else {
                Ok(serde_json::json!([[{"value": "0x"}]]))
            }
        })
        .await;

        assert!(gate(&provider).await, "the first candidate passes");
        assert!(gate(&provider).await, "the second candidate passes");

        let requests = sent(&log);
        assert_eq!(
            requests.len(),
            3,
            "one refused object probe, then one list request per candidate: {requests:?}"
        );
        assert!(is_doc_shape(&requests[0]), "the probe leads: {requests:?}");
        assert!(
            is_mev_geth_shape(&requests[1]) && is_mev_geth_shape(&requests[2]),
            "both candidates ride the negotiated list shape: {requests:?}"
        );
    }

    /// A reverted bundle proves the envelope too: the endpoint parsed and ran
    /// it. The memo records that, so the next candidate is not re-probed — and
    /// the candidate still fails.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_reverted_bundle_proves_the_shape_and_is_not_re_probed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (provider, log) = gate_fixture(dir.path(), |_params| {
            Ok(serde_json::json!([[{"error": "execution reverted"}]]))
        })
        .await;

        assert!(!gate(&provider).await, "a reverted bundle never passes");
        assert!(!gate(&provider).await, "the second candidate reverts too");

        let requests = sent(&log);
        assert_eq!(
            requests.len(),
            2,
            "a revert is the bundle's verdict, not a shape refusal: {requests:?}"
        );
        assert!(
            requests.iter().all(is_doc_shape),
            "the revert proved the doc shape, so it is never re-probed: {requests:?}"
        );
    }

    /// An unrelated JSON-RPC error must not masquerade as a shape refusal: it
    /// fails closed on the FIRST request, with no fallback probe spent.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn an_unrelated_rpc_error_is_not_shape_evidence() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (provider, log) = gate_fixture(dir.path(), |_params| {
            Err((-32000, "nonce too low".to_string()))
        })
        .await;

        assert!(!gate(&provider).await, "the failure fails closed");

        let requests = sent(&log);
        assert_eq!(
            requests.len(),
            1,
            "an unrelated RPC error spends no fallback probe: {requests:?}"
        );
    }

    /// An endpoint that stops accepting the memoized envelope renegotiates once
    /// instead of dropping every candidate forever — and does not re-probe the
    /// shape that just refused this call.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_memoized_shape_the_endpoint_stops_accepting_is_renegotiated_once() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("temp dir");
        let stale = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stale);
        let (provider, log) = gate_fixture(dir.path(), move |params| {
            if is_doc_shape(params) && flag.load(Ordering::Relaxed) {
                Err((-32601, "Method not found".to_string()))
            } else {
                Ok(serde_json::json!([[{"value": "0x"}]]))
            }
        })
        .await;

        assert!(
            gate(&provider).await,
            "the doc shape admits the first frame"
        );
        stale.store(true, Ordering::Relaxed);
        assert!(
            gate(&provider).await,
            "the gate renegotiates rather than dropping every candidate forever"
        );

        let requests = sent(&log);
        assert_eq!(
            requests.len(),
            3,
            "the memoized request, the stale refusal, then the remaining envelope: {requests:?}"
        );
        assert!(is_doc_shape(&requests[0]), "{requests:?}");
        assert!(
            is_doc_shape(&requests[1]),
            "the stale probe is the memoized shape: {requests:?}"
        );
        assert!(
            is_mev_geth_shape(&requests[2]),
            "renegotiation tries the envelope not just refused: {requests:?}"
        );
    }

    /// Concurrent first frames negotiate ONCE: the second waits for the verdict
    /// and spends exactly one request on the negotiated shape.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn concurrent_first_frames_negotiate_once() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (provider, log) = gate_fixture(dir.path(), |params| {
            if is_doc_shape(params) {
                Err((-32601, "Method not found".to_string()))
            } else {
                Ok(serde_json::json!([[{"value": "0x"}]]))
            }
        })
        .await;

        let (first, second) = tokio::join!(gate(&provider), gate(&provider));
        assert!(first && second, "both candidates ride the negotiated shape");

        let requests = sent(&log);
        assert_eq!(
            requests
                .iter()
                .filter(|params| is_doc_shape(params))
                .count(),
            1,
            "one probe for the endpoint, not one per waiting frame: {requests:?}"
        );
        assert_eq!(
            requests.len(),
            3,
            "the single refused probe, then one list request per candidate: {requests:?}"
        );
    }
}
