//! Shared chain-level coordinator orchestration.
//!
//! Both console and Python shells call this one entry so one-shot and
//! continuous-follow policies drive the same coordinator, fence, and report
//! aggregation. The report is derived from per-pool rows plus each exchange's
//! durable scan frontier; no exchange-wide liquidity stamp participates.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use degenbot_db::sync::pool_sync::ScanFrontier;
use degenbot_db::sync::BlockCoordinate;
use degenbot_db::PoolUpdaterDb;
use degenbot_rpc::provider::AlloyProvider;

use crate::coordinator::{CoordinatorError, SyncReportView};
use crate::coordinator_run::{
    run_exchanges_forever, run_exchanges_sync, BatchTiming, CoordinatorRunError,
    CoordinatorRunReport, RunStop, DEFAULT_SNAPSHOT_BATCH_SIZE,
};
use crate::spec::{load_active_exchange_specs, ExchangeSpec};
use crate::v4_read::V4SnapshotReadPlan;

/// Production snapshot batch width for a chain synchronization run.
pub const COORDINATED_BATCH_SIZE: usize = DEFAULT_SNAPSHOT_BATCH_SIZE;

/// Production in-flight snapshot read bound for a chain synchronization run.
pub const COORDINATED_MAX_IN_FLIGHT: usize = 8;

/// Default poll cadence for a continuous follow run, in milliseconds.
pub const DEFAULT_FOLLOW_POLL_MS: u64 = 250;

/// Build the production snapshot read plan shared by every shell.
///
/// # Errors
///
/// A refusal message when the fixed production plan is invalid.
pub fn production_plan() -> Result<V4SnapshotReadPlan, String> {
    V4SnapshotReadPlan::bounded(COORDINATED_BATCH_SIZE, COORDINATED_MAX_IN_FLIGHT)
        .map_err(|error| error.to_string())
}

/// The synchronization policy one chain-level run follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainSyncPolicy {
    /// Drive every active exchange toward a target ceiling once.
    OneShot {
        /// Optional target ceiling; `None` drives until no pool is pending.
        ceiling: Option<u64>,
    },
    /// Follow every active exchange until cooperative cancellation.
    Follow {
        /// Idle polling interval between head checks.
        poll_interval: Duration,
    },
}

impl ChainSyncPolicy {
    /// Whether this run follows continuously.
    #[must_use]
    pub const fn is_follow(self) -> bool {
        matches!(self, Self::Follow { .. })
    }

    /// The target ceiling for a one-shot run; `None` for follow.
    #[must_use]
    pub const fn ceiling(self) -> Option<u64> {
        match self {
            Self::OneShot { ceiling } => ceiling,
            Self::Follow { .. } => None,
        }
    }

    /// The poll cadence in milliseconds for follow, or `None` for one-shot.
    #[must_use]
    pub fn poll_interval_ms(self) -> Option<u64> {
        match self {
            Self::OneShot { .. } => None,
            Self::Follow { poll_interval } => {
                Some(u64::try_from(poll_interval.as_millis()).unwrap_or(u64::MAX))
            }
        }
    }
}

/// One committed snapshot batch, named with the exchange it advanced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainSyncBatch {
    /// The exchange the batch advanced.
    pub exchange: String,
    /// The batch's pin.
    pub pin: u64,
    /// How many pools the batch committed.
    pub subjects: usize,
    /// The batch's wall-clock cost.
    pub elapsed_ms: u64,
}

/// One exchange's terminal coordinator state in the chain report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainSyncExchange {
    /// The exchange name.
    pub name: String,
    /// The run's own terminal state, verbatim.
    pub stop: RunStop,
    /// Pools of this exchange in the initial pending state (including
    /// cursor-less registered subjects).
    pub pending: u64,
    /// Registered subjects of this exchange with no cursor row.
    pub missing_cursor: u64,
    /// Pools of this exchange that are not ready.
    pub incomplete: u64,
    /// The exchange's sticky synced-through coverage floor, when known.
    pub coverage: Option<u64>,
    /// The durable discovery/event scan frontier at report time.
    pub scan_frontier: Option<ScanFrontier>,
    /// The last canonical head this run selected.
    pub last_head: Option<BlockCoordinate>,
}

