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
#[expect(clippy::result_large_err)]
pub(crate) fn execute(
    command: &DatabaseCommand,
    ctx: &CliContext<'_>,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    match command {
        DatabaseCommand::Restore {
            source,
            destination,
            expect_sha256,
            expect_schema_version,
            row_probes,
            previous_binary,
            force,
            json,
        } => {
            return restore_normal(
                source,
                destination,
                expect_sha256,
                expect_schema_version,
                row_probes,
                previous_binary,
                *force,
                *json,
                prompter,
            );
        }
        DatabaseCommand::Recover { destination, json } => {
            return recover(destination, *json);
        }
        _ => {}
    }
    let path = ctx.database_path()?.value;
    if ops::has_unresolved_restore_manifest(&path) {
        return Err(CliError::RecoveryRequired {
            manifest_path: ops::restore_manifest_path(&path).display().to_string(),
        });
    }
    let plan = command.prompt_plan(ctx);
    match command {
        DatabaseCommand::Backup => backup(&path, plan, prompter),
        DatabaseCommand::Reset { force } => reset(&path, plan, *force, prompter),
        DatabaseCommand::Upgrade { force } => upgrade(&path, plan, *force, prompter),
        DatabaseCommand::MigratePoolSync {
            exchange,
            target,
            resnapshot_unit,
            dry_run,
            force,
        } => migrate_pool_sync(
            &path,
            plan,
            *exchange,
            *target,
            *resnapshot_unit,
            *dry_run,
            *force,
            prompter,
        ),
        DatabaseCommand::Compact => compact(&path),
        DatabaseCommand::Cutover { dry_run, force } => {
            cutover(&path, plan, *dry_run, *force, prompter)
        }
        DatabaseCommand::Heal { dry_run, force } => heal(&path, plan, *dry_run, *force, prompter),
        DatabaseCommand::Inspect => inspect(&path),
        DatabaseCommand::Status { json } => status(&path, *json),
        DatabaseCommand::ClearUpdater { projection, reason } => {
            clear_updater(&path, projection, reason.as_deref())
        }
        DatabaseCommand::Restore { .. } | DatabaseCommand::Recover { .. } => Err(
            CliError::InvalidArgument("restore dispatch was not handled".to_string()),
        ),
    }
}

/// `database restore`: normal console rollback path. Every flag is required;
/// omission rejects before any prompt, staging, or destination mutation.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per required operator flag keeps the arm's validation explicit"
)]
#[expect(
    clippy::ref_option,
    clippy::result_large_err,
    clippy::trivially_copy_pass_by_ref
)]
fn restore_normal(
    source: &Option<PathBuf>,
    destination: &Option<PathBuf>,
    expect_sha256: &Option<String>,
    expect_schema_version: &Option<u32>,
    row_probes: &[String],
    previous_binary: &Option<PathBuf>,
    force: bool,
    json: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    let source = source.as_ref().ok_or_else(|| {
        CliError::InvalidArgument("database restore requires --source <backup-path>".to_string())
    })?;
    let destination = destination.as_ref().ok_or_else(|| {
        CliError::InvalidArgument("database restore requires --destination <db-path>".to_string())
    })?;
    let expect_sha256 = expect_sha256.as_ref().ok_or_else(|| {
        CliError::InvalidArgument("database restore requires --expect-sha256 <hex>".to_string())
    })?;
    let expect_schema_version = expect_schema_version.as_ref().ok_or_else(|| {
        CliError::InvalidArgument(
            "database restore requires --expect-schema-version <N>".to_string(),
        )
    })?;
    let previous_binary = previous_binary.as_ref().ok_or_else(|| {
        CliError::InvalidArgument(
            "database restore requires --previous-binary <path> for Stage-B validation".to_string(),
        )
    })?;
    if row_probes.is_empty() {
        return Err(CliError::InvalidArgument(
            "database restore requires at least one --row-probe <json-file-or-inline>".to_string(),
        ));
    }
    let probes = parse_row_probes(row_probes)?;
    if ops::has_unresolved_restore_manifest(destination) {
        return Err(CliError::RecoveryRequired {
            manifest_path: ops::restore_manifest_path(destination)
                .display()
                .to_string(),
        });
    }
    if !force && !prompter.confirm(&restore_prompt(destination, source, expect_sha256), false) {
        return Err(CliError::Aborted);
    }
    let request = ops::RestoreRequest {
        source: source.clone(),
        destination: destination.clone(),
        expect_sha256: expect_sha256.clone(),
        expect_schema_version: *expect_schema_version,
        row_probes: probes,
        previous_binary: previous_binary.clone(),
    };
    let report = ops::restore_database(&request)?;
    tracing::info!(
        source = %source.display(),
        destination = %destination.display(),
        schema_version = report.schema_version,
        stage_a_probes = report.stage_a_probes,
        stage_b_exit_code = report.stage_b_exit_code,
        "restored SQLite database from verified backup"
    );
    Ok(DatabaseReport::Restored {
        destination: destination.clone(),
        report,
        json,
    })
}

