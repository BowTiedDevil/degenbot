//! The coordinator-driven run entry: ONE call assembles a family's
//! adapter, the durable cursor store and the serialized coordinator, drives the
//! loop toward a target, and returns the derived report a surface renders.
//!
//! The family match is exhaustive: V4, every V3 subclass and every V2 family are
//! assembled here, so a cutover through this entry serves all three families and
//! cannot silently skip one.
//!
//! The ceiling is a TARGET, never a pin: one header read resolves it and each
//! pool reaches it through its own coverage. Batch pins stay per batch (ADR-119
//! D2), so a run can legitimately report different snapshot heights per pool.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alloy::primitives::Address;
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::bridged_block_on;
use degenbot_db::pool_updater::V4PoolBootstrapState;
use degenbot_db::sync::pool_sync::ScanFrontier;
use degenbot_db::sync::{
    BlockCoordinate, EvidenceUsage, Lifecycle, Mode, PoolCoordinatorRun, PoolSubject, ProjectionId,
    RunOutcome, RunStart, StatusUpdate, StopReason, SyncError,
};
use degenbot_db::{DbError, PoolUpdaterDb};
use degenbot_rpc::chain_evidence::{resolve_anchor_at_for_chain, ChainEvidenceError};
use degenbot_rpc::factory_enumeration::{
    enumerate_factory_pools_with, EnumerationOutcome, FactoryEnumerator,
};
use degenbot_rpc::provider::AlloyProvider;
use hashbrown::HashMap;
use thiserror::Error;

use crate::coordinator::{
    CoordinatorError, CoordinatorTrace, DbPoolSyncStore, PoolSyncAdapter, PoolSyncCoordinator,
    PoolSyncStore, StepOutcome, SyncReportView,
};
use crate::family_sync::{V2AdapterSpec, V2PoolAdapter, V3AdapterSpec, V3PoolAdapter};
use crate::fetch::PoolFamily;
use crate::progress;
use crate::spec::ExchangeSpec;
use crate::v4_events::key_from_row;
use crate::v4_events::V4PoolEvents;
use crate::v4_read::{V4ChainAdapter, V4ReadIdentity, V4SnapshotReadPlan};

/// How many blocks one log request may cover. The Base node caps
/// `eth_getLogs` at 20,000 results; 2,000 blocks of dense V4 manager logs
/// stay under that cap.
const MAX_BLOCKS_PER_REQUEST: u64 = 2_000;

/// How many serialized steps one run may spend before it reports the budget.
pub const MAX_STEPS: usize = 256;

/// The production snapshot batch width for a coordinated exchange run.
///
/// 8,192 pools gives bounded, more frequent snapshot commits: a 95k-pool live
/// backlog takes ~12 snapshot batches (80k takes 10), leaving the 65 bounded
/// 100k-block catch-up chunks plus snapshot batches well inside the 256-step
/// run budget. Each batch's bitmap waves stream up to the full in-flight bound
/// inside the 1,024-block pin-age budget.
pub const DEFAULT_SNAPSHOT_BATCH_SIZE: usize = 8_192;

/// Why a coordinator-driven run refused or failed.
#[derive(Debug, Error)]
pub enum CoordinatorRunError {
    /// The coordinator refused (store, adapter, pin or hash failure).
    #[error(transparent)]
    Coordinator(#[from] CoordinatorError),
    /// A census read failed.
    #[error("reading the exchange's committed state failed: {0}")]
    Db(#[from] degenbot_db::DbError),
    /// The node could not state the ceiling's block.
    #[error("the node could not resolve the run's ceiling: {0}")]
    Ceiling(#[from] ChainEvidenceError),
    /// A V4 exchange has no configured `PoolManager`.
    #[error("exchange {exchange_id} has no configured PoolManager on chain {chain_id}")]
    MissingPoolManager {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// The chain.
        chain_id: i64,
    },
    /// The factory census could not be read.
    #[error("reading the factory census for exchange {exchange_id} failed: {reason}")]
    Census {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// Why the census failed.
        reason: String,
    },
    /// The family's adapter could not be assembled from the census.
    #[error("assembling exchange {exchange_id}'s adapter failed: {reason}")]
    Assembly {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// Why assembly failed.
        reason: String,
    },
    /// A committed V4 row could not be projected onto a read identity.
    #[error("managed pool {managed_pool_id} has a malformed committed row: {reason}")]
    MalformedPool {
        /// The `managed_pools.id`.
        managed_pool_id: i64,
        /// Why the row could not be used.
        reason: String,
    },
    /// The coordinator's projection fence or run record refused.
    #[error(transparent)]
    Fence(#[from] SyncError),
}

/// Assemble the durable legacy baseline metadata a run report carries.
#[expect(clippy::result_large_err, clippy::type_complexity)]
fn baseline_report_metadata<A: PoolSyncAdapter, S: PoolSyncStore>(
    coordinator: &PoolSyncCoordinator<A, S>,
) -> Result<
    (
        bool,
        Option<u64>,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
    CoordinatorRunError,
> {
    let state = coordinator
        .legacy_baseline_state()
        .map_err(CoordinatorError::Store)?;
    let discovery_from_genesis = coordinator
        .store()
        .discovery_covered_from_genesis()
        .map_err(CoordinatorError::Store)?;
    let (block, hash, source, verification) =
        state.baseline.map_or((None, None, None, None), |baseline| {
            (
                Some(baseline.block()),
                Some(baseline.hash().to_string()),
                Some(baseline.source().as_str().to_string()),
                Some(baseline.verification().as_str().to_string()),
            )
        });
    Ok((discovery_from_genesis, block, hash, source, verification))
}

/// The shared coordinator run capability: the outer entry records lifecycle
/// evidence and the store reconciles the same held fences inside commits.
type CoordinatorFence<'db> = Rc<RefCell<PoolCoordinatorRun<'db>>>;

/// One snapshot batch's wall-clock cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTiming {
    /// The batch's pin.
    pub pin: BlockCoordinate,
    /// How many pools the batch committed.
    pub subjects: usize,
    /// How long the step took.
    pub elapsed: Duration,
}

/// How the run stopped. Only [`RunStop::Complete`] claims the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStop {
    /// The derived report reached the target (or the exchange manages no pool).
    Complete,
    /// The cooperative cancel flag was observed between steps: the report is the
    /// partial state and the target was NOT reached.
    Cancelled,
    /// Factory (or `PoolManager`) evidence names pools the store has never seen, and
    /// no creation event was delivered for them: the exchange is UNRECONCILED, so
    /// the run is not complete and says why instead of pretending an empty registry
    /// is a finished one.
    DiscoveryIncomplete {
        /// How many factory-reported pools have no committed row. Zero for a
        /// family whose manager does not enumerate its pools.
        candidates: u64,
        /// Whether the discovery scan covered the whole creation history it
        /// needed: false when the lookback window truncated it.
        covered_history: bool,
        /// Whether the discovery scan was REFUSED because the node no longer
        /// serves the creation range (a family whose manager enumerates no
        /// candidates has only this signal).
        range_unavailable: bool,
    },
    /// The step budget ran out before the target was reached.
    StepBudget {
        /// The steps spent.
        steps: usize,
        /// The target the run was driving at, when a ceiling named one.
        target: Option<BlockCoordinate>,
    },
}

/// What a coordinator-driven run reports: the derived view plus the evidence a
/// surface renders beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorRunReport {
    /// The derived per-pool report (ADR-119 D8), read from the rows.
    pub view: SyncReportView,
    /// How the run stopped.
    pub stop: RunStop,
    /// One entry per snapshot batch that committed.
    pub batches: Vec<BatchTiming>,
    /// Snapshot batches that aborted uncommitted (pruning or a persist failure).
    pub aborted_batches: u64,
    /// How many registered pools exceed the factory candidates (`view.total()`
    /// minus `reported`). Non-zero means a pool entered the store from evidence
    /// outside the factory census: a reconciliation contradiction, recorded
    /// rather than hidden by a saturating subtraction.
    pub reconciliation_overshoot: u64,
    /// Pools marked `ResnapshotRequired` during the run.
    pub resnapshot_marks: u64,
    /// The factory's candidate addresses still without a committed row when the run
    /// stopped. Identities, so an operator sees WHICH pools were not reconciled.
    pub unreconciled: Vec<Address>,
    /// The exchange's durable verified discovery/event scan frontier at report
    /// time, distinct from per-pool liquidity coverage.
    pub scan_frontier: Option<ScanFrontier>,
    /// The last canonical head this run selected.
    pub last_head: Option<BlockCoordinate>,
    /// Whether this run reached forward completeness from a live-verified
    /// canonical legacy baseline (ADR-120 R3) without a genesis claim.
    pub baseline_covered: bool,
    /// Whether the independent durable genesis coverage claim is set.
    pub discovery_from_genesis: bool,
    /// The durable legacy baseline block, when one exists.
    pub legacy_baseline_block: Option<u64>,
    /// The durable legacy baseline hash, when one exists.
    pub legacy_baseline_hash: Option<String>,
    /// The durable legacy baseline provenance source, when one exists.
    pub legacy_baseline_source: Option<String>,
    /// The durable legacy baseline verification result, when one exists.
    pub legacy_baseline_verification: Option<String>,
}

impl CoordinatorRunReport {
    /// Whether the run reached the target it was driving at. A cancelled or
    /// budget-exhausted run is never complete, whatever its counters say.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.stop == RunStop::Complete
    }

    /// The discovery-completeness rendering: baseline forward completeness is
    /// never rendered as genesis coverage (ADR-120 R4).
    #[must_use]
    pub fn discovery_text(&self) -> String {
        if self.baseline_covered {
            format!(
                "forward-complete from legacy baseline at block {} (not genesis coverage)",
                self.legacy_baseline_block.unwrap_or_default()
            )
        } else if self.discovery_from_genesis {
            format!(
                "from genesis: yes; scanned through {}",
                self.scan_frontier.map_or_else(
                    || "unknown".to_string(),
                    |frontier| frontier.coordinate().block_number().to_string()
                )
            )
        } else {
            format!(
                "from genesis: no; scanned through {}",
                self.scan_frontier.map_or_else(
                    || "none".to_string(),
                    |frontier| frontier.coordinate().block_number().to_string()
                )
            )
        }
    }
}

/// Drive one exchange through the coordinator: assemble its family's adapter,
/// then catch up and snapshot until the target is reached, the cancel flag is
/// observed, or the step budget runs out.
///
/// # Errors
///
/// [`CoordinatorRunError::MissingPoolManager`] when a V4 exchange has no configured
/// `PoolManager`, [`CoordinatorRunError::MalformedPool`] when a committed row
/// cannot be projected onto a read identity, [`CoordinatorRunError::Census`] when
/// the factory enumeration or a census read fails,
/// [`CoordinatorRunError::Assembly`] when the family adapter cannot be built from
/// the census, [`CoordinatorRunError::Ceiling`] when the node cannot resolve the
/// ceiling's block, [`CoordinatorRunError::Db`] for a store read failure, and
/// [`CoordinatorRunError::Coordinator`] for any coordinator refusal.
#[expect(clippy::result_large_err)]
pub fn run_exchange_sync<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let fence = begin_fence(db, std::slice::from_ref(exchange), ceiling, false)?;
    let result = run_exchange_with_fence(db, provider, exchange, ceiling, cancel, plan, &fence);
    finalize_fence(&fence, result)
}

