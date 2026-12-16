//! The coordinator-driven `pool update` arm (ADR-119 D8, ADR-120): the console
//! delegates chain-level orchestration to the shared updater core so CLI and
//! Python call one coordinator implementation with one-shot/follow policy.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::spec::load_active_exchange_specs;
use degenbot_pool_updater::{
    production_plan, run_chain_sync, ChainSyncPolicy, CoordinatorRunError,
};
pub use degenbot_pool_updater::{COORDINATED_BATCH_SIZE, COORDINATED_MAX_IN_FLIGHT};

use crate::error::CliError;
use crate::report::CoordinatedSync;

/// Drive `pool update` through the shared chain coordinator: every active exchange
/// gets its own family adapter and cursor store, under one run identity.
///
/// # Errors
///
/// [`CliError::PoolCoordinated`] for a coordinator, census, assembly, or ceiling
/// failure, and [`CliError::InvalidArgument`] when the batch plan is refused.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the arm owns the run's provider and hands each exchange a clone, because an adapter consumes the provider it is built with"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the arm carries the console's resolved run inputs plus its cancellation latch"
)]
pub(crate) fn run_coordinated_update(
    database: &PoolUpdaterDb<'_>,
    provider: degenbot_rpc::provider::AlloyProvider,
    chain_id: i64,
    rpc_url: &str,
    ceiling: Option<u64>,
    follow: bool,
    poll_interval: Duration,
    cancel: &AtomicBool,
) -> Result<CoordinatedSync, CliError> {
    let policy = if follow {
        ChainSyncPolicy::Follow { poll_interval }
    } else {
        ChainSyncPolicy::OneShot { ceiling }
    };
    let plan = production_plan().map_err(|error| {
        CliError::InvalidArgument(format!("the coordinator batch plan was refused: {error}"))
    })?;
    run_chain_sync(database, provider, chain_id, policy, cancel, plan)
        .map_err(|error| coordinated_failure(database, chain_id, rpc_url, &error))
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
                "  {}: {} of {} pool(s) incomplete ({} pending, {} missing cursor, {} catching up,                  {} resnapshot required), minimum synced-through coverage {}",
                spec.name,
                report.incomplete_count(),
                report.total(),
                report.pending(),
                report.missing_cursor(),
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
    format!(
        "
{}",
        lines.join(
            "
"
        )
    )
}

/// The same state lines, opened read-only from a database path.
pub(crate) fn read_only_state_lines(path: &std::path::Path, chain_id: i64) -> String {
    let Ok((database, _state)) = PoolUpdaterDb::open_read_only(path) else {
        return String::new();
    };
    coordinator_state_lines(&database, chain_id)
}

/// The console failure a coordinated run's own refusal states, with the derived
/// per-exchange state a rerun picks up from.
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