/// `database restore --recover <path>`: recovery-only manifest phase-table
/// recovery/roll-forward/cleanup under the destination maintenance fence.
#[expect(clippy::result_large_err)]
fn recover(destination: &Path, json: bool) -> Result<DatabaseReport, CliError> {
    if destination.as_os_str().is_empty() {
        return Err(CliError::InvalidArgument(
            "database restore --recover requires a database path".to_string(),
        ));
    }
    let normalized = destination
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(|name| name.strip_suffix(degenbot_db::RESTORE_MANIFEST_SUFFIX))
        .filter(|stripped| !stripped.is_empty())
        .map_or_else(
            || destination.to_path_buf(),
            |stripped| {
                let mut path = destination.to_path_buf();
                path.set_file_name(stripped);
                path
            },
        );
    let destination = normalized.as_path();
    let outcome = ops::recover_interrupted_restore(destination)?;
    tracing::info!(
        path = %destination.display(),
        outcome = outcome.as_str(),
        "recovered interrupted restore"
    );
    Ok(DatabaseReport::Recovered {
        destination: destination.to_path_buf(),
        outcome,
        json,
    })
}

#[expect(clippy::result_large_err)]
fn parse_row_probes(entries: &[String]) -> Result<Vec<ops::RowProbe>, CliError> {
    let mut probes = Vec::new();
    for entry in entries {
        let trimmed = entry.trim_start();
        let text = if trimmed.starts_with('{') || trimmed.starts_with('[') {
            entry.clone()
        } else {
            std::fs::read_to_string(entry).map_err(|error| {
                CliError::InvalidArgument(format!(
                    "--row-probe {entry:?} is neither inline JSON nor a readable JSON file: {error}"
                ))
            })?
        };
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
            CliError::InvalidArgument(format!("--row-probe JSON is invalid: {error}"))
        })?;
        match value {
            serde_json::Value::Array(items) => {
                for item in items {
                    probes.push(serde_json::from_value(item).map_err(probe_shape_error)?);
                }
            }
            other => probes.push(serde_json::from_value(other).map_err(probe_shape_error)?),
        }
    }
    if probes.is_empty() {
        return Err(CliError::InvalidArgument(
            "database restore requires at least one row probe".to_string(),
        ));
    }
    Ok(probes)
}

#[expect(clippy::needless_pass_by_value)]
fn probe_shape_error(error: serde_json::Error) -> CliError {
    CliError::InvalidArgument(format!(
        "--row-probe must be a JSON object {{sql, expected}} or an array of them: {error}"
    ))
}

fn restore_prompt(destination: &Path, source: &Path, expect_sha256: &str) -> String {
    format!(
        "Replace the database at {} with backup {} (sha-256 {expect_sha256}) under the \
         destination maintenance fence? The original database and all sidecars are quarantined \
         until validation passes.",
        destination.display(),
        source.display()
    )
}

/// `migrate-pool-sync`: classify the exchange's legacy per-pool sync rows and,
/// unless `--dry-run` was given, apply the plan. The counters are the payload.
///
/// The open's [`SchemaState`] is judged before anything else: a write open hands back
/// a writer over an Alembic-stamped file, so a legacy file is refused here instead of
/// migrated by an arm that never adopted its schema. That same open is what applies
/// the head DDL, so `--dry-run` writes nothing to existing state but still
/// initialises a missing or empty file before it reads the plan.
#[expect(
    clippy::result_large_err,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