/// Drive every selected exchange under ONE sorted multi-exchange guard and one
/// admitted chain-level run, before any exchange RPC or write. The returned
/// reports are in selection order and stop at the first cancellation or error.
///
/// # Errors
///
/// The fence/registry refusal before any exchange work, or the first exchange
/// failure; every selected exchange's record receives that terminal outcome.
#[expect(clippy::needless_pass_by_value, clippy::result_large_err)]
pub fn run_exchanges_sync<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchanges: &[ExchangeSpec],
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
) -> Result<Vec<CoordinatorRunReport>, CoordinatorRunError> {
    if exchanges.is_empty() {
        return Ok(Vec::new());
    }
    let fence = begin_fence(db, exchanges, ceiling, false)?;
    let result = (|| {
        let mut reports = Vec::with_capacity(exchanges.len());
        for exchange in exchanges {
            if cancel.load(Ordering::Acquire) {
                record_stopping(&fence)?;
                break;
            }
            let report = run_exchange_with_fence(
                db,
                provider.clone(),
                exchange,
                ceiling,
                cancel,
                plan,
                &fence,
            )?;
            let cancelled = report.stop == RunStop::Cancelled;
            reports.push(report);
            if cancelled {
                break;
            }
        }
        Ok(reports)
    })();
    match result {
        Ok(reports) => {
            let stop = fold_report_stop(&reports, cancel);
            let outcome = RunOutcome {
                reason: report_stop_reason(&stop),
                last_error: report_stop_error(&stop),
            };
            if let Err(error) = fence.borrow_mut().stop(outcome, now_ms()) {
                return Err(CoordinatorRunError::Fence(error));
            }
            Ok(reports)
        }
        Err(error) => {
            let reason = error_stop_reason(&error);
            let last_error = error.to_string();
            let _ = record_stopping(&fence);
            if let Err(stop_error) = fence.borrow_mut().stop(
                RunOutcome {
                    reason,
                    last_error: Some(last_error),
                },
                now_ms(),
            ) {
                return Err(CoordinatorRunError::Fence(stop_error));
            }
            Err(error)
        }
    }
}

#[expect(clippy::result_large_err)]
fn run_exchange_with_fence<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
    fence: &CoordinatorFence<'db>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let started = Instant::now();
    progress::exchange_start(exchange.chain_id, exchange.id, &exchange.name);
    let result = match exchange.family {
        PoolFamily::V4 => run_v4(db, provider, exchange, ceiling, cancel, plan, fence),
        PoolFamily::V2 => run_v2(
            db,
            provider,
            exchange,
            ceiling,
            cancel,
            plan,
            FactoryEnumerator::AllPairs,
            fence,
        ),
        PoolFamily::AerodromeV2 => run_v2(
            db,
            provider,
            exchange,
            ceiling,
            cancel,
            plan,
            FactoryEnumerator::AllPools,
            fence,
        ),
        PoolFamily::V3 | PoolFamily::AerodromeV3 => {
            run_v3(db, provider, exchange, ceiling, cancel, plan, fence)
        }
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(report) => progress::exchange_done(
            exchange.chain_id,
            exchange.id,
            &exchange.name,
            run_stop_label(&report.stop),
            elapsed_ms,
            report.view.ready(),
            report.view.total(),
            report.view.incomplete_count(),
        ),
        Err(_) => progress::exchange_done(
            exchange.chain_id,
            exchange.id,
            &exchange.name,
            "failed",
            elapsed_ms,
            0,
            0,
            0,
        ),
    }
    result
}

fn run_stop_label(stop: &RunStop) -> &'static str {
    match stop {
        RunStop::Complete => "complete",
        RunStop::Cancelled => "cancelled",
        RunStop::StepBudget { .. } => "step_budget",
        RunStop::DiscoveryIncomplete { .. } => "discovery_incomplete",
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

#[expect(clippy::result_large_err)]
fn exchange_projection<'db>(
    db: &'db PoolUpdaterDb<'db>,
    exchange: &ExchangeSpec,
) -> Result<ProjectionId, CoordinatorRunError> {
    let database = db.main_database_file().ok_or_else(|| {
        CoordinatorRunError::Db(DbError::Decode(
            "a coordinator run needs a file-backed database: its fences name a path".to_string(),
        ))
    })?;
    Ok(ProjectionId::pool_exchange(
        database,
        exchange.chain_id,
        exchange.id,
    )?)
}

fn run_target_spec(ceiling: Option<u64>, forever: bool) -> String {
    if forever {
        "forever".to_string()
    } else {
        match ceiling {
            Some(number) => format!("one_shot:{number}"),
            None => "one_shot:head".to_string(),
        }
    }
}

#[expect(clippy::result_large_err)]
fn begin_fence<'db>(
    db: &'db PoolUpdaterDb<'db>,
    exchanges: &[ExchangeSpec],
    ceiling: Option<u64>,
    forever: bool,
) -> Result<CoordinatorFence<'db>, CoordinatorRunError> {
    let projections = exchanges
        .iter()
        .map(|exchange| exchange_projection(db, exchange))
        .collect::<Result<Vec<_>, _>>()?;
    let started = now_ms();
    let request = RunStart {
        mode: Mode::Continuous,
        target_spec: Some(run_target_spec(ceiling, forever)),
        family: Some("pool".to_string()),
        pending_action_resolved: false,
        now_ms: started,
    };
    let fence = Rc::new(RefCell::new(PoolCoordinatorRun::acquire(
        db,
        &projections,
        &request,
    )?));
    if let Err(error) = fence.borrow_mut().record_status(
        &StatusUpdate {
            lifecycle: Some(Lifecycle::CatchingUp),
            ..StatusUpdate::default()
        },
        started,
    ) {
        let reason = error.stop_reason();
        let _ = fence.borrow_mut().stop(
            RunOutcome {
                reason,
                last_error: Some(error.to_string()),
            },
            now_ms(),
        );
        return Err(CoordinatorRunError::Fence(error));
    }
    Ok(fence)
}

#[expect(clippy::result_large_err)]
fn record_stopping(fence: &CoordinatorFence<'_>) -> Result<(), CoordinatorRunError> {
    fence
        .borrow_mut()
        .record_status(
            &StatusUpdate {
                lifecycle: Some(Lifecycle::Stopping),
                ..StatusUpdate::default()
            },
            now_ms(),
        )
        .map(|_| ())
        .map_err(CoordinatorRunError::Fence)
}

#[expect(clippy::result_large_err)]
fn finalize_fence(
    fence: &CoordinatorFence<'_>,
    result: Result<CoordinatorRunReport, CoordinatorRunError>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    match result {
        Ok(report) => {
            let outcome = RunOutcome {
                reason: report_stop_reason(&report.stop),
                last_error: report_stop_error(&report.stop),
            };
            fence
                .borrow_mut()
                .stop(outcome, now_ms())
                .map_err(CoordinatorRunError::Fence)?;
            Ok(report)
        }
        Err(error) => {
            let reason = error_stop_reason(&error);
            let last_error = error.to_string();
            let _ = record_stopping(fence);
            if let Err(stop_error) = fence.borrow_mut().stop(
                RunOutcome {
                    reason,
                    last_error: Some(last_error),
                },
                now_ms(),
            ) {
                return Err(CoordinatorRunError::Fence(stop_error));
            }
            Err(error)
        }
    }
}

fn report_stop_reason(stop: &RunStop) -> StopReason {
    match stop {
        RunStop::Complete => StopReason::TargetComplete,
        RunStop::Cancelled => StopReason::Cancelled,
        RunStop::StepBudget { .. } | RunStop::DiscoveryIncomplete { .. } => {
            StopReason::AdministrativeStop
        }
    }
}

fn report_stop_error(stop: &RunStop) -> Option<String> {
    match stop {
        RunStop::Complete | RunStop::Cancelled => None,
        RunStop::StepBudget { steps, target } => Some(format!(
            "step budget exhausted after {steps} step(s); target {target:?}"
        )),
        RunStop::DiscoveryIncomplete {
            candidates,
            covered_history,
            range_unavailable,
        } => Some(format!(
            "discovery incomplete: {candidates} candidate(s) unreconciled; covered_history={covered_history}; range_unavailable={range_unavailable}"
        )),
    }
}

fn fold_report_stops(reports: &[CoordinatorRunReport]) -> RunStop {
    if reports.is_empty() {
        return RunStop::Complete;
    }
    let mut folded = RunStop::Complete;
    for report in reports {
        let rank = |stop: &RunStop| match stop {
            RunStop::DiscoveryIncomplete { .. } => 3,
            RunStop::StepBudget { .. } => 2,
            RunStop::Cancelled => 1,
            RunStop::Complete => 0,
        };
        if rank(&report.stop) > rank(&folded) {
            folded = report.stop.clone();
        }
    }
    folded
}

fn fold_report_stop(reports: &[CoordinatorRunReport], cancel: &AtomicBool) -> RunStop {
    if reports.is_empty() {
        return if cancel.load(Ordering::Acquire) {
            RunStop::Cancelled
        } else {
            RunStop::Complete
        };
    }
    let mut folded = if cancel.load(Ordering::Acquire) {
        RunStop::Cancelled
    } else {
        RunStop::Complete
    };
    let report_stop = fold_report_stops(reports);
    let rank = |stop: &RunStop| match stop {
        RunStop::DiscoveryIncomplete { .. } => 3,
        RunStop::StepBudget { .. } => 2,
        RunStop::Cancelled => 1,
        RunStop::Complete => 0,
    };
    if rank(&report_stop) > rank(&folded) {
        folded = report_stop;
    }
    folded
}

#[expect(clippy::match_same_arms)]
fn error_stop_reason(error: &CoordinatorRunError) -> StopReason {
    match error {
        CoordinatorRunError::Fence(error) => error.stop_reason(),
        CoordinatorRunError::Db(error) => error.stop_reason(),
        CoordinatorRunError::Coordinator(CoordinatorError::Fence(error)) => error.stop_reason(),
        CoordinatorRunError::Coordinator(CoordinatorError::Db(error)) => error.stop_reason(),
        CoordinatorRunError::Coordinator(CoordinatorError::Store(error)) => match error {
            degenbot_db::sync::PoolSyncError::Db(error) => error.stop_reason(),
            degenbot_db::sync::PoolSyncError::Fence(error) => error.stop_reason(),
            _ => StopReason::InternalFailure,
        },
        CoordinatorRunError::Coordinator(
            CoordinatorError::Adapter(_)
            | CoordinatorError::Incomplete { .. }
            | CoordinatorError::LegacyBaselineUnverified { .. },
        )
        | CoordinatorRunError::Ceiling(_)
        | CoordinatorRunError::Census { .. } => StopReason::AnchorUnavailable,
        // Legacy adoption refusals are anchor-level operator actions, not a
        // destructive pool reset: `AnchorUnavailable` is the retryable,
        // clear-updater-compatible stop reason, so after
        // `pool adopt-legacy --resnapshot-unresolved` a normal update is
        // admitted without a forced pool reset (ADR-119 W10).
        CoordinatorRunError::Coordinator(
            CoordinatorError::LegacyAdoptionRequired { .. }
            | CoordinatorError::LegacyBaselineInvalidated { .. }
            | CoordinatorError::AnchorWithinLookback { .. },
        ) => StopReason::AnchorUnavailable,
        CoordinatorRunError::Coordinator(
            CoordinatorError::ZeroBatchLimit
            | CoordinatorError::StalePin { .. }
            | CoordinatorError::PinMismatch { .. }
            | CoordinatorError::PinReorg { .. }
            | CoordinatorError::SnapshotSubjectsMismatch,
        )
        | CoordinatorRunError::MalformedPool { .. }
        | CoordinatorRunError::Assembly { .. } => StopReason::InternalFailure,
        CoordinatorRunError::MissingPoolManager { .. } => StopReason::ObservationUnavailable,
    }
}

