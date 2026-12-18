//! The constructor-parsed command model (ADR-051 D1).
//!
//! One `Command` enum, one execution entry. The argv facade maps clap matches
//! into a `Command` value; it never re-encodes semantics.

use std::path::PathBuf;

use crate::aave::{self, AaveCommand};
use crate::cancel::CancelHandle;
use crate::config::{self, ConfigCommand};
use crate::context::CliContext;
use crate::database;
use crate::error::CliError;
use crate::exchange::{self, ExchangeCommand};
use crate::fleet::{self, FleetCommand};
use crate::path::{self, PathCommand};
use crate::pool::{self, PoolCommand};
use crate::prompt::{PromptPlan, Prompter};
use crate::report::CommandReport;
use crate::strategy::{self, StrategyCommand};

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Database(DatabaseCommand),
    Exchange(ExchangeCommand),
    Pool(PoolCommand),
    Aave(AaveCommand),
    Fleet(FleetCommand),
    Path(PathCommand),
    Strategy(StrategyCommand),
    Config(ConfigCommand),
}

impl Command {
    #[must_use]
    pub fn prompt_plan(&self, ctx: &CliContext<'_>) -> PromptPlan {
        match self {
            Self::Database(command) => command.prompt_plan(ctx),
            Self::Exchange(command) => command.prompt_plan(ctx),
            Self::Pool(command) => command.prompt_plan(ctx),
            Self::Aave(command) => command.prompt_plan(ctx),
            Self::Fleet(command) => command.prompt_plan(ctx),
            Self::Path(command) => command.prompt_plan(ctx),
            Self::Strategy(command) => command.prompt_plan(ctx),
            Self::Config(command) => command.prompt_plan(ctx),
        }
    }

    /// Execute the command, asking `prompter` per the command's [`PromptPlan`].
    ///
    /// The updater arms thread a fresh [`CancelHandle`]; use
    /// [`execute_with_cancel`](Self::execute_with_cancel) to share the facade's
    /// SIGINT-driven handle.
    ///
    /// # Errors
    ///
    /// [`CliError`] for a declined prompt, a database failure, a schema refusal,
    /// an unresolved driver-domain value, or a core arm failure.
    #[expect(clippy::result_large_err)]
    pub fn execute(
        &self,
        ctx: &CliContext<'_>,
        prompter: &dyn Prompter,
    ) -> Result<CommandReport, CliError> {
        self.execute_with_cancel(ctx, prompter, &CancelHandle::new())
    }

    /// Execute the command with the caller's [`CancelHandle`] (ADR-051 D7: the
    /// facade installs the SIGINT policy and hands the handle in).
    ///
    /// # Errors
    ///
    /// As [`execute`](Self::execute).
    #[expect(clippy::result_large_err)]
    pub fn execute_with_cancel(
        &self,
        ctx: &CliContext<'_>,
        prompter: &dyn Prompter,
        cancel: &CancelHandle,
    ) -> Result<CommandReport, CliError> {
        match self {
            Self::Database(command) => {
                database::execute(command, ctx, prompter).map(CommandReport::Database)
            }
            Self::Exchange(command) => {
                exchange::execute(command, ctx, prompter).map(CommandReport::Exchange)
            }
            Self::Pool(command) => {
                pool::execute(command, ctx, prompter, cancel).map(CommandReport::Pool)
            }
            Self::Aave(command) => {
                aave::execute(command, ctx, prompter, cancel).map(CommandReport::Aave)
            }
            Self::Fleet(command) => fleet::execute(command, ctx).map(CommandReport::Fleet),
            Self::Path(command) => path::execute(command, ctx).map(CommandReport::Path),
            Self::Strategy(command) => {
                strategy::execute(command, ctx, prompter).map(CommandReport::Strategy)
            }
            Self::Config(command) => {
                config::execute(command.clone(), ctx, prompter).map(CommandReport::Config)
            }
        }
    }
}

