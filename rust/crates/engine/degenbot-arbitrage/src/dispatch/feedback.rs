//! The feedback and ordering phases: the divergence and fee-on-transfer
//! feedback a failed fan-out row feeds, the suppression outcome recording, the
//! FoT success clearing, and the outcome ordering.
//!
//! Each phase is a synchronous bookend over a shared registry — the parent
//! module owns why: no guard is ever held across the fan-out's `.await`s.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use degenbot_execution::CandidateId;
use degenbot_submission::PathSuppression;

use super::outcome::DispatchOutcome;
use crate::{
    diverging_pool_keys, fot_suspected_token, hop_input_token, hop_output_token,
    is_solver_calc_failure, FeeOnTransferRegistry, PathInfoIndex, PoolDivergence, SimFailure,
};

/// The divergence feedback phase: record every diverging hop's pool key for a
/// `SolverCalc`-classified failure, so the NEXT block's admission drops paths
/// routing through it.
///
/// A pool flagged this block stays divergent for
/// [`degenbot_simulation::POOL_DIVERGENCE_DECAY_BLOCKS`]. The diverging hop's
/// key is derived from the path's own hops (index correspondence is
/// [`is_solver_calc_failure`]'s count-guard contract): the V4 `poolId` comes
/// from the hop, NOT the captured swap's emitter, which is the shared
/// PoolManager. The memo's guard is held for this whole loop and never across an
/// `.await`.
#[expect(clippy::expect_used)] // a poisoned shared memo is a sibling task's bug and must fail loudly
pub(super) fn record_divergence_feedback(
    failures: &[SimFailure],
    path_info_by_id: &PathInfoIndex,
    pool_divergence: &Arc<Mutex<PoolDivergence>>,
    current_block: u64,
) {
    let mut pd = pool_divergence
        .lock()
        .expect("pool_divergence mutex poisoned");
    for failure in failures {
        if !is_solver_calc_failure(failure) {
            continue;
        }
        // A path dropped by a PRE-sim filter never reaches sim, so it has no
        // failure row here; the lookup hits for every SolverCalc-classified
        // failure (it was simulated).
        if let Some(path_info) = path_info_by_id.get(failure.candidate_id.path_id()) {
            for key in diverging_pool_keys(failure, &path_info.hops) {
                pd.record_divergence(key, current_block);
            }
        }
    }
}

/// The FoT feedback phase: record a suspicion for every FoT-suspected failure.
///
/// [`fot_suspected_token`] answers `(token, pool_key)` for a failure whose
/// reverting frame carries a FoT signature label; the registry tracks the
/// distinct failing pool identities per token plus the 0-success flag, and the
/// admission skip drops paths whose any hop's input token is FoT-confirmed.
#[expect(clippy::expect_used)] // a poisoned shared registry is a sibling task's bug and must fail loudly
pub(super) fn record_fot_suspicions(
    failures: &[SimFailure],
    path_info_by_id: &PathInfoIndex,
    fot_registry: &Arc<Mutex<FeeOnTransferRegistry>>,
    current_block: u64,
) {
    let mut registry = fot_registry.lock().expect("fot_registry mutex poisoned");
    for failure in failures {
        if let Some(path_info) = path_info_by_id.get(failure.candidate_id.path_id()) {
            if let Some((token, pool_key)) = fot_suspected_token(failure, &path_info.hops) {
                registry.record_suspicion(token, pool_key, current_block);
            }
        }
    }
}

/// The suppression-outcome phase: `record_success` for the rows whose sim
/// returned a result, `record_failure` for every other row
/// (revert/no-profit/overflow/exception).
#[expect(clippy::expect_used)] // a poisoned shared ledger is a sibling task's bug and must fail loudly
pub(super) fn record_suppression_outcomes(
    candidate_ids: &[CandidateId],
    succeeded: &HashSet<CandidateId>,
    path_suppression: &Arc<Mutex<PathSuppression>>,
) {
    let mut suppression = path_suppression.lock().expect("suppression mutex poisoned");
    for &candidate_id in candidate_ids {
        if succeeded.contains(&candidate_id) {
            suppression.record_success(candidate_id);
        } else {
            suppression.record_failure(candidate_id);
        }
    }
}