/// The retained snapshot-batch timing window for a continuous `Forever` run.
/// One-shot runs keep all timings (bounded by `MAX_STEPS`); a Forever run only
/// reports its most recent bounded tail so process memory cannot grow with
/// lifetime snapshot count.
pub const FOREVER_MAX_RETAINED_BATCH_TIMINGS: usize = 64;

/// Drive one exchange as a continuous `Forever` follower.
///
/// # Errors
///
/// The same assembly, fence, coordinator, and database failures as
/// [`run_exchange_sync`]; the held fence is released on every exit while a
/// crash leaves the active record for stale-run recovery.
#[expect(clippy::result_large_err)]
pub fn run_exchange_forever<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
    poll_interval: Duration,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let mut reports = run_exchanges_forever(
        db,
        provider,
        std::slice::from_ref(exchange),
        cancel,
        plan,
        poll_interval,
    )?;
    reports.pop().ok_or_else(|| CoordinatorRunError::Assembly {
        exchange_id: exchange.id,
        reason: String::from("the Forever run produced no report"),
    })
}

/// Drive every selected exchange as one chain-level continuous `Forever` run
/// under ONE sorted multi-exchange guard and one admitted run identity.
///
/// Each outer round advances every non-idle exchange by one bounded
/// `coordinator.step()` in round-robin order. An exchange that reaches the head
/// becomes idle without blocking later exchanges; later exchanges continue to
/// catch up and commit until the shared cancellation flag ends the chain. Every
/// scope records its own lifecycle/checkpoint evidence through the shared run
/// record, and the whole chain is terminalized on cancel or any error.
///
/// # Errors
///
/// The fence/registry refusal before any exchange work, or the first exchange
/// assembly/step failure; every selected exchange's record receives that
/// terminal outcome. Preparation and stepping share one closure so every
/// post-acquisition error is finalized.
#[expect(
    clippy::needless_pass_by_value,
    clippy::result_large_err,
    clippy::too_many_lines
)]
pub fn run_exchanges_forever<'db, 'ctx>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchanges: &[ExchangeSpec],
    cancel: &'ctx AtomicBool,
    plan: V4SnapshotReadPlan,
    poll_interval: Duration,
) -> Result<Vec<CoordinatorRunReport>, CoordinatorRunError>
where
    'db: 'ctx,
{
    if exchanges.is_empty() {
        return Ok(Vec::new());
    }
    let fence = begin_fence(db, exchanges, None, true)?;
    let result = (|| -> Result<Vec<CoordinatorRunReport>, CoordinatorRunError> {
        let mut members: Vec<ChainForeverMember<'db, 'ctx>> = Vec::with_capacity(exchanges.len());
        let run_started = Instant::now();
        for exchange in exchanges {
            let projection = exchange_projection(db, exchange)?;
            progress::exchange_start(exchange.chain_id, exchange.id, &exchange.name);
            let member = match exchange.family {
                PoolFamily::V4 => {
                    let (coordinator, context) =
                        prepare_v4_fenced(db, provider.clone(), exchange, &plan, cancel, &fence)?;
                    ChainForeverMember::V4(ForeverMember::new(projection, coordinator, context))
                }
                PoolFamily::V2 => {
                    let (coordinator, context) = assemble_v2_run_with_fence(
                        db,
                        provider.clone(),
                        exchange,
                        None,
                        &plan,
                        cancel,
                        FactoryEnumerator::AllPairs,
                        Some(&fence),
                    )?;
                    ChainForeverMember::V2(ForeverMember::new(projection, coordinator, context))
                }
                PoolFamily::AerodromeV2 => {
                    let (coordinator, context) = assemble_v2_run_with_fence(
                        db,
                        provider.clone(),
                        exchange,
                        None,
                        &plan,
                        cancel,
                        FactoryEnumerator::AllPools,
                        Some(&fence),
                    )?;
                    ChainForeverMember::V2(ForeverMember::new(projection, coordinator, context))
                }
                PoolFamily::V3 | PoolFamily::AerodromeV3 => {
                    let (coordinator, context) =
                        prepare_v3_fenced(db, provider.clone(), exchange, &plan, cancel, &fence)?;
                    ChainForeverMember::V3(ForeverMember::new(projection, coordinator, context))
                }
            };
            members.push(member);
        }
        for member in &mut members {
            member.recover_stale()?;
        }
        let chain_id = exchanges
            .first()
            .map_or(0, |exchange| exchange.chain_id.cast_unsigned());
        let chain_exchange_id = exchanges.first().map_or(0, |exchange| exchange.id);
        let stop;
        'cycles: loop {
            if cancel.load(Ordering::Acquire) {
                record_stopping(&fence)?;
                stop = RunStop::Cancelled;
                break;
            }
            let head = resolve_forever_head(&provider, chain_id, chain_exchange_id)?;
            let mut all_idle = true;
            for member in &mut members {
                if cancel.load(Ordering::Acquire) {
                    record_stopping(&fence)?;
                    stop = RunStop::Cancelled;
                    break 'cycles;
                }
                if member.idle_at(head) {
                    member.record_idle(&fence, head)?;
                    continue;
                }
                match member.step(&fence, head)? {
                    MemberStep::Progress => all_idle = false,
                    MemberStep::Idle => {}
                    MemberStep::DiscoveryIncomplete(reason) => {
                        stop = reason;
                        break 'cycles;
                    }
                }
            }
            if all_idle {
                if cancel.load(Ordering::Acquire) {
                    record_stopping(&fence)?;
                    stop = RunStop::Cancelled;
                    break;
                }
                std::thread::sleep(poll_interval);
            }
        }
        let mut reports = Vec::with_capacity(members.len());
        for member in &members {
            reports.push(member.report(stop.clone())?);
        }
        let elapsed_ms = u64::try_from(run_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        for (exchange, report) in exchanges.iter().zip(&reports) {
            progress::exchange_done(
                exchange.chain_id,
                exchange.id,
                &exchange.name,
                run_stop_label(&report.stop),
                elapsed_ms,
                report.view.ready(),
                report.view.total(),
                report.view.incomplete_count(),
            );
        }
        Ok(reports)
    })();
    finalize_chain_fence(&fence, result)
}

#[expect(clippy::result_large_err)]
fn resolve_forever_head(
    provider: &AlloyProvider,
    chain_id: u64,
    exchange_id: i64,
) -> Result<BlockCoordinate, CoordinatorRunError> {
    let number = bridged_block_on(provider.get_block_number()).map_err(|error| {
        CoordinatorRunError::Census {
            exchange_id,
            reason: format!("the head read failed: {error}"),
        }
    })?;
    let anchor = bridged_block_on(resolve_anchor_at_for_chain(provider, chain_id, number))?;
    Ok(BlockCoordinate::new(anchor.number(), anchor.hash()))
}

#[expect(clippy::result_large_err)]
fn finalize_chain_fence(
    fence: &CoordinatorFence<'_>,
    result: Result<Vec<CoordinatorRunReport>, CoordinatorRunError>,
) -> Result<Vec<CoordinatorRunReport>, CoordinatorRunError> {
    match result {
        Ok(reports) => {
            let stop = fold_report_stops(&reports);
            let outcome = RunOutcome {
                reason: report_stop_reason(&stop),
                last_error: report_stop_error(&stop),
            };
            fence
                .borrow_mut()
                .stop(outcome, now_ms())
                .map_err(CoordinatorRunError::Fence)?;
            Ok(reports)
        }
        Err(error) => {
            let reason = error_stop_reason(&error);
            let last_error = error.to_string();
            let _ = record_stopping(fence);
            if let Err(stop_error) = fence.borrow_mut().stop(
                RunOutcome {
                    reason,
                    last_error: Some(last_error),
                },
                now_ms(),
            ) {
                return Err(CoordinatorRunError::Fence(stop_error));
            }
            Err(error)
        }
    }
}

fn retain_batch_timing(batches: &mut Vec<BatchTiming>, timing: BatchTiming) {
    if batches.len() >= FOREVER_MAX_RETAINED_BATCH_TIMINGS {
        let overflow = batches.len() + 1 - FOREVER_MAX_RETAINED_BATCH_TIMINGS;
        batches.drain(0..overflow);
    }
    batches.push(timing);
}

#[derive(Debug)]
enum MemberStep {
    Progress,
    Idle,
    DiscoveryIncomplete(RunStop),
}

#[expect(clippy::type_complexity)]
struct ForeverMember<'ctx, A: PoolSyncAdapter, S: PoolSyncStore> {
    coordinator: PoolSyncCoordinator<A, S>,
    projection: ProjectionId,
    reported: u64,
    candidates: Vec<Address>,
    recheck: Box<dyn Fn(&[Address]) -> Result<Vec<Address>, CoordinatorRunError> + 'ctx>,
    durable_coverage: Box<dyn Fn(bool) -> Result<bool, CoordinatorRunError> + 'ctx>,
    discovery_refused: bool,
    head_unverified: bool,
    unreconciled: Vec<Address>,
    batches: Vec<BatchTiming>,
    aborted_batches: u64,
    resnapshot_marks: u64,
    idle_head: Option<BlockCoordinate>,
    baseline_covered: bool,
}

impl<'ctx, A: PoolSyncAdapter, S: PoolSyncStore> ForeverMember<'ctx, A, S> {
    fn new(
        projection: ProjectionId,
        coordinator: PoolSyncCoordinator<A, S>,
        context: RunContext<'ctx>,
    ) -> Self {
        let RunContext {
            target: _,
            reported,
            cancel: _,
            candidates,
            recheck,
            durable_coverage,
        } = context;
        Self {
            coordinator,
            projection,
            reported,
            candidates,
            recheck,
            durable_coverage,
            discovery_refused: false,
            head_unverified: false,
            unreconciled: Vec::new(),
            batches: Vec::new(),
            aborted_batches: 0,
            resnapshot_marks: 0,
            idle_head: None,
            baseline_covered: false,
        }
    }

    #[expect(clippy::result_large_err)]
    fn recover_stale(&mut self) -> Result<(), CoordinatorRunError> {
        self.coordinator.recover_stale_snapshotting()?;
        Ok(())
    }

    fn idle_at(&self, head: BlockCoordinate) -> bool {
        self.idle_head == Some(head)
    }

    #[expect(clippy::result_large_err)]
    fn update_status(
        &self,
        fence: &CoordinatorFence<'_>,
        update: &StatusUpdate,
    ) -> Result<(), CoordinatorRunError> {
        fence
            .borrow_mut()
            .record_scope_status(&self.projection, update, now_ms())
            .map(|_| ())
            .map_err(CoordinatorRunError::Fence)
    }

    #[expect(clippy::result_large_err)]
    fn record_idle(
        &mut self,
        fence: &CoordinatorFence<'_>,
        head: BlockCoordinate,
    ) -> Result<(), CoordinatorRunError> {
        let newly_idle = self.idle_head != Some(head);
        self.idle_head = Some(head);
        if newly_idle {
            self.coordinator.emit_idle(head.block_number());
        }
        self.update_status(
            fence,
            &StatusUpdate {
                lifecycle: Some(Lifecycle::Following),
                observed_head: i64::try_from(head.block_number()).ok(),
                evidence: Some(EvidenceUsage {
                    rows: None,
                    bytes: None,
                    checkpoint: Some(format!(
                        "idle:{}:{}",
                        head.block_number(),
                        head.block_hash()
                    )),
                }),
                ..StatusUpdate::default()
            },
        )
    }