fn migrate_pool_sync(
    path: &Path,
    prompt_plan: PromptPlan,
    exchange: i64,
    target: u64,
    resnapshot_unit: Option<u64>,
    dry_run: bool,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    use degenbot_pool_updater::migration::{Disposition, RecoveryChoice, RESNAPSHOT_UNIT_BLOCKS};
    use degenbot_pool_updater::migration_runner::MigrationRunner;

    let (database, state) = degenbot_db::PoolUpdaterDb::open(path)?;
    if matches!(state, SchemaState::LegacyAlembic) {
        return Err(CliError::LegacyAlembic);
    }
    // A supplied unit is a MEASUREMENT; the fallback is the policy's uncalibrated one.
    // `unit_supplied` is what the apply arm asks about below.
    let unit_supplied = resnapshot_unit.is_some();
    let resnapshot_unit = resnapshot_unit.unwrap_or(RESNAPSHOT_UNIT_BLOCKS);
    let runner = MigrationRunner::new(&database, exchange, target, resnapshot_unit);
    if let Err(error) = runner.refuse_legacy_adoption() {
        return Err(match error {
            degenbot_pool_updater::migration::MigrationError::LegacyAdoptionState {
                exchange,
                reason,
            } => CliError::LegacyAdoptionRefusal { exchange, reason },
            other => CliError::MigratePoolSync {
                exchange,
                reason: migration_message(&other),
            },
        });
    }
    // Dry run takes no fence: it writes nothing. The apply arm fences BEFORE
    // classification, so the plan cannot be derived from state the fence does not hold.
    // The confirmation sits before the fence, so a declined prompt never takes one.
    let held_guard = if dry_run {
        None
    } else {
        if prompt_plan.asks(force)
            && !prompter.confirm(&migrate_pool_sync_prompt(path, exchange), false)
        {
            return Err(CliError::Aborted);
        }
        // The chain comes from the data, never from operator input: a fence built from a
        // typed chain could silence the wrong projection.
        let chain_id =
            database
                .exchange_chain_id(exchange)
                .map_err(|error| CliError::MigratePoolSync {
                    exchange,
                    reason: format!("the exchange's chain could not be read: {error}"),
                })?;
        let projection = degenbot_db::sync::ProjectionId::pool_exchange(path, chain_id, exchange)
            .map_err(|error| CliError::MigratePoolSync {
            exchange,
            reason: format!("the projection id could not be built: {error}"),
        })?;
        Some(
            degenbot_db::sync::ProjectionWriterGuard::acquire(
                path,
                std::slice::from_ref(&projection),
            )
            .map_err(|error| CliError::MigratePoolSync {
                exchange,
                reason: format!("the projection writer fence was refused: {error}"),
            })?,
        )
    };

    // The plan is read-only: `--dry-run` stops before any fence exists.
    let plan = runner
        .dry_run()
        .map_err(|error| CliError::MigratePoolSync {
            exchange,
            reason: migration_message(&error),
        })?;

    let choice = plan.recommend();
    let mut needs_catch_up = 0_usize;
    let mut needs_first_snapshot = 0_usize;
    for row in &plan.rows {
        match &row.disposition {
            Disposition::Current { .. } => {}
            Disposition::CatchUp { .. } => needs_catch_up += 1,
            Disposition::Pending => needs_first_snapshot += 1,
        }
    }
    let recommended = match choice {
        RecoveryChoice::CatchUp { .. } => String::from("catch-up"),
        RecoveryChoice::Resnapshot { .. } => String::from("resnapshot"),
    };

    let (written, already_applied) = if dry_run {
        (None, None)
    } else {
        let guard = held_guard
            .as_ref()
            .ok_or_else(|| CliError::MigratePoolSync {
                exchange,
                reason: String::from("the apply arm ran without its fence"),
            })?;
        // A recommendation priced by the uncalibrated constant does not decide on its
        // own: committing it would drop the synced-through evidence the database already
        // holds. The operator supplies the measurement, or answers for the constant.
        if !unit_supplied
            && matches!(choice, RecoveryChoice::Resnapshot { .. })
            && !prompter.confirm(
                &migrate_pool_sync_uncalibrated_prompt(path, exchange, &plan),
                false,
            )
        {
            return Err(CliError::Aborted);
        }
        let report = runner
            .run(&plan, choice, None::<usize>, now_ms()?, guard)
            .map_err(|error| CliError::MigratePoolSync {
                exchange,
                reason: migration_message(&error),
            })?;
        (Some(report.written), Some(report.already_applied))
    };

    Ok(DatabaseReport::MigratePoolSync {
        path: path.to_path_buf(),
        dry_run,
        accounts_for: plan.accounts_for(),
        already_current: plan.already_current(),
        needs_catch_up,
        needs_first_snapshot,
        catch_up_blocks: plan.cost.catch_up_blocks,
        // Every pool needing work, not only the ones needing a first snapshot: this
        // figure prices the second population, the counters name the first.
        resnapshot_all_blocks: {
            let [_, resnapshot] = plan.choices();
            resnapshot.blocks()
        },
        resnapshot_unit,
        resnapshot_unit_calibrated: unit_supplied,
        recommended,
        written,
        already_applied,
    })
}

