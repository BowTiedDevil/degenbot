//! The Batch outcome record + its typed verdict vocabulary (glossary:
//! "Batch outcome record" — "The typed result of one candidate's ordered pass
//! through the pipeline ... delivered as the stream both first-class consumers
//! drain ... One record vocabulary, so a driver's remaining responsibility is
//! display.").
//!
//! Field set = the union of what the two drains read: the Python renderers
//! read every stage + `path_info`; the
//! Rust bot's `HeartbeatSink` reads only `block`. Batch-level counters are
//! NOT record fields: a drain folds them from the records it reads.

use alloy::primitives::U256;
use degenbot_arbitrage::SimFailure;
use degenbot_execution::{CandidateId, HopInfo, PathInfo};
use degenbot_submission::SubmitRecord;

/// The typed result of one candidate's ordered pass through the pipeline.
#[derive(Debug, Clone)]
pub struct BatchOutcome {
    /// The candidate identity — keys every stage; read by all four Python
    /// renderers. The solver path alone cannot key this record: two deployments
    /// simulating the same path are two candidates.
    pub candidate_id: CandidateId,
    /// Block the batch was consumed at (the Rust drain's only read today —
    /// the liveness heartbeat).
    pub block: u64,
    /// Stage 1 — the assembly verdict.
    pub assembly: AssemblyVerdict,
    /// Stage 2 — the simulate verdict (`None` for an assembly-stage skip
    /// record; the assembly stage emits a typed record for every drop it
    /// projects, including the cap and pre-selection staleness drops).
    pub simulate: Option<SimulateVerdict>,
    /// Stage 3 — the submit receipt or typed failure (`Some` only after a
    /// gas-profitable sim reaches the submit lane). No drain reads inside
    /// this slot today; the glossary mandates the slot.
    pub submit: Option<SubmitVerdict>,
    /// Display context: `path_type` + hop detail (read by the profit-log,
    /// failure, and diag renderers).
    pub path_info: PathInfoView,
}

/// Stage 1 — one variant per pre-sim cause the two consumers apply today.
/// Stable `label()` per the `DispatchDecision` precedent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssemblyVerdict {
    /// The row entered the sim (or payload) stage.
    Assembled,
    /// `hop_outputs` was empty — not an encodable path (the `[sim-none]` skip).
    SkipEmptyHops,
    /// The row's path did not resolve to a registered `PathInfo`.
    ///
    /// A resolve miss is a TYPED SKIP + counted, never an abort: a path
    /// de-registered between solve and dispatch is a normal race, and the row is
    /// otherwise well-formed — not batch corruption. The loud-abort rule
    /// ([`AssemblyError`]) is reserved for corruption, in three cases: a row
    /// whose per-hop lengths disagree with the RESOLVED path's hop count (raw
    /// arm — the batch and the registry diverged), a PAYLOAD-row resolve miss
    /// (`merge_payload_results` / `assemble_batch`'s payload arm — a payload row
    /// is engine-born, so a miss there evidences registry divergence), and a
    /// PROFITABLE payload row whose registered path resolves without hops
    /// (`join_sim_result` — its pool-exclusion keys cannot be derived, so it can
    /// never become a submittable row). Each re-raises in the driver's frame, for
    /// both consumers.
    SkipResolveMiss,
    /// The engine already simulated this path inline; its record comes from
    /// the payload arm, not the FFI sim batch (the batch-local dedup).
    SkipPayloadServed,
    /// `PathSuppression::is_suppressed` held (the cross-block failure registry).
    SkipSuppressed,
    /// Dropped by the thin-margin pre-filter.
    SkipThinMargin,
    /// Every surviving hop routed through a pool flagged `SolverCalc` within
    /// the decay window.
    SkipDivergentPool,
    /// A hop's input token is FoT-confirmed.
    SkipFeeOnTransfer,
    /// The caller's per-lane cap left no room for the row (input-order tail).
    SkipOverCap,
    /// The projection's PRE-SELECTION staleness gate dropped the row: its
    /// hop-nonce snapshot was no longer live.
    SkipStale,
}

impl AssemblyVerdict {
    /// The stable machine label (the driver-diff column).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Assembled => "assembled",
            Self::SkipEmptyHops => "skip-empty-hops",
            Self::SkipResolveMiss => "skip-resolve-miss",
            Self::SkipPayloadServed => "skip-payload-served",
            Self::SkipSuppressed => "skip-suppressed",
            Self::SkipThinMargin => "skip-thin-margin",
            Self::SkipDivergentPool => "skip-divergent-pool",
            Self::SkipFeeOnTransfer => "skip-fee-on-transfer",
            Self::SkipOverCap => "skip-over-cap",
            Self::SkipStale => "skip-stale",
        }
    }
}

