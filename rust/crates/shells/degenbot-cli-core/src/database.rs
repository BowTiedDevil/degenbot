//! The database command arms (ADR-051 D1/D4) — the template group.
//!
//! The console's dry-run text, confirmation conditions and refusals are the
//! contract here: a `--dry-run` prints what it would do and writes nothing.
//! `database upgrade` is the ONE operation that applies schema steps
//! (ADR-112 D11), under the exclusive maintenance fence; ordinary opens refuse
//! an unmigrated file instead of mutating it, and `database heal` remains the
//! explicit out-of-place repair.
//!
//! These arms never call heal on another command's behalf; the open path
//! (`ensure_schema_at_open`) owns the heal decision and the schema gate.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::ops;
use degenbot_db::read_session::ReadError;
use degenbot_db::sync::{ProjectionFamily, ProjectionId, RunRegistry, UpdaterClearError};
use degenbot_db::{read_updater_status, BackupGuard, SchemaState};

use crate::command::DatabaseCommand;
use crate::context::CliContext;
use crate::error::CliError;
use crate::prompt::{PromptPlan, Prompter};
use crate::report::{ClearUpdaterOutcome, CutoverOutcome, DatabaseReport, DryRunKind};

/// Execute a `database` command.
///
/// # Errors
///
/// [`CliError`] for a declined prompt, a schema refusal
/// ([`CliError::DatabaseForeign`] / [`CliError::DatabaseNothingToDo`]), or a
/// degenbot-db op failure.
pub(crate) fn execute(
    command: &DatabaseCommand,
    ctx: &CliContext<'_>,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    let path = ctx.database_path()?.value;
    let plan = command.prompt_plan(ctx);
    match command {
        DatabaseCommand::Backup => backup(&path, plan, prompter),
        DatabaseCommand::Reset { force } => reset(&path, plan, *force, prompter),
        DatabaseCommand::Upgrade { force } => upgrade(&path, plan, *force, prompter),
        DatabaseCommand::Compact => compact(&path),
        DatabaseCommand::Cutover { dry_run, force } => {
            cutover(&path, plan, *dry_run, *force, prompter)
        }
        DatabaseCommand::Heal { dry_run, force } => heal(&path, plan, *dry_run, *force, prompter),
        DatabaseCommand::Inspect => inspect(&path),
        DatabaseCommand::Status => status(&path),
        DatabaseCommand::ClearUpdater { projection, reason } => {
            clear_updater(&path, projection, reason.as_deref())
        }
    }
}

/// `backup`: write the `.db.bak` sibling, confirming replacement when the target
/// already exists (the `backup-target-exists` condition). The existing backup is
/// replaced only when the new one is complete and verified, so a declined or
/// failed run leaves it in place.
fn backup(
    path: &Path,
    plan: PromptPlan,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    let backup_path = database_backup_path(path);
    if plan.asks(false) && !prompter.confirm(&backup_prompt(&backup_path), false) {
        return Err(CliError::Aborted);
    }

    let guard = BackupGuard::acquire(path)?;
    let mut last_progress = Instant::now();
    let report = ops::backup_database(&guard, &backup_path, &mut |progress| {
        if last_progress.elapsed() >= PROGRESS_INTERVAL {
            tracing::info!(
                remaining_pages = progress.remaining,
                total_pages = progress.pagecount,
                "copying SQLite database pages"
            );
            last_progress = Instant::now();
        }
        true
    })?;
    tracing::info!(
        source = %path.display(),
        backup = %backup_path.display(),
        pages = report.pages,
        bytes = report.bytes,
        restarts = report.restarts,
        wal_growth_bytes = report.wal_growth_bytes,
        "backed up SQLite database"
    );
    Ok(DatabaseReport::BackedUp {
        source: path.to_path_buf(),
        backup: backup_path,
        report,
    })
}

/// `reset`: remove and recreate the database (confirms unless `--force`).
fn reset(
    path: &Path,
    plan: PromptPlan,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    if plan.asks(force) && !prompter.confirm(&reset_prompt(path), false) {
        return Err(CliError::Aborted);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(CliError::Io)?;
    }
    remove_file_if_exists(path)?;
    ops::create_new_database(path)?;
    // A fresh DB is born fully registered: every supported (chain, DEX) pair
    // + Aave market exists inactive, so activation is a pure flag flip.
    crate::registrations::ensure_supported_registrations(path)?;
    tracing::info!(path = %path.display(), "initialized new SQLite database");
    Ok(DatabaseReport::Reset {
        path: path.to_path_buf(),
    })
}

/// `upgrade`: the explicit, maintenance-fenced schema application (ADR-112
/// D11). Confirms unless `--force`; a current schema is a no-op, a stale
/// Rust-owned schema applies the ordered steps, an empty file is created
/// fresh, a legacy Alembic file is healed, and a foreign file is refused.
fn upgrade(
    path: &Path,
    plan: PromptPlan,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    if plan.asks(force) && !prompter.confirm(&upgrade_prompt(path), false) {
        return Err(CliError::Aborted);
    }
    let maintenance = MaintenanceGuard::acquire(path)?;
    let outcome = ops::upgrade_database(&maintenance)?;
    tracing::info!(path = %path.display(), outcome = ?outcome, "upgraded SQLite schema");
    Ok(DatabaseReport::Upgraded {
        path: path.to_path_buf(),
        outcome,
    })
}