/// The FoT success phase: record a success for EVERY token a committed path
/// crossed — each hop's input AND output — the 0-success disambiguator.
///
/// A true FoT token can never succeed (the fee always shorts the input), so one
/// success clears the token. Recording both sides matters: a committed swap
/// proves every token that crossed a leg transferred without shorting the fee,
/// because any short would have reverted, so a token appearing only as a hop
/// OUTPUT is cleared too. Both categories are "execute() succeeded" — the
/// question is whether the swap committed, not whether it was profitable. A
/// failed path is not recorded here: its FoT evidence is a suspicion, and a
/// stale-state failure is neither.
#[expect(clippy::expect_used)] // a poisoned shared registry is a sibling task's bug and must fail loudly
pub(super) fn record_fot_successes(
    candidate_ids: &[CandidateId],
    succeeded: &HashSet<CandidateId>,
    path_info_by_id: &PathInfoIndex,
    fot_registry: &Arc<Mutex<FeeOnTransferRegistry>>,
    current_block: u64,
) {
    if succeeded.is_empty() {
        return;
    }
    let mut registry = fot_registry.lock().expect("fot_registry mutex poisoned");
    for &candidate_id in candidate_ids {
        if succeeded.contains(&candidate_id) {
            if let Some(path_info) = path_info_by_id.get(candidate_id.path_id()) {
                for hop in &path_info.hops {
                    registry.record_success(hop_input_token(hop), current_block);
                    registry.record_success(hop_output_token(hop), current_block);
                }
            }
        }
    }
}

/// Order both categories by net profit descending.
pub(super) fn sort_by_net_profit(outcome: &mut DispatchOutcome) {
    outcome
        .gas_profitable
        .sort_by_key(|r| std::cmp::Reverse(r.net_profit));
    outcome
        .gas_unprofitable
        .sort_by_key(|r| std::cmp::Reverse(r.net_profit));
}

#[cfg(test)]
#[expect(clippy::unwrap_used)] // each pin seeds the shared registry it drives
mod tests {
    use super::*;

    use std::collections::HashSet;

    use alloy::primitives::{address, Address, Bytes, U256};
    use degenbot_execution::{HopInfo, V2HopInfo};
    use degenbot_submission::PathSuppression;

    use crate::dispatch::tests::{
        captured_swap, deployment_id, simulated_result, solver_calc_failure, two_v2_hops, WETH,
    };
    use crate::{PathInfoIndex, SimResult};
    use degenbot_execution::PathInfo;

    /// The divergence feedback records EVERY diverging hop's pool key against
    /// the block, so the next block's admission drops paths through it.
    #[test]
    fn the_divergence_feedback_records_every_diverging_hop_key() {
        const MATCHED: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        const DIVERGED: Address = address!("cccccccccccccccccccccccccccccccccccccccc");
        let failures = vec![solver_calc_failure(
            7,
            vec![captured_swap(-1_000, 3_000), captured_swap(-500, 1_500)],
            vec![3_000, 1_450],
        )];
        let path_info_by_id = PathInfoIndex::from_iter([(7, two_v2_hops())]);
        let pool_divergence = Arc::new(Mutex::new(crate::PoolDivergence::new()));

        record_divergence_feedback(&failures, &path_info_by_id, &pool_divergence, 100);

        let memo = pool_divergence.lock().unwrap();
        assert!(
            memo.is_divergent(crate::PoolDivergenceKey::V2(DIVERGED), 100),
            "the hop whose captured output mismatched flags its pool"
        );
        assert!(
            !memo.is_divergent(crate::PoolDivergenceKey::V2(MATCHED), 100),
            "a hop whose captured output matched flags nothing"
        );
    }

