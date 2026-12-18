//! The inline-sim hook seam.
//!
//! ADR-019 D7 keeps the engine free of strategy-simulation types — so the
//! inline simulation (run the per-path EVM sim inside the Rust
//! solver sandwich instead of the post-batch Python FFI round-trip) is
//! expressed as a **dependency inversion**: this crate defines the
//! [`InlineSimulator`] trait + the primitive payload struct
//! ([`SimulatedPathResult`]) and the engine exposes the construction-time
//! setter; `degenbot-python` installs the real implementation (a closure
//! over the `AlloyProvider` + session sim config + warm-code cache) at
//! engine construction, exactly mirroring the `set_result_channel`
//! plumbing.
//!
//! Every type here is PRIMITIVE (alloy `Address`/`U256`/`I256`/`B256`/`u64`/
//! `u128`, `Vec<u8>` calldata, plain rows, and `degenbot-execution`'s own
//! value rows): no `degenbot-arbitrage` or `degenbot-simulation` type appears
//! in this module, and the bot crate gains no dependency on either. A value the
//! engine records in one of those crates crosses as its mirror here.
//!
//! ## Parity with the FFI contract
//!
//! [`SimulatedPathResult`] carries, field-for-field, everything
//! `degenbot_arbitrage::SimResult` exposes through
//! `degenbot_batch_executor::assembly::join_sim_result` →
//! `SubmitCandidate`:
//!
//! | `SimResult` / `SubmitCandidate` | `SimulatedPathResult` |
//! |---|---|
//! | `path_id` | `path_id` |
//! | `gross_profit` | `gross_profit` |
//! | `net_profit` | `net_profit` |
//! | `gas_used` (UN-inflated; 1.5× at submit) | `gas_used` (same contract) |
//! | `priority_fee` | `priority_fee` |
//! | `base_fee_next` | `base_fee_next` |
//! | `execute_calldata` (`alloy Bytes`) | `execute_calldata: Vec<u8>` |
//! | `access_list` (`Option<AccessList>`) | `access_list: Option<Vec<AccessListRow>>` |
//! | `captured_swaps` (`Vec<CapturedSwap>`) | `captured_swaps: Vec<CapturedSwapRow>` |
//! | `hop_count` | `hop_count` |
//! | — (dispatch failures only) | `failure: Option<InlineSimFailure>` |
//!
//! ## The two sim arms, and why they can legitimately disagree
//!
//! Both arms simulate the same clamped path, but against DIFFERENT state
//! anchors — a contract, not folklore:
//!
//! | | inline arm (this seam) | FFI fan-out arm |
//! |---|---|---|
//! | state snapshot | `SimAnchorState` taken during the solve bin, at the block the solve priced | `SimAnchorState` taken LATER, on the fan-out's spawned task, at the dispatch block |
//! | block priority fees | `block_priority_fees: None` — the inline sim prices no market percentile | the dispatcher's `eth_feeHistory` ring, read at p10/p50 |
//! | anchor owner | the solve worker, before the bin hands off | `degenbot-batch-executor`'s session, after assembly |
//!
//! So a candidate the inline arm prices may meet a pool state that advanced
//! (or a fee the ring has since learned) by the time the fan-out would have
//! simulated it. Neither is wrong; they answer different questions. A degrade
//! is not one of these differences, and it is never a capability fact:
//! [`run_inline_sim`] counts it and stamps the span verdict, so an
//! un-simulated candidate is a named outcome on whichever arm it landed.
#[cfg(test)]
use crate::arb_engine::ArbitrageEngine;
#[cfg(test)]
use crate::arb_engine::BlockMetadata;
use alloy::primitives::{Address, B256, I256, U256};
use degenbot_pools::solve::{MixedPoolRef, SolvePathResult};
// the pipelined sim scheduler lives here beside `PendingSim` /
// `SimulatedPathResult`; it takes the cycle context from `solve_cycle` and
// owns the boot-refusal log latch.
use super::solve_cycle::SolveCycleShared;
use degenbot_core::op_error;
/// The cycle's inline-sim posture: the ONE value the walk's clamp/sim gates, the
/// admission floor's counting seam, and the delivery window's seam read.
///
/// The middle state is live, not a shape guard: the stance is a construction-time
/// engine value, while the hook starts `None` and is installed only from the
/// `PyO3` shell (`EngineStages::set_inline_simulator`), so a pure-Rust operator runs
/// every cycle with the stance on and no hook. In that state the walk still
/// clamps in the worker (the merge-site clamp moves off the merge), no sim can
/// land, and the delivery window owns the floor's count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineSimPosture {
    /// The stance is off: no worker clamp, no sim.
    Off,
    /// The stance is on and no hook is installed: clamp only.
    StanceWithoutHook,
    /// The stance is on and the hook is installed: clamp + inline sim.
    Armed,
}

impl InlineSimPosture {
    /// The one derivation: the stance and the hook's presence in, the posture
    /// out. Both inputs are engine instance values, so no process static can
    /// move this.
    pub(crate) const fn of_cycle(inline_sim_enabled: bool, hook_installed: bool) -> Self {
        match (inline_sim_enabled, hook_installed) {
            (false, _) => Self::Off,
            (true, false) => Self::StanceWithoutHook,
            (true, true) => Self::Armed,
        }
    }

    /// Whether the walk drives the merge-site clamp in the worker. `Off` leaves
    /// that finalization to the merge; both on-stance phases clamp in the walk.
    pub(crate) const fn drives_worker_clamp(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Whether a scheduled sim can land at all — only an installed hook answers.
    pub(crate) const fn schedules_sims(self) -> bool {
        matches!(self, Self::Armed)
    }
}
/// The engine → simulator request for ONE clamp-admitted path.
///
/// Primitive by design: `hops` are the to_solve-aligned
/// [`MixedPoolRef`]s straight from the engine's immutable
/// `path_pools` snapshot (`family` + `BotState` pool id + direction), the
/// amounts are the clamp-committed wei. The installed implementation
/// resolves pool identity (addresses/fees/hooks) from its own registry —
/// the same tables `PyBot::register_v*_pool` populated — so the engine
/// never handles pool-construction types it doesn't already own.
#[derive(Clone, Debug)]
pub struct InlineSimRequest {
    /// The path id (the engine's registered path identity).
    pub path_id: u64,
    /// One ref per hop, in path order (the clamp-admitted alignment).
    pub hops: Vec<MixedPoolRef>,
    /// The clamp-committed optimal input (wei) for hop 0.
    pub optimal_input: U256,
    /// The clamp-committed per-hop consumed inputs (wei), path order.
    pub consumed_inputs: Vec<U256>,
    /// The solver's per-hop outputs (wei), path order — the step outputs the
    /// encoder must feed forward.
    pub hop_outputs: Vec<U256>,
    /// The per-hop solve-time state nonces.
    pub state_nonces: Vec<u64>,
    // ---- The block env (the sim's `SimulateContext` primitives) ----
    /// The block to simulate against (the cycle's solve block — the
    /// head-anchored promoted block.
    pub sim_block: u64,
    /// The block timestamp (the pump's header; the default `1`
    /// timestamp forks Solidity-0.8 pair updates).
    pub block_timestamp: u64,
    /// The parent block's base fee + gas used/limit — the EIP-1559
    /// `next_base_fee` inputs (the worker's `BlockMetadata`). `base_fee
    /// None` (pre-EIP-1559) rides as `parent_base_fee = 0`.
    pub parent_base_fee: u64,
    pub parent_gas_used: u64,
    pub parent_gas_limit: u64,
}
/// One EIP-2930 access-list row (primitive mirror of `AccessListItem`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessListRow {
    /// The touched contract address.
    pub address: Address,
    /// The touched storage keys, in access order.
    pub storage_keys: Vec<U256>,
}
/// The swap-family tag of a captured swap, as a local primitive enum (the
/// `CapturedSwap` original lives in `degenbot-simulation` and is forbidden
/// here by ADR-019 D7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineSwapFamily {
    V2,
    V3,
    V4,
}
impl InlineSwapFamily {
    /// The registration family this captured swap belongs to.
    #[must_use]
    pub const fn registered_family(self) -> degenbot_pools::RegisteredPoolFamily {
        use degenbot_pools::RegisteredPoolFamily as Family;

        match self {
            Self::V2 => Family::V2,
            Self::V3 => Family::V3,
            Self::V4 => Family::V4,
        }
    }
    /// The internal family tag this capture spells — the registry's kebab
    /// vocabulary, the same spelling `degenbot-simulation`'s capture emits.
    #[must_use]
    pub const fn as_tag(self) -> &'static str {
        self.registered_family().tag()
    }
}
/// The post-swap concentrated-liquidity state a V3/V4 `Swap` event carries,
/// mirrored field-for-field from the sim's capture type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapturedSwapScalars {
    /// Post-swap `sqrtPriceX96`.
    pub sqrt_price_x96: U256,
    /// Post-swap active liquidity.
    pub liquidity: U256,
    /// Post-swap tick.
    pub tick: i32,
}

