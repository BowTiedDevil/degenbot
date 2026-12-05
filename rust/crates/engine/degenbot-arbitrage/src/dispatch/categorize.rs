//! The categorization phase: merge each row's failure tally, bucket its result,
//! and answer the identities whose sim returned one.
//!
//! Simulation answers `Ok(Some(result))` for a path it executed, `Ok(None)` for
//! a failure it already tallied into the row's own buckets, and `Err(_)` for an
//! unrecoverable RPC failure — counted as an exception, because one broken path
//! must not sink a batch.

use std::collections::HashSet;

use degenbot_core::op_warn;
use degenbot_execution::CandidateId;

use super::fanout::SimulatedCandidate;
use super::outcome::DispatchOutcome;

/// The categorization phase: merge each row's failure tally, bucket its result,
/// and answer the identities whose sim returned one.
///
/// Simulation answers `Ok(Some(result))` for a path it executed, `Ok(None)`
/// for a failure it already tallied into the row's buckets, and `Err(_)` for an
/// unrecoverable RPC failure — counted as an exception, because one broken path
/// must not sink a batch.
pub(super) fn categorize_sim_results(
    sim_results: Vec<SimulatedCandidate>,
    outcome: &mut DispatchOutcome,
) -> HashSet<CandidateId> {
    let mut succeeded_candidate_ids: HashSet<CandidateId> = HashSet::new();
    for (cid, buckets, result) in sim_results {
        // Merge the per-path buckets into the outcome tally first.
        for (bucket, count) in buckets.buckets() {
            let entry = outcome
                .fail_buckets
                .buckets_mut()
                .entry(bucket.clone())
                .or_insert(0);
            *entry += count;
        }
        // Surface the per-candidate failure detail (`path_id` + `fail_index` +
        // `revert_data`) across the FFI so the Python driver can render a
        // `[sim-fail]` line. `fail_buckets.tally` was paired with `record`
        // (pushing a `SimFailure`) at every site that should be surfaced;
        // `into_failures()` moves them out of the dropped `buckets` instance
        // into the outcome without a clone.
        outcome.failures.extend(buckets.into_failures());
        match result {
            Ok(Some(r)) => {
                succeeded_candidate_ids.insert(cid);
                if r.is_submittable() {
                    outcome.gas_profitable.push(r);
                } else {
                    outcome.gas_unprofitable.push(r);
                }
            }
            Ok(None) => {
                // Already tallied into `buckets` above.
            }
            Err(msg) => {
                op_warn!(
                    domain = sim,
                    path_id = cid.path_id(),
                    error = %msg,
                    "candidate simulation raised an exception"
                );
                outcome.exception_count += 1;
            }
        }
    }

    // `fail_count = len(candidates) - sim_ok_count - exception_count`.
    outcome.fail_count = outcome.candidate_count - outcome.sim_ok_count() - outcome.exception_count;
    succeeded_candidate_ids
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloy::primitives::Bytes;

    use crate::dispatch::tests::{deployment_id, simulated_result};
    use crate::{FailBuckets, MIN_PROFIT_NET};

    /// The categorize phase maps each row to its bucket, tallies the remainder
    /// as failures, and reports the identities that returned a result.
    #[test]
    fn the_categorize_phase_maps_each_row_to_its_bucket() {
        let failed = CandidateId::new(3, deployment_id());
        let mut buckets = FailBuckets::new();
        buckets.record(failed, "no-profit", None, Bytes::new(), 1_000, vec![900]);
        let rows: Vec<SimulatedCandidate> = vec![
            (
                CandidateId::new(1, deployment_id()),
                FailBuckets::new(),
                Ok(Some(simulated_result(1, MIN_PROFIT_NET + 10, true))),
            ),
            (
                CandidateId::new(2, deployment_id()),
                FailBuckets::new(),
                Ok(Some(simulated_result(2, MIN_PROFIT_NET + 10, false))),
            ),
            (failed, buckets, Ok(None)),
            (
                CandidateId::new(4, deployment_id()),
                FailBuckets::new(),
                Err("the provider died mid-sim".to_string()),
            ),
        ];
        let mut outcome = DispatchOutcome {
            candidate_count: 4,
            ..DispatchOutcome::default()
        };
        let succeeded = categorize_sim_results(rows, &mut outcome);

        assert_eq!(
            outcome.gas_profitable.len(),
            1,
            "a submittable result is gas-profitable"
        );
        assert_eq!(
            outcome.gas_unprofitable.len(),
            1,
            "a declined assessment is returned, never profitable"
        );
        assert_eq!(
            outcome.exception_count, 1,
            "an Err is an exception, never a failure"
        );
        assert_eq!(
            outcome.fail_count, 1,
            "the failure count is the remainder after the successes and exceptions"
        );
        assert_eq!(outcome.fail_buckets.get("no-profit"), 1);
        assert_eq!(
            outcome.failures.len(),
            1,
            "the per-candidate record survives the merge"
        );
        assert_eq!(succeeded.len(), 2, "both returned results are successes");
        assert!(!succeeded.contains(&failed), "a failed row is no success");
    }
}