/// How the chain-level synchronization as a whole stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainSyncOutcome {
    /// Every active exchange reached the target (or there was none to reach).
    Complete,
    /// Cooperative cancellation was observed; the report is durable partial progress.
    Cancelled,
    /// No exchange is active on the chain.
    NoActiveExchanges,
    /// A one-shot run spent its whole step budget before reaching the target.
    StepBudget {
        /// The steps the run spent.
        steps: usize,
    },
    /// Discovery evidence is unreconciled.
    DiscoveryIncomplete {
        /// Factory-reported pools with no committed row.
        candidates: u64,
        /// Whether the creation history was covered.
        covered_history: bool,
        /// Whether the creation range was unavailable.
        range_unavailable: bool,
    },
}

/// The derived report shared by CLI and Python pool synchronization surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainSyncReport {
    /// The policy this run followed.
    pub policy: ChainSyncPolicy,
    /// The target ceiling for a one-shot run; `None` for follow.
    pub target: Option<u64>,
    /// Every registered pool subject across the run's active exchanges.
    pub total: u64,
    /// Pools in the initial pending state (including cursor-less subjects).
    pub pending: u64,
    /// Registered subjects with no cursor row.
    pub missing_cursor: u64,
    /// Pools inside an in-flight snapshot batch.
    pub snapshotting: u64,
    /// Pools committed but not yet caught up to the target.
    pub catching_up: u64,
    /// Pools at the target.
    pub ready: u64,
    /// Pools whose committed evidence is no longer usable.
    pub resnapshot_required: u64,
    /// Pools that block completeness: every registered subject that is not
    /// ready (including cursor-less subjects).
    pub incomplete: u64,
    /// The sticky synced-through block floor: `None` when any non-empty
    /// exchange lacks coverage, while a legitimately empty exchange does not
    /// poison it.
    pub min_synced_through: Option<u64>,
    /// The freshest pin any committed batch used in this run.
    pub fresh_pin: Option<u64>,
    /// Every batch that committed, with its own pin and wall-clock cost.
    pub batches: Vec<ChainSyncBatch>,
    /// Batches that aborted uncommitted.
    pub aborted_batches: u64,
    /// Pools marked `ResnapshotRequired` during the run.
    pub resnapshot_marks: u64,
    /// Per-exchange terminal states and scan evidence.
    pub exchanges: Vec<ChainSyncExchange>,
    /// How the run as a whole stopped.
    pub outcome: ChainSyncOutcome,
}

impl ChainSyncReport {
    /// An empty report for `policy`, still complete until an outcome says otherwise.
    #[must_use]
    pub fn empty(policy: ChainSyncPolicy) -> Self {
        Self {
            policy,
            target: policy.ceiling(),
            total: 0,
            pending: 0,
            missing_cursor: 0,
            snapshotting: 0,
            catching_up: 0,
            ready: 0,
            resnapshot_required: 0,
            incomplete: 0,
            min_synced_through: None,
            fresh_pin: None,
            batches: Vec::new(),
            aborted_batches: 0,
            resnapshot_marks: 0,
            exchanges: Vec::new(),
            outcome: ChainSyncOutcome::Complete,
        }
    }

    /// A report for a chain with no active exchange.
    #[must_use]
    pub fn no_active_exchanges(policy: ChainSyncPolicy) -> Self {
        let mut report = Self::empty(policy);
        report.outcome = ChainSyncOutcome::NoActiveExchanges;
        report
    }

    /// A report for a run cancelled before any exchange work landed.
    #[must_use]
    pub fn cancelled(policy: ChainSyncPolicy) -> Self {
        let mut report = Self::empty(policy);
        report.outcome = ChainSyncOutcome::Cancelled;
        report
    }

    /// Pools that block completeness: every registered pool that is not ready.
    #[must_use]
    pub const fn incomplete_count(&self) -> u64 {
        self.incomplete
    }

