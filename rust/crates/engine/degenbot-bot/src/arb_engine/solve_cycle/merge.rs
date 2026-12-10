//! The epoch's merge phase: the per-result clamp, the Q1a intake policy, and
//! the drain that carries a lane outcome into the epoch's result set.
//!
//! Machine-direct free functions over the epoch's [`EpochContext`]: the merge
//! runs on the detached-merge sidecar (and inline for the test harness), so
//! the bodies take the epoch workspace the spine builds rather than the whole
//! cycle. The clamp is the ONE body both entries drive, so it takes the core
//! handle and the margin explicitly — the `&self` accessor on
//! [`super::SolveCycle`] is the only caller with no context to hand. The ORDER
//! around it (facts -> re-quote with the lease dropped -> charge commit ->
//! clamp) has one home too, and it is not here:
//! [`super::super::hooked_leg_requote::finalize_hooked_legs_and_clamp`].

use super::deliver;
use super::{describe_path_cached_with, EpochContext};
use crate::arb_engine::delivery_policy::DeliveryPolicy;
use crate::arb_engine::detached_cycle::{self, LaneDrainCounts};
use crate::arb_engine::executor::{LaneOutcome, SolveClamp, SolveOutcome};
use crate::arb_engine::hooked_leg_requote::{
    finalize_hooked_legs_and_clamp, HookedLegAnchor, HookedLegPlan, HookedLegReQuote,
    HookedLegStance,
};
use crate::arb_engine::inline_sim::SimulatedPathResult;
use crate::arb_engine::lane_walk::LaneArmPolicy;
use crate::arb_engine::path_registry::PathRegistry;
use ::degenbot_pools::solve::{HopType, MixedPoolRef, SolvePathResult};
use alloy::primitives::{I256, U256};
use degenbot_core::{diag, op_error, op_info};
use degenbot_pools::v4_simulate_swap;
use degenbot_pools::{v3_simulate_swap, Caveats, V3PoolState};
use degenbot_substrate::state_lock::StateLock;
use degenbot_substrate::{BlockMetadata, BotState};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// ===========================================================================
// the concentrated-liquidity-hop clamp and its profit recompute, moved off the
// deleted `ArbitrageEngine` twins onto their real owner. `SolveCycle::
// clamp_concentrated_liquidity_hop_capacity` and the worker-side `lane_walk::clamp_result_in_
// worker` both drive the same `clamp_result_with_state` through the same
// finalization door; there is exactly one clamp body (ADR-046 "no inherent
// twins") and exactly one owner of the order around it.
// ===========================================================================
/// The clamp shared by the merge-site gate and the worker-side clamp — the
/// pool list is a parameter so the WORKER can drive the
/// identical logic from its `to_solve`-aligned snapshot, and the clamp margin
/// arrives as a parameter packed from the typed config (never a process-static
/// read). The worker takes the SAME short core read the merge-site clamp took
/// (engine-then-core, short read, no guard across awaits).
///
/// ## Margin basis
///
/// `margin` is an absolute wei amount subtracted from `input_consumed` before
/// it is committed. The typed config default is 1 wei: the exact-in loop then
/// converts nearly everything and stops on `amountRemaining==0` at the last
/// funded tick, the maximum-extraction choice. The margin must stay strictly
/// larger than the worst solver-vs-engine over-prediction, so the clamp never
/// lands exactly on an over-predicted tight value and re-enters the empty-word
/// march. The `v4_crossing_solver_vs_sim_parity` /
/// `v4_word_boundary_solver_divergence` / `v4_fee1_solver_path_matches_v4_simulate_swap`
/// suites assert byte-exact solver==twin across the fee-3000/ts-60 multi-tick
/// corpus AND the fee-1/ts-1 low-fee topology in both swap directions — the
/// worst observed over-prediction is **0 wei**. The historical live `+1..+3`
/// wei residuals (fee-1, ts=1) were localized to crossing-math rounding and
/// fixed (the zfo step-0 current-tick flooring), not absorbed by margin. A
/// dedicated sweep (`concentrated_liquidity_hop_clamp_margin_exceeds_worst_solver_over_prediction`)
/// measures the strict over-prediction direction across the corpus and asserts
/// `margin > worst`, guarding the choice against regression. 1 wei is the
/// smallest positive integer > 0, giving zero extraction loss (path-5000
/// fixture: clamped output == solver output byte-identical).
/// The clamp's verification status for one path's final figures.
///
/// The variants are ORDERED — `Exact < Adjusted < Unverified` — so the clamp
/// escalates through [`Ord::max`] and one unsupported or unverifiable hop
/// downgrades the whole path no matter what the other hops did.
///
/// `Unverified` is the ONE unsupported-family verdict: the clamp reports it here,
/// and the diagnostics snapshot reports the same status for a hop with no
/// authoritative quote (`DiagnosticPoolState::Unsupported`), so a family's
/// policy cannot be stated in two different vocabularies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ClampStatus {
    /// Every hop is a twin-verified family, and every executable amount as
    /// well as the recomputed profit equal the solver's own figures.
    Exact,
    /// At least one executable amount (a consumed input, a hop output, or the
    /// forward into the next hop) or the selection profit changed to the
    /// byte-exact figure.
    Adjusted,
    /// At least one hop has no byte-exact twin at this seam (Curve, Balancer,
    /// Solidly) or its twin could not be run (missing pool state, an input the
    /// twin cannot price): the solver's figures stand, unverified.
    Unverified,
}