/// Stage 2 — the per-candidate simulation outcome.
#[derive(Debug, Clone)]
pub enum SimulateVerdict {
    /// The sim committed and net profit reached the floor — every field of
    /// the receipt is renderer-read.
    Profitable(SimReceipt),
    /// Onchain-valid but below the net threshold — the receipt is the same
    /// value the core sorts on.
    GasUnprofitable(SimReceipt),
    /// A per-candidate failure record (the renderer's `[sim-fail]` input).
    /// Boxed: `SimFailure` is far larger than the other variants' payloads.
    Failed(Box<FailureDetail>),
    /// An unrecoverable per-path exception (counted, not propagated — the
    /// core's `return_exceptions=True` tolerance).
    Exception,
}

/// The renderer-read projection of a profitable sim result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimReceipt {
    /// Gross on-chain profit (wei).
    pub gross_profit: U256,
    /// Net profit = gross − gas cost (wei).
    pub net_profit: U256,
    /// The simulate's raw `gasUsed` (UN-inflated; the 1.5× margin is applied
    /// at submit time).
    pub gas_used: u64,
    /// The priority fee the result was priced with: the deployment's own
    /// `FeePolicy` fee - the fixed floor by default, the strategy-computed
    /// market fee when the deployment selects `FeeSizing::MarketAware`.
    pub priority_fee: u128,
}

/// The per-candidate failure detail. One source of truth: the core fan-out's
/// [`SimFailure`] already carries every field the failure renderers read
/// (bucket, fail index, revert bytes, reverting frame, captured/reverted
/// swaps, call trace, log count) — the alias keeps the record vocabulary named
/// without duplicating the struct.
pub type FailureDetail = SimFailure;

/// Stage 3 — the submit receipt or typed failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitVerdict {
    /// The tx was broadcast.
    Submitted,
    /// The candidate reached the submit lane and did not broadcast.
    Failed(FailureKind),
}

/// The typed submit-failure taxonomy — the only submit-failure
/// classification; `from_bucket` maps the shared revert-bucket labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureKind {
    /// A revert label produced by `classify_revert`.
    Revert,
    /// `no-profit` — the sim ran but the path was unprofitable.
    NoProfit,
    /// `int128-overflow` — a V4 amount exceeded `int128`.
    Int128Overflow,
    /// `encode-failed` — the encoder refused the path.
    EncodeFailed,
    /// `rpc-failed` — an RPC failure (sim cold-miss or broadcast failure).
    RpcFailed,
    /// `stale` — the solve snapshot advanced before the stage ran.
    Stale,
    /// Anything else (never silently dropped).
    Other,
}

impl FailureKind {
    /// Classify a `FailBuckets` label (the shared revert taxonomy).
    #[must_use]
    #[expect(clippy::match_same_arms)]
    pub fn from_bucket(bucket: &str) -> Self {
        match bucket {
            "no-profit" => Self::NoProfit,
            "int128-overflow" => Self::Int128Overflow,
            "encode-failed" => Self::EncodeFailed,
            "rpc-failed" => Self::RpcFailed,
            "stale" => Self::Stale,
            "empty" | "numeric-revert" => Self::Revert,
            "halt" => Self::Revert,
            other => {
                if other.starts_with("halt:") {
                    return Self::Revert;
                }
                // The taxonomy's custom-error + Error(string) + Panic labels
                // are all non-orchestration strings; treat them as reverts.
                if other.starts_with("unknown:0x")
                    || other.starts_with("short:")
                    || other.starts_with("Panic(")
                    || other.starts_with("Error(")
                    || other.ends_with("NotSettled")
                {
                    Self::Revert
                } else {
                    Self::Other
                }
            }
        }
    }

    /// Map a submit-lane skip reason onto the taxonomy.
    ///
    /// The lane's typed skips (pools already claimed, dry-run, inject-code
    /// guard, and a nonce-contended block) are orchestration outcomes, not sim
    /// failures — `Other` carries them; a broadcast RPC failure is `RpcFailed`.
    #[must_use]
    pub fn from_skip_reason(reason: &degenbot_submission::SkipReason) -> Self {
        match reason {
            degenbot_submission::SkipReason::BroadcastFailed(_) => Self::RpcFailed,
            degenbot_submission::SkipReason::PoolsClaimed
            | degenbot_submission::SkipReason::DryRun
            | degenbot_submission::SkipReason::InjectCode
            | degenbot_submission::SkipReason::NonceContended => Self::Other,
        }
    }