    #[expect(clippy::result_large_err, clippy::too_many_lines)]
    fn step(
        &mut self,
        fence: &CoordinatorFence<'_>,
        head: BlockCoordinate,
    ) -> Result<MemberStep, CoordinatorRunError> {
        let started = Instant::now();
        let step_outcome = self.coordinator.step()?;
        let elapsed = started.elapsed();
        let trace_entries = self.coordinator.drain_trace();
        let mut checkpoint: Option<(BlockCoordinate, &'static str)> = None;
        for trace_entry in trace_entries {
            match trace_entry {
                CoordinatorTrace::DiscoveryRangeUnavailable { head } => {
                    self.discovery_refused = true;
                    checkpoint = Some((head, "discovery_range_unavailable"));
                }
                CoordinatorTrace::CatchUpHeadUnverified { head } => {
                    self.head_unverified = true;
                    checkpoint = Some((head, "unverified_head"));
                }
                CoordinatorTrace::SnapshotBatchAborted { pin, .. } => {
                    self.aborted_batches += 1;
                    checkpoint = Some((pin, "snapshot_aborted"));
                }
                CoordinatorTrace::PoolsMarkedResnapshotRequired { subjects, .. } => {
                    self.resnapshot_marks += u64::try_from(subjects.len()).unwrap_or(0);
                }
                CoordinatorTrace::SnapshotCommitted { pin, subjects } => {
                    retain_batch_timing(
                        &mut self.batches,
                        BatchTiming {
                            pin,
                            subjects: subjects.len(),
                            elapsed,
                        },
                    );
                    checkpoint = Some((pin, "snapshot"));
                }
                CoordinatorTrace::CoverageAdvanced { through, .. } => {
                    checkpoint = Some((through, "coverage"));
                }
                _ => {}
            }
        }
        if checkpoint.is_none() {
            checkpoint = match step_outcome {
                StepOutcome::CaughtUpOnly { head } => Some((head, "caught_up")),
                StepOutcome::Snapshotted { pin, .. } => Some((pin, "snapshot")),
                StepOutcome::SnapshotAborted { pin, .. } => Some((pin, "snapshot_aborted")),
            };
        }
        let view = self.coordinator.report()?;
        self.coordinator.emit_state(&view);
        let scan_from_genesis = self.coordinator.verified_scanned_from() == Some(0);
        let covered_from_scan = (self.durable_coverage)(
            scan_from_genesis && !self.discovery_refused && !self.head_unverified,
        )?;
        let baseline_covered = !self.discovery_refused
            && !self.head_unverified
            && self
                .coordinator
                .baseline_covered(Some(head), head)
                .map_err(CoordinatorError::Store)?;
        self.baseline_covered = baseline_covered;
        let missing = (self.recheck)(self.candidates.as_slice())?;
        let unreconciled_count = u64::try_from(missing.len()).unwrap_or(0);
        let catch_up_complete = self.coordinator.catch_up_complete();
        let discovery_incomplete = self.discovery_refused
            || self.head_unverified
            || (catch_up_complete
                && (!(covered_from_scan || baseline_covered) || !missing.is_empty()));
        let complete = !discovery_incomplete && view.is_complete_for(head);
        let lifecycle = if discovery_incomplete || view.incomplete_count() > 0 || !complete {
            Lifecycle::CatchingUp
        } else {
            Lifecycle::Following
        };
        let mut update = StatusUpdate {
            lifecycle: Some(lifecycle),
            ..StatusUpdate::default()
        };
        if let Some((coordinate, kind)) = checkpoint {
            update.observed_head = i64::try_from(coordinate.block_number()).ok();
            update.evidence = Some(EvidenceUsage {
                rows: None,
                bytes: None,
                checkpoint: Some(format!(
                    "{kind}:{}:{}",
                    coordinate.block_number(),
                    coordinate.block_hash()
                )),
            });
        }
        self.update_status(fence, &update)?;
        if discovery_incomplete {
            self.unreconciled = missing;
            return Ok(MemberStep::DiscoveryIncomplete(
                RunStop::DiscoveryIncomplete {
                    candidates: unreconciled_count,
                    covered_history: covered_from_scan || baseline_covered,
                    range_unavailable: self.discovery_refused,
                },
            ));
        }
        if complete {
            self.record_idle(fence, head)?;
            return Ok(MemberStep::Idle);
        }
        self.idle_head = None;
        Ok(MemberStep::Progress)
    }

    #[expect(clippy::result_large_err)]
    fn report(&self, stop: RunStop) -> Result<CoordinatorRunReport, CoordinatorRunError> {
        let final_view = self.coordinator.report()?;
        let reconciliation_overshoot = final_view.total().saturating_sub(self.reported);
        let (
            discovery_from_genesis,
            legacy_baseline_block,
            legacy_baseline_hash,
            legacy_baseline_source,
            legacy_baseline_verification,
        ) = baseline_report_metadata(&self.coordinator)?;
        Ok(CoordinatorRunReport {
            view: final_view,
            reconciliation_overshoot,
            stop,
            batches: self.batches.clone(),
            aborted_batches: self.aborted_batches,
            resnapshot_marks: self.resnapshot_marks,
            unreconciled: self.unreconciled.clone(),
            scan_frontier: self.coordinator.store().scan_frontier().map_err(|error| {
                CoordinatorRunError::Coordinator(CoordinatorError::Store(error))
            })?,
            last_head: self.coordinator.last_head(),
            baseline_covered: self.baseline_covered,
            discovery_from_genesis,
            legacy_baseline_block,
            legacy_baseline_hash,
            legacy_baseline_source,
            legacy_baseline_verification,
        })
    }
}

#[expect(clippy::large_enum_variant)]
enum ChainForeverMember<'db, 'ctx>
where
    'db: 'ctx,
{
    V2(ForeverMember<'ctx, V2PoolAdapter<'db>, DbPoolSyncStore<'db>>),
    V3(ForeverMember<'ctx, V3PoolAdapter<'db>, DbPoolSyncStore<'db>>),
    V4(ForeverMember<'ctx, V4ChainAdapter<V4PoolEvents<'db>>, DbPoolSyncStore<'db>>),
}

impl<'db, 'ctx> ChainForeverMember<'db, 'ctx>
where
    'db: 'ctx,
{
    #[expect(clippy::result_large_err)]
    fn recover_stale(&mut self) -> Result<(), CoordinatorRunError> {
        match self {
            Self::V2(member) => member.recover_stale(),
            Self::V3(member) => member.recover_stale(),
            Self::V4(member) => member.recover_stale(),
        }
    }

    fn idle_at(&self, head: BlockCoordinate) -> bool {
        match self {
            Self::V2(member) => member.idle_at(head),
            Self::V3(member) => member.idle_at(head),
            Self::V4(member) => member.idle_at(head),
        }
    }

    #[expect(clippy::result_large_err)]
    fn record_idle(
        &mut self,
        fence: &CoordinatorFence<'_>,
        head: BlockCoordinate,
    ) -> Result<(), CoordinatorRunError> {
        match self {
            Self::V2(member) => member.record_idle(fence, head),
            Self::V3(member) => member.record_idle(fence, head),
            Self::V4(member) => member.record_idle(fence, head),
        }
    }

    #[expect(clippy::result_large_err)]
    fn step(
        &mut self,
        fence: &CoordinatorFence<'_>,
        head: BlockCoordinate,
    ) -> Result<MemberStep, CoordinatorRunError> {
        match self {
            Self::V2(member) => member.step(fence, head),
            Self::V3(member) => member.step(fence, head),
            Self::V4(member) => member.step(fence, head),
        }
    }

    #[expect(clippy::result_large_err)]
    fn report(&self, stop: RunStop) -> Result<CoordinatorRunReport, CoordinatorRunError> {
        match self {
            Self::V2(member) => member.report(stop),
            Self::V3(member) => member.report(stop),
            Self::V4(member) => member.report(stop),
        }
    }
}

#[expect(clippy::result_large_err)]
fn prepare_v4_fenced<'db, 'ctx>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    plan: &V4SnapshotReadPlan,
    cancel: &'ctx AtomicBool,
    fence: &CoordinatorFence<'db>,
) -> Result<
    (
        PoolSyncCoordinator<V4ChainAdapter<V4PoolEvents<'db>>, DbPoolSyncStore<'db>>,
        RunContext<'ctx>,
    ),
    CoordinatorRunError,
>
where
    'db: 'ctx,
{
    let manager = db
        .pool_manager_for_exchange(exchange.chain_id, exchange.id)?
        .ok_or(CoordinatorRunError::MissingPoolManager {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
        })?;
    let states = db.v4_pool_bootstrap_states_for_manager(exchange.chain_id, manager)?;
    let identities = v4_census(&states, manager)?;
    let known: Vec<PoolSubject> = identities
        .iter()
        .map(|identity| PoolSubject::ManagedPool {
            id: identity.managed_pool_id(),
        })
        .collect();
    let events = V4PoolEvents::from_manager_states(
        db,
        Arc::new(provider.clone()),
        exchange.id,
        exchange.chain_id,
        manager,
        exchange.fee_denominator,
        MAX_BLOCKS_PER_REQUEST,
        &states,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 event half could not be built: {error}"),
    })?;
    let adapter = V4ChainAdapter::new(
        provider,
        exchange.chain_id.cast_unsigned(),
        *plan,
        identities,
        events,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 read half could not be built: {error}"),
    })?;
    let chain_id = exchange.chain_id;
    let exchange_id = exchange.id;
    let store = DbPoolSyncStore::new_fenced(db, exchange_id, Rc::clone(fence));
    let coordinator = assemble(adapter, store, exchange_id, plan, &known)?.with_progress_identity(
        exchange.chain_id,
        exchange.id,
        exchange.name.clone(),
    );
    Ok((
        coordinator,
        RunContext {
            target: None,
            reported: 0,
            cancel,
            candidates: Vec::new(),
            recheck: Box::new(empty_recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                db,
                chain_id,
                exchange_id,
                Some(Rc::clone(fence)),
            )),
        },
    ))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the entry point owns the provider and hands a clone to the adapter, which consumes it"
)]
#[expect(clippy::result_large_err)]
fn run_v4<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
    fence: &CoordinatorFence<'db>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let manager = db
        .pool_manager_for_exchange(exchange.chain_id, exchange.id)?
        .ok_or(CoordinatorRunError::MissingPoolManager {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
        })?;
    // ONE manager-scoped committed-row load feeds both the census and the
    // event half; later agent steps never reload the chain's V4 table.
    let states = db.v4_pool_bootstrap_states_for_manager(exchange.chain_id, manager)?;
    let identities = v4_census(&states, manager)?;
    let known: Vec<PoolSubject> = identities
        .iter()
        .map(|identity| PoolSubject::ManagedPool {
            id: identity.managed_pool_id(),
        })
        .collect();
    let events = V4PoolEvents::from_manager_states(
        db,
        Arc::new(provider.clone()),
        exchange.id,
        exchange.chain_id,
        manager,
        exchange.fee_denominator,
        MAX_BLOCKS_PER_REQUEST,
        &states,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 event half could not be built: {error}"),
    })?;
    let adapter = V4ChainAdapter::new(
        provider.clone(),
        exchange.chain_id.cast_unsigned(),
        plan,
        identities,
        events,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 read half could not be built: {error}"),
    })?;
    let store = DbPoolSyncStore::new_fenced(db, exchange.id, Rc::clone(fence));
    // The ceiling is a TARGET, resolved by ONE header read; no pin is forced.
    let target = resolve_target(&provider, exchange.chain_id.cast_unsigned(), ceiling)?;
    // No enumeration-based reconciliation for V4: the `PoolManager` singleton does
    // not list its pools, so the only discovery evidence is the `Initialize` scan.
    // The uniform rule therefore leans on `covered_history` here: a V4 run whose
    // scan window was truncated cannot claim an empty registry is complete.
    let coordinator = assemble(adapter, store, exchange.id, &plan, &known)?.with_progress_identity(
        exchange.chain_id,
        exchange.id,
        exchange.name.clone(),
    );
    drive_assembled_observed(
        coordinator,
        RunContext {
            target,
            reported: 0,
            cancel,
            candidates: Vec::new(),
            recheck: Box::new(empty_recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                db,
                exchange.chain_id,
                exchange.id,
                Some(Rc::clone(fence)),
            )),
        },
        Some(fence),
    )
}