/// The clamp's ONE product: the final consumed inputs, hop outputs, and
/// recomputed profit, together with how far they were verified.
///
/// Nothing downstream corrects these values: a second correction pass would
/// re-apply the margin over already-committed amounts — exactly the
/// double-clamp and raw-profit divergence this report makes unrepresentable.
///
/// The report is what the engine HOLDS per path, so how far its figures were
/// verified cannot be dropped by a store that only kept the amounts.
#[derive(Debug, Clone)]
pub struct ClampReport {
    /// The final figures this report owns — the same values every consumer
    /// reads through [`Deref`](std::ops::Deref).
    pub result: SolvePathResult,
    /// How far those figures were verified against the byte-exact twins.
    pub status: ClampStatus,
}

/// A report reads AS the result it carries: every consumer of the stored
/// figures (delivery, the accessors, the tests) keeps addressing
/// `optimal_input` / `profit` / `consumed_inputs` / `hop_outputs` directly.
impl std::ops::Deref for ClampReport {
    type Target = SolvePathResult;

    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

impl std::ops::DerefMut for ClampReport {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.result
    }
}

#[cfg(test)]
impl ClampReport {
    /// A hand-built report for the merge/lane fixtures; production reports
    /// only ever come out of [`clamp_result_with_state`].
    pub(crate) fn for_test(result: SolvePathResult, status: ClampStatus) -> Self {
        Self { result, status }
    }
}