    /// Whether no pending work remains and the coverage floor reaches the target.
    ///
    /// A legitimately empty active exchange (zero registered pools after its
    /// discovery scan completed) has no coverage to state; it is complete when
    /// every exchange report is itself complete, matching
    /// [`SyncReportView::is_complete_for`]. An uninitialized empty report (no
    /// exchange reports) is not complete.
    #[must_use]
    pub fn coverage_reaches_target(&self) -> bool {
        if self.incomplete_count() != 0 {
            return false;
        }
        if self.total == 0 {
            return !self.exchanges.is_empty()
                && self
                    .exchanges
                    .iter()
                    .all(|exchange| exchange.stop == RunStop::Complete);
        }
        match (self.target, self.min_synced_through) {
            (None, _) => true,
            (Some(target), Some(coverage)) => coverage >= target,
            (Some(_), None) => false,
        }
    }

    /// Whether this report may render as complete.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        match self.outcome {
            ChainSyncOutcome::Complete => self.coverage_reaches_target(),
            ChainSyncOutcome::NoActiveExchanges => true,
            ChainSyncOutcome::Cancelled
            | ChainSyncOutcome::StepBudget { .. }
            | ChainSyncOutcome::DiscoveryIncomplete { .. } => false,
        }
    }
}

struct ExchangeRun {
    name: String,
    report: CoordinatorRunReport,
}

/// Drive every active exchange on `chain_id` through the shared coordinator.
///
/// One-shot drives toward `policy`'s ceiling and returns a report whose outcome
/// may be incomplete; follow runs until the cooperative `cancel` flag is
/// observed and returns the durable partial report.
///
/// # Errors
///
/// [`CoordinatorRunError`] for a store, census, assembly, fence, or ceiling
/// refusal from the coordinator.
#[expect(clippy::result_large_err)]
pub fn run_chain_sync<'db>(
    db: &'db PoolUpdaterDb<'db>,
    provider: AlloyProvider,
    chain_id: i64,
    policy: ChainSyncPolicy,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
) -> Result<ChainSyncReport, CoordinatorRunError> {
    let specs = load_active_exchange_specs(db, chain_id)?;
    let cancelled = cancel.load(Ordering::Acquire);
    if specs.is_empty() {
        return Ok(if cancelled {
            ChainSyncReport::cancelled(policy)
        } else {
            ChainSyncReport::no_active_exchanges(policy)
        });
    }
    if cancelled {
        return cancelled_report(db, policy, &specs);
    }
    let reports = match policy {
        ChainSyncPolicy::OneShot { ceiling } => {
            run_exchanges_sync(db, provider, &specs, ceiling, cancel, plan)?
        }
        ChainSyncPolicy::Follow { poll_interval } => {
            run_exchanges_forever(db, provider, &specs, cancel, plan, poll_interval)?
        }
    };
    finish_chain_report(db, policy, &specs, reports)
}

/// Combine the reports a coordinator sweep produced with durable cancellation
/// rows for every active exchange the sweep never visited.
#[expect(clippy::result_large_err)]
fn finish_chain_report(
    db: &PoolUpdaterDb<'_>,
    policy: ChainSyncPolicy,
    specs: &[ExchangeSpec],
    reports: Vec<CoordinatorRunReport>,
) -> Result<ChainSyncReport, CoordinatorRunError> {
    let mut reports = reports.into_iter();
    let mut runs: Vec<ExchangeRun> = Vec::with_capacity(specs.len());
    for spec in specs {
        match reports.next() {
            Some(report) => runs.push(ExchangeRun {
                name: spec.name.clone(),
                report,
            }),
            None => runs.push(durable_unvisited_run(db, spec)?),
        }
    }
    Ok(aggregate(policy, runs))
}

/// A cancellation report built from the durable per-exchange rows for every
/// active exchange, including exchanges the run never visited.
#[expect(clippy::result_large_err)]
fn cancelled_report(
    db: &PoolUpdaterDb<'_>,
    policy: ChainSyncPolicy,
    specs: &[ExchangeSpec],
) -> Result<ChainSyncReport, CoordinatorRunError> {
    let runs = specs
        .iter()
        .map(|spec| durable_unvisited_run(db, spec))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(aggregate(policy, runs))
}