/// Assemble the V4 run WITHOUT driving it.
///
/// The same split as [`assemble_v2_run`]: each family is monomorphic, so the adapter
/// trait's associated payload types never have to be unified.
///
/// # Errors
///
/// [`CoordinatorRunError::MissingPoolManager`] when the exchange has no manager,
/// [`CoordinatorRunError::MalformedPool`] when a read half cannot be built, and the
/// census, target or store failures the run entry reports.
#[expect(clippy::needless_pass_by_value, clippy::result_large_err)]
pub fn assemble_v4_run<'a>(
    db: &'a PoolUpdaterDb<'a>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    plan: V4SnapshotReadPlan,
    cancel: &'a AtomicBool,
) -> Result<
    (
        PoolSyncCoordinator<V4ChainAdapter<V4PoolEvents<'a>>, DbPoolSyncStore<'a>>,
        RunContext<'a>,
    ),
    CoordinatorRunError,
> {
    let manager = db
        .pool_manager_for_exchange(exchange.chain_id, exchange.id)?
        .ok_or(CoordinatorRunError::MissingPoolManager {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
        })?;
    // ONE manager-scoped committed-row load feeds both the census and the
    // event half; later agent steps never reload the chain's V4 table.
    let states = db.v4_pool_bootstrap_states_for_manager(exchange.chain_id, manager)?;
    let identities = v4_census(&states, manager)?;
    let known: Vec<PoolSubject> = identities
        .iter()
        .map(|identity| PoolSubject::ManagedPool {
            id: identity.managed_pool_id(),
        })
        .collect();
    let events = V4PoolEvents::from_manager_states(
        db,
        Arc::new(provider.clone()),
        exchange.id,
        exchange.chain_id,
        manager,
        exchange.fee_denominator,
        MAX_BLOCKS_PER_REQUEST,
        &states,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 event half could not be built: {error}"),
    })?;
    let adapter = V4ChainAdapter::new(
        provider.clone(),
        exchange.chain_id.cast_unsigned(),
        plan,
        identities,
        events,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 read half could not be built: {error}"),
    })?;
    let store = DbPoolSyncStore::new(db, exchange.id);
    let target = resolve_target(&provider, exchange.chain_id.cast_unsigned(), ceiling)?;
    let coordinator = assemble(adapter, store, exchange.id, &plan, &known)?.with_progress_identity(
        exchange.chain_id,
        exchange.id,
        exchange.name.clone(),
    );
    Ok((
        coordinator,
        RunContext {
            target,
            reported: 0,
            cancel,
            candidates: Vec::new(),
            recheck: Box::new(empty_recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                db,
                exchange.chain_id,
                exchange.id,
                None,
            )),
        },
    ))
}

/// The serialized loop every family shares: build the coordinator over the
/// adapter and the cursor store, then catch up and snapshot toward `target`,
/// stopping on the cancel flag or the step budget.
///
/// Family-specific assembly stops at the adapter, so this function names no
/// family type.
///
/// # Errors
///
/// [`CoordinatorRunError`] for any coordinator refusal (store, adapter, pin or
/// hash failure).
/// What a run needs once its coordinator exists: the target it drives toward, the
/// candidate count it reconciles against, whether the discovery scan covered all
/// history, and the cancel latch it observes.
#[expect(clippy::type_complexity)]
pub struct RunContext<'a> {
    pub target: Option<BlockCoordinate>,
    pub reported: u64,
    pub cancel: &'a AtomicBool,
    /// The factory's candidate addresses with no committed row at assembly time.
    /// Completion requires EACH to hold a row, so a pool gained elsewhere cannot
    /// cancel an unreconciled candidate the way a count could.
    pub candidates: Vec<Address>,
    /// Re-reads those addresses and answers the ones still without a row.
    pub recheck: Box<dyn Fn(&[Address]) -> Result<Vec<Address>, CoordinatorRunError> + 'a>,
    /// The DURABLE coverage predicate: given whether this scan began at block 0, it
    /// records that fact when true and returns what the database says the exchange's
    /// discovery has ever covered. This — not a process-local scan bound — decides
    /// completion, so a resumed run can finish (ADR-120 P2).
    pub durable_coverage: Box<dyn Fn(bool) -> Result<bool, CoordinatorRunError> + 'a>,
}

#[cfg(test)]
std::thread_local! {
    static DISCOVERY_FENCE_FAULT_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn arm_discovery_fence_fault_hook(hook: impl FnOnce() + 'static) {
    DISCOVERY_FENCE_FAULT_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
pub(crate) fn clear_discovery_fence_fault_hook() {
    DISCOVERY_FENCE_FAULT_HOOK.with(|slot| {
        let _ = slot.borrow_mut().take();
    });
}

#[cfg(test)]
fn run_discovery_fence_fault_hook() {
    DISCOVERY_FENCE_FAULT_HOOK.with(|slot| {
        let hook = slot.borrow_mut().take();
        if let Some(hook) = hook {
            hook();
        }
    });
}

#[cfg(not(test))]
fn run_discovery_fence_fault_hook() {}

/// The durable coverage closure for one exchange: records the claim when a scan
/// really began at block 0, then answers what the database holds. The answer is
/// cached for the run, so a multi-step run issues at most one claim write and one
/// read instead of UPDATE+SELECT on every step.
#[expect(clippy::result_large_err)]
fn durable_coverage_reader<'a>(
    db: &'a PoolUpdaterDb<'a>,
    chain_id: i64,
    exchange_id: i64,
    fence: Option<CoordinatorFence<'a>>,
) -> impl Fn(bool) -> Result<bool, CoordinatorRunError> + 'a {
    let recorded = Cell::new(false);
    let covered = Cell::new(None::<bool>);
    move |scan_from_genesis| {
        if scan_from_genesis && !recorded.get() {
            if covered.get() != Some(true) {
                if let Some(fence) = fence.as_ref() {
                    db.pool_sync_transaction::<(), CoordinatorError>(exchange_id, |tx| {
                        fence.borrow().reconcile_guard()?;
                        run_discovery_fence_fault_hook();
                        tx.mark_exchange_discovered_from_genesis(chain_id)?;
                        fence.borrow().reconcile_guard()?;
                        Ok(())
                    })
                    .map_err(|error| match error {
                        CoordinatorError::Fence(error) => CoordinatorRunError::Fence(error),
                        other => CoordinatorRunError::Coordinator(other),
                    })?;
                } else {
                    // Low-level test-composition path only: runtime entries always
                    // install the admitted fence and take the transaction branch.
                    db.mark_exchange_discovered_from_genesis(chain_id, exchange_id)
                        .map_err(|error| CoordinatorRunError::Census {
                            exchange_id,
                            reason: format!("recording discovery coverage failed: {error}"),
                        })?;
                }
                covered.set(Some(true));
            }
            recorded.set(true);
        }
        if let Some(answer) = covered.get() {
            return Ok(answer);
        }
        let answer = db
            .exchange_discovered_from_genesis(chain_id, exchange_id)
            .map_err(|error| CoordinatorRunError::Census {
                exchange_id,
                reason: format!("reading discovery coverage failed: {error}"),
            })?;
        covered.set(Some(answer));
        Ok(answer)
    }
}

/// A recheck for a family that enumerates no candidates: there is nothing to answer.
#[expect(clippy::result_large_err, clippy::unnecessary_wraps)]
fn empty_recheck(_addresses: &[Address]) -> Result<Vec<Address>, CoordinatorRunError> {
    Ok(Vec::new())
}

/// Assemble a run's coordinator and stop there, so a caller that needs the step loop
/// (an interruption-aware driver, a fault campaign) composes exactly what the run
/// entry composes instead of rebuilding it.
///
/// # Errors
///
/// [`CoordinatorRunError`] from the composition, as the run entry reports it.
#[expect(clippy::result_large_err)]
fn assemble<A: PoolSyncAdapter, S: PoolSyncStore>(
    adapter: A,
    store: S,
    exchange_id: i64,
    plan: &V4SnapshotReadPlan,
    known: &[PoolSubject],
) -> Result<PoolSyncCoordinator<A, S>, CoordinatorRunError> {
    PoolSyncCoordinator::new(adapter, store, exchange_id, plan.batch_size(), known)
        .map_err(CoordinatorRunError::Coordinator)
}

/// Drive an already-assembled coordinator to its stop condition.
///
/// # Errors
///
/// [`CoordinatorRunError`] when a step fails.
#[expect(clippy::result_large_err)]
pub fn drive_assembled<A: PoolSyncAdapter, S: PoolSyncStore>(
    coordinator: PoolSyncCoordinator<A, S>,
    context: RunContext<'_>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    drive_assembled_observed(coordinator, context, None)
}