pub(crate) fn clamp_result_with_state(
    core: &BotState,
    path_id: u64,
    pools: &[MixedPoolRef],
    margin: U256,
    plan: &HookedLegPlan,
    mut result: SolvePathResult,
) -> Option<ClampReport> {
    // THREE refusals return `None` from this body, and none is a clamp: a
    // pool/committed-input length misalignment, a hooked leg the plan could not
    // price exactly, and a measured hook charge that never reached the search
    // tier's record. Each leaves no executable figure to commit, so there is no
    // report to carry a corrected one either; the caller drops the candidate
    // (the delivery window then expires the path) instead of merging a fiction.
    //
    // The misalignment is checked FIRST: a path can carry it beside either other
    // defect, and the structural refusal is the one the misalignment counter
    // exists to make visible — an arm that returns before the counter would hide
    // it. Index misalignment is a re-registration or a stale `path_resolved`,
    // not a coverage grade (`Unverified` means "a family this seam cannot twin";
    // grading it that way shipped the un-clamped figures).
    refuse_misaligned(pools, &result, path_id)?;
    charge_recorded_or_refuse(plan, path_id)?;
    if result.caveats.contains(Caveats::HOOKED_POOL) && !plan.lifts_caveat() {
        op_info!(
            domain = solver,
            path_id,
            hooked_legs = plan.hooked_legs(),
            "hooked leg unpriced at the anchor — candidate refused"
        );
        return None;
    }
    // ADR-090 H3 → the admission floor: an exact leg commits its MEASURED frame
    // gas onto this result's floor profiles, so the figure reaches BOTH floor
    // seams (the inline gate and the delivery window price this same result). A
    // refused re-quote writes nothing and the hookless row stands.
    crate::arb_engine::admission_floor::commit_measured_leg_gas(&mut result, plan);

    let mut status = ClampStatus::Exact;
    for (i, pool_ref) in pools.iter().enumerate() {
        let requested = result.consumed_inputs[i];
        // Run the tier-3-validated twin once per clamped family so we can
        // (a) clamp this hop's INPUT (concentrated liquidity marching empty-word EMPTY-HALT
        // class), (b) clamp this hop's FORWARD (`consumed_inputs[i+1]` =
        // the next hop's input, which the composer's V4 take/exchange
        // derives from this hop's OUTPUT) to the byte-exact twin output,
        // and (c) re-align this hop's REPORTED output. (b)/(c) close the
        // path-73385 class: the solver OVer-predicted the V4 output by
        // 3 wei, so the take (`consumed_inputs[i+1]`) over-took the pool's
        // actual output and the trailing V4_SETTLE_ALL repaid the 3-wei
        // residual via a `USDT.transfer(PM,3)` that halted (0xfe). (c) is
        // equally load-bearing for a V2 hop whose INPUT the upstream hop's
        // (b) just reduced: the walk-frozen `hop_outputs[i]` would
        // otherwise keep the pre-clamp input's output — the
        // path-182449/110302 1-wei over-prediction that failed on-chain
        // with `UniswapV2: K`.
        let Some(HopTwin { out, input_clamp }) =
            hop_twin(core, pool_ref, plan, i, requested, margin)
        else {
            // No byte-exact twin at this seam for this hop (an unsupported
            // family — counted inside `hop_twin` — missing pool state, or an
            // input the twin cannot price): the reported figures stand and
            // the path is not exactly verified.
            status = status.max(ClampStatus::Unverified);
            continue;
        };
        // (a) Input clamp: cap this concentrated liquidity hop's committed input at
        // `input_consumed - margin` when over-fed (the empty-march class).
        if let Some(clamped) = input_clamp {
            if clamped < requested {
                crate::instruments::record(crate::instruments::CensusEvent::SolverClampApplied);
                op_info!(
                    domain = solver,
                    "path_id={path_id} hop={i} family={:?} input requested={requested} \
                     clamped={clamped} reduction={}",
                    pool_ref.hop_type,
                    requested - clamped
                );
                result.consumed_inputs[i] = clamped;
                status = status.max(ClampStatus::Adjusted);
            }
        }
        // (c) Align the solver's REPORTED output (`hop_outputs[i]`) to the
        // byte-exact twin output, so the solver is exact (not merely the
        // consumed forward). This is the path-73385 fix: the solver
        // over-predicted the V4 output by 3 wei; the twin is the on-chain
        // truth, so the published hop_outputs become byte-exact too.
        if let Some(hop_out) = result.hop_outputs.get_mut(i) {
            if *hop_out != out {
                crate::instruments::record(crate::instruments::CensusEvent::SolverClampApplied);
                op_info!(
                    domain = solver,
                    "path_id={path_id} hop={i} family={:?} hop_outputs={hop_out} \
                     twin_out={out} delta={}",
                    pool_ref.hop_type,
                    if *hop_out > out {
                        *hop_out - out
                    } else {
                        out - *hop_out
                    }
                );
                *hop_out = out;
                status = status.max(ClampStatus::Adjusted);
            }
        }
        // (b) Forward clamp: the next hop's executable input
        // (`consumed_inputs[i+1]` — what the composer's V4 take/exchange
        // withdraws from this hop's output) must not exceed this hop's
        // actual yield, or the pool is over-taken and a residual delta is
        // repaid via a failing USDT transfer (path-73385).
        if i + 1 < pools.len() {
            let forward = result.consumed_inputs[i + 1];
            if out < forward {
                crate::instruments::record(crate::instruments::CensusEvent::SolverClampApplied);
                op_info!(
                    domain = solver,
                    "path_id={path_id} hop={i} family={:?} forward={forward} \
                     twin_out={out} reduction={}",
                    pool_ref.hop_type,
                    forward - out
                );
                result.consumed_inputs[i + 1] = out;
                status = status.max(ClampStatus::Adjusted);
            }
        }
    }
    // The solver's `profit` is computed on its RAW hop outputs; the clamp above
    // realigns execution to the twin, so the selection profit is recomputed from
    // the clamped values (see `recompute_clamped_profit`) — a post-clamp loss
    // saturates to 0 and the candidate is dropped rather than dispatched to a
    // loss.
    if let Some(recomputed) = recompute_clamped_profit(&result) {
        let profit_before = result.profit;
        if recomputed != profit_before {
            op_info!(domain = solver, path_id,
                profit_before = %profit_before,
                profit_after = %recomputed,
                profit_delta = %profit_before.saturating_sub(recomputed),
                "recomputed selection profit from twin-aligned outputs"
            );
            result.profit = recomputed;
            status = status.max(ClampStatus::Adjusted);
        }
    }
    // ADR-090 §4: the caveat lifts off a quote whose every hooked leg was
    // re-quoted exact at the anchor — the figure is the chain's answer, so the
    // approximation no longer describes it (settlement risk stays the
    // verification frame's domain). One approximate leg keeps the path flagged.
    if plan.lifts_caveat() && result.caveats.contains(Caveats::HOOKED_POOL) {
        result.caveats = result.caveats.without(Caveats::HOOKED_POOL);
        op_info!(
            domain = solver,
            path_id,
            hooked_legs = plan.hooked_legs(),
            "path caveat lifted: every hooked leg re-quoted exact at the anchor"
        );
    }
    Some(ClampReport { result, status })
}