/// `compact`: `VACUUM` the database under the exclusive maintenance fence;
/// never prompts.
fn compact(path: &Path) -> Result<DatabaseReport, CliError> {
    ops::compact_database(&MaintenanceGuard::acquire(path)?)?;
    tracing::info!(path = %path.display(), "compacted SQLite database");
    Ok(DatabaseReport::Compacted {
        path: path.to_path_buf(),
    })
}

/// `cutover`: the opt-in one-way ownership flip (ADR-010). Refuses foreign /
/// empty file DBs BEFORE any prompt; confirms unless `--force`.
fn cutover(
    path: &Path,
    plan: PromptPlan,
    dry_run: bool,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    let state = ops::inspect_schema_state(path)?;
    if dry_run {
        return Ok(DatabaseReport::DryRun {
            path: path.to_path_buf(),
            state,
            kind: DryRunKind::Cutover,
        });
    }
    match &state {
        SchemaState::Unrecognized => return Err(CliError::DatabaseForeign),
        SchemaState::FreshStandalone { .. } => return Err(CliError::DatabaseNothingToDo),
        SchemaState::LegacyAlembic | SchemaState::RustOwned { .. } => {}
    }
    if plan.asks(force) && !prompter.confirm(&cutover_prompt(path), false) {
        return Err(CliError::Aborted);
    }
    let outcome = if matches!(state, SchemaState::RustOwned { .. }) {
        CutoverOutcome::AlreadyRustOwned
    } else {
        CutoverOutcome::Converted
    };
    ops::convert_alembic_to_rust_owned(&MaintenanceGuard::acquire(path)?)?;
    tracing::info!(path = %path.display(), "database schema ownership cutover");
    Ok(DatabaseReport::Cutover {
        path: path.to_path_buf(),
        state,
        outcome,
    })
}

/// `heal`: the out-of-place dump-and-restore rebuild (ADR-011). ACCEPTS a
/// legacy `alembic_version`-marked DB (unlike `cutover`); refuses a foreign
/// file; confirms unless `--force`.
fn heal(
    path: &Path,
    plan: PromptPlan,
    dry_run: bool,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    let state = ops::inspect_schema_state(path)?;
    if dry_run {
        return Ok(DatabaseReport::DryRun {
            path: path.to_path_buf(),
            state,
            kind: DryRunKind::Heal,
        });
    }
    if matches!(state, SchemaState::Unrecognized) {
        return Err(CliError::DatabaseForeign);
    }
    if plan.asks(force) && !prompter.confirm(&heal_prompt(path), false) {
        return Err(CliError::Aborted);
    }
    let report = ops::heal_database(&MaintenanceGuard::acquire(path)?)?;
    tracing::info!(path = %path.display(), "healed SQLite database");
    Ok(DatabaseReport::Healed {
        path: path.to_path_buf(),
        report,
    })
}

/// `inspect`: read-only schema-state inspection; never writes.
fn inspect(path: &Path) -> Result<DatabaseReport, CliError> {
    let state = ops::inspect_schema_state(path)?;
    Ok(DatabaseReport::Inspected {
        path: path.to_path_buf(),
        state,
    })
}

/// `status`: the read-only updater snapshot (ADR-112 D11).
///
/// The degenbot-db capability owns the whole read — shared maintenance
/// participation, the schema gate, the one query-only transaction over the
/// projection rows and registry records, and the fence probes beside it — so
/// this arm takes no hold, opens no connection, and acquires no chain
/// observation. Nothing here can issue RPC: `read_updater_status` has no
/// provider to call.
fn status(path: &Path) -> Result<DatabaseReport, CliError> {
    let snapshot = read_updater_status(path, now_ms()?).map_err(status_failure)?;
    tracing::info!(
        path = %path.display(),
        projections = snapshot.len(),
        records = snapshot.recorded(),
        "read the updater status snapshot"
    );
    Ok(DatabaseReport::Status {
        path: path.to_path_buf(),
        snapshot,
    })
}

/// A status read's refusals keep the family that answered them: the database's
/// own (schema gate, participation, transaction) and coordination's (a record,
/// a row, or a fence probe).
fn status_failure(error: ReadError) -> CliError {
    match error {
        ReadError::Db(error) => CliError::from(error),
        ReadError::Sync(error) => CliError::Sync(error),
        other => CliError::from(degenbot_db::DbError::Decode(other.to_string())),
    }
}