/// One exchange that never produced a live run report: its durable derived
/// state is read fresh from the database, it is marked cancelled, and no last
/// head is invented.
#[expect(clippy::result_large_err)]
fn durable_unvisited_run(
    db: &PoolUpdaterDb<'_>,
    spec: &ExchangeSpec,
) -> Result<ExchangeRun, CoordinatorRunError> {
    let report = db
        .pool_sync_report(spec.id)
        .map_err(|error| CoordinatorRunError::Coordinator(CoordinatorError::Store(error)))?;
    let scan_frontier = db
        .exchange_scan_frontier(spec.id)
        .map_err(|error| CoordinatorRunError::Coordinator(CoordinatorError::Store(error)))?;
    let adoption = db
        .exchange_legacy_adoption_state(spec.chain_id, spec.id)
        .map_err(CoordinatorRunError::Db)?;
    let discovery_from_genesis = db
        .exchange_discovered_from_genesis(spec.chain_id, spec.id)
        .map_err(CoordinatorRunError::Db)?;
    let (
        legacy_baseline_block,
        legacy_baseline_hash,
        legacy_baseline_source,
        legacy_baseline_verification,
    ) = adoption
        .baseline
        .map_or((None, None, None, None), |baseline| {
            (
                Some(baseline.block()),
                Some(baseline.hash().to_string()),
                Some(baseline.source().as_str().to_string()),
                Some(baseline.verification().as_str().to_string()),
            )
        });
    Ok(ExchangeRun {
        name: spec.name.clone(),
        report: CoordinatorRunReport {
            view: SyncReportView::from_db_report(&report),
            stop: RunStop::Cancelled,
            batches: Vec::new(),
            aborted_batches: 0,
            resnapshot_marks: 0,
            reconciliation_overshoot: 0,
            unreconciled: Vec::new(),
            scan_frontier,
            last_head: None,
            baseline_covered: false,
            discovery_from_genesis,
            legacy_baseline_block,
            legacy_baseline_hash,
            legacy_baseline_source,
            legacy_baseline_verification,
        },
    })
}

fn aggregate(policy: ChainSyncPolicy, runs: Vec<ExchangeRun>) -> ChainSyncReport {
    let mut state = ChainSyncReport::empty(policy);
    let mut batches = Vec::new();
    let mut exchanges = Vec::with_capacity(runs.len());
    let mut outcome = ChainSyncOutcome::Complete;
    let mut coverage: Option<u64> = None;
    let mut sticky_unknown_floor = false;
    for run in runs {
        let view = &run.report.view;
        state.total += view.total();
        state.pending += view.pending();
        state.missing_cursor += view.missing_cursor();
        state.snapshotting += view.snapshotting();
        state.catching_up += view.catching_up();
        state.ready += view.ready();
        state.resnapshot_required += view.resnapshot_required();
        state.incomplete += view.incomplete_count();
        state.aborted_batches += run.report.aborted_batches;
        state.resnapshot_marks += run.report.resnapshot_marks;
        // Sticky unknown floors: a non-empty exchange with unknown coverage
        // forces the chain floor to unknown; a legitimately empty exchange
        // (total_pools = 0) never poisons it.
        if view.total() > 0 {
            match view.min_synced_through() {
                Some(minimum) => {
                    let block = minimum.block_number();
                    coverage = Some(coverage.map_or(block, |current| current.min(block)));
                }
                None => sticky_unknown_floor = true,
            }
        }
        for batch in &run.report.batches {
            let pin = batch.pin.block_number();
            state.fresh_pin = Some(state.fresh_pin.map_or(pin, |current| current.max(pin)));
            batches.push(batch_of(&run.name, batch));
        }
        exchanges.push(ChainSyncExchange {
            name: run.name,
            stop: run.report.stop.clone(),
            pending: view.pending(),
            missing_cursor: view.missing_cursor(),
            incomplete: view.incomplete_count(),
            coverage: view.min_synced_through().map(BlockCoordinate::block_number),
            scan_frontier: run.report.scan_frontier,
            last_head: run.report.last_head,
        });
        outcome = worse(outcome, &run.report);
    }
    state.min_synced_through = if sticky_unknown_floor { None } else { coverage };
    state.batches = batches;
    state.exchanges = exchanges;
    state.outcome = outcome;
    state
}