/// The post-swap state a family's `Swap` event states — the family tag that
/// keeps a V2 row from being read as carrying a price, liquidity, or tick it
/// never had. Mirrors `degenbot_simulation::PostSwapState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturedSwapState {
    /// The family's event states amounts only — no post-swap price, liquidity,
    /// or tick exists in the row.
    AmountsOnly,
    /// The family's event states the post-swap concentrated-liquidity state.
    Concentrated(CapturedSwapScalars),
}

impl CapturedSwapState {
    /// The post-swap scalars, or `None` when the family's event states none.
    #[must_use]
    pub const fn scalars(self) -> Option<CapturedSwapScalars> {
        match self {
            Self::AmountsOnly => None,
            Self::Concentrated(scalars) => Some(scalars),
        }
    }
}

/// Primitive mirror of `degenbot_simulation::CapturedSwap` — the swap events
/// the sim inspector decoded.
///
/// The two types cannot be merged (this crate must not depend on
/// `degenbot-simulation`), so the tie is MECHANICAL rather than a doc claim:
/// `degenbot-arbitrage/tests/captured_swap_mirror_parity.rs` builds one row of
/// each from one table and asserts field parity, including the family-tagged
/// post-swap state (`AmountsOnly` for V2, `Concentrated` for V3/V4). A field
/// added, renamed, or re-typed on either side fails there.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedSwapRow {
    /// The pool/PoolManager contract that emitted the event.
    pub emitter: Address,
    /// Which Uniswap family emitted the event.
    pub family: InlineSwapFamily,
    /// Amount of token0/currency0, signed in the emitting family's own
    /// perspective (V2/V4: the swapper's delta; V3: the POOL's delta). Which
    /// side the swapper received therefore differs per family — the capture's
    /// `output_amount`/`input_amount` own that rule and this row copies the
    /// pair verbatim rather than re-deriving it.
    pub amount0: I256,
    /// Amount of token1/currency1, signed in the emitting family's own
    /// perspective (see `amount0`).
    pub amount1: I256,
    /// The post-swap state the family's event states — absence is
    /// `CapturedSwapState::AmountsOnly`, never a minted zero measurement.
    pub state: CapturedSwapState,
}
/// Primitive mirror of `degenbot_arbitrage::RevertingFrame` — the failing
/// frame the engine attributed, carried across this seam field for field.
///
/// The mirror exists because this module holds no strategy-simulation type (see
/// the module doc) and the bot crate must not depend on `degenbot-arbitrage`,
/// which already depends on this crate. It is the same shape as
/// [`CapturedSwapRow`]: a plain row restating the engine type it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineRevertingFrame {
    /// The call-stack depth (1 = top-level `execute()`, 2 = first sub-call, …).
    pub depth: usize,
    /// The reverting/halting contract's address.
    pub target: Address,
    /// The first 4 bytes of the call's calldata (the Solidity selector).
    pub selector: [u8; 4],
    /// The V4 pool the frame's call names, when that call is a canonical
    /// `PoolManager.swap` — the `poolId` the manager indexes the pool under.
    pub pool_id: Option<B256>,
    /// The reverting frame's revert data (`0x` for a `Halt`).
    pub revert_data: Vec<u8>,
    /// The `classify_revert` label run on `revert_data`.
    pub label: String,
    /// Whether the frame was a clean `REVERT` or a hard `HALT` — the engine's
    /// own `outcome_kind` vocabulary, static by construction.
    pub outcome_kind: &'static str,
    /// Gas spent by the failing frame.
    pub gas_used: u64,
}
/// A failed inline simulation, rendered for the `[sim-fail]` rows.
/// `fail_index` is `Some(call idx)` when one specific simulated call
/// reverted; `revert_data` is the raw revert payload.
// Not `Eq`: the reverted-frame swap rows carry signed amounts (`CapturedSwapRow`
// is `PartialEq` only), the same standing as the capture mirrors beside it.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineSimFailure {
    /// The index of the failing call in the simulated call vector, when
    /// attributable to one call.
    pub fail_index: Option<usize>,
    /// The raw revert data bytes (empty for orchestration-only failures).
    pub revert_data: Vec<u8>,
    /// The bucket label for the `[sim] by reason` breakdown + the
    /// `[sim-fail]` render (the `fail_buckets` key parity).
    pub bucket: String,
    /// The failing frame the engine attributed to this failure — a traced
    /// inspector revert, or the seam's frame synthesized from the failing
    /// step's own identity.
    pub reverting_frame: Option<InlineRevertingFrame>,
    /// The typed capital-policy deficit when this failure is a zero-capital
    /// refusal — `asset` / `required` / `available` as data.
    pub zero_capital: Option<degenbot_execution::ZeroCapitalDeficit>,
    /// Every `log` hook firing the capture saw during `execute()` (ALL logs,
    /// incl. non-swap + reverted-frame), or `None` when no inspector ran: the
    /// seam capture has no hook to count, so the figure is absent rather than
    /// zero.
    pub log_hook_firings: Option<usize>,
    /// Swaps emitted inside REVERTED frames — preserved for the divergence
    /// diagnostic the EVM pops. `None` when the capture classified no frames at
    /// all (the seam mechanism); `Some` with no entries when an inspector
    /// classified frames and none reverted.
    pub reverted_swaps: Option<Vec<CapturedSwapRow>>,
    /// Compact per-frame summary of the full EVM call trace captured during
    /// `execute()` (`depth,target,selector,outcome_kind,gas_used`). `None` when
    /// the capture collected no trace at all (the seam mechanism), `Some` with
    /// no lines when every frame was still open when it ended.
    pub call_trace: Option<Vec<String>>,
}
/// The inline simulation result — THE primitive payload (module doc has the
/// field-parity table against `SimResult`/`SubmitCandidate`). `None` from
/// [`InlineSimulator::simulate_path`] = the path failed simulation without a
/// payload worth carrying (the entry is treated as sim-failed).
#[derive(Clone, Debug, PartialEq)]
pub struct SimulatedPathResult {
    /// The path id this payload belongs to.
    pub path_id: u64,
    /// Gross profit wei (C2 accounting — WETH + ETH + ERC-6909 deltas).
    pub gross_profit: U256,
    /// Net profit wei = `gross − gas·(base_fee_next + priority_fee)`.
    pub net_profit: U256,
    /// The simulate's `gasUsed` for `execute()`, UN-inflated (the 1.5×
    /// safety margin is applied at submit time — the `SimResult` contract).
    pub gas_used: u64,
    /// The priority fee the result was priced with: the deployment's own `FeePolicy` fee - the fixed floor by default, the strategy-computed market fee when the deployment selects `FeeSizing::MarketAware`.
    pub priority_fee: u128,
    /// The next block's base fee.
    pub base_fee_next: u128,
    /// The `execute()` calldata (selector + ABI-wrapped `(bytes, uint256)`).
    pub execute_calldata: Vec<u8>,
    /// The EIP-2930 access list for `execute()`, if any.
    pub access_list: Option<Vec<AccessListRow>>,
    /// The captured swap events (per-hop ground truth, inspector-decoded).
    pub captured_swaps: Vec<CapturedSwapRow>,
    /// The hop count (the caller's `path_info` reshape input).
    pub hop_count: usize,
    /// `Some` = the path failed simulation (`[sim-fail]` render through the
    /// payload). A failed payload carries no useful profit/gas values.
    pub failure: Option<InlineSimFailure>,
}
/// A scheduled-but-maybe-unfinished inline sim. The solve worker schedules
/// the eager EVM simulation and keeps walking paths; the receipt is polled
/// non-blockingly (delivery as soon as each sim lands) and joined at bin end.
#[must_use]
pub struct PendingSim {
    rx: std::sync::mpsc::Receiver<Option<SimulatedPathResult>>,
}
/// What one scheduled sim's receipt says when it settles — THE vocabulary the
/// poll and the join both report.
///
/// `Disconnected` is not `Completed(None)` by construction: a sim that RAN and
/// produced no payload answers the payload contract with `None`, while a unit
/// that dropped its sender before reporting answers nothing at all. Folding the
/// two together made a dead sim unit indistinguishable from a failed sim, and
/// left the poll reading "in flight" forever — nothing could ever arrive.
#[derive(Debug)]
pub(crate) enum SimReceipt {
    /// The sim finished. The inner `Option` is the payload contract: `None`
    /// means the sim RAN and produced no payload. (The `Box` keeps the verdict
    /// pointer-sized on the drain's hot path.)
    Completed(Option<Box<SimulatedPathResult>>),
    /// The receipt's sender dropped before sending: the sim's unit died, so
    /// there is no payload and none will arrive.
    Disconnected,
}
impl SimReceipt {
    /// The completed verdict for a receipt read.
    fn completed(payload: Option<SimulatedPathResult>) -> Self {
        Self::Completed(payload.map(Box::new))
    }
}
/// Poll verdict for a scheduled sim.
#[derive(Debug)]
pub(crate) enum SimPoll {
    /// The receipt settled: this is its verdict.
    Ready(SimReceipt),
    /// Nothing has arrived yet and the receipt is still connected.
    InFlight,
}
impl PendingSim {
    pub(crate) fn new(rx: std::sync::mpsc::Receiver<Option<SimulatedPathResult>>) -> Self {
        Self { rx }
    }
    /// Non-blocking poll. A dropped sender settles to
    /// [`SimReceipt::Disconnected`] instead of reading as "in flight": a receipt
    /// nobody will ever write to must conclude its parked outcome.
    pub(crate) fn try_result(&self) -> SimPoll {
        match self.rx.try_recv() {
            Ok(payload) => SimPoll::Ready(SimReceipt::completed(payload)),
            Err(std::sync::mpsc::TryRecvError::Empty) => SimPoll::InFlight,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                SimPoll::Ready(SimReceipt::Disconnected)
            }
        }
    }
    /// Blocking join (bin-tail collection): the receipt's verdict, with a
    /// dropped sender reported as [`SimReceipt::Disconnected`].
    pub(crate) fn result(self) -> SimReceipt {
        match self.rx.recv() {
            Ok(payload) => SimReceipt::completed(payload),
            Err(std::sync::mpsc::RecvError) => SimReceipt::Disconnected,
        }
    }
}
/// Why the inline-sim hook refused a composed path without producing a
/// payload. The trait returns this typed refusal, so the degrade reason is
/// the hook's actual cause rather than one collapsed constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineSimRefusal {
    /// A hop's pool was unregistered between solve and dispatch.
    UnregisteredPool,
    /// A solved amount did not fit the seam's u128 projection.
    ProjectionOverflow,
    /// The target `PoolManager` did not match the registered pool's manager.
    PoolManagerMismatch,
    /// Any other hook refusal (including an unencodable hop family).
    HookRefused,
}