/// `clear-updater`: acknowledge an `InterventionRequired` run record under the
/// exclusive maintenance fence (ADR-112 D10).
///
/// The registry's [`RunRegistry::acknowledge_updater`] owns the whole guarded
/// clear — the hold first, so no participant can race it, then the write open,
/// the record read under that hold, and the acknowledgement pinned to the version
/// that read saw — so this arm spells neither a lock nor a connection. The
/// registry reconciles the rest: a missing fence is recreated, a foreign inode is
/// re-recorded, an intact one is left untouched, and a record that moved under a
/// live writer is refused rather than acknowledged blind.
fn clear_updater(
    path: &Path,
    projection_key: &str,
    reason: Option<&str>,
) -> Result<DatabaseReport, CliError> {
    let projection = projection_of(path, projection_key)?;
    let registry = RunRegistry::new(path)?;
    let cleared = registry
        .acknowledge_updater(
            &projection,
            reason.unwrap_or(DEFAULT_CLEAR_REASON),
            now_ms()?,
        )
        .map_err(clear_updater_error)?;
    let acknowledgement = cleared.acknowledgement();
    let fence = cleared.fence();
    tracing::info!(
        projection = %cleared.projection().key(),
        record_version = acknowledgement.record_version,
        origin = acknowledgement.record_origin.as_str(),
        device = fence.device,
        inode = fence.inode,
        "cleared an updater run record under the maintenance fence"
    );
    Ok(DatabaseReport::ClearedUpdater {
        path: path.to_path_buf(),
        outcome: ClearUpdaterOutcome {
            projection: cleared.projection().key(),
            acknowledgement: acknowledgement.clone(),
            fence,
        },
    })
}

/// A guarded clear's refusals keep the stage that answered them: the maintenance
/// fence and the write open are the database's, while the record's own read and
/// acknowledgement are coordination's — the same families the staged spelling
/// reported, whatever `SyncError` variant the record half carries.
fn clear_updater_error(error: UpdaterClearError) -> CliError {
    match error {
        UpdaterClearError::Database(db) => CliError::Database(db),
        UpdaterClearError::Coordination(sync) => CliError::Sync(sync),
    }
}

/// The projection `key` names on `database`.
///
/// # Errors
///
/// [`CliError::InvalidArgument`] when `key` is not a projection key, or
/// [`CliError::Database`] when the database identity cannot be resolved.
fn projection_of(database: &Path, key: &str) -> Result<ProjectionId, CliError> {
    let family = ProjectionFamily::parse(key).map_err(|_| {
        CliError::InvalidArgument(format!(
            "{key:?} is not a projection key: expected aave-market:<id> or pool-exchange:<chain>:<exchange>"
        ))
    })?;
    match family {
        ProjectionFamily::AaveMarket(market_id) => {
            Ok(ProjectionId::aave_market(database, market_id)?)
        }
        ProjectionFamily::PoolExchange {
            chain_id,
            exchange_id,
        } => Ok(ProjectionId::pool_exchange(
            database,
            chain_id,
            exchange_id,
        )?),
    }
}

/// The reason an acknowledgement records when the operator supplies none.
const DEFAULT_CLEAR_REASON: &str = "operator cleared the updater record";

/// When the clear happens, in Unix milliseconds — the wall clock the
/// acknowledgement is stated against.
fn now_ms() -> Result<i64, CliError> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|err| CliError::Io(std::io::Error::other(err)))?;
    Ok(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}

/// How often a long copy reports progress to the operator.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

/// The `.db.bak` sibling of `path`, mirroring Python's
/// `Path.with_suffix(".db.bak")`.
#[must_use]
pub fn database_backup_path(path: &Path) -> PathBuf {
    let mut backup = path.to_path_buf();
    backup.set_extension("db.bak");
    backup
}

fn backup_prompt(backup_path: &Path) -> String {
    format!(
        "An existing backup was found at {}. Do you want to replace it?",
        backup_path.display()
    )
}

fn reset_prompt(path: &Path) -> String {
    format!(
        "The existing database at {} will be removed and a new, empty database will be \
         created and initialized using the schema included in degenbot version {}. Do you \
         want to proceed?",
        path.display(),
        env!("CARGO_PKG_VERSION")
    )
}

fn upgrade_prompt(path: &Path) -> String {
    format!(
        "The database at {} will be upgraded to the current Rust schema under an exclusive \
         maintenance lock. A backup is not taken automatically. Proceed?",
        path.display()
    )
}

fn cutover_prompt(path: &Path) -> String {
    format!(
        "The database at {} will be cut over from Alembic to Rust schema ownership. This is \
         ONE-WAY and cannot be undone. Proceed?",
        path.display()
    )
}

fn heal_prompt(path: &Path) -> String {
    format!(
        "The database at {} will be rebuilt out-of-place: a fresh Rust-schema DB is created, \
         all user rows are copied across, and the result is atomically swapped into place \
         (the old DB is preserved as *.bak). Proceed?",
        path.display()
    )
}

/// Remove `path` when present (Python's `unlink(missing_ok=True)`).
fn remove_file_if_exists(path: &Path) -> Result<(), CliError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(degenbot_db::DbError::Io(err).into()),
    }
}