/// The template group the other command groups' shape follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseCommand {
    /// Back up the database to its `.db.bak` sibling. Confirms replacement only
    /// when the target already exists.
    Backup,
    /// Remove and recreate the database (confirms unless `--force`).
    Reset {
        /// Skip the confirmation prompt.
        force: bool,
    },
    /// Apply the pending Rust schema steps explicitly, under the exclusive
    /// maintenance fence (ADR-112 D11). Ordinary opens never migrate.
    Upgrade {
        /// Skip the confirmation prompt.
        force: bool,
    },
    /// Classify and apply the per-pool sync migration for one exchange.
    /// Explicit, operator-driven, never implicit.
    MigratePoolSync {
        /// The exchange whose legacy rows are migrated.
        exchange: i64,
        /// The resume anchor the plan targets.
        target: u64,
        /// What one resnapshot is assumed to cost, in pool-blocks. `None` means the
        /// operator supplied no measurement: the policy's uncalibrated default then
        /// prices the plan, and an apply that would commit a `resnapshot_required`
        /// choice on it asks first.
        resnapshot_unit: Option<u64>,
        /// Report the plan and write nothing.
        dry_run: bool,
        /// Skip the confirmation prompt.
        force: bool,
    },

    /// Compact the database (`VACUUM`); never prompts.
    Compact,
    /// Flip an Alembic-stamped DB into Rust schema ownership (ADR-010).
    Cutover {
        /// Report the schema state and what cutover would do; write nothing.
        dry_run: bool,
        /// Skip the confirmation prompt.
        force: bool,
    },
    /// Rebuild an Alembic-stamped DB into Rust ownership out-of-place (ADR-011).
    Heal {
        /// Report the schema state and what heal would do; write nothing.
        dry_run: bool,
        /// Skip the confirmation prompt.
        force: bool,
    },
    /// Read-only schema-state inspection; never triggers a write.
    Inspect,
    /// Restore a verified pre-upgrade backup onto the destination database,
    /// failure-atomically under the destination maintenance fence. All fields
    /// are required normal-mode inputs; --previous-binary is REQUIRED for
    /// Stage-B validation and automatic golden derivation.
    Restore {
        /// Verified pre-upgrade backup path.
        source: Option<PathBuf>,
        /// Destination database path.
        destination: Option<PathBuf>,
        /// Expected SHA-256 of the backup.
        expect_sha256: Option<String>,
        /// Expected schema version stamped in the backup.
        expect_schema_version: Option<u32>,
        /// Stage-A row probes, each an inline JSON object/array or a JSON file.
        row_probes: Vec<String>,
        /// Required previous release binary for Stage-B status validation.
        previous_binary: Option<PathBuf>,
        /// Skip the confirmation prompt.
        force: bool,
        /// Render the restore outcome as one stable JSON object.
        json: bool,
    },
    /// Recovery-only mode: complete the manifest phase-table recovery or
    /// rollback for an interrupted restore under the destination fence. Never
    /// opens or creates the database through a schema gate.
    Recover {
        /// Destination database path carrying the sibling restore manifest.
        destination: PathBuf,
        /// Render the recovery outcome as one stable JSON object.
        json: bool,
    },
    /// The read-only updater status snapshot (ADR-112 D11): every registered
    /// projection's cursor state and current run record, with the health the
    /// fence probe derives. Takes no chain observation and no maintenance hold.
    Status {
        /// Render the snapshot as one deterministic JSON object.
        json: bool,
    },
    /// Acknowledge an `InterventionRequired` updater run record under the
    /// exclusive maintenance fence, after the operator has stopped the old
    /// process (ADR-112 D10). Never an automatic takeover.
    ClearUpdater {
        /// The projection whose record is acknowledged: `aave-market:<id>` or
        /// `pool-exchange:<chain>:<exchange>`.
        projection: String,
        /// Why the record is cleared; the console supplies a default.
        reason: Option<String>,
    },
}

impl DatabaseCommand {
    /// The arm's declared confirmation policy (backup: `backup-target-exists`;
    /// reset/upgrade/cutover/heal: unless-force; compact/inspect/clear-updater:
    /// none — the clear is already an explicit operator command).
    #[must_use]
    pub fn prompt_plan(&self, ctx: &CliContext<'_>) -> PromptPlan {
        match self {
            Self::Backup => match ctx.database_path() {
                Ok(path) => {
                    PromptPlan::OnCondition(database::database_backup_path(&path.value).exists())
                }
                // A context whose config layers do not load must not SKIP the
                // confirmation: ask, and let the arm fail loudly with the
                // loader's own message.
                Err(_) => PromptPlan::UnlessForce,
            },
            Self::Reset { .. }
            | Self::MigratePoolSync { .. }
            | Self::Upgrade { .. }
            | Self::Cutover { .. }
            | Self::Heal { .. }
            | Self::Restore { .. } => PromptPlan::UnlessForce,
            Self::Recover { .. }
            | Self::Compact
            | Self::Inspect
            | Self::Status { .. }
            | Self::ClearUpdater { .. } => PromptPlan::None,
        }
    }
}