#[expect(
    clippy::result_large_err,
    clippy::similar_names,
    clippy::too_many_lines
)]
fn drive_assembled_observed<A: PoolSyncAdapter, S: PoolSyncStore>(
    mut coordinator: PoolSyncCoordinator<A, S>,
    context: RunContext<'_>,
    fence: Option<&CoordinatorFence<'_>>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let RunContext {
        target,
        reported,
        cancel,
        candidates,
        recheck,
        durable_coverage,
    } = context;
    coordinator.recover_stale_snapshotting()?;
    let mut batches: Vec<BatchTiming> = Vec::new();
    let mut aborted_batches: u64 = 0;
    let mut resnapshot_marks: u64 = 0;
    let mut counted: usize = 0;
    let mut discovery_refused = false;
    let mut head_unverified = false;
    let mut final_baseline_covered = false;
    let mut stop = RunStop::StepBudget {
        steps: MAX_STEPS,
        target,
    };
    let mut unreconciled: Vec<Address> = Vec::new();
    for step_index in 0..MAX_STEPS {
        if cancel.load(Ordering::Acquire) {
            stop = RunStop::Cancelled;
            if let Some(fence) = fence {
                record_stopping(fence)?;
            }
            break;
        }
        let started = Instant::now();
        let step = coordinator.step()?;
        let elapsed = started.elapsed();
        // The trace is append-only across steps: count only what this step added.
        let trace = coordinator.trace();
        let new_entries = &trace[counted..];
        let mut checkpoint: Option<(BlockCoordinate, &'static str)> = None;
        for entry in new_entries {
            match entry {
                CoordinatorTrace::DiscoveryRangeUnavailable { head } => {
                    discovery_refused = true;
                    checkpoint = Some((*head, "discovery_range_unavailable"));
                }
                CoordinatorTrace::CatchUpHeadUnverified { head } => {
                    head_unverified = true;
                    checkpoint = Some((*head, "unverified_head"));
                }
                CoordinatorTrace::SnapshotBatchAborted { pin, .. } => {
                    aborted_batches += 1;
                    checkpoint = Some((*pin, "snapshot_aborted"));
                }
                CoordinatorTrace::PoolsMarkedResnapshotRequired { subjects, .. } => {
                    resnapshot_marks += u64::try_from(subjects.len()).unwrap_or(0);
                }
                CoordinatorTrace::SnapshotCommitted { pin, subjects } => {
                    batches.push(BatchTiming {
                        pin: *pin,
                        subjects: subjects.len(),
                        elapsed,
                    });
                    checkpoint = Some((*pin, "snapshot"));
                }
                CoordinatorTrace::CoverageAdvanced { through, .. } => {
                    checkpoint = Some((*through, "coverage"));
                }
                _ => {}
            }
        }
        if checkpoint.is_none() {
            checkpoint = match step {
                StepOutcome::CaughtUpOnly { head } => Some((head, "caught_up")),
                StepOutcome::Snapshotted { pin, .. } => Some((pin, "snapshot")),
                StepOutcome::SnapshotAborted { pin, .. } => Some((pin, "snapshot_aborted")),
            };
        }
        counted = trace.len();
        let view = coordinator.report()?;
        coordinator.emit_state(&view);
        // An empty registry is complete ONLY when the factory names no candidate
        // either: a factory address with no committed row is evidence the run has
        // not reconciled, so `total() == 0` alone is not success.
        // Discovery evidence is INDEPENDENT of how many pools were found: a
        // truncated or refused scan cannot be complete however many pools it
        // discovered, and every factory candidate must be reconciled.
        // Coverage is the fact the VERIFIED scan receipt produced: did its ACTUAL
        // scanned interval begin at block 0? A receipt stays provisional until the
        // coordinator verifies the scanned head and the apply commits; a refused
        // range or an unverified head can neither seed a claim nor permit
        // completion.
        let scan_from_genesis = coordinator.verified_scanned_from() == Some(0);
        let covered_from_scan =
            (durable_coverage)(scan_from_genesis && !discovery_refused && !head_unverified)?;
        let baseline_covered = !discovery_refused
            && !head_unverified
            && match coordinator.last_head() {
                Some(head) => coordinator
                    .baseline_covered(target, head)
                    .map_err(CoordinatorError::Store)?,
                None => false,
            };
        final_baseline_covered = baseline_covered;
        // The decision is made of IDENTITIES, not counts: `missing` names every
        // factory candidate that still has no row, so no subtraction can absorb one.
        let missing = (recheck)(candidates.as_slice())?;
        let unreconciled_count = u64::try_from(missing.len()).unwrap_or(0);
        let catch_up_complete = coordinator.catch_up_complete();
        let discovery_incomplete = discovery_refused
            || head_unverified
            || (catch_up_complete
                && (!(covered_from_scan || baseline_covered) || !missing.is_empty()));
        let reached = !discovery_incomplete
            && target.map_or_else(
                || view.total() == 0 || view.incomplete_count() == 0,
                |target| view.is_complete_for(target),
            );
        if let Some(fence) = fence {
            let lifecycle = if discovery_incomplete
                || view.incomplete_count() > 0
                || target.is_some_and(|target| !view.is_complete_for(target))
            {
                Lifecycle::CatchingUp
            } else {
                Lifecycle::Following
            };
            let mut update = StatusUpdate {
                lifecycle: Some(lifecycle),
                ..StatusUpdate::default()
            };
            if let Some((coordinate, kind)) = checkpoint {
                update.observed_head = i64::try_from(coordinate.block_number()).ok();
                update.evidence = Some(EvidenceUsage {
                    rows: None,
                    bytes: None,
                    checkpoint: Some(format!(
                        "{kind}:{}:{}",
                        coordinate.block_number(),
                        coordinate.block_hash()
                    )),
                });
            }
            fence
                .borrow_mut()
                .record_status(&update, now_ms())
                .map(|_| ())
                .map_err(CoordinatorRunError::Fence)?;
        }
        // Identities gate completion: every factory candidate must hold a row. An
        // overshoot (a row outside the census) is disclosure only and is recomputed on
        // the final report below, never a refusal by itself.
        if discovery_incomplete {
            unreconciled = missing;
            stop = RunStop::DiscoveryIncomplete {
                candidates: unreconciled_count,
                covered_history: covered_from_scan || baseline_covered,
                range_unavailable: discovery_refused,
            };
            break;
        }
        if reached {
            stop = RunStop::Complete;
            break;
        }
        if step_index + 1 == MAX_STEPS {
            stop = RunStop::StepBudget {
                steps: MAX_STEPS,
                target,
            };
        }
    }
    let final_view = coordinator.report()?;
    let reconciliation_overshoot = final_view.total().saturating_sub(reported);
    let (
        discovery_from_genesis,
        legacy_baseline_block,
        legacy_baseline_hash,
        legacy_baseline_source,
        legacy_baseline_verification,
    ) = baseline_report_metadata(&coordinator)?;
    Ok(CoordinatorRunReport {
        view: final_view,
        reconciliation_overshoot,
        stop,
        batches,
        aborted_batches,
        resnapshot_marks,
        unreconciled,
        scan_frontier: coordinator
            .store()
            .scan_frontier()
            .map_err(|error| CoordinatorRunError::Coordinator(CoordinatorError::Store(error)))?,
        last_head: coordinator.last_head(),
        baseline_covered: final_baseline_covered,
        discovery_from_genesis,
        legacy_baseline_block,
        legacy_baseline_hash,
        legacy_baseline_source,
        legacy_baseline_verification,
    })
}
/// The exchange's committed V4 pools as read identities, projected from the
/// one manager-scoped committed-row load the run already owns.
#[expect(clippy::result_large_err)]
fn v4_census(
    rows: &HashMap<(Address, alloy::primitives::B256), V4PoolBootstrapState>,
    manager: Address,
) -> Result<Vec<V4ReadIdentity>, CoordinatorRunError> {
    let mut identities = Vec::with_capacity(rows.len());
    for ((row_manager, pool_id), state) in rows {
        if *row_manager != manager {
            continue;
        }
        let key = key_from_row(&state.key).ok_or(CoordinatorRunError::MalformedPool {
            managed_pool_id: state.state.pool_id,
            reason: String::from("its fee or tick spacing does not fit the key widths"),
        })?;
        identities.push(V4ReadIdentity::new(
            state.state.pool_id,
            *row_manager,
            key,
            *pool_id,
        ));
    }
    Ok(identities)
}

/// The factory's pools as the census the address-keyed adapters take:
/// `(pools.id, address)` for every enumerated pool that already has a committed
/// row whose exchange and kind match this run.
///
/// A pool the factory reports but the database does not hold is deliberately
/// ABSENT: it is discovered later by its own creation event (ADR-119 D6), which
/// keeps the naming door the only id source here.
#[expect(clippy::result_large_err, clippy::type_complexity)]
fn factory_census(
    db: &PoolUpdaterDb<'_>,
    exchange: &ExchangeSpec,
    provider: &AlloyProvider,
    enumerator: FactoryEnumerator,
) -> Result<(Vec<(i64, Address)>, Vec<Address>), CoordinatorRunError> {
    // The census is read at ONE stated height, not `latest`: a discovery
    // enumeration still names where it read, so no read outs this run bypasses
    // an explicit block.
    let head = bridged_block_on(provider.get_block_number()).map_err(|error| {
        CoordinatorRunError::Census {
            exchange_id: exchange.id,
            reason: format!("the head read failed: {error}"),
        }
    })?;
    let addresses =
        enumerate_factory_with_progress(provider, exchange, enumerator, head).map_err(|error| {
            CoordinatorRunError::Census {
                exchange_id: exchange.id,
                reason: format!("the factory enumeration failed: {error}"),
            }
        })?;
    let (census, candidates) = scope_factory_census(db, exchange, addresses)?;
    progress::census_done(
        exchange.chain_id,
        exchange.id,
        &exchange.name,
        u64::try_from(census.len()).unwrap_or(u64::MAX),
        u64::try_from(candidates.len()).unwrap_or(u64::MAX),
    );
    Ok((census, candidates))
}

/// Enumerate one factory's pools with progress events. The enumeration itself
/// keeps its historical non-cancellable boundary here; the callback only reports
/// leg progress to the console.
fn enumerate_factory_with_progress(
    provider: &AlloyProvider,
    exchange: &ExchangeSpec,
    enumerator: FactoryEnumerator,
    head: u64,
) -> Result<Vec<Address>, ProviderError> {
    let never_cancel = AtomicBool::new(false);
    let on_progress = |progress: degenbot_rpc::factory_enumeration::EnumerationProgress| {
        progress::census_progress(
            exchange.chain_id,
            exchange.id,
            &exchange.name,
            progress.read,
            progress.total,
        );
    };
    let outcome = bridged_block_on(enumerate_factory_pools_with(
        provider,
        exchange.factory,
        enumerator,
        Some(head),
        &never_cancel,
        &on_progress,
    ))?;
    match outcome {
        EnumerationOutcome::Complete(addresses) => Ok(addresses),
        EnumerationOutcome::Cancelled { read, total } => Err(ProviderError::Other {
            message: format!(
                "factory enumeration was cancelled at {read}/{total}; no partial census may advance coverage"
            ),
        }),
    }
}

/// The V3 census: probe the factory's enumerator, or fall back to the committed
/// V3 rows when the factory has none.
///
/// Canonical V3 factories expose only `getPool(token0, token1, fee)`; their
/// enumeration selectors revert. Falling back to committed rows keeps the run
/// alive over log discovery, with the same no-enumerator completeness shape as
/// V4 (committed rows plus durable scan coverage and no factory candidates).
#[expect(clippy::result_large_err, clippy::type_complexity)]
fn v3_factory_census(
    db: &PoolUpdaterDb<'_>,
    exchange: &ExchangeSpec,
    provider: &AlloyProvider,
) -> Result<(Vec<(i64, Address)>, Vec<Address>), CoordinatorRunError> {
    let head = bridged_block_on(provider.get_block_number()).map_err(|error| {
        CoordinatorRunError::Census {
            exchange_id: exchange.id,
            reason: format!("the head read failed: {error}"),
        }
    })?;
    match enumerate_factory_with_progress(provider, exchange, FactoryEnumerator::AllPools, head) {
        Ok(addresses) => {
            let (census, candidates) = scope_factory_census(db, exchange, addresses)?;
            progress::census_done(
                exchange.chain_id,
                exchange.id,
                &exchange.name,
                u64::try_from(census.len()).unwrap_or(u64::MAX),
                u64::try_from(candidates.len()).unwrap_or(u64::MAX),
            );
            Ok((census, candidates))
        }
        Err(ProviderError::ExecutionReverted { .. }) => {
            let identities = db
                .v3_pool_identities_for_exchange(exchange.chain_id, exchange.id, &exchange.name)
                .map_err(|error| CoordinatorRunError::Census {
                    exchange_id: exchange.id,
                    reason: format!("reading the committed V3 pool census failed: {error}"),
                })?;
            progress::census_done(
                exchange.chain_id,
                exchange.id,
                &exchange.name,
                u64::try_from(identities.len()).unwrap_or(u64::MAX),
                0,
            );
            Ok((identities, Vec::new()))
        }
        Err(error) => Err(CoordinatorRunError::Census {
            exchange_id: exchange.id,
            reason: format!("the factory enumeration failed: {error}"),
        }),
    }
}

