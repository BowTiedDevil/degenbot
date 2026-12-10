//! The epoch's delivery seam: the merged result's inline-sim payload store and
//! the streaming single-result emission.
//!
//! The delivery policy itself lives in [`super::delivery_policy`]; this module
//! owns the two steps the merge phase takes THROUGH it — the payload the
//! delivery diff ships with the batch, and the immediate per-result emission
//! when the streaming stance is on. Machine-direct free functions over the
//! epoch's [`EpochContext`].

use super::EpochContext;
use crate::arb_engine::admission_floor::AdmissionSeam;
use crate::arb_engine::delivery_policy::DeliveryPolicy;
use crate::arb_engine::inline_sim::SimulatedPathResult;
use ::degenbot_pools::solve::SolvePathResult;
use degenbot_core::diag;
use degenbot_substrate::BlockMetadata;

/// The ONE failure bucket that answers the economic question: the sim ran and
/// the path's own balance legs netted non-positive. Every sibling bucket names a
/// run that produced no economic answer — `no-profit-reverted` (swaps emitted
/// inside reverted frames), `execute-no-op` / `execute-unobserved` (nothing ran
/// or nothing was observed), a revert label, `rpc-failed`, a capital refusal —
/// so none of them may be reported as `not_profitable`.
const ECONOMIC_NO_PROFIT: &str = "no-profit";

/// The terminal settle verdict the delivery seam records for one payload — the
/// class of answer the cycle produced, never a summary of one arm's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettleVerdict {
    /// No payload landed this cycle (stance off, the admission floor, or an
    /// inline degrade).
    NoPayload,
    /// The sim ran and the path kept its profit.
    Profitable,
    /// The sim ran and the path's own economics came out non-positive.
    NotProfitable,
    /// The sim produced no economic answer at all: it reverted, its transport
    /// failed, a probe read could not be decoded, or an orchestration refusal
    /// stopped the run before the profit check. The payload's failure `bucket`
    /// rides the same payload, so the exact cause is still readable beside this
    /// class.
    Infrastructure,
}

impl SettleVerdict {
    /// The verdict one settle records for `payload`.
    pub(super) fn of(payload: Option<&SimulatedPathResult>) -> Self {
        let Some(payload) = payload else {
            return Self::NoPayload;
        };
        match &payload.failure {
            None => Self::Profitable,
            Some(failure) if failure.bucket == ECONOMIC_NO_PROFIT => Self::NotProfitable,
            Some(_) => Self::Infrastructure,
        }
    }

    /// The verdict's closed-vocabulary label, as the settle event states it.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::NoPayload => "no_payload",
            Self::Profitable => "profitable",
            Self::NotProfitable => "not_profitable",
            Self::Infrastructure => "infrastructure",
        }
    }
}