/// The clamp's structural gate: the pool list and the committed inputs must
/// describe ONE path (hops and amounts). Counts the refusal before returning, so
/// a misalignment is never silent.
fn refuse_misaligned(pools: &[MixedPoolRef], result: &SolvePathResult, path_id: u64) -> Option<()> {
    if pools.len() == result.consumed_inputs.len() {
        return Some(());
    }
    crate::instruments::record(crate::instruments::CensusEvent::SolverClampMisaligned);
    op_error!(
        domain = solver,
        path_id,
        pools = pools.len(),
        committed_inputs = result.consumed_inputs.len(),
        "pool/committed-input length misalignment — candidate refused, nothing clamped"
    );
    None
}

/// The clamp's charges-first gate (ADR-090 F2): a plan carrying a hook-carried
/// reading must already be in the search tier's record. Clamping it first
/// commits amounts priced by a charge the next cycle's walk would read as
/// "fee 0, take it" — the F2 inversion. The finalization door
/// ([`super::super::hooked_leg_requote::finalize_hooked_legs_and_clamp`])
/// records before it clamps, so production never reaches this arm; it is the
/// sequence's tripwire, not a fallback.
fn charge_recorded_or_refuse(plan: &HookedLegPlan, path_id: u64) -> Option<()> {
    if !plan.requires_charge_commit() || plan.charge_recording_block().is_some() {
        return Some(());
    }
    op_error!(
        domain = solver,
        path_id,
        hooked_legs = plan.hooked_legs(),
        "measured hook charge not recorded before the clamp — candidate refused, \
         nothing committed"
    );
    None
}

/// The byte-exact V4 white-box twin for one hop's committed input — the
/// standard-math walk the clamp aligns to, and the fallback figure for a
/// hooked leg the black-box tier could not price (ADR-090 fail-soft).
fn white_box_v4_twin(
    state: &degenbot_pools::V4PoolState,
    fee: u32,
    tick_spacing: i32,
    zero_for_one: bool,
    requested: U256,
) -> Option<degenbot_pools::V3SwapOutcome> {
    let amount = I256::try_from(requested).ok()?;
    // V4 exact-in passes a NEGATIVE amount (opposite sign to V3).
    let neg = amount.checked_neg()?; // MIN_i256 (no positive twin) → skip
    let limit = V3PoolState::default_sqrt_price_limit(zero_for_one);
    v4_simulate_swap(state, fee, tick_spacing, zero_for_one, neg, limit).ok()
}

/// One clamped hop's byte-exact figure: the output the composer's next hop may
/// consume, and — for the concentrated-liquidity families — the input bound the
/// empty-word march implies.
struct HopTwin {
    out: U256,
    input_clamp: Option<U256>,
}

/// The byte-exact twin for ONE hop of the clamp seam, or `None` when the hop has
/// no twin at this seam (Curve / Balancer / Solidly) or the twin cannot
/// price it (missing pool state, an input past the twin's range). A `None` is
/// what makes the path's clamp status `Unverified`: the reported figures stand,
/// and nothing downstream pretends they were verified.
fn hop_twin(
    core: &BotState,
    pool_ref: &MixedPoolRef,
    plan: &HookedLegPlan,
    i: usize,
    requested: U256,
    margin: U256,
) -> Option<HopTwin> {
    match pool_ref.hop_type {
        HopType::V3 => v3_hop_twin(core, pool_ref, requested, margin),
        HopType::V4 => v4_hop_twin(core, pool_ref, plan, i, requested, margin),
        HopType::V2 => v2_hop_twin(core, pool_ref, requested),
        // No byte-exact twin at this seam: the caller reads the `None` as the
        // ONE verdict, `ClampStatus::Unverified` — the reported figures stand and
        // nothing downstream presents them as verified.
        HopType::SolidlyStable
        | HopType::BalancerWeighted
        | HopType::BalancerStable
        | HopType::CurveStableswap => None,
    }
}

