//! The coordinator-driven `pool update` arm (ADR-119 D8, ADR-120): one
//! `run_exchange_sync` per active exchange, aggregated into the derived report an
//! operator reads.
//!
//! The surface this module exists for is the one ADR-119 D8 makes mandatory:
//! completeness is derived from per-pool rows on every read, so the report states
//! the per-state counts, the minimum synced-through coverage, the pins the run
//! actually committed at, and the retry/resnapshot evidence — never one
//! exchange-wide stamp. A `--to-block` value is a TARGET CEILING: each pool
//! reaches it through its own coverage, so pools legitimately sit at different
//! snapshot heights and that is reported as normal, not as a fault.

use std::sync::atomic::{AtomicBool, Ordering};

use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::spec::load_active_exchange_specs;
use degenbot_pool_updater::{
    run_exchanges_sync, BatchTiming, CoordinatorRunError, CoordinatorRunReport, RunStop,
    V4SnapshotReadPlan,
};

use crate::error::CliError;
use crate::report::{CoordinatedBatch, CoordinatedExchange, CoordinatedOutcome, CoordinatedSync};

/// How many pools one snapshot batch reads at a single pin.
///
/// A batch is the atomic unit of ADR-119 D2: every pool in it is read at one
/// coordinate and committed with that coordinate, so the width trades pin
/// freshness against round trips rather than being an operator knob. The
/// shared production width fits a live ~80k-pool discovery backlog inside the
/// coordinator's 256-step budget (~10 snapshot steps; ~12 for a 95k backlog)
/// while one batch's reads stay inside the pin-age budget and commit
/// frequently enough for live iteration.
pub const COORDINATED_BATCH_SIZE: usize =
    degenbot_pool_updater::coordinator_run::DEFAULT_SNAPSHOT_BATCH_SIZE;

/// How many of one batch's snapshot read requests may be in flight at once.
///
/// 8 is the safe bound for the local Base node's `eth_call` execution budget:
/// 64 concurrent 16k-slot extsload envelopes saturated the node into 30s RPC
/// timeouts while `eth_blockNumber` stayed fast. The bitmap/tick wave budgets
/// still scale with this bound, so each 8,192-pool batch runs two 8-envelope
/// waves rather than serializing one envelope at a time.
pub const COORDINATED_MAX_IN_FLIGHT: usize = 8;

/// One exchange's coordinated run, named for the report.
struct ExchangeRun {
    name: String,
    report: CoordinatorRunReport,
}

/// Drive `pool update` through the coordinator: every active exchange gets its
/// own family adapter and cursor store, and each is driven toward `ceiling`.
///
/// A cancel observed between exchanges stops the run there; the exchanges that
/// did run keep their committed batches, and the aggregate reports cancellation
/// rather than completion.
///
/// # Errors
///
/// [`CliError::PoolCoordinated`] for a coordinator, census, assembly, or ceiling
/// failure, and [`CliError::InvalidArgument`] when the batch plan is refused.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the arm owns the run's provider and hands each exchange a clone, because an adapter consumes the provider it is built with"
)]
pub(crate) fn run_coordinated_update(
    database: &PoolUpdaterDb<'_>,
    provider: degenbot_rpc::provider::AlloyProvider,
    chain_id: i64,
    rpc_url: &str,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
) -> Result<CoordinatedSync, CliError> {
    // The latch is read BEFORE anything else, including the registry census: an
    // invocation the operator already cancelled is a cancelled run whatever the
    // exchange table holds. Reading it after the empty-registry shortcut made a
    // cancelled empty run report (and exit as) a completed update.
    if cancel.load(Ordering::Acquire) {
        return Ok(CoordinatedSync::cancelled(ceiling));
    }
    let specs = load_active_exchange_specs(database, chain_id)?;
    if specs.is_empty() {
        // Reaching here means the latch was clear: nothing to advance, and the
        // no-active registry is a genuine (if empty) completion.
        return Ok(CoordinatedSync::no_active_exchanges(ceiling));
    }
    let plan = V4SnapshotReadPlan::bounded(COORDINATED_BATCH_SIZE, COORDINATED_MAX_IN_FLIGHT)
        .map_err(|error| {
            CliError::InvalidArgument(format!("the coordinator batch plan was refused: {error}"))
        })?;
    let reports = run_exchanges_sync(database, provider, &specs, ceiling, cancel, plan)
        .map_err(|error| coordinated_failure(database, chain_id, rpc_url, &error))?;
    let runs: Vec<ExchangeRun> = specs
        .iter()
        .zip(reports)
        .map(|(spec, report)| ExchangeRun {
            name: spec.name.clone(),
            report,
        })
        .collect();
    // The same latch read again after the sweep: a cancel that arrived while the
    // spec list was being loaded stopped the loop before any exchange ran, and an
    // empty aggregate there would read as a completed update.
    if runs.is_empty() && cancel.load(Ordering::Acquire) {
        return Ok(CoordinatedSync::cancelled(ceiling));
    }
    let cancel_between = cancel.load(Ordering::Acquire) && runs.len() < specs.len();
    let mut sync = aggregate(ceiling, runs);
    if cancel_between && sync.outcome == CoordinatedOutcome::Complete {
        sync.outcome = CoordinatedOutcome::Cancelled;
    }
    Ok(sync)
}