/// The merged result's delivery steps, in the merge's own order: store (or
/// drop) the inline-sim payload the delivery diff ships with the batch, then
/// emit the single-result batch when the streaming stance is on.
pub(super) fn deliver_merged_result(
    ctx: &EpochContext<'_>,
    delivery: &mut DeliveryPolicy,
    anchor: crate::bot_core::solve_anchor::SolveAnchor,
    metadata: &BlockMetadata,
    pid: u64,
    result: &SolvePathResult,
    payload: Option<SimulatedPathResult>,
) {
    // The batch's stamp: the block the merge's OWN resolve anchored, with that
    // block's exact identity. Both halves come from the one value the item
    // carried across the merge, so the streamed batch can never pair the
    // current solve's height with the cursor's PREVIOUS anchor (the cursor
    // advances at the cycle tail, after every merge).
    let stamp = crate::arb_engine::SolveStamp {
        block: anchor.block(),
        anchor: anchor.exact(),
    };
    // the inline-sim payload — store it so the delivery
    // diff ships it with the batch (`None` = the path re-solved without a
    // payload this cycle — stance off or hook failure — so any stale
    // entry MUST drop). The merge emits the terminal
    // verdict as an EVENT on the enclosing merge span (both arms hold
    // `degenbot.arb.merge` here; the detached sidecar re-enters the solve
    // span). The former `degenbot.bundle.simulate` marker span collided
    // with the real EVM-sim spans of the same name and flooded every
    // block trace with 90-300 microsecond lookalikes. The span name now
    // belongs to simulation work only (worker seam + the FFI seam in
    // degenbot-arbitrage/simulator.rs).
    // The settle verdict for BOTH payload arms: a `None` payload (no sim landed
    // this cycle — stance off, the admission floor, or an inline degrade) is the
    // same diagnosis problem as a failed one, so it is named here rather than
    // read off the absence of a payload.
    let verdict = SettleVerdict::of(payload.as_ref()).as_str();
    // DEBUG-gated: on the settled arms this event duplicates the
    // `[path] profitable solve` event above (same path.id/profit) and the
    // Python-side `[sim]` summary; the settle verdict is also observable as an
    // event on the enclosing `degenbot.arb.merge` OTel span. Re-enable with
    // `RUST_LOG=degenbot_bot=debug`. The `no_payload` arm has no other line at
    // this seam — the entry is dropped from the payload store here, so this is
    // where an un-simulated candidate is named.
    diag!(domain = solver, { path.id = pid, verdict, expected_profit = %result.profit, sim.seam = "inline_payload_store" },
        "inline payload settle"
    );
    hotpath::measure_block!("merge.payload_store", {
        match payload {
            Some(p) => {
                ctx.inline_payloads.insert(pid, p);
            }
            None => {
                ctx.inline_payloads.remove(&pid);
            }
        }
    });
    // T3: DEGENBOT_STREAMING_DELIVERY - each above-threshold
    // merged result is emitted IMMEDIATELY (before the slowest path can
    // possibly delay it). The per-entry emission composes with the
    // debounce sweep, which still owns expired/removed + the end-of-cycle
    // metadata batch.
    let payload_now = ctx.inline_payloads.get(&pid).map(|e| e.value().clone());
    if ctx.streaming_delivery {
        // The same counting-seam ownership as the batch sweep: an armed inline
        // gate already decided this candidate's floor, so its suppression is
        // counted at that seam and not again here.
        let seam = AdmissionSeam::of_cycle(ctx.posture);
        hotpath::measure_block!("merge.delivery_emit", {
            delivery.emit_single_result_batch(
                stamp,
                metadata,
                pid,
                result,
                payload_now.as_ref(),
                seam,
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arb_engine::inline_sim::InlineSimFailure;

    /// A streamed batch is stamped from the ONE resolve that solved it: the
    /// block the merge anchored AND that block's exact identity. The cursor is
    /// the trap this pins — it advances only at the cycle tail, so a stamp built
    /// from the kernel's cursor reading pairs THIS solve's height with the
    /// PREVIOUS cycle's anchor.
    #[test]
    #[expect(clippy::expect_used)]
    fn a_streamed_batch_is_stamped_from_the_one_resolve_that_solved_it() {
        use crate::arb_engine::delivery_policy::set_result_channel;
        use crate::arb_engine::test_harness::{expect_batch, metered};
        use crate::arb_engine::ArbitrageEngine;
        use crate::bot_core::solve_anchor::SolveAnchor;
        use alloy::primitives::{B256, U256};
        use degenbot_core::canonical_head::ChainAnchor;

        /// The chain identity of `number`: every field named, so the anchor is a
        /// real identity rather than an absence.
        fn identity(number: u64) -> ChainAnchor {
            ChainAnchor::new(1, number, B256::from([0xaa; 32]), B256::from([0x99; 32]))
                .expect("the fixture names every identity field")
        }

        /// The anchor a solve at `block` resolved when the state view named that
        /// block's header.
        fn solve_at(block: u64) -> SolveAnchor {
            let mut core = degenbot_substrate::BotState::new();
            core.set_state_anchor(identity(block));
            let anchor = SolveAnchor::resolve(block, &core);
            assert_eq!(
                anchor.exact(),
                Some(identity(block)),
                "fixture: the view names the solved block"
            );
            anchor
        }

        const BLOCK: u64 = 101;
        let mut engine = ArbitrageEngine::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        set_result_channel(&mut engine, tx);
        engine.cycle.set_streaming_delivery(true);
        // The PREVIOUS cycle's stamp is already on the cursor, and the cursor
        // does not advance again until THIS cycle's tail — after every merge.
        engine.cycle.cursor.advance_solved(&solve_at(100));
        let anchor = solve_at(BLOCK);
        let metadata = metered();
        let pid = 7_u64;
        let result = SolvePathResult {
            optimal_input: U256::from(1_000_000_000_u64),
            profit: U256::from(1_000_000_000_000_000_000_u64),
            ..Default::default()
        };
        {
            let ctx = engine.cycle.epoch_context(&engine.registry, &metadata);
            deliver_merged_result(
                &ctx,
                &mut engine.delivery,
                anchor,
                &metadata,
                pid,
                &result,
                None,
            );
        }
        let batch = expect_batch(rx.try_recv())
            .expect("the streaming stance emits the merged result's own batch");
        assert!(
            batch.fresh.iter().any(|(id, _)| *id == pid),
            "the merged candidate is the streamed batch's fresh row"
        );
        assert_eq!(
            batch.solve_block, BLOCK,
            "the batch names the block ITS OWN solve anchored"
        );
        assert_eq!(
            batch.solve_anchor,
            Some(identity(BLOCK)),
            "and that block's exact identity — never the cursor's previous anchor"
        );
        assert_eq!(
            batch.solve_anchor.map(|anchor| anchor.number()),
            Some(batch.solve_block),
            "the stamp's halves always name one block"
        );
        // The stamp did not consume the cursor's own (still previous) reading.
        let coordinates = engine.cycle.cursor.coordinates();
        assert_eq!(
            coordinates.results_block, 100,
            "premise: the cursor has not advanced past the previous cycle"
        );
    }

    fn payload(failure: Option<InlineSimFailure>) -> SimulatedPathResult {
        SimulatedPathResult {
            path_id: 7,
            gross_profit: alloy::primitives::U256::ZERO,
            net_profit: alloy::primitives::U256::ZERO,
            gas_used: 0,
            priority_fee: 0,
            base_fee_next: 0,
            execute_calldata: Vec::new(),
            access_list: None,
            captured_swaps: Vec::new(),
            hop_count: 2,
            failure,
        }
    }

    fn failure(bucket: &str) -> InlineSimFailure {
        InlineSimFailure {
            fail_index: Some(3),
            revert_data: vec![0x08, 0xc3, 0x79, 0xa0],
            bucket: bucket.to_string(),
            reverting_frame: None,
            zero_capital: None,
            log_hook_firings: None,
            reverted_swaps: None,
            call_trace: None,
        }
    }

    /// A cycle whose sim reverted produced no economic answer, so the settle
    /// verdict may not name one: only the `no-profit` bucket is the sim's own
    /// economics, and every other bucket is the infrastructure class. A
    /// `not_profitable` on a revert tells a reader the path was priced and
    /// found unprofitable, which nobody observed.
    #[test]
    fn a_revert_only_cycle_settles_as_infrastructure_never_not_profitable() {
        let reverted = payload(Some(failure("unknown:0x08c379a0")));
        assert_eq!(
            SettleVerdict::of(Some(&reverted)),
            SettleVerdict::Infrastructure,
            "a reverted sim is an infrastructure outcome, not an economic one"
        );
        assert_eq!(
            SettleVerdict::of(Some(&reverted)).as_str(),
            "infrastructure"
        );

        let refused = payload(Some(failure("capital-plan-refused")));
        assert_eq!(
            SettleVerdict::of(Some(&refused)).as_str(),
            "infrastructure",
            "a hook refusal answers no economic question either"
        );

        let no_profit = payload(Some(failure("no-profit")));
        assert_eq!(
            SettleVerdict::of(Some(&no_profit)).as_str(),
            "not_profitable",
            "the sim's own non-positive economics is the one arm the economic verdict names"
        );

        let settled = payload(None);
        assert_eq!(SettleVerdict::of(Some(&settled)).as_str(), "profitable");
        assert_eq!(SettleVerdict::of(None).as_str(), "no_payload");
        let no_profit_reverted = payload(Some(failure("no-profit-reverted")));
        assert_eq!(
            SettleVerdict::of(Some(&no_profit_reverted)).as_str(),
            "infrastructure",
            "the reverted sibling of the no-profit bucket is a reverted run, not an economic answer"
        );
        assert_ne!(
            SettleVerdict::of(Some(&reverted)).as_str(),
            SettleVerdict::of(Some(&no_profit)).as_str(),
            "the two answers must be separable from the verdict alone"
        );
    }
}