/// Scope-correct a factory-enumerated address list against the committed rows.
#[expect(clippy::result_large_err, clippy::type_complexity)]
fn scope_factory_census(
    db: &PoolUpdaterDb<'_>,
    exchange: &ExchangeSpec,
    addresses: Vec<Address>,
) -> Result<(Vec<(i64, Address)>, Vec<Address>), CoordinatorRunError> {
    // Scope-corrected: an address whose committed row belongs to ANOTHER exchange
    // or family is not a candidate for this run and must not inflate the
    // reconciliation count, or a shared factory leaves this exchange
    // perpetually incomplete.
    let mut row_less: Vec<Address> = Vec::new();
    let mut census = Vec::with_capacity(addresses.len());
    for address in addresses {
        let row = db
            .pool_by_address(address, exchange.chain_id)
            .map_err(|error| CoordinatorRunError::Census {
                exchange_id: exchange.id,
                reason: format!("reading pool {address}'s row failed: {error}"),
            })?;
        let Some(row) = row else {
            // No committed row: the factory that enumerated it IS this exchange's
            // factory, so it is a genuine unregistered candidate.
            row_less.push(address);
            continue;
        };
        if row.exchange_id != exchange.id || row.kind != exchange.name {
            // Another exchange's or family's pool: out of scope, never a candidate.
            continue;
        }
        census.push((row.id, address));
    }
    // The factory-reported total travels with the census instead of a pre-run
    // "candidates" count: the run reconciles EVERY candidate against the rows,
    // so a subset discovery cannot mask an unreconciled one.
    Ok((census, row_less))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the prepared fenced assembler takes the provider by value from the run entry"
)]
#[expect(clippy::result_large_err)]
fn prepare_v3_fenced<'db, 'ctx>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    plan: &V4SnapshotReadPlan,
    cancel: &'ctx AtomicBool,
    fence: &CoordinatorFence<'db>,
) -> Result<
    (
        PoolSyncCoordinator<V3PoolAdapter<'db>, DbPoolSyncStore<'db>>,
        RunContext<'ctx>,
    ),
    CoordinatorRunError,
>
where
    'db: 'ctx,
{
    let (census, candidates) = v3_factory_census(db, exchange, &provider)?;
    let known: Vec<PoolSubject> = census
        .iter()
        .map(|(pool_id, _)| PoolSubject::Pool { id: *pool_id })
        .collect();
    let adapter = V3PoolAdapter::new(
        db,
        Arc::new(provider.clone()),
        V3AdapterSpec {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
            factory: exchange.factory,
            kind: exchange.name.clone(),
            fee_denominator: exchange.fee_denominator,
        },
        &census,
    )
    .map_err(|error| CoordinatorRunError::Assembly {
        exchange_id: exchange.id,
        reason: format!("the V3 adapter could not be built: {error}"),
    })?;
    let chain_id = exchange.chain_id;
    let exchange_id = exchange.id;
    let store = DbPoolSyncStore::new_fenced(db, exchange_id, Rc::clone(fence));
    let coordinator = assemble(adapter, store, exchange_id, plan, &known)?.with_progress_identity(
        exchange.chain_id,
        exchange.id,
        exchange.name.clone(),
    );
    let reconciled = u64::try_from(known.len()).unwrap_or(0);
    let recheck = move |addresses: &[Address]| -> Result<Vec<Address>, CoordinatorRunError> {
        let mut missing = Vec::new();
        for address in addresses {
            if db.pool_by_address(*address, chain_id)?.is_none() {
                missing.push(*address);
            }
        }
        Ok(missing)
    };
    Ok((
        coordinator,
        RunContext {
            target: None,
            reported: reconciled.saturating_add(u64::try_from(candidates.len()).unwrap_or(0)),
            cancel,
            candidates,
            recheck: Box::new(recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                db,
                chain_id,
                exchange_id,
                Some(Rc::clone(fence)),
            )),
        },
    ))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the entry point owns the provider and hands a clone to the adapter, which consumes it"
)]
#[expect(clippy::result_large_err)]
fn run_v3<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
    fence: &CoordinatorFence<'db>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let (census, candidates) = v3_factory_census(db, exchange, &provider)?;
    let known: Vec<PoolSubject> = census
        .iter()
        .map(|(pool_id, _)| PoolSubject::Pool { id: *pool_id })
        .collect();
    let adapter = V3PoolAdapter::new(
        db,
        Arc::new(provider.clone()),
        V3AdapterSpec {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
            factory: exchange.factory,
            // `exchange.name` IS the `pools.kind` discriminator, so the marker
            // fence keeps resolving from the pool's own committed kind.
            kind: exchange.name.clone(),
            fee_denominator: exchange.fee_denominator,
        },
        &census,
    )
    .map_err(|error| CoordinatorRunError::Assembly {
        exchange_id: exchange.id,
        reason: format!("the V3 adapter could not be built: {error}"),
    })?;
    let store = DbPoolSyncStore::new_fenced(db, exchange.id, Rc::clone(fence));
    let target = resolve_target(&provider, exchange.chain_id.cast_unsigned(), ceiling)?;
    let reconciled = u64::try_from(known.len()).unwrap_or(0);
    let recheck = |addresses: &[Address]| -> Result<Vec<Address>, CoordinatorRunError> {
        let mut missing = Vec::new();
        for address in addresses {
            if db.pool_by_address(*address, exchange.chain_id)?.is_none() {
                missing.push(*address);
            }
        }
        Ok(missing)
    };
    let reported = reconciled.saturating_add(u64::try_from(candidates.len()).unwrap_or(0));
    let coordinator = assemble(adapter, store, exchange.id, &plan, &known)?.with_progress_identity(
        exchange.chain_id,
        exchange.id,
        exchange.name.clone(),
    );
    drive_assembled_observed(
        coordinator,
        RunContext {
            target,
            reported,
            cancel,
            candidates,
            recheck: Box::new(recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                db,
                exchange.chain_id,
                exchange.id,
                Some(Rc::clone(fence)),
            )),
        },
        Some(fence),
    )
}

#[expect(clippy::result_large_err, clippy::too_many_arguments)]
fn run_v2<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
    enumerator: FactoryEnumerator,
    fence: &CoordinatorFence<'db>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let (coordinator, context) = assemble_v2_run_with_fence(
        db,
        provider,
        exchange,
        ceiling,
        &plan,
        cancel,
        enumerator,
        Some(fence),
    )?;
    drive_assembled_observed(coordinator, context, Some(fence))
}

/// Assemble the V2 run WITHOUT driving it.
///
/// This is the composition `run_v2` uses, named so a caller that needs the step loop
/// composes exactly what the run entry composes. A test that rebuilt this assembly
/// itself would drift the moment the real composition changed.
///
/// # Errors
///
/// [`CoordinatorRunError`] from the census, the adapter, the target or the store.
#[expect(clippy::result_large_err)]
pub fn assemble_v2_run<'a>(
    db: &'a PoolUpdaterDb<'a>,
    provider: AlloyProvider,
    exchange: &'a ExchangeSpec,
    ceiling: Option<u64>,
    plan: &V4SnapshotReadPlan,
    cancel: &'a AtomicBool,
    enumerator: FactoryEnumerator,
) -> Result<
    (
        PoolSyncCoordinator<V2PoolAdapter<'a>, DbPoolSyncStore<'a>>,
        RunContext<'a>,
    ),
    CoordinatorRunError,
> {
    assemble_v2_run_with_fence(
        db, provider, exchange, ceiling, plan, cancel, enumerator, None,
    )
}

#[expect(
    clippy::needless_pass_by_value,
    clippy::result_large_err,
    clippy::too_many_arguments
)]
fn assemble_v2_run_with_fence<'db, 'ctx>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    plan: &V4SnapshotReadPlan,
    cancel: &'ctx AtomicBool,
    enumerator: FactoryEnumerator,
    fence: Option<&CoordinatorFence<'db>>,
) -> Result<
    (
        PoolSyncCoordinator<V2PoolAdapter<'db>, DbPoolSyncStore<'db>>,
        RunContext<'ctx>,
    ),
    CoordinatorRunError,
>
where
    'db: 'ctx,
{
    let (census, candidates) = factory_census(db, exchange, &provider, enumerator)?;
    let known: Vec<PoolSubject> = census
        .iter()
        .map(|(pool_id, _)| PoolSubject::Pool { id: *pool_id })
        .collect();
    let adapter = V2PoolAdapter::new(
        db,
        Arc::new(provider.clone()),
        V2AdapterSpec {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
            factory: exchange.factory,
            kind: exchange.name.clone(),
            fee_denominator: exchange.fee_denominator,
            // `0` for `aerodrome_v2`, whose fee the factory answers per pool.
            fee_token: exchange.v2_fee_token.unwrap_or(0),
        },
        &census,
    )
    .map_err(|error| CoordinatorRunError::Assembly {
        exchange_id: exchange.id,
        reason: format!("the V2 adapter could not be built: {error}"),
    })?;
    let store = match fence {
        Some(fence) => DbPoolSyncStore::new_fenced(db, exchange.id, Rc::clone(fence)),
        None => DbPoolSyncStore::new(db, exchange.id),
    };
    let chain_id = exchange.chain_id;
    let exchange_id = exchange.id;
    let target = resolve_target(&provider, exchange.chain_id.cast_unsigned(), ceiling)?;
    let coordinator = assemble(adapter, store, exchange_id, plan, &known)?.with_progress_identity(
        exchange.chain_id,
        exchange.id,
        exchange.name.clone(),
    );
    let reconciled = u64::try_from(known.len()).unwrap_or(0);
    let recheck = move |addresses: &[Address]| -> Result<Vec<Address>, CoordinatorRunError> {
        let mut missing = Vec::new();
        for address in addresses {
            if db.pool_by_address(*address, chain_id)?.is_none() {
                missing.push(*address);
            }
        }
        Ok(missing)
    };
    Ok((
        coordinator,
        RunContext {
            target,
            reported: reconciled.saturating_add(u64::try_from(candidates.len()).unwrap_or(0)),
            cancel,
            candidates,
            recheck: Box::new(recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                db,
                chain_id,
                exchange_id,
                fence.map(Rc::clone),
            )),
        },
    ))
}