/// The derived per-exchange state a rerun picks up from, as report lines.
///
/// Best-effort and read-only: a diagnostic that fails must not replace the
/// failure it describes, so an unreadable database yields an empty string.
pub(crate) fn coordinator_state_lines(database: &PoolUpdaterDb<'_>, chain_id: i64) -> String {
    let Ok(specs) = load_active_exchange_specs(database, chain_id) else {
        return String::new();
    };
    let mut lines: Vec<String> = Vec::with_capacity(specs.len());
    for spec in &specs {
        if let Ok(report) = database.pool_sync_report(spec.id) {
            lines.push(format!(
                "  {}: {} of {} pool(s) pending ({} discovered, {} catching up, \
                 {} resnapshot required), minimum synced-through coverage {}",
                spec.name,
                report.pending_count(),
                report.total(),
                report.discovered(),
                report.catching_up(),
                report.resnapshot_required(),
                report.min_synced_through().map_or_else(
                    || String::from("unknown"),
                    |coordinate| coordinate.block_number().to_string()
                )
            ));
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("\n{}", lines.join("\n"))
}

/// The same state lines, opened read-only from a database path — the diagnostic
/// the arm can afford before its write handle exists.
pub(crate) fn read_only_state_lines(path: &std::path::Path, chain_id: i64) -> String {
    let Ok((database, _state)) = PoolUpdaterDb::open_read_only(path) else {
        return String::new();
    };
    coordinator_state_lines(&database, chain_id)
}

/// The console failure a coordinated run's own refusal states, with the derived
/// per-exchange state a rerun picks up from.
///
/// The cursor read is read-only and best-effort: a diagnostic that fails must
/// not replace the failure it was describing.
fn coordinated_failure(
    database: &PoolUpdaterDb<'_>,
    chain_id: i64,
    rpc_url: &str,
    error: &CoordinatorRunError,
) -> CliError {
    let mut message = error.to_string();
    message.push_str(&coordinator_state_lines(database, chain_id));
    CliError::PoolCoordinated {
        chain_id,
        rpc_url: rpc_url.to_string(),
        message,
    }
}

/// Fold every exchange's run into the one derived report.
fn aggregate(ceiling: Option<u64>, runs: Vec<ExchangeRun>) -> CoordinatedSync {
    let mut state = CoordinatedSync::empty(ceiling);
    let mut batches: Vec<CoordinatedBatch> = Vec::new();
    let mut exchanges: Vec<CoordinatedExchange> = Vec::with_capacity(runs.len());
    let mut outcome = CoordinatedOutcome::Complete;
    let mut coverage: Option<u64> = None;
    for run in runs {
        let view = &run.report.view;
        state.total += view.total();
        state.discovered += view.discovered();
        state.snapshotting += view.snapshotting();
        state.catching_up += view.catching_up();
        state.ready += view.ready();
        state.resnapshot_required += view.resnapshot_required();
        state.aborted_batches += run.report.aborted_batches;
        state.resnapshot_marks += run.report.resnapshot_marks;
        if let Some(minimum) = view.min_synced_through() {
            let block = minimum.block_number();
            coverage = Some(coverage.map_or(block, |current| current.min(block)));
        }
        for batch in &run.report.batches {
            let pin = batch.pin.block_number();
            state.fresh_pin = Some(state.fresh_pin.map_or(pin, |current| current.max(pin)));
            batches.push(batch_of(&run.name, batch));
        }
        exchanges.push(CoordinatedExchange {
            name: run.name,
            stop: run.report.stop.clone(),
            pending: view.pending_count(),
            coverage: view
                .min_synced_through()
                .map(degenbot_db::sync::BlockCoordinate::block_number),
        });
        outcome = worse(outcome, &run.report);
    }
    state.min_synced_through = coverage;
    state.batches = batches;
    state.exchanges = exchanges;
    state.outcome = outcome;
    state
}

/// The worse of two run outcomes: a single incomplete exchange makes the whole
/// update incomplete, and a cancellation outranks a completion.
fn worse(current: CoordinatedOutcome, report: &CoordinatorRunReport) -> CoordinatedOutcome {
    let next = match &report.stop {
        RunStop::Complete => CoordinatedOutcome::Complete,
        RunStop::Cancelled => CoordinatedOutcome::Cancelled,
        RunStop::StepBudget { steps, .. } => CoordinatedOutcome::StepBudget { steps: *steps },
        RunStop::DiscoveryIncomplete {
            candidates,
            covered_history,
            range_unavailable,
        } => CoordinatedOutcome::DiscoveryIncomplete {
            candidates: *candidates,
            covered_history: *covered_history,
            range_unavailable: *range_unavailable,
        },
    };
    match (&current, &next) {
        (CoordinatedOutcome::DiscoveryIncomplete { .. }, _) => current,
        (_, CoordinatedOutcome::DiscoveryIncomplete { .. }) => next,
        (CoordinatedOutcome::StepBudget { .. }, _) => current,
        (_, CoordinatedOutcome::StepBudget { .. }) => next,
        (CoordinatedOutcome::Cancelled, _) => current,
        (_, CoordinatedOutcome::Cancelled) => next,
        _ => current,
    }
}

/// One committed batch, named for the report.
fn batch_of(exchange: &str, batch: &BatchTiming) -> CoordinatedBatch {
    CoordinatedBatch {
        exchange: exchange.to_string(),
        pin: batch.pin.block_number(),
        subjects: batch.subjects,
        elapsed_ms: u64::try_from(batch.elapsed.as_millis()).unwrap_or(u64::MAX),
    }
}