    /// The FoT feedback records a suspicion for the failing hop's INPUT token
    /// under that hop's own pool key.
    #[test]
    fn the_fot_feedback_records_the_failing_hops_token_and_pool() {
        const FAILING_POOL: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let mut failure = solver_calc_failure(8, Vec::new(), Vec::new());
        failure.bucket = "UniswapV2: K".to_string();
        failure.reverting_frame = Some(crate::RevertingFrame {
            depth: 1,
            target: FAILING_POOL,
            selector: [0, 0, 0, 0],
            pool_id: None,
            revert_data: Bytes::new(),
            label: "UniswapV2: K".to_string(),
            outcome_kind: "revert",
            gas_used: 0,
        });
        let path_info_by_id = PathInfoIndex::from_iter([(8, two_v2_hops())]);
        let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));

        record_fot_suspicions(&[failure], &path_info_by_id, &fot_registry, 100);

        let registry = fot_registry.lock().unwrap();
        let record = registry.record_for(WETH).unwrap();
        assert!(
            record
                .failing_pools
                .contains(&crate::PoolDivergenceKey::V2(FAILING_POOL)),
            "the suspicion names the failing hop's pool key"
        );
        assert!(
            !record.has_any_success,
            "a failed row is no success for the token"
        );
        assert!(
            !registry.is_fot(WETH, 100),
            "one failing pool is a suspicion, not a confirmation"
        );
    }

    /// The suppression phase moves each identity on its OWN outcome: a
    /// returned result clears the ledger, a failed row counts toward the
    /// suppress threshold.
    #[test]
    fn the_suppression_phase_moves_each_identity_on_its_own_outcome() {
        let succeeded_id = CandidateId::new(1, deployment_id());
        let failed_id = CandidateId::new(2, deployment_id());
        let threshold = degenbot_submission::PATH_SUPPRESS_THRESHOLD;
        let ledger = Arc::new(Mutex::new(PathSuppression::new()));
        {
            let mut ledger = ledger.lock().unwrap();
            for _ in 0..(threshold - 1) {
                ledger.record_failure(failed_id);
            }
            for _ in 0..threshold {
                ledger.record_failure(succeeded_id);
            }
            assert!(!ledger.is_in_suppressed_set(failed_id));
            assert!(
                ledger.is_in_suppressed_set(succeeded_id),
                "the seeded successes-threshold row is suppressed before the phase"
            );
        }

        record_suppression_outcomes(
            &[succeeded_id, failed_id],
            &HashSet::from([succeeded_id]),
            &ledger,
        );

        let ledger = ledger.lock().unwrap();
        assert!(
            ledger.is_in_suppressed_set(failed_id),
            "the threshold failure suppresses the path"
        );
        assert!(
            !ledger.is_in_suppressed_set(succeeded_id),
            "a returned result un-suppresses the path"
        );
        assert_eq!(ledger.total_suppressed(), 2, "both rows counted once each");
    }

    /// The FoT success phase clears every token a committed path crossed —
    /// BOTH sides of each hop, so a token that appears only as an output is
    /// cleared too.
    #[test]
    fn the_fot_success_phase_clears_both_sides_of_every_hop() {
        const POOL: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        const OTHER_POOL: Address = address!("dddddddddddddddddddddddddddddddddddddddd");
        const OUTPUT_TOKEN: Address = address!("1111111111111111111111111111111111111111");
        let succeeded_id = CandidateId::new(1, deployment_id());
        let path_info_by_id = PathInfoIndex::from_iter([(
            1,
            PathInfo::new(vec![HopInfo::V2(V2HopInfo {
                pool_address: POOL,
                token0_address: WETH,
                token1_address: OUTPUT_TOKEN,
                fee: 30,
                zfo: true,
            })]),
        )]);
        let fot_registry = Arc::new(Mutex::new(crate::FeeOnTransferRegistry::new()));
        {
            let mut registry = fot_registry.lock().unwrap();
            for token in [WETH, OUTPUT_TOKEN] {
                for pool in [POOL, OTHER_POOL] {
                    registry.record_suspicion(token, crate::PoolDivergenceKey::V2(pool), 100);
                }
            }
            assert!(
                registry.is_fot(WETH, 100) && registry.is_fot(OUTPUT_TOKEN, 100),
                "two distinct failing pools confirm the suspicion"
            );
        }

        record_fot_successes(
            &[succeeded_id],
            &HashSet::from([succeeded_id]),
            &path_info_by_id,
            &fot_registry,
            100,
        );

        let registry = fot_registry.lock().unwrap();
        assert!(
            !registry.is_fot(WETH, 100),
            "the hop's input token is cleared"
        );
        assert!(
            !registry.is_fot(OUTPUT_TOKEN, 100),
            "the hop's output token is cleared too"
        );
    }

    /// The sort phase orders both categories by net profit descending.
    #[test]
    fn the_sort_phase_orders_both_categories_by_net_profit() {
        let mut outcome = DispatchOutcome {
            gas_profitable: vec![simulated_result(1, 5, true), simulated_result(2, 9, true)],
            gas_unprofitable: vec![simulated_result(3, 1, false), simulated_result(4, 7, false)],
            ..DispatchOutcome::default()
        };

        sort_by_net_profit(&mut outcome);

        let nets = |rows: &[SimResult]| rows.iter().map(|r| r.net_profit).collect::<Vec<_>>();
        assert_eq!(
            nets(&outcome.gas_profitable),
            vec![U256::from(9), U256::from(5)],
            "the profitable category sorts descending"
        );
        assert_eq!(
            nets(&outcome.gas_unprofitable),
            vec![U256::from(7), U256::from(1)],
            "the unprofitable category sorts descending"
        );
    }
}