impl InlineSimRefusal {
    /// The stable `simulate.error_reason` tag for this refusal cause.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::UnregisteredPool => "pool_not_registered",
            Self::ProjectionOverflow => "projection_overflow",
            Self::PoolManagerMismatch => "pool_manager_mismatch",
            Self::HookRefused => "hook_refused",
        }
    }
}

impl std::fmt::Display for InlineSimRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

/// The hook the outer driver installs (ADR-019 D7 dependency inversion).
/// `Send + Sync + 'static` so the engine can hold it as
/// `Arc<dyn InlineSimulator>` and call it from any solve/merge context.
pub trait InlineSimulator: Send + Sync + 'static {
    /// Simulate ONE clamp-admitted path. `Err` = refused without a payload
    /// (the entry's batch payload slot stays empty and the dispatch leaf falls
    /// back to the FFI sim path for that entry); the error names the cause.
    #[expect(clippy::missing_errors_doc)]
    fn simulate_path(
        &self,
        request: InlineSimRequest,
    ) -> Result<SimulatedPathResult, InlineSimRefusal>;
    /// Eagerly START the sim for ONE clamp-admitted path and return a
    /// receipt the worker polls/joins later. The
    /// default runs the synchronous [`InlineSimulator::simulate_path`]
    /// immediately and hands the finished value back through the receipt
    /// (stubs and sync-only hooks stay correct without threads); the
    /// production hook starts the sim on the dedicated runtime and only
    /// blocks when the receipt is collected.
    fn simulate_path_pipelined(
        &self,
        request: InlineSimRequest,
    ) -> std::sync::mpsc::Receiver<Option<SimulatedPathResult>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(self.simulate_path(request).ok());
        rx
    }
}
/// Build the primitive request one clamp-admitted path hands the installed
/// inline sim: the path's hops, the clamp-committed amounts and nonces from
/// `result`, and the cycle's block metadata.
pub(crate) fn build_inline_sim_request(
    ctx: &crate::arb_engine::solve_cycle::SolveCycleShared,
    idx: usize,
    pid: u64,
    result: &degenbot_pools::solve::SolvePathResult,
) -> InlineSimRequest {
    InlineSimRequest {
        path_id: pid,
        hops: std::clone::Clone::clone(&ctx.pool_refs[idx].pools),
        optimal_input: result.optimal_input,
        consumed_inputs: std::clone::Clone::clone(&result.consumed_inputs),
        hop_outputs: std::clone::Clone::clone(&result.hop_outputs),
        state_nonces: std::clone::Clone::clone(&result.state_nonces),
        sim_block: ctx.solve_block,
        block_timestamp: ctx.metadata.timestamp,
        // fact-fallback: a pre-London parent carries no base fee, and zero is the fee it charged
        parent_base_fee: ctx.metadata.base_fee_per_gas.unwrap_or(0),
        parent_gas_used: ctx.metadata.gas_used,
        parent_gas_limit: ctx.metadata.gas_limit,
    }
}

/// The `simulate.verdict` a DEGRADED sim records — never left empty, so a
/// degraded trace is distinguishable without arithmetic between two counters.
const DEGRADED_VERDICT: &str = "degraded";

/// Run one clamp-admitted path's sim under the ONE worker-inline span
/// (`degenbot.bundle.simulate`, explicitly parented — TLS re-entry
/// alone forked orphan roots on worker threads). The verdict records live here
/// (SIMSPANDUP): failure classification arrives via the seam's
/// `SimSpanVerdict` Drop; this function stamps the successful arm plus
/// `expected_profit`, and — since a refusal would otherwise leave BOTH
/// verdict fields empty — the degrade arm with [`DEGRADED_VERDICT`] and the
/// refusal's own [`InlineSimRefusal::reason`], counted once at the census
/// door. `None` = hook refusal with no payload.
pub(crate) fn run_inline_sim(
    sim: &std::sync::Arc<dyn InlineSimulator>,
    request: InlineSimRequest,
    expected_profit: alloy::primitives::U256,
    parent: tracing::Span,
) -> Option<SimulatedPathResult> {
    let span = tracing::info_span!(
        target: "degenbot::solver",
        parent: parent,
        "degenbot.bundle.simulate",
        sim.path = "worker_inline",
        path_id = request.path_id,
        sim_block = request.sim_block,
        simulate.verdict = tracing::field::Empty,
        simulate.expected_profit = tracing::field::Empty,
        simulate.error_reason = tracing::field::Empty,
    );
    let _enter = span.enter();
    // Candidate census for the inline arm: this seam is the ONE assembly every
    // clamp-admitted candidate's inline sim rides, so the count lands here
    // (`arm="inline"`) beside the fan-out's `arm="fanout"` batch sizes.
    crate::instruments::record(crate::instruments::CensusEvent::CandidatesEntered {
        n: 1,
        arm: "inline",
    });
    let outcome = sim.simulate_path(request);
    match &outcome {
        Ok(p) if p.failure.is_none() => {
            span.record("simulate.verdict", "profitable");
        }
        // A failed payload is a sim that RAN: its classification rides the
        // payload into the batch record's `SimulateVerdict`.
        Ok(_) => {}
        Err(refusal) => {
            span.record("simulate.verdict", DEGRADED_VERDICT);
            span.record("simulate.error_reason", refusal.reason());
            crate::instruments::record(crate::instruments::CensusEvent::InlineSimDegraded);
        }
    }
    span.record(
        "simulate.expected_profit",
        tracing::field::display(expected_profit),
    );
    outcome.ok()
}