    /// The stable machine label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Revert => "revert",
            Self::NoProfit => "no-profit",
            Self::Int128Overflow => "int128-overflow",
            Self::EncodeFailed => "encode-failed",
            Self::RpcFailed => "rpc-failed",
            Self::Stale => "stale",
            Self::Other => "other",
        }
    }
}

/// Stamp each submit record's verdict on the row that OWNS it.
///
/// A verdict belongs to the row that PRODUCED the submit candidate — the one
/// whose simulation was [`SimulateVerdict::Profitable`] — never to whichever row
/// happens to carry the identity first: a payload failure row ordered before the
/// profitable one is a different record about the same candidate, and stamping
/// it hides the submit outcome from every drain.
///
/// Returns the number of records that found no owning row. The caller counts
/// and reports them; a record is never silently dropped.
#[must_use]
pub fn stamp_submit_verdicts(rows: &mut [BatchOutcome], records: &[SubmitRecord]) -> usize {
    let mut orphans = 0usize;
    for record in records {
        let (candidate_id, verdict) = match record {
            SubmitRecord::Submitted { candidate_id, .. } => {
                (*candidate_id, SubmitVerdict::Submitted)
            }
            SubmitRecord::Skipped {
                candidate_id,
                reason,
            } => (
                *candidate_id,
                SubmitVerdict::Failed(FailureKind::from_skip_reason(reason)),
            ),
        };
        let owner = rows.iter_mut().find(|row| {
            row.candidate_id == candidate_id
                && row.submit.is_none()
                && matches!(row.simulate, Some(SimulateVerdict::Profitable(_)))
        });
        match owner {
            Some(row) => row.submit = Some(verdict),
            None => orphans += 1,
        }
    }
    orphans
}

/// Display context for one candidate: the combined pool-type label
/// (`"V2-V3"`, `"V4-V2"`, … — the renderers' `path_type`) + the typed hops.
#[derive(Debug, Clone)]
pub struct PathInfoView {
    /// The combined pool-type label.
    pub path_type: String,
    /// The typed hops (family + that variant's fields — the renderers read
    /// per-variant fields directly off `HopInfo`).
    pub hops: Vec<HopInfo>,
}

impl PathInfoView {
    /// The view for a row that never resolved a path (a pre-resolve skip —
    /// there is nothing to display).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            path_type: String::new(),
            hops: Vec::new(),
        }
    }
}

impl From<&PathInfo> for PathInfoView {
    fn from(path: &PathInfo) -> Self {
        let mut names: Vec<&'static str> = Vec::with_capacity(path.hops.len());
        for hop in &path.hops {
            names.push(match hop {
                HopInfo::V2(_) => "V2",
                HopInfo::V3(_) => "V3",
                HopInfo::V4(_) => "V4",
            });
        }
        Self {
            path_type: names.join("-"),
            hops: path.hops.clone(),
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "tests assert on known-valid inputs; parse_address fixtures are valid"
)]
mod tests {
    use super::*;
    use degenbot_core::address_utils::parse_address;
    use degenbot_execution::V2HopInfo;

    fn v2_path() -> PathInfo {
        let pool = parse_address("0x1111111111111111111111111111111111111111").unwrap();
        let t0 = parse_address("0x2222222222222222222222222222222222222222").unwrap();
        let t1 = parse_address("0x3333333333333333333333333333333333333333").unwrap();
        PathInfo::new(vec![HopInfo::V2(V2HopInfo {
            pool_address: pool,
            token0_address: t0,
            token1_address: t1,
            fee: 30,
            zfo: true,
        })])
    }

    #[test]
    fn assembly_verdict_labels_are_stable() {
        assert_eq!(AssemblyVerdict::Assembled.label(), "assembled");
        assert_eq!(AssemblyVerdict::SkipEmptyHops.label(), "skip-empty-hops");
        assert_eq!(
            AssemblyVerdict::SkipResolveMiss.label(),
            "skip-resolve-miss"
        );
        assert_eq!(
            AssemblyVerdict::SkipPayloadServed.label(),
            "skip-payload-served"
        );
        assert_eq!(AssemblyVerdict::SkipSuppressed.label(), "skip-suppressed");
        assert_eq!(AssemblyVerdict::SkipThinMargin.label(), "skip-thin-margin");
        assert_eq!(
            AssemblyVerdict::SkipDivergentPool.label(),
            "skip-divergent-pool"
        );
        assert_eq!(
            AssemblyVerdict::SkipFeeOnTransfer.label(),
            "skip-fee-on-transfer"
        );
        assert_eq!(AssemblyVerdict::SkipOverCap.label(), "skip-over-cap");
        assert_eq!(AssemblyVerdict::SkipStale.label(), "skip-stale");
    }