/// The confirmation question the migration asks before it rewrites cursors.
fn migrate_pool_sync_prompt(path: &Path, exchange: i64) -> String {
    format!(
        "Rewrite the per-pool sync cursors of exchange {exchange} in {}? This updates committed cursor state for every legacy row of that exchange.",
        path.display()
    )
}

/// The question an apply asks when its recommendation rests on the policy's
/// uncalibrated resnapshot unit: the figures it weighed, the constant that set one of
/// them, and what agreeing commits.
fn migrate_pool_sync_uncalibrated_prompt(
    path: &Path,
    exchange: i64,
    plan: &degenbot_pool_updater::migration::MigrationPlan,
) -> String {
    let [_, resnapshot] = plan.choices();
    format!(
        "recommend=resnapshot for exchange {exchange} in {} prices one resnapshot at the \
         policy's uncalibrated unit of {} block(s) of replay per pool, a figure never \
         measured against a live node: {resnapshot_blocks} pool-blocks for {pools} pool(s) \
         needing work. Applying it writes `resnapshot_required` state, which drops the \
         synced-through coverage the database holds for each matched pool. Pass \
         --resnapshot-unit <N> with a measurement from your own run, or proceed?",
        path.display(),
        plan.cost.resnapshot_unit_blocks,
        resnapshot_blocks = resnapshot.blocks(),
        pools = plan.cost.pools_needing_work,
    )
}

/// The operator-facing text for a migration refusal: the two causes an operator can
/// produce read as instructions; anything else keeps its debug form.
#[expect(clippy::format_push_string)]
fn migration_message(error: &degenbot_pool_updater::migration::MigrationError) -> String {
    use degenbot_pool_updater::migration::MigrationError;
    match error {
        MigrationError::TargetBelowEvidence {
            subject,
            evidence,
            target,
        } => format!(
            "the target {target} is below evidence already held at {evidence} for {subject:?}; refusing to mix heights"
        ),
        MigrationError::LegacyAdoptionState { reason, .. } => reason.clone(),
        MigrationError::Ambiguous { subjects } => {
            let mut text = format!(
                "{} legacy rows cannot be interpreted (an operator must inspect them):",
                subjects.len()
            );
            for (subject, reason) in subjects {
                text.push_str(&format!("\n  {subject:?}: {reason}"));
            }
            text
        }
        other => format!("{other:?}"),
    }
}

/// `backup`: write the `.db.bak` sibling, confirming replacement when the target
/// already exists (the `backup-target-exists` condition). The existing backup is
/// replaced only when the new one is complete and verified, so a declined or
/// failed run leaves it in place.
#[expect(clippy::result_large_err)]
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
#[expect(clippy::result_large_err)]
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
#[expect(clippy::result_large_err)]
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
#[expect(clippy::result_large_err)]
fn compact(path: &Path) -> Result<DatabaseReport, CliError> {
    ops::compact_database(&MaintenanceGuard::acquire(path)?)?;
    tracing::info!(path = %path.display(), "compacted SQLite database");
    Ok(DatabaseReport::Compacted {
        path: path.to_path_buf(),
    })
}