/// The V3 hop's twin: the swap walk at the committed input, plus the input
/// clamp bound the empty-word march implies (`input_consumed - margin` when the
/// pool could not convert the whole input).
fn v3_hop_twin(
    core: &BotState,
    pool_ref: &MixedPoolRef,
    requested: U256,
    margin: U256,
) -> Option<HopTwin> {
    let (state, identity) = (
        core.pool_slice::<degenbot_pools::V3PoolState>(pool_ref.pool_key)?,
        core.pool_slice::<degenbot_pools::V3PoolIdentity>(pool_ref.pool_key)?,
    );
    let amount = I256::try_from(requested).ok()?;
    let limit = V3PoolState::default_sqrt_price_limit(pool_ref.zero_for_one);
    let twin = v3_simulate_swap(
        state,
        identity.fee,
        identity.tick_spacing,
        pool_ref.zero_for_one,
        amount,
        limit,
    )
    .ok()?;
    Some(HopTwin {
        out: if pool_ref.zero_for_one {
            twin.amount1
        } else {
            twin.amount0
        },
        input_clamp: twin.exact_input_clamp_bound(requested, margin),
    })
}

/// The V4 hop's twin. ADR-090: a hooked leg re-quoted black-box at the anchor
/// commits the chain's own answer. There is no white-box twin to run (the hook's
/// deltas own the flow) and no empty-march input bound to derive from it — the
/// exact output is the authority, and a candidate whose exact figure no longer
/// clears the bar falls through the profit recompute like any other. A hooked
/// leg with NO exact quote is refused before this seam; the white-box arm is
/// reachable only for hookless paths and legacy result fixtures.
fn v4_hop_twin(
    core: &BotState,
    pool_ref: &MixedPoolRef,
    plan: &HookedLegPlan,
    i: usize,
    requested: U256,
    margin: U256,
) -> Option<HopTwin> {
    let (state, identity) = (
        core.pool_slice::<degenbot_pools::V4PoolState>(pool_ref.pool_key)?,
        core.pool_slice::<degenbot_pools::V4PoolIdentity>(pool_ref.pool_key)?,
    );
    if let Some(exact) = plan.exact_out(i) {
        return Some(HopTwin {
            out: exact,
            input_clamp: None,
        });
    }
    let twin = white_box_v4_twin(
        state,
        identity.pool_key.fee,
        identity.pool_key.tick_spacing,
        pool_ref.zero_for_one,
        requested,
    )?;
    Some(HopTwin {
        out: if pool_ref.zero_for_one {
            twin.amount1
        } else {
            twin.amount0
        },
        input_clamp: twin.exact_input_clamp_bound(requested, margin),
    })
}

/// The V2 hop's twin. V2 has no empty-march class (no input clamp), but its
/// byte-exact output must still be the authoritative report once the forward
/// clamp upstream reduced its input — the path-182449/110302 `UniswapV2: K`
/// class. Orientation mirrors `simulate_swap`'s V2 arm.
fn v2_hop_twin(core: &BotState, pool_ref: &MixedPoolRef, requested: U256) -> Option<HopTwin> {
    let (state, identity) = (
        core.pool_slice::<degenbot_pools::V2PoolState>(pool_ref.pool_key)?,
        core.pool_slice::<degenbot_pools::V2PoolIdentity>(pool_ref.pool_key)?,
    );
    let (reserve_in, reserve_out, gamma_numer, fee_denom) = if pool_ref.zero_for_one {
        (
            state.reserve0.to::<U256>(),
            state.reserve1.to::<U256>(),
            identity.fee_token0.gamma_numer(),
            identity.fee_token0.denominator(),
        )
    } else {
        (
            state.reserve1.to::<U256>(),
            state.reserve0.to::<U256>(),
            identity.fee_token1.gamma_numer(),
            identity.fee_token1.denominator(),
        )
    };
    let out = degenbot_math::v2::IntHopState::new(reserve_in, reserve_out, gamma_numer, fee_denom)
        .swap(requested)
        .ok()?;
    Some(HopTwin {
        out,
        input_clamp: None,
    })
}

/// Recompute a path result's selection profit from its CLAMPED
/// (twin-aligned) outputs, per the documented `SolvePathResult::profit`
/// semantics `final_output - consumed_inputs[0]` (with
/// `final_output = hop_outputs[last]`), evaluated on the corrected values
/// so it reflects the executable state rather than the solver's pre-clamp
/// over-prediction. A post-clamp loss saturates to `0`, which is dropped by
/// the `profit > min_profit` delivery gate. Returns `None` for a degenerate
/// path (no `hop_outputs` / `consumed_inputs`). Pure (no env, no `core`
/// lock) so it is directly unit-testable independent of the concentrated-liquidity-twin
/// machinery.
#[must_use]
pub(crate) fn recompute_clamped_profit(result: &SolvePathResult) -> Option<U256> {
    let final_output = result.hop_outputs.last().copied()?;
    let first_consumed = result.consumed_inputs.first().copied()?;
    Some(final_output.saturating_sub(first_consumed))
}