    #[test]
    fn failure_kind_taxonomy_matches_settlement_bot_precedent() {
        assert_eq!(FailureKind::from_bucket("no-profit"), FailureKind::NoProfit);
        assert_eq!(
            FailureKind::from_bucket("int128-overflow"),
            FailureKind::Int128Overflow
        );
        assert_eq!(
            FailureKind::from_bucket("encode-failed"),
            FailureKind::EncodeFailed
        );
        assert_eq!(
            FailureKind::from_bucket("rpc-failed"),
            FailureKind::RpcFailed
        );
        assert_eq!(FailureKind::from_bucket("stale"), FailureKind::Stale);
        assert_eq!(FailureKind::from_bucket("empty"), FailureKind::Revert);
        assert_eq!(FailureKind::from_bucket("halt"), FailureKind::Revert);
        assert_eq!(
            FailureKind::from_bucket("halt:OutOfGas"),
            FailureKind::Revert
        );
        assert_eq!(
            FailureKind::from_bucket("CurrencyNotSettled"),
            FailureKind::Revert
        );
        assert_eq!(FailureKind::from_bucket("other"), FailureKind::Other);
        assert_eq!(FailureKind::Revert.label(), "revert");
        assert_eq!(FailureKind::RpcFailed.label(), "rpc-failed");
    }

    #[test]
    fn path_info_view_derives_the_type_label_and_keeps_hops() {
        let view = PathInfoView::from(&v2_path());
        assert_eq!(view.path_type, "V2");
        assert_eq!(view.hops.len(), 1);
    }

    fn receipt(net: u64) -> SimReceipt {
        SimReceipt {
            gross_profit: U256::from(net),
            net_profit: U256::from(net),
            gas_used: 1,
            priority_fee: 1,
        }
    }

    fn row(id: CandidateId, simulate: Option<SimulateVerdict>) -> BatchOutcome {
        BatchOutcome {
            candidate_id: id,
            block: 1,
            assembly: AssemblyVerdict::Assembled,
            simulate,
            submit: None,
            path_info: PathInfoView::empty(),
        }
    }

    fn one_id(path_id: u64) -> CandidateId {
        CandidateId::new(path_id, degenbot_execution::DeploymentId::new(1))
    }

    #[test]
    fn a_submit_verdict_lands_on_the_profitable_row_not_the_first_row_with_the_id() {
        // Two records for one candidate: a payload row that FAILED, ordered
        // first, and the profitable row that produced the submit candidate.
        // The verdict belongs to the profitable row; stamping the first row by
        // id would attribute a broadcast to a record that never reached the
        // lane.
        let id = one_id(7);
        let mut rows = vec![
            row(id, Some(SimulateVerdict::Exception)),
            row(id, Some(SimulateVerdict::Profitable(receipt(5)))),
        ];
        let records = vec![SubmitRecord::Submitted {
            candidate_id: id,
            tx_hash: alloy::primitives::B256::repeat_byte(0x11),
            nonce: 3,
        }];

        let orphans = stamp_submit_verdicts(&mut rows, &records);

        assert_eq!(orphans, 0, "the profitable row owns the verdict");
        assert!(
            rows[0].submit.is_none(),
            "the failure row is not the submit row"
        );
        assert_eq!(rows[1].submit, Some(SubmitVerdict::Submitted));
    }

    #[test]
    fn a_submit_record_with_no_profitable_row_is_counted_not_dropped() {
        let id = one_id(8);
        let mut rows = vec![row(id, Some(SimulateVerdict::GasUnprofitable(receipt(0))))];
        let records = vec![SubmitRecord::Skipped {
            candidate_id: id,
            reason: degenbot_submission::SkipReason::DryRun,
        }];

        let orphans = stamp_submit_verdicts(&mut rows, &records);

        assert_eq!(
            orphans, 1,
            "an unplaceable record is counted, never dropped"
        );
        assert!(rows[0].submit.is_none(), "the row stays unstamped");
    }
}