/// One scheduled sim: the parked obligation whose record the sim concludes, plus
/// the receipt the worker polls/joins. The row's key IS the lane's
/// [`ParkedObligation`] witness, so an in-flight sim cannot exist without an
/// obligation parked on it — a refused park leaves no row at all.
#[derive(Default)]
pub(crate) struct PipelinedSims {
    pending: Vec<(crate::arb_engine::executor::ParkedObligation, PendingSim)>,
}
impl PipelinedSims {
    /// Schedule ONE sim for a parked path and hold its receipt, keyed by the
    /// witness the receipt will consume.
    ///
    /// `false` = no sim rides the item (stance or hook off, no pool ref for the
    /// bin, under the gas floor, a refused fleet boot): the caller concludes the
    /// parked obligation immediately instead of waiting on a receipt that can
    /// never arrive. A caller that could not park has nothing to hand this door,
    /// so no row can name an un-parked path.
    pub(crate) fn schedule_one(
        &mut self,
        ctx: &SolveCycleShared,
        idx: usize,
        pid: u64,
        result: &SolvePathResult,
        parent_span: &tracing::Span,
    ) -> bool {
        // No hook / clamp stance off: no sim can ever land, so the caller
        // must flush the item immediately (payload None) — otherwise the
        // held item would wait on a receipt that never exists.
        if !ctx.posture.schedules_sims() || idx >= ctx.pool_refs.len() {
            return false;
        }
        let Some(sim) = ctx.inline_sim.as_ref() else {
            return false;
        };
        // THE FLOOR at this seam: a clamp-committed result whose margin does not
        // cover its OWN measured execution gas at this block's base fee is not
        // worth a simulation. The floor is the delivery window's, applied
        // upstream — the same result, the same census it carries, the same base
        // fee — so this denies the sim, never the candidate's delivery: the
        // walk flushes the item with no payload and the window floors it again
        // for the batch (one decision, counted here; see
        // `arb_engine::admission_floor`).
        if !crate::arb_engine::admission_floor::admit_inline(
            pid,
            result,
            ctx.min_profit,
            ctx.metadata.base_fee_per_gas,
        ) {
            return false;
        }
        // The request is assembled here on the driver thread; the worker's sim
        // span is explicitly parented to the caller's span so nesting survives
        // the thread hop, and stays open until the sim completes.
        let request =
            crate::arb_engine::inline_sim::build_inline_sim_request(ctx, idx, pid, result);
        let sim = std::sync::Arc::clone(sim);
        let parent = parent_span.clone();
        let expected_profit = result.profit;
        // The sim EXECUTION body is stance-invariant: one span
        // (`degenbot.bundle.simulate`, explicitly parented under the
        // caller's span), one `simulate_path` call, the SIMSPANDUP verdict
        // records, and the receipt send.
        let (tx, rx) = std::sync::mpsc::channel();
        let run_sim_body = move || {
            let payload = crate::arb_engine::inline_sim::run_inline_sim(
                &sim,
                request,
                expected_profit,
                parent,
            );
            let _ = tx.send(payload);
        };
        // ADR-042 F4 (sole posture): the fleet is the sole executor
        // of inline sims — the request rides a pooled SimDriver unit
        // (dispatch lane 2: queued sims drain before new Solver intake;
        // cordon floors the sim intake and never cancels in-flight sims).
        // The seat pool is the budget's sim slot cap — the fleet-side bound
        // that replaced the SimSlots semaphore. Receipts ride the SAME
        // per-request channel, so the poll/join contract is untouched.
        // ADR-042 F4: submit through the pooled-executor seam — arb_engine
        // hosts TWO executor traits since the unified executor port: Executor (solve, bin-indexed)
        // and FleetIntake (pooled sim/intake, fire-and-dispatch). Pooled SimDriver
        // unit, lane-2 dispatch precedence; receipts stay on the caller's
        // per-request channel (unchanged contract).
        // a refused fleet boot surfaces the TYPED, sticky
        // BootError here — never a process abort, and never a submit into a
        // pipe that will not be drained. The walker's existing “no sim can
        // ever land” arm (the same one a missing hook/clamp takes above)
        // flushes the item immediately with a None payload: the outcome
        // ledger counts it, the caller never parks. The refusal logs ONCE
        // per process — every later dispatch re-derives the same sticky Err
        // from the materializer without spamming the per-block cadence.
        match crate::arb_engine::executor::global_sim_executor() {
            Ok(intake) => intake.spawn(Box::new(run_sim_body)),
            Err(err) => {
                if !ctx
                    .sim_boot_refusal_logged
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    op_error!(domain = solver, error = %err,
                        "sim dispatch skipped — the fleet boot was refused (typed); the item flushes un-simulated (None payload)"
                    );
                }
                return false;
            }
        }
        self.pending.push((
            crate::arb_engine::executor::ParkedObligation::of_path(pid),
            PendingSim::new(rx),
        ));
        true
    }
    /// Non-blocking sweep: hand back every sim that settled while the bin kept
    /// walking, each with the witness its receipt will consume. Every parked
    /// witness surfaces exactly once — a receipt whose sender dropped settles
    /// here as [`SimReceipt::Disconnected`] rather than staying parked on a
    /// write that can never arrive.
    pub(crate) fn drain_ready(
        &mut self,
    ) -> Vec<(crate::arb_engine::executor::ParkedObligation, SimReceipt)> {
        let mut ready = Vec::new();
        let mut still = Vec::with_capacity(self.pending.len());
        for (parked, ps) in self.pending.drain(..) {
            match ps.try_result() {
                SimPoll::Ready(receipt) => ready.push((parked, receipt)),
                SimPoll::InFlight => still.push((parked, ps)),
            }
        }
        self.pending = still;
        ready
    }
    /// Bin-tail join: block for every outstanding sim. Order preserved, and
    /// every parked witness comes back exactly once — the receipt read is
    /// total, so a sim whose unit died still yields its witness, carrying the
    /// [`SimReceipt::Disconnected`] cause rather than a payload-less `None`.
    pub(crate) fn join_all(
        self,
    ) -> impl Iterator<Item = (crate::arb_engine::executor::ParkedObligation, SimReceipt)> {
        self.pending
            .into_iter()
            .map(|(parked, p)| (parked, p.result()))
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}
#[cfg(test)]
mod inline_sim_tests {
    use super::*;
    use crate::arb_engine::admission_floor::AdmissionSeam;
    use crate::arb_engine::lifecycle::register_path;
    use crate::arb_engine::solve_cycle::SolveCycleShared;
    use crate::arb_engine::test_harness::metered;
    use alloy::primitives::U256;
    use degenbot_pools::solve::{HopType, PoolHop};
    use degenbot_pools::RegisterV4PoolParams;
    use hashbrown::HashMap;
    use parking_lot::Mutex;
    use std::sync::Arc;
    struct RecordingSim {
        requests: Mutex<Vec<InlineSimRequest>>,
        payload: SimulatedPathResult,
    }
    impl InlineSimulator for RecordingSim {
        fn simulate_path(
            &self,
            request: InlineSimRequest,
        ) -> Result<SimulatedPathResult, InlineSimRefusal> {
            self.requests.lock().push(request);
            let mut payload = self.payload.clone();
            payload.path_id = 42; // echo the engine's identity on return
            Ok(payload)
        }
    }
    #[expect(clippy::unwrap_used)]
    fn stub_payload() -> SimulatedPathResult {
        SimulatedPathResult {
            path_id: 0,
            gross_profit: U256::from(1_000u64),
            net_profit: U256::from(900u64),
            gas_used: 300_000,
            priority_fee: 2,
            base_fee_next: 30,
            execute_calldata: vec![0xab, 0x58, 0x98, 0xe8, 0x1, 0x2, 0x3],
            access_list: Some(vec![AccessListRow {
                address: Address::from([0x7au8; 20]),
                storage_keys: vec![U256::from(7u64)],
            }]),
            captured_swaps: vec![CapturedSwapRow {
                emitter: Address::from([0x11u8; 20]),
                family: InlineSwapFamily::V2,
                amount0: I256::try_from(-5_000_000_000i64).unwrap(),
                amount1: I256::try_from(4_900_000_000i64).unwrap(),
                state: CapturedSwapState::AmountsOnly,
            }],
            hop_count: 2,
            failure: None,
        }
    }
    #[expect(clippy::expect_used)]
    fn two_hop_engine() -> (ArbitrageEngine, u64) {
        use degenbot_pools::PoolTickCoverage;
        use degenbot_pools::TickInfo;
        let mut engine = ArbitrageEngine::new();
        let to_u112 = |v: u64| {
            (U256::from(v) * U256::from(10u64).pow(U256::from(18)))
                .to::<alloy::primitives::Uint<112, 2>>()
        };
        let v2 = engine.register_v2_pool(
            Address::from([0x11u8; 20]),
            to_u112(1_500),
            to_u112(20_000_000),
            997,
            1000,
        );
        let mut tick_data = HashMap::new();
        tick_data.insert(
            60,
            TickInfo {
                liquidity_gross: alloy::primitives::U128::from(300),
                liquidity_net: 150i128,
                block: 0,
            },
        );
        tick_data.insert(
            -60,
            TickInfo {
                liquidity_gross: alloy::primitives::U128::from(200),
                liquidity_net: -100i128,
                block: 0,
            },
        );
        let v4_id = engine
            .register_v4_pool(&RegisterV4PoolParams {
                pool_manager: Address::from([0x44u8; 20]),
                pool_id: [0xabu8; 32],
                pool_key: degenbot_pools::V4PoolKey {
                    currency0: Address::from([0x30u8; 20]),
                    currency1: Address::from([0x31u8; 20]),
                    fee: 500,
                    tick_spacing: 10,
                    hooks: Address::ZERO,
                },
                state_view: Address::ZERO,
                protocol_fee: 0,
                sqrt_price_x96: U256::from(1u128) << 96,
                liquidity: 1_000_000,
                tick: 0,
                tick_data,
                update_block: 0,
                tick_data_block: None,
                coverage: PoolTickCoverage::Tracked,
                fetcher: None,
                known_bitmap_words: Vec::new(),
            })
            .expect("V4 registration failed");
        let path_id = register_path(
            &mut engine,
            vec![
                PoolHop {
                    pool_id: v2,
                    zero_for_one: true,
                },
                PoolHop {
                    pool_id: v4_id,
                    zero_for_one: false,
                },
            ],
        )
        .expect("path registers");
        (engine, path_id)
    }
    fn admitted() -> SolvePathResult {
        SolvePathResult {
            optimal_input: U256::from(1_000_000_000u64),
            profit: U256::from(1_000u64),
            hop_outputs: vec![U256::from(900_000_000u64), U256::from(1_001_000_000_000u64)],
            consumed_inputs: vec![U256::from(1_000_000_000u64), U256::from(900_000_000u64)],
            state_nonces: vec![0, 0],
            solver_pool_states: Vec::new(),
            ..Default::default()
        }
    }
    #[test]
    #[expect(clippy::expect_used)]
    fn engine_calls_hook_with_aligned_primitive_request() {
        let (mut engine, path_id) = two_hop_engine();
        let sim = Arc::new(RecordingSim {
            requests: Mutex::new(Vec::new()),
            payload: stub_payload(),
        });
        engine.cycle.inline_sim = Some(sim.clone());
        let got = engine
            .cycle
            .inline_simulate(path_id, &engine.registry, &admitted(), &metered())
            .expect("hook returns the payload");
        // The request the engine built: hops in path order, engine-native
        // primitives only.
        let reqs = sim.requests.lock();
        assert_eq!(reqs.len(), 1, "one request per admitted path");
        let req = &reqs[0];
        assert_eq!(req.path_id, path_id);
        assert_eq!(req.hops.len(), 2, "one ref per hop");
        assert_eq!(req.hops[0].hop_type, HopType::V2);
        assert!(req.hops[0].zero_for_one);
        assert_eq!(req.hops[1].hop_type, HopType::V4);
        assert!(!req.hops[1].zero_for_one);
        assert_eq!(
            req.optimal_input,
            U256::from(1_000_000_000u64),
            "clamp-committed optimal input passed through"
        );
        assert_eq!(req.consumed_inputs.len(), 2, "per-hop consumed inputs");
        // The payload round-trips untouched (field parity — module doc table).
        assert_eq!(got.execute_calldata, stub_payload().execute_calldata);
        assert_eq!(got.gross_profit, U256::from(1_000u64));
        assert_eq!(got.net_profit, U256::from(900u64));
        assert_eq!(got.gas_used, 300_000);
        assert_eq!(got.access_list.as_ref().map(Vec::len), Some(1));
        assert_eq!(got.captured_swaps.len(), 1);
        assert_eq!(got.hop_count, 2);
        assert!(got.failure.is_none());
    }
    // ------------------------------------------------------------------
    // THE INLINE ADMISSION FLOOR at this seam: a clamp-committed result the
    // gas floor excludes earns no simulation, and an admitted one keeps the
    // untouched pacing/receipt contract downstream of the guard.
    // ------------------------------------------------------------------