/// The merge of ONE lane outcome's result onto the epoch's result set: the ONE
/// finalization door, the per-result telemetry, the delivery handoff, and the
/// result-store write.
///
/// Returns the clamp status of the merged figures, or `None` when the clamp
/// REFUSED the candidate — nothing merges and nothing is delivered, so the
/// delivery window expires the path.
#[expect(clippy::too_many_arguments)] // the epoch's whole per-result input set
pub(super) fn merge_one_result(
    ctx: &EpochContext<'_>,
    anchor: crate::bot_core::solve_anchor::SolveAnchor,
    metadata: &BlockMetadata,
    pid: u64,
    clamp: SolveClamp,
    payload: Option<SimulatedPathResult>,
    registry: &PathRegistry,
    delivery: &mut DeliveryPolicy,
) -> Option<ClampStatus> {
    let solve_block = anchor.block();
    let Some(report) = finalize_clamp(ctx, solve_block, metadata, pid, clamp, registry) else {
        refuse_merged_candidate(ctx, pid);
        return None;
    };
    let status = report.status;
    // Telemetry: profitable solves are the signal in the noise -
    // emit the economics + the concrete hop list on the solve span.
    // Per-result events cross the Python log bridge (GIL) -
    // size that cost vs the map/delivery work (hotpath-attributed).
    hotpath::measure_block!("merge.telemetry_event", {
        diag!(domain = path, block_number = solve_block,
            path.id = pid,
            input = %report.optimal_input,
            profit = %report.profit,
            path.hops = %describe_path_cached_with(ctx.path_description_cache, ctx.core, ctx.registry, pid),
            "profitable solve"
        );
    });
    deliver::deliver_merged_result(ctx, delivery, anchor, metadata, pid, &report, payload);
    // The report is the stored row: its status rides with the figures, so no
    // consumer can see a clamped amount whose verification was dropped.
    ctx.results.insert(pid, report);
    #[cfg(test)]
    if let Some(probe) = ctx.merge_probe {
        probe.lock().push(pid);
    }
    Some(status)
}

/// The ONE finalization door: a worker-finalized report is stored as-is (its
/// amounts were committed together with the profit they imply — never
/// re-clamped), and an unfinalized result is clamped HERE exactly once.
fn finalize_clamp(
    ctx: &EpochContext<'_>,
    solve_block: u64,
    metadata: &BlockMetadata,
    pid: u64,
    clamp: SolveClamp,
    registry: &PathRegistry,
) -> Option<ClampReport> {
    match clamp {
        SolveClamp::Finalized(report) => Some(report),
        SolveClamp::Unfinalized(result) => clamp_concentrated_liquidity_hop_capacity(
            ctx.core,
            ctx.clamp_margin,
            pid,
            result,
            registry,
            ctx.hooked_leg_requote
                .as_deref()
                .map(|tier| (HookedLegAnchor::at(solve_block, metadata), tier)),
        ),
    }
}

/// A refused candidate has no executable figures: drop any result the epoch
/// still holds for the path (and its stale sim payload) so the delivery window
/// expires it instead of re-publishing a superseded figure.
fn refuse_merged_candidate(ctx: &EpochContext<'_>, pid: u64) {
    ctx.results.remove(&pid);
    ctx.inline_payloads.remove(&pid);
    op_info!(
        domain = solver,
        path_id = pid,
        "candidate refused at the clamp — no executable figures merged"
    );
}