/// Resolve the ceiling to the ONE target coordinate, with one header read.
#[expect(clippy::result_large_err)]
fn resolve_target(
    provider: &AlloyProvider,
    chain_id: u64,
    ceiling: Option<u64>,
) -> Result<Option<BlockCoordinate>, CoordinatorRunError> {
    match ceiling {
        Some(number) => {
            let anchor = bridged_block_on(resolve_anchor_at_for_chain(provider, chain_id, number))?;
            Ok(Some(BlockCoordinate::new(anchor.number(), anchor.hash())))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use std::rc::Rc;

    use alloy::primitives::B256;

    use super::*;
    use crate::coordinator::{AdapterError, PoolSyncEvent, ScanReceipt, SnapshotRead};
    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::sync::{Mode, PoolCoordinatorRun, ProjectionId, RunStart, SyncError};
    use tempfile::TempDir;

    pub(super) struct ReceiptedScanAdapter {
        head: BlockCoordinate,
        receipt_from: Option<u64>,
        requested: Rc<Cell<Option<u64>>>,
    }

    impl PoolSyncAdapter for ReceiptedScanAdapter {
        type EventPayload = ();
        type SnapshotPayload = ();

        fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
            Ok(self.head)
        }

        fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
            if block_number == self.head.block_number() {
                Ok(self.head.block_hash())
            } else {
                Ok(B256::ZERO)
            }
        }

        fn scan_events(
            &mut self,
            after_block: u64,
            _through: BlockCoordinate,
        ) -> Result<ScanReceipt<Self::EventPayload>, AdapterError> {
            self.requested.set(Some(after_block));
            Ok(ScanReceipt::new(Vec::new(), self.receipt_from))
        }

        fn scanned_from(&self) -> Option<u64> {
            Some(0)
        }

        fn read_snapshot(
            &mut self,
            _pin: BlockCoordinate,
            _subjects: &[PoolSubject],
        ) -> Result<Vec<SnapshotRead<Self::SnapshotPayload>>, AdapterError> {
            Ok(Vec::new())
        }

        fn persist_snapshot(
            &mut self,
            _pin: BlockCoordinate,
            _reads: &[SnapshotRead<Self::SnapshotPayload>],
            _family: Option<&rusqlite::Connection>,
        ) -> Result<(), AdapterError> {
            Ok(())
        }

        fn apply_event(
            &mut self,
            _event: &PoolSyncEvent<Self::EventPayload>,
            _family: Option<&rusqlite::Connection>,
        ) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    #[test]
    fn durable_coverage_records_at_most_one_claim_write_per_run() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("durable-coverage.db");
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange_id = fixture
            .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
            .unwrap()
            .id;
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let durable_coverage = durable_coverage_reader(&updater, 1, exchange_id, None);

        assert!(
            !durable_coverage(false).unwrap(),
            "no claim exists before a genesis scan"
        );
        let before_mark = fixture.lock().total_changes();
        assert!(
            durable_coverage(true).unwrap(),
            "a genesis scan records the claim"
        );
        let after_mark = fixture.lock().total_changes();
        assert!(
            after_mark > before_mark,
            "the first genesis answer writes the claim"
        );
        assert!(
            durable_coverage(true).unwrap(),
            "the cached claim still answers true"
        );
        assert_eq!(
            fixture.lock().total_changes(),
            after_mark,
            "later steps issue no second claim write"
        );
    }

    #[test]
    fn a_custom_adapters_actual_scan_bound_gates_the_genesis_claim() {
        for receipt_from in [None, Some(80)] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("custom-scan-bound.db");
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let exchange_id = fixture
                .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
                .unwrap()
                .id;
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            let requested = Rc::new(Cell::new(None));
            let adapter = ReceiptedScanAdapter {
                head: BlockCoordinate::new(100, B256::repeat_byte(0xab)),
                receipt_from,
                requested: Rc::clone(&requested),
            };
            let coordinator = PoolSyncCoordinator::new(
                adapter,
                DbPoolSyncStore::new(&updater, exchange_id),
                exchange_id,
                4,
                &[],
            )
            .unwrap();
            let cancel = AtomicBool::new(false);
            let context = RunContext {
                target: None,
                reported: 0,
                cancel: &cancel,
                candidates: Vec::new(),
                recheck: Box::new(empty_recheck),
                durable_coverage: Box::new(durable_coverage_reader(&updater, 1, exchange_id, None)),
            };
            let report = drive_assembled(coordinator, context).unwrap();
            assert_eq!(
                requested.get(),
                Some(0),
                "the coordinator requested a block-0 scan"
            );
            assert!(
                !report.is_complete(),
                "actual bound {receipt_from:?} must not complete from requested block 0"
            );
            assert_eq!(
                report.stop,
                RunStop::DiscoveryIncomplete {
                    candidates: 0,
                    covered_history: false,
                    range_unavailable: false,
                }
            );
            let claim: Option<i64> = fixture
                .lock()
                .query_row(
                    "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state WHERE exchange_id = ?1)",
                    [exchange_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_ne!(
                claim,
                Some(1),
                "actual bound {receipt_from:?} writes no genesis claim"
            );
        }
    }

    #[test]
    fn forever_batch_retention_keeps_only_a_bounded_recent_tail() {
        let mut batches = Vec::new();
        for number in 0..500_u64 {
            retain_batch_timing(
                &mut batches,
                BatchTiming {
                    pin: BlockCoordinate::new(number, B256::repeat_byte(0xab)),
                    subjects: 1,
                    elapsed: Duration::from_millis(1),
                },
            );
        }
        assert_eq!(batches.len(), FOREVER_MAX_RETAINED_BATCH_TIMINGS);
        assert_eq!(
            batches.first().map(|batch| batch.pin.block_number()),
            Some(500 - 64)
        );
        assert_eq!(
            batches.last().map(|batch| batch.pin.block_number()),
            Some(499)
        );
    }

    #[test]
    fn draining_the_trace_prevents_cross_step_retention() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("trace-drain.db");
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange_id = fixture
            .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
            .unwrap()
            .id;
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let requested = Rc::new(Cell::new(None));
        let adapter = ReceiptedScanAdapter {
            head: BlockCoordinate::new(100, B256::repeat_byte(0xab)),
            receipt_from: Some(0),
            requested,
        };
        let mut coordinator = PoolSyncCoordinator::new(
            adapter,
            DbPoolSyncStore::new(&updater, exchange_id),
            exchange_id,
            4,
            &[],
        )
        .unwrap();
        for _ in 0..20 {
            let _ = coordinator.step().unwrap();
            let drained = coordinator.drain_trace();
            assert!(
                coordinator.trace().is_empty(),
                "a drained trace retains nothing between steps"
            );
            drop(drained);
        }
    }
    #[test]
    fn one_shot_discovery_claim_rolls_back_on_fence_compromise() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("one-shot-discovery-fence.db");
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange_id = fixture
            .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
            .unwrap()
            .id;
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let projection = ProjectionId::pool_exchange(&path, 1, exchange_id).unwrap();
        let fence = Rc::new(RefCell::new(
            PoolCoordinatorRun::acquire(
                &updater,
                std::slice::from_ref(&projection),
                &RunStart {
                    mode: Mode::Continuous,
                    target_spec: Some(String::from("one_shot:100")),
                    family: Some(String::from("pool")),
                    pending_action_resolved: false,
                    now_ms: 1,
                },
            )
            .unwrap(),
        ));
        let lock_path = fence.borrow().lock_paths()[0].clone();
        let store = DbPoolSyncStore::new_fenced(&updater, exchange_id, Rc::clone(&fence));
        let adapter = ReceiptedScanAdapter {
            head: BlockCoordinate::new(100, B256::repeat_byte(0xab)),
            receipt_from: Some(0),
            requested: Rc::new(Cell::new(None)),
        };
        let coordinator = PoolSyncCoordinator::new(adapter, store, exchange_id, 4, &[]).unwrap();
        let cancel = AtomicBool::new(false);
        let context = RunContext {
            target: Some(BlockCoordinate::new(100, B256::repeat_byte(0xab))),
            reported: 0,
            cancel: &cancel,
            candidates: Vec::new(),
            recheck: Box::new(empty_recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                &updater,
                1,
                exchange_id,
                Some(Rc::clone(&fence)),
            )),
        };
        arm_discovery_fence_fault_hook(move || {
            let _ = std::fs::remove_file(lock_path);
        });
        let result = drive_assembled(coordinator, context);
        clear_discovery_fence_fault_hook();
        assert!(
            matches!(
                result,
                Err(CoordinatorRunError::Fence(
                    SyncError::FenceCompromised { .. }
                ))
            ),
            "expected FenceCompromised on the discovery claim, got {result:?}"
        );
        let claim: Option<i64> = fixture
            .lock()
            .query_row(
                "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state WHERE exchange_id = ?1)",
                [exchange_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(
            claim,
            Some(1),
            "a compromised discovery claim must roll back with its transaction"
        );
    }

    #[test]
    fn forever_discovery_claim_rolls_back_on_fence_compromise() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("forever-discovery-fence.db");
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange_id = fixture
            .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
            .unwrap()
            .id;
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let projection = ProjectionId::pool_exchange(&path, 1, exchange_id).unwrap();
        let fence = Rc::new(RefCell::new(
            PoolCoordinatorRun::acquire(
                &updater,
                std::slice::from_ref(&projection),
                &RunStart {
                    mode: Mode::Continuous,
                    target_spec: Some(String::from("forever")),
                    family: Some(String::from("pool")),
                    pending_action_resolved: false,
                    now_ms: 1,
                },
            )
            .unwrap(),
        ));
        let lock_path = fence.borrow().lock_paths()[0].clone();
        let store = DbPoolSyncStore::new_fenced(&updater, exchange_id, Rc::clone(&fence));
        let adapter = ReceiptedScanAdapter {
            head: BlockCoordinate::new(100, B256::repeat_byte(0xab)),
            receipt_from: Some(0),
            requested: Rc::new(Cell::new(None)),
        };
        let coordinator = PoolSyncCoordinator::new(adapter, store, exchange_id, 4, &[]).unwrap();
        let cancel = AtomicBool::new(false);
        let context = RunContext {
            target: None,
            reported: 0,
            cancel: &cancel,
            candidates: Vec::new(),
            recheck: Box::new(empty_recheck),
            durable_coverage: Box::new(durable_coverage_reader(
                &updater,
                1,
                exchange_id,
                Some(Rc::clone(&fence)),
            )),
        };
        let mut member = ForeverMember::new(projection, coordinator, context);
        arm_discovery_fence_fault_hook(move || {
            let _ = std::fs::remove_file(lock_path);
        });
        let result = member.step(&fence, BlockCoordinate::new(100, B256::repeat_byte(0xab)));
        clear_discovery_fence_fault_hook();
        assert!(
            matches!(
                result,
                Err(CoordinatorRunError::Fence(
                    SyncError::FenceCompromised { .. }
                ))
            ),
            "expected FenceCompromised on the Forever discovery claim, got {result:?}"
        );
        let claim: Option<i64> = fixture
            .lock()
            .query_row(
                "SELECT (SELECT covered_from_genesis FROM exchange_discovery_state WHERE exchange_id = ?1)",
                [exchange_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(
            claim,
            Some(1),
            "a compromised Forever discovery claim must roll back with its transaction"
        );
    }

    #[test]
    fn durable_coverage_reader_persists_genesis_claim_in_discovery_state() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("discovery-claim.db");
        degenbot_db::create_new_database(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO exchanges (id, chain_id, name, active, factory) \
                 VALUES (7, 1, 'uniswap_v2', 1, '0x1F98431c8aD98523631AE4a59f267346ea31F984')",
                [],
            )
            .unwrap();
        let (updater, _state) = PoolUpdaterDb::open(&path).unwrap();
        let reader = durable_coverage_reader(&updater, 1, 7, None);
        assert!(!reader(false).unwrap(), "no claim exists before genesis");
        assert!(reader(true).unwrap(), "the genesis scan records the claim");
        let row: (i64, Option<i64>) = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT covered_from_genesis, scanned_block \
                 FROM exchange_discovery_state WHERE exchange_id = 7",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (1, None),
            "the coordinator claim lands as a claim-only discovery row"
        );
    }

    #[test]
    fn legacy_refusals_map_to_a_non_blocking_clear_updater_stop_reason() {
        use degenbot_db::sync::{DeclaredClear, ProjectionFamily, TerminalDisposition};
        let family = ProjectionFamily::PoolExchange {
            chain_id: 1,
            exchange_id: 7,
        };
        for error in [
            CoordinatorError::LegacyAdoptionRequired { exchange_id: 7 },
            CoordinatorError::LegacyBaselineInvalidated {
                exchange_id: 7,
                block: 100,
            },
            CoordinatorError::AnchorWithinLookback {
                baseline_block: 5_000,
                lookback: 5_000,
            },
        ] {
            let reason = error_stop_reason(&CoordinatorRunError::Coordinator(error));
            assert_eq!(
                reason.declared_clear(family),
                DeclaredClear::ClearUpdater,
                "legacy refusal must never declare a destructive pool reset"
            );
            assert_ne!(
                reason.disposition(),
                TerminalDisposition::InterventionRequired,
                "legacy refusal must not block the post-recovery normal update"
            );
        }
        let genuine_reset = CoordinatorRunError::Coordinator(CoordinatorError::Store(
            degenbot_db::sync::PoolSyncError::Db(degenbot_db::DbError::CursorResetRequired {
                exchange_id: 7,
                state: String::from("cursor_origin=unknown"),
            }),
        ));
        assert_eq!(
            error_stop_reason(&genuine_reset),
            StopReason::ResetRequired,
            "genuine reset conditions keep the ResetRequired/PoolReset mapping"
        );
    }
}