    /// The anchor block the corpus floor was measured at (26,335,759): its own
    /// base fee, the figure the live parity rig prices the corpus with.
    const ANCHOR_BASE_FEE: u64 = 175_374_373;

    /// A block base fee the two-V2-leg fixture floor is priced at in the seam
    /// tests (an ordinary mainnet fee, chosen so the floor sits well above the
    /// fixture margins).
    const SEAM_BASE_FEE: u64 = 12_000_000_000;

    /// The phantom corpus's closed-loop candidate margins (wei): 1.0e12 …
    /// 2.4e12, the range `docs/gas-estimation.md` §Verification on the corpus
    /// reports as 6 of 6 floored at the anchor block's base fee.
    const PHANTOM_MARGINS_WEI: [u64; 6] = [
        1_000_000_000_000,
        1_200_000_000_000,
        1_400_000_000_000,
        1_600_000_000_000,
        2_000_000_000_000,
        2_400_000_000_000,
    ];

    /// Install this process's sim boot stamp (the fixture the fleet stance
    /// tests use), so `schedule_one`'s production intake RESOLVES instead of
    /// refusing: a refused boot flushes the item un-simulated, which would make
    /// a scheduling assertion vacuous.
    #[expect(
        clippy::expect_used,
        reason = "the fixture installs this process's own boot, so a divergent ride here is the fixture's own bug"
    )]
    fn install_sim_boot() {
        let slot = crate::arb_engine::fleet_boot::FleetBootRegistry::process().sim();
        // Always validate/install this fixture's boot: an earlier sibling test
        // installing the SAME config rides it, while a divergent installed boot
        // fails the fixture loudly instead of leaving its assertions vacuous.
        slot.install(crate::arb_engine::boot_stamp::BootStamp::of(
            degenbot_workers::dispatcher::FleetBoot::from_config(
                degenbot_substrate::stance::config(),
            )
            .expect("quota detection in the sim test fixture"),
        ))
        .expect("the fixture's boot rides this process's own fleet boot");
    }

    /// The seam's cycle context: four registered paths of `hops` hops each, the
    /// walk's inline stance ARMED, the installed hook, and the block's base fee.
    #[expect(clippy::expect_used)]
    fn seam_ctx(
        sim: Arc<dyn InlineSimulator>,
        hops: usize,
        base_fee_per_gas: u64,
    ) -> Arc<SolveCycleShared> {
        let pool_refs: Vec<Arc<degenbot_pools::solve::MixedPath>> = (0..4)
            .map(|_| {
                Arc::new(degenbot_pools::solve::MixedPath {
                    pools: (0..hops)
                        .map(|i| degenbot_pools::solve::MixedPoolRef {
                            hop_type: HopType::V3,
                            pool_key: u64::try_from(i).expect("fixture hop"),
                            zero_for_one: i % 2 == 0,
                        })
                        .collect(),
                })
            })
            .collect();
        Arc::new(SolveCycleShared::for_test(
            42,
            BlockMetadata {
                base_fee_per_gas: Some(base_fee_per_gas),
                ..BlockMetadata::default()
            },
            Arc::new(degenbot_substrate::state_lock::StateLock::new(
                degenbot_substrate::BotState::new(),
            )),
            pool_refs,
            true,
            Some(sim),
        ))
    }

    /// The posture is ONE value: the walk's clamp, the sim scheduler and the
    /// admission floor's counting seam all read it, so no second derivation can
    /// disagree about whether this cycle is armed.
    #[test]
    fn posture_is_one_derivation_for_walk_window_and_merge() {
        for (stance, hook, expected, clamps, schedules, seam) in [
            (
                false,
                false,
                InlineSimPosture::Off,
                false,
                false,
                AdmissionSeam::DeliveryWindow,
            ),
            (
                false,
                true,
                InlineSimPosture::Off,
                false,
                false,
                AdmissionSeam::DeliveryWindow,
            ),
            (
                true,
                false,
                InlineSimPosture::StanceWithoutHook,
                true,
                false,
                AdmissionSeam::DeliveryWindow,
            ),
            (
                true,
                true,
                InlineSimPosture::Armed,
                true,
                true,
                AdmissionSeam::InlineSim,
            ),
        ] {
            let ctx = posture_ctx(stance, hook);
            assert_eq!(
                ctx.posture, expected,
                "the cycle seam derives the posture from the stance and the hook"
            );
            assert_eq!(ctx.posture, InlineSimPosture::of_cycle(stance, hook));
            assert_eq!(ctx.posture.drives_worker_clamp(), clamps);
            assert_eq!(ctx.posture.schedules_sims(), schedules);
            assert_eq!(
                AdmissionSeam::of_cycle(ctx.posture),
                seam,
                "the counting seam is a projection of the same value"
            );
        }
    }

    /// The middle state is live for a pure-Rust operator: stance on, hook not
    /// installed. The walk still clamps in the worker, no sim can land (the item
    /// is flushed with no payload instead of parking on a receipt that can never
    /// exist), and the delivery window owns the floor's count.
    #[test]
    fn stance_without_hook_counts_at_the_window_not_the_walk() {
        let ctx = posture_ctx(true, false);
        assert_eq!(ctx.posture, InlineSimPosture::StanceWithoutHook);
        assert!(
            ctx.posture.drives_worker_clamp(),
            "the clamp still runs in the worker"
        );
        assert!(
            !ctx.posture.schedules_sims(),
            "no hook is installed, so no sim can answer"
        );
        let seam = AdmissionSeam::of_cycle(ctx.posture);
        assert_eq!(
            seam,
            AdmissionSeam::DeliveryWindow,
            "the window is the only gate that runs"
        );
        assert!(
            seam.owns_count_at(AdmissionSeam::DeliveryWindow),
            "and it counts its own suppression"
        );
        let mut pending = PipelinedSims::default();
        assert!(
            !schedule(
                &ctx,
                &mut pending,
                0,
                7,
                &priced_result(2, U256::from(u128::MAX)),
            ),
            "a stance without a hook schedules nothing"
        );
        assert!(pending.is_empty(), "nothing is parked on a receipt");
    }

    /// The install is the only transition into the armed phase, and it cannot be
    /// undone: the hook field's sole writer is `set_inline_simulator` (a
    /// construction-time install), so the posture never leaves `Armed` again.
    #[test]
    fn posture_never_changes_after_install() {
        let mut engine = ArbitrageEngine::new();
        engine.cycle.inline_sim_enabled = true;
        assert_eq!(
            engine.cycle.inline_sim_posture(),
            InlineSimPosture::StanceWithoutHook,
            "the stance is on and no hook has been installed yet"
        );
        let hook: Arc<dyn InlineSimulator> = recording_sim();
        engine.cycle.inline_sim = Some(hook);
        assert_eq!(engine.cycle.inline_sim_posture(), InlineSimPosture::Armed);
        let second: Arc<dyn InlineSimulator> = recording_sim();
        engine.cycle.inline_sim = Some(second);
        assert_eq!(
            engine.cycle.inline_sim_posture(),
            InlineSimPosture::Armed,
            "the armed phase is absorbing"
        );
    }

    /// A cycle-seam context with the given stance and hook presence, one
    /// two-hop path so a sim gate is decided by the posture and not by an empty
    /// pool list.
    fn posture_ctx(stance: bool, hook: bool) -> Arc<SolveCycleShared> {
        let hook: Option<Arc<dyn InlineSimulator>> =
            if hook { Some(recording_sim()) } else { None };
        Arc::new(SolveCycleShared::for_test(
            42,
            BlockMetadata {
                base_fee_per_gas: Some(SEAM_BASE_FEE),
                ..BlockMetadata::default()
            },
            Arc::new(degenbot_substrate::state_lock::StateLock::new(
                degenbot_substrate::BotState::new(),
            )),
            vec![Arc::new(degenbot_pools::solve::MixedPath {
                pools: vec![
                    degenbot_pools::solve::MixedPoolRef {
                        hop_type: HopType::V2,
                        pool_key: 1,
                        zero_for_one: true,
                    },
                    degenbot_pools::solve::MixedPoolRef {
                        hop_type: HopType::V2,
                        pool_key: 2,
                        zero_for_one: false,
                    },
                ],
            })],
            stance,
            hook,
        ))
    }

    /// A lane over `pids` with an inert pipe: the tail-join test reads the
    /// concluded records back off the receiver.
    fn lane_over(
        pids: Vec<u64>,
    ) -> (
        crate::arb_engine::executor::SolveLane,
        std::sync::mpsc::Receiver<crate::arb_engine::executor::LaneOutcome>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            crate::arb_engine::executor::SolveLane::new(5, 2, pids, tx, None, None),
            rx,
        )
    }

    /// A clamp-committed outcome for `pid` (the walk stamps this from the
    /// worker clamp; the obligation tests only need the identity).
    fn outcome(pid: u64) -> crate::arb_engine::executor::SolveOutcome {
        crate::arb_engine::executor::SolveOutcome {
            pid,
            clamp: crate::arb_engine::executor::SolveClamp::finalized_for_test(
                SolvePathResult::default(),
            ),
            payload: None,
            anchor: crate::bot_core::solve_anchor::SolveAnchor::at(42),
            metadata: metered(),
            cycle_seq: 1,
            update_stamp: Vec::new(),
            solve_span: tracing::Span::none(),
        }
    }

    /// The tail join is total and the witness is the only way to conclude a
    /// parked obligation: every parked sim comes back exactly once with the
    /// witness its receipt consumes, so the bin's tail leaves no path stranded.
    #[test]
    fn tail_join_concludes_every_parked_sim_once() {
        install_sim_boot();
        let sim = recording_sim();
        let ctx = seam_ctx(sim.clone(), 2, SEAM_BASE_FEE);
        let floor = priced_floor(2, SEAM_BASE_FEE);
        let candidate = priced_result(2, floor + U256::ONE);
        let (mut lane, rx) = lane_over(vec![7, 8]);
        let mut pending = PipelinedSims::default();

        assert!(lane.park(outcome(7)).is_ok(), "path 7 parks on its sim");
        assert!(schedule(&ctx, &mut pending, 0, 7, &candidate));
        assert!(lane.park(outcome(8)).is_ok(), "path 8 parks on its sim");
        assert!(schedule(&ctx, &mut pending, 0, 8, &candidate));
        assert_eq!(lane.parked(), 2, "both outcomes are parked on their sims");

        let joined: Vec<_> = pending.join_all().collect();
        assert_eq!(joined.len(), 2, "every in-flight sim comes back");
        for (parked, receipt) in joined {
            let payload = completed_payload(receipt);
            assert!(payload.is_some(), "the hook answered every admitted sim");
            assert!(
                lane.receipt(parked, payload).is_ok(),
                "each witness concludes its own parked obligation"
            );
        }
        assert_eq!(
            lane.parked(),
            0,
            "no path is left parked after the tail join"
        );
        assert!(
            lane.owed().is_empty(),
            "every obligation concluded exactly once"
        );
        drop(lane);
        let pids: Vec<u64> = rx.into_iter().map(|record| record.pid()).collect();
        assert_eq!(pids, vec![7, 8], "one record per submitted path");
        assert_eq!(sim.requests.lock().len(), 2, "one sim per parked path");
    }
    /// A sim unit that dies before it can report (its sender drops un-sent) is
    /// a NAMED disconnect on BOTH doors. The two collapses this pins: the poll
    /// said "still in flight" forever (nothing would ever arrive, so a drained
    /// row could never conclude), and the join answered a payload-less `None` —
    /// the same value a sim that RAN and failed returns, so a dead unit was
    /// indistinguishable from a failed sim.
    #[test]
    fn a_dropped_sender_is_a_named_disconnect_on_both_the_poll_and_the_join() {
        // The poll: a dead receipt is never "in flight".
        let (tx, rx) = std::sync::mpsc::channel::<Option<SimulatedPathResult>>();
        drop(tx);
        let polled = PendingSim::new(rx).try_result();
        assert!(
            matches!(polled, SimPoll::Ready(SimReceipt::Disconnected)),
            "a dead receipt is a named disconnect, never 'still in flight' — nothing will ever \
             arrive; got {polled:?}"
        );

        // The drain: the dead receipt leaves the pipeline (concluded once)
        // instead of staying parked on a receipt that can never arrive.
        let mut pending = PipelinedSims::default();
        let (tx, rx) = std::sync::mpsc::channel::<Option<SimulatedPathResult>>();
        drop(tx);
        pending.pending.push((
            crate::arb_engine::executor::ParkedObligation::of_path(11),
            PendingSim::new(rx),
        ));
        let drained = pending.drain_ready();
        assert_eq!(
            drained.len(),
            1,
            "a dead receipt concludes instead of staying parked"
        );
        assert_eq!(drained[0].0.path_id(), 11);
        assert!(
            matches!(drained[0].1, SimReceipt::Disconnected),
            "the drain hands back the named cause; got {:?}",
            drained[0].1
        );
        assert!(
            pending.is_empty(),
            "no parked outcome survives a dead receipt"
        );

        // The tail join: the same cause, never a bare 'None'.
        let mut pending = PipelinedSims::default();
        let (tx, rx) = std::sync::mpsc::channel::<Option<SimulatedPathResult>>();
        drop(tx);
        pending.pending.push((
            crate::arb_engine::executor::ParkedObligation::of_path(12),
            PendingSim::new(rx),
        ));
        let joined: Vec<_> = pending.join_all().collect();
        assert_eq!(joined.len(), 1, "the join is total");
        assert_eq!(joined[0].0.path_id(), 12);
        assert!(
            matches!(joined[0].1, SimReceipt::Disconnected),
            "the tail join must surface the disconnected cause, not a payload-less None; got {:?}",
            joined[0].1
        );
    }

    /// The payload a COMPLETED receipt carries. The fixture's sim units always
    /// report, so a disconnected receipt here is a broken fixture, not an outcome.
    #[expect(clippy::panic)]
    fn completed_payload(receipt: SimReceipt) -> Option<SimulatedPathResult> {
        match receipt {
            SimReceipt::Completed(payload) => payload.map(|boxed| *boxed),
            SimReceipt::Disconnected => panic!("the fixture's sim units always report"),
        }
    }

    /// A clamp-committed result carrying the census the floor prices: `hops`
    /// flat V2 legs and the given margin.
    fn priced_result(hops: usize, profit: U256) -> SolvePathResult {
        SolvePathResult {
            optimal_input: U256::from(1_000_000_000u64),
            profit,
            hop_outputs: vec![U256::from(1u64); hops],
            consumed_inputs: vec![U256::from(1u64); hops],
            state_nonces: vec![0; hops],
            gas_hops: vec![degenbot_pools::solve::HopGasProfile::V2; hops],
            ..Default::default()
        }
    }

    /// Schedule through the production door for `pid`: these tests exercise the
    /// scheduler, not the lane, so the pending row mints its own row key. `false`
    /// reads as "no sim rides this item", which is what the walk concludes
    /// immediately with the witness it parked.
    fn schedule(
        ctx: &Arc<SolveCycleShared>,
        pending: &mut PipelinedSims,
        idx: usize,
        pid: u64,
        result: &SolvePathResult,
    ) -> bool {
        pending.schedule_one(ctx, idx, pid, result, &tracing::Span::none())
    }

    #[expect(clippy::expect_used)]
    fn priced_floor(hops: usize, base_fee_per_gas: u64) -> U256 {
        degenbot_pools::solve::path_gas_floor_wei(
            &priced_result(hops, U256::ZERO),
            u128::from(base_fee_per_gas),
        )
        .expect("a V2-only path is priced")
    }

    fn recording_sim() -> Arc<RecordingSim> {
        Arc::new(RecordingSim {
            requests: Mutex::new(Vec::new()),
            payload: stub_payload(),
        })
    }

    /// A clamp-committed result whose margin cannot pay its own measured
    /// execution gas at this block's base fee is NOT scheduled for an inline
    /// sim: nothing is dispatched, nothing parks on a receipt, and the hook
    /// never runs (the walk flushes the item with no payload — the candidate
    /// still flows to delivery).
    #[test]
    fn a_below_floor_candidate_is_not_scheduled_for_an_inline_sim() {
        let sim = recording_sim();
        let ctx = seam_ctx(sim.clone(), 2, SEAM_BASE_FEE);
        let floor = priced_floor(2, SEAM_BASE_FEE);
        let below_floor = priced_result(2, floor / U256::from(2u64));
        let mut pending = PipelinedSims::default();
        assert!(
            !schedule(&ctx, &mut pending, 0, 7, &below_floor),
            "a sub-gas candidate earns no simulation"
        );
        assert!(pending.is_empty(), "nothing is parked on a receipt");
        assert!(
            sim.requests.lock().is_empty(),
            "the hook never ran for a floored candidate"
        );
    }

    /// The same guard at the boundary: a margin exactly ON the floor is
    /// excluded (the min bound stays strict), one wei over is scheduled — and
    /// the admitted candidate keeps the untouched contract (one receipt, the
    /// request's own pid, a payload).
    #[test]
    #[expect(clippy::expect_used)]
    fn an_above_floor_candidate_still_schedules() {
        install_sim_boot();
        let sim = recording_sim();
        let ctx = seam_ctx(sim.clone(), 2, SEAM_BASE_FEE);
        let floor = priced_floor(2, SEAM_BASE_FEE);
        let mut pending = PipelinedSims::default();
        assert!(
            !schedule(&ctx, &mut pending, 0, 7, &priced_result(2, floor)),
            "a margin exactly ON the floor is excluded"
        );
        assert!(pending.is_empty());
        assert!(schedule(
            &ctx,
            &mut pending,
            0,
            8,
            &priced_result(2, floor + U256::ONE),
        ));
        assert!(!pending.is_empty(), "the admitted sim is in flight");
        let joined: Vec<_> = pending.join_all().collect();
        assert_eq!(joined.len(), 1, "one receipt per admitted candidate");
        let (parked, receipt) = joined.into_iter().next().expect("one receipt");
        assert_eq!(parked.path_id(), 8, "the receipt carries its request's pid");
        assert!(
            completed_payload(receipt).is_some(),
            "the admitted sim returned a payload"
        );
        assert_eq!(
            sim.requests.lock().len(),
            1,
            "exactly the admitted candidate rode a sim"
        );
    }

    /// A result the model cannot price (no hop projection — a family with no
    /// measured coefficient row, or a hand-built result) keeps the pre-existing
    /// static window: no floor is better than an invented one, so it schedules.
    #[test]
    fn an_unpriceable_candidate_still_schedules() {
        install_sim_boot();
        let sim = recording_sim();
        let ctx = seam_ctx(sim.clone(), 2, 30_000_000_000);
        let unpriced = SolvePathResult {
            optimal_input: U256::from(1_000_000_000u64),
            profit: U256::from(1u64),
            hop_outputs: vec![U256::from(1u64); 2],
            consumed_inputs: vec![U256::from(1u64); 2],
            state_nonces: vec![0; 2],
            ..Default::default()
        };
        assert_eq!(
            unpriced.gas_hops,
            [] as [degenbot_pools::solve::HopGasProfile; 0]
        );
        let mut pending = PipelinedSims::default();
        assert!(
            schedule(&ctx, &mut pending, 0, 9, &unpriced),
            "an unpriced candidate is admitted on the static window alone"
        );
        let joined: Vec<_> = pending.join_all().collect();
        assert_eq!(joined.len(), 1);
        assert_eq!(sim.requests.lock().len(), 1);
    }

    /// The corpus at the scheduling seam: every closed-loop phantom candidate
    /// (margins 1.0e12 … 2.4e12 wei) sits under the three-hop floor at the
    /// anchor block's base fee, so not one of them reaches the pipeline — while
    /// a leg whose margin covers its own gas (the profitable class the corpus
    /// rig admits) does.
    #[test]
    #[expect(clippy::expect_used)]
    fn the_phantom_corpus_never_reaches_the_inline_pipeline() {
        install_sim_boot();
        let sim = recording_sim();
        let ctx = seam_ctx(sim.clone(), 3, ANCHOR_BASE_FEE);
        let floor = priced_floor(3, ANCHOR_BASE_FEE);
        let mut pending = PipelinedSims::default();
        for (idx, margin) in PHANTOM_MARGINS_WEI.iter().enumerate() {
            let candidate = priced_result(3, U256::from(*margin));
            assert!(
                U256::from(*margin) < floor,
                "corpus margin {margin} wei must sit under the anchor floor {floor}"
            );
            assert!(
                !schedule(
                    &ctx,
                    &mut pending,
                    0,
                    u64::try_from(idx).expect("fixture pid"),
                    &candidate,
                ),
                "corpus candidate {idx} (margin {margin} wei) must not schedule"
            );
        }
        assert!(pending.is_empty(), "no phantom sim is in flight");
        assert!(
            sim.requests.lock().is_empty(),
            "not one phantom simulation ran"
        );

        // The profitable class: a single-hop leg (the corpus's REN leg rows are
        // single-hop, and the live rig prices each one against its measured
        // gas) whose margin clears the floor is scheduled.
        let leg_floor = priced_floor(1, ANCHOR_BASE_FEE);
        assert!(
            schedule(
                &ctx,
                &mut pending,
                1,
                100,
                &priced_result(1, leg_floor + U256::ONE),
            ),
            "a leg that pays its own gas is scheduled"
        );
        let joined: Vec<_> = pending.join_all().collect();
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].0.path_id(), 100);
        assert_eq!(sim.requests.lock().len(), 1, "only the profitable leg ran");
    }

    #[test]
    fn no_hook_or_unknown_path_is_none() {
        let (engine, path_id) = two_hop_engine();
        assert!(
            engine
                .cycle
                .inline_simulate(path_id, &engine.registry, &admitted(), &metered(),)
                .is_none(),
            "no hook installed → None"
        );
        let mut engine2 = engine;
        engine2.cycle.inline_sim = Some(Arc::new(RecordingSim {
            requests: Mutex::new(Vec::new()),
            payload: stub_payload(),
        }));
        assert!(
            engine2
                .cycle
                .inline_simulate(99_999, &engine2.registry, &admitted(), &metered(),)
                .is_none(),
            "unknown path → None (no request built)"
        );
    }

    // ------------------------------------------------------------------
    // THE DEGRADE CENSUS: a hook that produces no payload is a NAMED
    // outcome, never the silent gap between `candidates_found{arm="inline"}`
    // and the verdict counters.
    // ------------------------------------------------------------------

    /// The degenerate hook the degrade contract needs a producer for: it
    /// refuses every request.
    struct DegradingSim;

    impl InlineSimulator for DegradingSim {
        fn simulate_path(
            &self,
            _request: InlineSimRequest,
        ) -> Result<SimulatedPathResult, InlineSimRefusal> {
            Err(InlineSimRefusal::HookRefused)
        }
    }

    /// A refusing hook whose refusal names a specific cause.
    struct TypedRefusingSim(InlineSimRefusal);

    impl InlineSimulator for TypedRefusingSim {
        fn simulate_path(
            &self,
            _request: InlineSimRequest,
        ) -> Result<SimulatedPathResult, InlineSimRefusal> {
            Err(self.0)
        }
    }

    #[test]
    fn a_typed_sim_refusal_carries_its_own_reason() {
        let reasons = [
            (InlineSimRefusal::UnregisteredPool, "pool_not_registered"),
            (InlineSimRefusal::ProjectionOverflow, "projection_overflow"),
            (
                InlineSimRefusal::PoolManagerMismatch,
                "pool_manager_mismatch",
            ),
            (InlineSimRefusal::HookRefused, "hook_refused"),
        ];
        let all: std::collections::HashSet<_> = reasons.iter().map(|(r, _)| r.reason()).collect();
        assert_eq!(all.len(), reasons.len(), "each cause has a distinct tag");
        for (refusal, expected) in reasons {
            assert_eq!(refusal.reason(), expected);
        }
        let sim: Arc<dyn InlineSimulator> =
            Arc::new(TypedRefusingSim(InlineSimRefusal::ProjectionOverflow));
        let payload = run_inline_sim(
            &sim,
            request_over(vec![mixed_hop(HopType::V2), mixed_hop(HopType::V4)]),
            U256::from(1_000u64),
            tracing::Span::none(),
        );
        assert!(payload.is_none());
    }

    fn mixed_hop(hop_type: HopType) -> MixedPoolRef {
        MixedPoolRef {
            hop_type,
            pool_key: 1,
            zero_for_one: true,
        }
    }

    /// One clamp-admitted request over the given hop families.
    fn request_over(hops: Vec<MixedPoolRef>) -> InlineSimRequest {
        InlineSimRequest {
            path_id: 7,
            hops,
            optimal_input: U256::from(1_000u64),
            consumed_inputs: vec![U256::from(1_000u64)],
            hop_outputs: vec![U256::from(1_010u64)],
            state_nonces: vec![0],
            sim_block: 100,
            block_timestamp: 1,
            parent_base_fee: 1,
            parent_gas_used: 0,
            parent_gas_limit: 30_000_000,
        }
    }

    /// A hook that returns no payload is ONE census fact, with no class
    /// beside it: admission refuses every route no command arm can compose, so
    /// the seam has no second no-payload outcome to name (ADR-107 D8). The
    /// counter is what an operator reads instead of subtracting the verdict
    /// counters from the candidate count.
    #[test]
    fn a_degraded_sim_is_one_census_fact() {
        // The probe is thread-local and per-test: clear anything an earlier
        // observation on this thread left behind.
        let _ = crate::census::test_probe::take();
        let sim: Arc<dyn InlineSimulator> = Arc::new(DegradingSim);

        let payload = run_inline_sim(
            &sim,
            request_over(vec![mixed_hop(HopType::V2), mixed_hop(HopType::V3)]),
            U256::from(1_000u64),
            tracing::Span::none(),
        );

        assert!(payload.is_none(), "the refusing hook produces no payload");
        let degraded = crate::census::test_probe::take()
            .into_iter()
            .filter(|event| matches!(event, crate::instruments::CensusEvent::InlineSimDegraded))
            .count();
        assert_eq!(degraded, 1, "one degraded sim, one census fact");
    }

    /// The degraded span is self-describing: the verdict says `degraded` and
    /// the reason names the class, so one trace answers it without comparing
    /// two counters.
    #[cfg(feature = "otel")]
    #[test]
    #[expect(clippy::expect_used)]
    fn a_degraded_sim_stamps_the_span_verdict() {
        use opentelemetry_sdk::trace::InMemorySpanExporter;
        use tracing_subscriber::layer::SubscriberExt;

        let exporter = InMemorySpanExporter::default();
        let (provider, tracer) = crate::otel::provider_with_exporter(exporter.clone());
        let subscriber = tracing_subscriber::registry().with(crate::otel::layer(tracer));
        let sim: Arc<dyn InlineSimulator> = Arc::new(DegradingSim);

        let payload = tracing::subscriber::with_default(subscriber, || {
            run_inline_sim(
                &sim,
                request_over(vec![mixed_hop(HopType::V2), mixed_hop(HopType::V4)]),
                U256::from(1_000u64),
                tracing::Span::none(),
            )
        });

        assert!(payload.is_none(), "the refusing hook produces no payload");
        provider.force_flush().expect("flush");

        let spans = exporter.get_finished_spans().expect("spans");
        let span = spans
            .iter()
            .find(|sp| sp.name.as_ref() == "degenbot.bundle.simulate")
            .expect("the worker-inline sim span exported");
        let attr = |key: &'static str| {
            span.attributes
                .iter()
                .find(|kv| kv.key == opentelemetry::Key::from_static_str(key))
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(
            attr("simulate.verdict").as_deref(),
            Some("degraded"),
            "a degraded sim records a verdict; attrs: {:?}",
            span.attributes
        );
        assert_eq!(
            attr("simulate.error_reason").as_deref(),
            Some("hook_refused"),
            "the span names the no-payload cause"
        );
    }
}