/// The detached-merge envelope for ONE lane outcome: the Q1a stale/deregister
/// gates, the per-item claim, and the drain handoff. Every envelope leaves
/// through the drain (the claim's one door).
pub(super) fn merge_detached_item(
    ctx: &mut EpochContext<'_>,
    item: LaneOutcome,
    registry: &PathRegistry,
    delivery: &mut DeliveryPolicy,
) {
    // test-only per-path panic hook — kill this merge
    // mid-item so the sidecar's catch_unwind guard + caught-panic
    // disposition (sticky cordon) can be pinned.
    #[cfg(test)]
    if let Some(panic_pid) = ctx.test_merge_panic.as_ref() {
        panic_pid(item.pid());
    }
    let LaneOutcome::Solved(solved) = &item else {
        // Keyless Suppressed/Failed witnesses have no envelope work
        // (the gauge never bumped them — REV 2 Defect 1): straight to
        // the drain's no-claim arms. Seq/block fields are inert here
        // (nothing is claimed — contract 4's no-claim witness).
        let policy = LaneArmPolicy {
            ledger_seq: 0,
            anchor: crate::bot_core::solve_anchor::SolveAnchor::at(0),
            metadata: BlockMetadata::default(),
        };
        let mut counts = LaneDrainCounts::default();
        drain_lane_outcomes(
            ctx,
            std::iter::once(item),
            &policy,
            &mut counts,
            registry,
            delivery,
        );
        let _ = counts;
        return;
    };
    // The in-flight gauge was bumped at SEND time in the enqueue
    // half and is decremented here exactly once per Solved item,
    // so a bin that dies before sending never leaks a count.
    // the machine owns the pair — this is the RECEIPT half
    // (the decrement + both meter publishes ride with it,
    // byte-identical).
    ctx.detached_cycle.solved_received();
    // re-enter the enqueue-time cycle span for the
    // whole merge (Q1a drop/apply events + any profit emit
    // parent there). Inert without a subscriber or for
    // `Span::none()` test items.
    let merge_span = solved.solve_span.clone();
    let _merge_ctx = merge_span.enter();
    let age_cycles = ctx
        .detached_cycle
        .issued_seq()
        .saturating_sub(solved.cycle_seq);
    // Q1a deregister: nothing to merge into — drop, never
    // re-create.
    let Some(registered) = registry.get(solved.pid) else {
        ctx.detached_cycle
            .disposition(detached_cycle::Disposition::DroppedDeregistered);
        diag!(
            domain = solver,
            path_id = solved.pid,
            detached_seq = solved.cycle_seq,
            "straggler dropped (path deregistered)"
        );
        return;
    };
    // Q1a stale: re-read the LIVE per-hop clocks; any advance
    // since the enqueue resolve invalidates the straggler's
    // intake.
    let live_stamp: Vec<u64> = {
        let core = ctx
            .core
            .read_at(degenbot_substrate::state_lock::LockSite::Solver);
        registered
            .pools
            .iter()
            .map(|pool_ref| core.pool_update_block(pool_ref.pool_key))
            .collect()
    };
    if live_stamp != solved.update_stamp {
        ctx.detached_cycle
            .disposition(detached_cycle::Disposition::DroppedStale);
        op_info!(
            domain = solver,
            path_id = solved.pid,
            detached_seq = solved.cycle_seq,
            detached_age_cycles = age_cycles,
            "straggler dropped (stale: pools moved during the solve)"
        );
        return;
    }
    // Exactness fuse carried to the DETACHED sidecar
    // Note-(a) carry: the in-cycle drain claims the same engine-side ledger keyed
    // (solve_seq, pid) — this sidecar claims (cycle_seq, pid)
    // with the cycle_seq its enqueue stamped. A duplicate
    // delivery is a bin/pipe bug (an outcome emitted twice):
    // merge-twice would double-apply the Q1a policy and
    // double-emit, so the fuse trips loudly and the item is
    // refused. The ledger keeps recent cycles only (the
    // in-flight cap bounds meaningful straggler age); older
    // cycle keys are pruned. The claim follows the Q1a gates
    // and precedes the applied increment — the ledger records
    // exactly what reached the merge (an item Q1a dropped was
    // never a merge attempt; its flags stay fireable).
    // THE claim itself is the drain's Solved arm below
    // (one claim per outcome — the table's role). This envelope
    // owns the CLAIM'S ORDER: the Q1a gates above run BEFORE the
    // drain, so a Q1a-dropped straggler still never reaches the
    // claim and its flags stay fireable.
    // THE DRAIN: claim + merge for the Q1a-fresh
    // straggler under the sidecar's per-item Mutex hold
    // (contract 3's SidecarPerItemHold; the drain never locks).
    // Borrow-scope note: the envelope's post-drain log fields are
    // read BEFORE the item moves into the drain (the drain's own
    // merge logs carry the same fields forward).
    let (log_pid, log_seq) = (solved.pid, solved.cycle_seq);
    let policy = LaneArmPolicy {
        ledger_seq: solved.cycle_seq,
        anchor: solved.anchor,
        metadata: solved.metadata,
    };
    let mut counts = LaneDrainCounts::default();
    drain_lane_outcomes(
        ctx,
        std::iter::once(item),
        &policy,
        &mut counts,
        registry,
        delivery,
    );
    // The applied flag rides the DRAIN's admitted merge: the claim
    // precedes the applied increment and the ledger records exactly
    // what reached the merge — a refused duplicate increments only
    // `duplicate_outcomes` (the fuse), never this flag.
    if counts.solved > 0 {
        ctx.detached_cycle
            .disposition(detached_cycle::Disposition::Applied);
        diag!(
            domain = solver,
            path_id = log_pid,
            detached_seq = log_seq,
            detached_age_cycles = age_cycles,
            "straggler merged (unchanged intake)"
        );
    }
    // ADR-021 publish-verifier scoping retired : the
    // solver-state verifier (and its publish change set) is gone
    // merges apply the Q1a stale policy only.
}