/// `cutover`: the opt-in one-way ownership flip (ADR-010). Refuses foreign /
/// empty file DBs BEFORE any prompt; confirms unless `--force`.
#[expect(clippy::result_large_err)]
fn cutover(
    path: &Path,
    plan: PromptPlan,
    dry_run: bool,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    let state = ops::inspect_schema_state(path)?;
    if dry_run {
        if matches!(
            state,
            SchemaState::LegacyAlembic | SchemaState::RustOwned { .. }
        ) {
            ops::cutover_disposition(path)?;
        }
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
    let disposition = ops::cutover_disposition(path)?;
    if plan.asks(force) && !prompter.confirm(&cutover_prompt(path), false) {
        return Err(CliError::Aborted);
    }
    let outcome = match disposition {
        ops::CutoverDisposition::AlreadyRustOwned => CutoverOutcome::AlreadyRustOwned,
        ops::CutoverDisposition::ConvertLegacy => CutoverOutcome::Converted,
        ops::CutoverDisposition::RepairShapeMismatch { from } => CutoverOutcome::RepairedShape {
            from,
            to: degenbot_db::schema::RUST_SCHEMA_VERSION,
        },
        ops::CutoverDisposition::NothingToDo => return Err(CliError::DatabaseNothingToDo),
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
#[expect(clippy::result_large_err)]
fn heal(
    path: &Path,
    plan: PromptPlan,
    dry_run: bool,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<DatabaseReport, CliError> {
    let state = ops::inspect_schema_state(path)?;
    if dry_run {
        if matches!(
            state,
            SchemaState::LegacyAlembic | SchemaState::RustOwned { .. }
        ) {
            ops::cutover_disposition(path)?;
        }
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
#[expect(clippy::result_large_err)]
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
#[expect(clippy::result_large_err)]
fn status(path: &Path, json: bool) -> Result<DatabaseReport, CliError> {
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
        json,
    })
}

/// A status read's refusals keep the family that answered them: the database's
/// own (schema gate, participation, transaction) and coordination's (a record,
/// a row, or a fence probe).
fn status_failure(error: ReadError) -> CliError {
    CliError::from(error)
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
#[expect(clippy::result_large_err)]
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
#[expect(clippy::result_large_err)]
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

/// The wall clock every registry write is stated against, in Unix
/// milliseconds — the crate's one fallible epoch read.
#[expect(clippy::result_large_err)]
pub(crate) fn now_ms() -> Result<i64, CliError> {
    let unix_ms = degenbot_core::time::try_unix_ms()
        .map_err(|err| CliError::Io(std::io::Error::other(err)))?;
    unix_ms_to_i64(unix_ms).map_err(|unix_ms| {
        CliError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the wall clock {unix_ms} ms does not fit a signed 64-bit millisecond"),
        ))
    })
}

/// Convert the wall clock's epoch milliseconds into the signed column domain,
/// refusing a value past `i64::MAX` instead of pinning a fabricated instant.
fn unix_ms_to_i64(unix_ms: u64) -> Result<i64, u64> {
    i64::try_from(unix_ms).map_err(|_| unix_ms)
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

/// Remove `path` when present: `Ok` on any `NotFound`, `DbError::Io` for
/// other filesystem errors.
#[expect(clippy::result_large_err)]
fn remove_file_if_exists(path: &Path) -> Result<(), CliError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(degenbot_db::DbError::Io(err).into()),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::unix_ms_to_i64;

    /// An epoch past i64 refuses instead of pinning a fabricated far-future
    /// instant into run records, acknowledgements, and fence rows.
    #[test]
    fn an_epoch_past_i64_refuses_instead_of_saturating() {
        assert_eq!(
            unix_ms_to_i64(1_700_000_000_000).unwrap(),
            1_700_000_000_000
        );
        assert!(unix_ms_to_i64(u64::MAX).is_err());
    }
}