fn worse(current: ChainSyncOutcome, report: &CoordinatorRunReport) -> ChainSyncOutcome {
    let next = match &report.stop {
        RunStop::Complete => ChainSyncOutcome::Complete,
        RunStop::Cancelled => ChainSyncOutcome::Cancelled,
        RunStop::StepBudget { steps, .. } => ChainSyncOutcome::StepBudget { steps: *steps },
        RunStop::DiscoveryIncomplete {
            candidates,
            covered_history,
            range_unavailable,
        } => ChainSyncOutcome::DiscoveryIncomplete {
            candidates: *candidates,
            covered_history: *covered_history,
            range_unavailable: *range_unavailable,
        },
    };
    match (&current, &next) {
        (ChainSyncOutcome::DiscoveryIncomplete { .. }, _) => current,
        (_, ChainSyncOutcome::DiscoveryIncomplete { .. }) => next,
        (ChainSyncOutcome::StepBudget { .. }, _) => current,
        (_, ChainSyncOutcome::StepBudget { .. }) => next,
        (ChainSyncOutcome::Cancelled, _) => current,
        (_, ChainSyncOutcome::Cancelled) => next,
        _ => current,
    }
}

fn batch_of(exchange: &str, batch: &BatchTiming) -> ChainSyncBatch {
    ChainSyncBatch {
        exchange: exchange.to_string(),
        pin: batch.pin.block_number(),
        subjects: batch.subjects,
        elapsed_ms: u64::try_from(batch.elapsed.as_millis()).unwrap_or(u64::MAX),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, B256};
    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::sync::pool_sync::ScanFrontierOrigin;
    use degenbot_db::sync::BlockCoordinate;
    use rusqlite::params;

    fn seed_two_active_exchanges(fixture: &FixtureDb) -> (i64, i64) {
        let first = fixture
            .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf1), None)
            .unwrap()
            .id;
        let second = fixture
            .upsert_exchange(1, "pancakeswap_v2", Address::repeat_byte(0xf2), None)
            .unwrap()
            .id;
        let hash = B256::repeat_byte(0xab).to_string();
        let conn = fixture.lock();
        conn.execute(
            "UPDATE exchanges SET active = 1 WHERE id IN (?1, ?2)",
            params![first, second],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO erc20_tokens (id, chain, address) VALUES \
             (1, 1, ?1), (2, 1, ?2), (3, 1, ?3), (4, 1, ?4)",
            params![
                Address::repeat_byte(0x01).to_checksum(None),
                Address::repeat_byte(0x02).to_checksum(None),
                Address::repeat_byte(0x03).to_checksum(None),
                Address::repeat_byte(0x04).to_checksum(None),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (1, ?1, 1, 'uniswap_v2', 1, 2, ?2), (2, ?3, 1, 'pancakeswap_v2', 3, 4, ?4)",
            params![
                Address::repeat_byte(0x81).to_checksum(None),
                first,
                Address::repeat_byte(0x82).to_checksum(None),
                second,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) VALUES (1, 3, 3, 1000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pancakeswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) VALUES (2, 3, 3, 1000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pool_sync_cursors (subject_kind, subject_id, exchange_id, state) \
             VALUES ('pool', 1, ?1, 'pending'), ('pool', 2, ?2, 'pending')",
            params![first, second],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exchange_discovery_state \
             (exchange_id, scanned_block, scanned_hash, scanned_origin) \
             VALUES (?1, 80, ?3, 'windowed'), (?2, 80, ?3, 'windowed')",
            params![first, second, hash],
        )
        .unwrap();
        (first, second)
    }

    #[test]
    fn unvisited_prefix_cancellation_keeps_all_active_exchanges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chain-sync.db");
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let (first, _second) = seed_two_active_exchanges(&fixture);
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let specs = load_active_exchange_specs(&updater, 1).unwrap();
        assert_eq!(specs.len(), 2);
        let policy = ChainSyncPolicy::OneShot { ceiling: Some(88) };

        let pre_cancel = cancelled_report(&updater, policy, &specs).unwrap();
        assert_eq!(pre_cancel.outcome, ChainSyncOutcome::Cancelled);
        assert_eq!(pre_cancel.total, 2);
        assert_eq!(pre_cancel.incomplete_count(), 2);
        assert_eq!(pre_cancel.incomplete, 2);
        assert_eq!(pre_cancel.pending, 2);
        assert_eq!(pre_cancel.missing_cursor, 0);
        assert_eq!(pre_cancel.exchanges.len(), 2);
        assert!(pre_cancel
            .exchanges
            .iter()
            .all(|exchange| exchange.stop == RunStop::Cancelled));
        assert!(pre_cancel
            .exchanges
            .iter()
            .all(|exchange| exchange.pending == 1 && exchange.incomplete == 1));
        assert!(pre_cancel
            .exchanges
            .iter()
            .all(|exchange| exchange.last_head.is_none()));
        assert!(pre_cancel
            .exchanges
            .iter()
            .all(|exchange| exchange.scan_frontier.is_some()));
        assert!(!pre_cancel.is_complete());

        let pin = BlockCoordinate::new(88, B256::repeat_byte(0xaa));
        let visited = CoordinatorRunReport {
            view: SyncReportView::new(first, 1, 0, 0, 0, 0, 1, 0, Some(pin)),
            stop: RunStop::Complete,
            batches: vec![BatchTiming {
                pin,
                subjects: 1,
                elapsed: Duration::ZERO,
            }],
            aborted_batches: 0,
            resnapshot_marks: 0,
            reconciliation_overshoot: 0,
            unreconciled: Vec::new(),
            scan_frontier: Some(ScanFrontier::new(pin, ScanFrontierOrigin::Windowed)),
            last_head: Some(pin),
            baseline_covered: false,
            discovery_from_genesis: false,
            legacy_baseline_block: None,
            legacy_baseline_hash: None,
            legacy_baseline_source: None,
            legacy_baseline_verification: None,
        };
        let partial = finish_chain_report(&updater, policy, &specs, vec![visited]).unwrap();
        assert_eq!(partial.outcome, ChainSyncOutcome::Cancelled);
        assert_eq!(partial.total, 2);
        assert_eq!(partial.incomplete_count(), 1);
        assert_eq!(partial.batches.len(), 1);
        assert_eq!(partial.exchanges.len(), 2);
        assert_eq!(partial.exchanges[0].stop, RunStop::Complete);
        assert_eq!(partial.exchanges[1].stop, RunStop::Cancelled);
        assert_eq!(partial.exchanges[1].incomplete, 1);
        assert!(partial.exchanges[1].last_head.is_none());
        assert!(partial.exchanges[1].scan_frontier.is_some());
    }

    #[test]
    fn sticky_unknown_chain_floor_and_cursorless_counts_aggregate() {
        let policy = ChainSyncPolicy::OneShot { ceiling: Some(100) };
        let pin = BlockCoordinate::new(100, B256::repeat_byte(0xaa));
        let make = |name: &str, view: SyncReportView| ExchangeRun {
            name: name.to_string(),
            report: CoordinatorRunReport {
                view,
                stop: RunStop::Cancelled,
                batches: Vec::new(),
                aborted_batches: 0,
                resnapshot_marks: 0,
                reconciliation_overshoot: 0,
                unreconciled: Vec::new(),
                scan_frontier: None,
                last_head: None,
                baseline_covered: false,
                discovery_from_genesis: false,
                legacy_baseline_block: None,
                legacy_baseline_hash: None,
                legacy_baseline_source: None,
                legacy_baseline_verification: None,
            },
        };
        let ready_a = SyncReportView::new(1, 1, 0, 0, 0, 0, 1, 0, Some(pin));
        let cursorless_b = SyncReportView::new(2, 1, 1, 1, 0, 0, 0, 0, None);
        let empty_c = SyncReportView::new(3, 0, 0, 0, 0, 0, 0, 0, None);

        let report = aggregate(
            policy,
            vec![
                make("a", ready_a.clone()),
                make("b", cursorless_b),
                make("c", empty_c.clone()),
            ],
        );
        assert_eq!(report.total, 2);
        assert_eq!(report.ready, 1);
        assert_eq!(report.pending, 1);
        assert_eq!(report.missing_cursor, 1);
        assert_eq!(report.incomplete, 1);
        assert_eq!(report.incomplete_count(), 1);
        assert_eq!(
            report.min_synced_through, None,
            "a non-empty exchange with a cursor-less subject poisons the chain floor"
        );

        let report = aggregate(policy, vec![make("a", ready_a), make("c", empty_c)]);
        assert_eq!(
            report.min_synced_through,
            Some(100),
            "a legitimately empty exchange does not poison a numeric floor"
        );
        assert_eq!(report.incomplete, 0);
        assert_eq!(report.missing_cursor, 0);
    }
}