/// The drain: one claim and one merge per solved lane outcome, with the
/// keyless Suppressed/Failed witnesses never claiming.
pub(super) fn drain_lane_outcomes(
    ctx: &mut EpochContext<'_>,
    items: impl IntoIterator<Item = LaneOutcome>,
    policy: &LaneArmPolicy,
    counts: &mut LaneDrainCounts,
    registry: &PathRegistry,
    delivery: &mut DeliveryPolicy,
) {
    for item in items {
        match item {
            LaneOutcome::Solved(o) => {
                let pid = o.pid;
                // the claim runs through the machine's one
                // ledger door (the KEY policy — the seq half — is
                // machine-issued); a refused duplicate lands on the
                // machine's fuse counter.
                if ctx.detached_cycle.claim((policy.ledger_seq, pid)).is_err() {
                    ctx.detached_cycle
                        .disposition(detached_cycle::Disposition::Duplicate);
                    op_error!(
                        domain = solver,
                        path_id = pid,
                        ledger_seq = policy.ledger_seq,
                        "duplicate lane outcome for path — exactness fuse tripped"
                    );
                    continue;
                }
                debug_assert_eq!(
                    o.anchor, policy.anchor,
                    "carrier/drain solve anchor mismatch — wrong-arm delivery"
                );
                let SolveOutcome { clamp, payload, .. } = o;
                if !clamp.result().solver_pool_states.is_empty() {
                    diag!(
                        domain = solver,
                        "path_id={pid} hops=[{}]",
                        clamp.result().solver_pool_states.join(";")
                    );
                }
                // A refused candidate (`None`) merges and delivers nothing —
                // the delivery window expires the path — but it still consumed
                // its one outcome (the claim above).
                let _merged = merge_one_result(
                    ctx,
                    o.anchor,
                    &policy.metadata,
                    pid,
                    clamp,
                    payload,
                    registry,
                    delivery,
                );
                counts.solved += 1;
            }
            LaneOutcome::Suppressed { pid } => {
                // CONTRACT 4: the pid-only witness NEVER claims.
                diag!(
                    domain = solver,
                    path_id = pid,
                    "suppressed outcome delivered by the lane witness — no merge, no claim"
                );
                counts.suppressed += 1;
            }
            LaneOutcome::Failed { pid, failure } => {
                // CONTRACT 4: the pid-only witness NEVER claims.
                // The envelope's per-item accounting (the ancestral
                // sidecar's Failed arm — the deregistered bucket: the
                // panic record is a genuine final drop, NOT the stale
                // bucket, which the Q1a stale gate alone owns).
                ctx.detached_cycle
                    .disposition(detached_cycle::Disposition::DroppedDeregistered);
                op_error!(domain = solver, path_id = pid,
                    failure = ?failure,
                    "path outcome lost to a seat panic — typed failure record"
                );
                counts.failed += 1;
            }
        }
    }
}

/// The merge-site clamp door: resolve the path's pool refs, then hand the
/// candidate to the ONE hooked-leg finalization door — which owns the order
/// (facts, re-quote with the lease dropped, charge commit, clamp) for this
/// entry and the solve worker's alike. `None` is the clamp's refusal (or an
/// unknown path): no report, nothing to commit.
pub(super) fn clamp_concentrated_liquidity_hop_capacity(
    core: &Arc<StateLock<BotState>>,
    clamp_margin: U256,
    path_id: u64,
    result: SolvePathResult,
    registry: &PathRegistry,
    requote: Option<(HookedLegAnchor, &dyn HookedLegReQuote)>,
) -> Option<ClampReport> {
    let Some(path) = registry.get(path_id) else {
        return None; // Unknown path → no executable figures to commit
    };
    let stance = match requote {
        Some((anchor, tier)) => HookedLegStance::AtAnchor(anchor, Some(tier)),
        None => HookedLegStance::NoAnchor,
    };
    finalize_hooked_legs_and_clamp(core, path_id, &path.pools, clamp_margin, stance, result)
}
