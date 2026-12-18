//! The dispatch floor and the fan-out outcome: the one min-net threshold, the
//! gas-profitability predicate, and the typed categorization tallies the driver
//! renders.
//!
//! The candidate vocabulary these tallies are keyed by lives in `candidate`
//! (re-exported by the parent module). This module is the data and the one
//! predicate over it, so the FFI batch fan-out and the inline-payload join read
//! one home.

use alloy::primitives::U256;
use alloy::rpc::types::AccessList;

use crate::{FailBuckets, SimFailure, SimResult};

/// The min net-profit threshold — a gross-profitable result is "gas-profitable"
/// iff `net_profit >= MIN_PROFIT_NET`.
///
/// One wei: `net_profit` already carries the gas cost, so this seam is not the
/// place for a second value judgement — every gross-profitable path reaches the
/// operator's inspect surface.
pub const MIN_PROFIT_NET: u128 = 1;

/// The gas-profitability predicate — the dispatch-floor half of the submit
/// decision, and the one home for it: the FFI batch fan-out and the
/// inline-payload join both route through it. Keeping the comparison here keeps
/// it out of either adapter.
///
/// The floor alone does not make a result submittable: the deployment's own
/// assessment verdict must have passed too ([`SimResult::is_submittable`]).
/// A result below the floor is tallied gas-unprofitable.
#[must_use]
pub fn is_gas_profitable(net_profit: U256) -> bool {
    net_profit >= U256::from(MIN_PROFIT_NET)
}

/// The dispatch fan-out outcome — the categorization + tallies.
///
/// The `[sim] ... by reason: {breakdown}` RENDERING belongs to the driver; this
/// struct exposes the typed buckets it renders.
#[derive(Debug, Default)]
pub struct DispatchOutcome {
    /// Submittable results: the deployment's assessment passed AND the net
    /// clears [`MIN_PROFIT_NET`] ([`SimResult::is_submittable`]), sorted by net
    /// profit descending.
    pub gas_profitable: Vec<SimResult>,
    /// Returned but not submittable, sorted by net profit descending: the
    /// gross-positive rows that either fell below the gas floor or whose
    /// deployment assessment declined them. A failed assessment stays visible
    /// here — the same "every gross-profitable path stays visible" policy —
    /// instead of vanishing at the sim seam.
    pub gas_unprofitable: Vec<SimResult>,
    /// The number of candidates that raised an exception during simulation.
    pub exception_count: usize,
    /// The number of candidates that returned `None` from `simulate_path_on_evm`
    /// (revert / no-profit / int128-overflow / etc.): the candidate count less
    /// the simulated-ok and exception tallies.
    pub fail_count: usize,
    /// The number of candidates passed to simulation (after the pre-filters
    /// + the `MAX_SIMULATE_CONCURRENT` cap).
    pub candidate_count: usize,
    /// The number of candidates dropped by [`PathSuppression::is_suppressed`].
    pub suppressed_count: usize,
    /// The number of candidates dropped by [`filter_thin_margin_results`].
    pub thin_dropped: usize,
    /// The number of candidates dropped pre-sim because every surviving
    /// hop routed through a pool flagged `SolverCalc` within the decay window.
    /// Mirrors `suppressed_count` / `thin_dropped` — a per-call
    /// pre-filter drop count; the lifetime tally lives on
    /// [`PoolDivergence::total_divergent_dropped`].
    pub divergent_dropped: usize,
    /// The number of candidates dropped pre-sim because any hop's input token
    /// is FoT-confirmed. Mirrors `divergent_dropped` — a
    /// per-call pre-filter drop count; the lifetime tally lives on
    /// [`FeeOnTransferRegistry::total_fot_dropped`].
    pub fot_dropped: usize,
    /// candidates dropped because a pool's state nonce advanced past
    /// the snapshot captured at solve time (the solver computed against
    /// state the pump has since superseded — simulating would revert).
    pub stale_dropped: usize,
    /// candidates dropped by the final [`MAX_SIMULATE_CONCURRENT`] cap after
    /// reorder. Mirrors the other per-stage drop counters — a cap drop is a
    /// record, never a silent disappearance.
    pub cap_dropped: usize,
    /// The revert/no-profit/overflow bucket tally accumulated across the
    /// fan-out. The aggregation rendering (`format_failure_breakdown`) belongs
    /// to the driver; this exposes the typed buckets it renders.
    pub fail_buckets: FailBuckets,
    /// The per-path `SimFailure` records (one per `tally`/`record` site across
    /// the fan-out), in fan-out completion order — surfaced across the FFI so
    /// the Python driver can render a per-candidate `[sim-fail]` line carrying
    /// `path_id` + `fail_index` + the raw revert bytes. The aggregation
    /// (`fail_buckets`) collapses these into a count; this preserves the
    /// per-candidate attribution the operator needs to identify WHICH path
    /// reverted against WHICH pools.
    pub failures: Vec<SimFailure>,
}

impl DispatchOutcome {
    /// The total `sim_ok_count` — `len(gas_profitable) + len(gas_unprofitable)`.
    #[must_use]
    pub fn sim_ok_count(&self) -> usize {
        self.gas_profitable.len() + self.gas_unprofitable.len()
    }
}

/// The storage identities a candidate's post-execution access list names, as
/// `<address>:<slot>` strings, ascending. Empty when the frame recorded none.
#[must_use]
pub fn read_set(access_list: Option<&AccessList>) -> String {
    let mut reads: Vec<String> = access_list.map_or_default(|list| {
        list.0
            .iter()
            .flat_map(|item| {
                item.storage_keys
                    .iter()
                    .map(|slot| format!("{}:{}", item.address, slot))
                    .collect::<Vec<String>>()
            })
            .collect()
    });
    reads.sort();
    format!("[{}]", reads.join(","))
}

/// One candidate's verdict: the bucket that claimed it, or the priced figures
/// that decided it — plus the post-execution access list the frame's own
/// storage loads left behind. Two lanes agree only when every row matches.
#[must_use]
pub fn verdicts(outcome: &DispatchOutcome) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = outcome
        .gas_profitable
        .iter()
        .map(|result| {
            (
                result.candidate_id.to_string(),
                format!(
                    "profitable gross={} net={} gas={} passed={} reads={}",
                    result.gross_profit,
                    result.net_profit,
                    result.gas_used,
                    result.passed,
                    read_set(result.access_list.as_ref())
                ),
            )
        })
        .chain(outcome.gas_unprofitable.iter().map(|result| {
            (
                result.candidate_id.to_string(),
                format!(
                    "unprofitable gross={} net={} gas={} passed={} reads={}",
                    result.gross_profit,
                    result.net_profit,
                    result.gas_used,
                    result.passed,
                    read_set(result.access_list.as_ref())
                ),
            )
        }))
        .chain(
            outcome
                .failures
                .iter()
                .map(|failure| (failure.candidate_id.to_string(), failure.bucket.clone())),
        )
        .collect();
    rows.sort();
    rows
}
