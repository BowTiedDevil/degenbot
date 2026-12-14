//! Typed command reports (ADR-051 D1: execution returns typed results; the
//! facade renders them — Q1).

use std::path::PathBuf;

use alloy::primitives::U256;
use degenbot_db::aave_lifecycle::AaveResetClearOutcome;
use degenbot_db::ops::{HealReport, UpgradeOutcome};
use degenbot_db::sync::{
    ClearAck, DeclaredClear, FenceIdentity, Health, PendingAction, RecordOrigin, RecordedMode,
    RunId, StopReason, TerminalDisposition, HEARTBEAT_STALE_MS,
};
use degenbot_db::{
    render_completed_market_manifest, AaveMarketPurgeCount, BackupReport, CompletedMarketManifest,
    ContinuousEvidence, CursorOrigin, FenceProbe, PoolResetClearOutcome, SchemaState,
    UpdaterStatus, UpdaterStatusSnapshot,
};

use crate::error::{CliError, ExitCode};
use crate::pool::PoolFamily;

use crate::strategy::StrategyFacetDescriptor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandReport {
    Database(DatabaseReport),
    Exchange(ExchangeReport),
    Pool(PoolReport),
    Aave(AaveReport),
    Fleet(FleetReport),
    Path(PathReport),
    Strategy(StrategyReport),
    Config(ConfigReport),
}

impl CommandReport {
    /// The terminal disposition this report carries, when it carries one: a
    /// multi-scope report reports its MOST SEVERE entry, so a supervisor never
    /// mistakes one stopped market for a clean invocation (ADR-112 D7/D11).
    #[must_use]
    pub fn disposition(&self) -> Option<TerminalDisposition> {
        match self {
            Self::Aave(AaveReport::Updated { entries }) => entries
                .iter()
                .map(|entry| entry.outcome.disposition())
                .max(),
            Self::Pool(PoolReport::Synced { outcome, .. }) => Some(outcome.disposition()),
            Self::Database(DatabaseReport::Status { snapshot, .. }) => snapshot.disposition(),
            _ => None,
        }
    }

    /// The operator-facing lines the argv facade renders.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Database(report) => report.render_lines(),
            Self::Exchange(report) => report.render_lines(),
            Self::Pool(report) => report.render_lines(),
            Self::Aave(report) => report.render_lines(),
            Self::Fleet(report) => report.render_lines(),
            Self::Path(report) => report.render_lines(),
            Self::Strategy(report) => report.render_lines(),
            Self::Config(report) => report.render_lines(),
        }
    }
}

/// One resolved (or absent) driver-domain value, as `config show` renders it.
///
/// The key is the operator's own spelling: a declared key
/// (`session.chain_id`, `database.path`), a per-chain endpoint entry
/// (`nodes.ws[8453]`), or a whole transport's explicit slot (`nodes.ws`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigValue {
    /// The key as the operator writes it.
    pub key: String,
    /// The value, verbatim; `(unresolved)` is carried by the absent source
    /// rather than a sentinel string.
    pub value: String,
    /// The layer that supplied the value, or `None` when no layer did.
    pub source: Option<degenbot_config::Source>,
}

impl ConfigValue {
    #[must_use]
    pub fn new(key: &str, value: String, source: degenbot_config::Source) -> Self {
        Self {
            key: key.to_string(),
            value,
            source: Some(source),
        }
    }

    /// A key no layer supplied: reported, never guessed and never omitted.
    #[must_use]
    pub fn unresolved(key: &str) -> Self {
        Self {
            key: key.to_string(),
            value: String::new(),
            source: None,
        }
    }

    /// The `key = value` line (the file view). The value is redacted at
    /// render time: the file keeps the operator's bytes, but a rendered line
    /// never prints a credential (ADR-062 D12).
    #[must_use]
    pub fn line(&self) -> String {
        match self.source {
            Some(_) => format!(
                "{} = {}",
                self.key,
                degenbot_config::redact_uri(&self.value)
            ),
            None => format!("{} = (unresolved)", self.key),
        }
    }

    /// The `key = value (source)` line (`config show --resolved`), redacted.
    #[must_use]
    pub fn resolved_line(&self) -> String {
        match self.source {
            Some(source) => format!(
                "{} = {} ({source})",
                self.key,
                degenbot_config::redact_uri(&self.value)
            ),
            None => format!("{} = (unresolved)", self.key),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigReport {
    Shown {
        /// The config file in play, absent when no location resolves.
        file: Option<PathBuf>,
        /// The values, in the operator's key order.
        values: Vec<ConfigValue>,
        resolved: bool,
    },
    Path(PathBuf),
    Got {
        /// The key as the operator spelled it.
        key: String,
        /// The resolved value, verbatim (redacted at render time).
        value: String,
        /// The layer that supplied it, or `None` when none did.
        source: Option<degenbot_config::Source>,
    },
    Set {
        /// The key as the operator spelled it.
        key: String,
        /// The value written, verbatim (redacted at render time).
        value: String,
        outcome: crate::strategy::MutationOutcome,
    },
    Unset {
        /// The key as the operator spelled it.
        key: String,
        outcome: crate::strategy::MutationOutcome,
    },
}

impl ConfigReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Shown {
                file,
                values,
                resolved,
            } => {
                // The file in play is also the mutating arms' write target, so
                // an absent file is named as such rather than presented as a
                // file the values were read from.
                let mut lines = vec![match file {
                    Some(path) if path.exists() => format!("config = {}", path.display()),
                    Some(path) => format!("config = {} (not yet created)", path.display()),
                    None => "config = (no config file location)".to_string(),
                }];
                lines.extend(values.iter().map(|value| {
                    if *resolved {
                        value.resolved_line()
                    } else {
                        value.line()
                    }
                }));
                lines
            }
            Self::Path(path) => vec![path.display().to_string()],
            Self::Got { key, value, source } => vec![match source {
                Some(source) => {
                    format!("{key} = {} ({source})", degenbot_config::redact_uri(value))
                }
                None => format!("{key} = (unresolved)"),
            }],
            Self::Set {
                key,
                value,
                outcome,
            } => vec![
                format!("set {key} = {}", degenbot_config::redact_uri(value)),
                shadow_line(outcome),
            ],
            Self::Unset { key, outcome } => {
                vec![format!("removed {key}"), shadow_line(outcome)]
            }
        }
    }
}

#[derive(Debug)]
pub struct CommandOutcome {
    result: Result<CommandReport, CliError>,
    /// The process exit code derived at the single `From<&CliError>` site.
    pub exit_code: ExitCode,
}

impl CommandOutcome {
    #[must_use]
    pub(crate) const fn new(result: Result<CommandReport, CliError>, exit_code: ExitCode) -> Self {
        Self { result, exit_code }
    }

    #[must_use]
    pub fn report(&self) -> Option<&CommandReport> {
        self.result.as_ref().ok()
    }

    #[must_use]
    pub fn error(&self) -> Option<&CliError> {
        self.result.as_ref().err()
    }
}

/// Which dry-run arm produced a [`DatabaseReport::DryRun`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DryRunKind {
    Cutover,
    Heal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutoverOutcome {
    /// The DB was Alembic-stamped and is now Rust-owned.
    Converted,
    /// The DB was already Rust-owned; the cutover was a no-op.
    AlreadyRustOwned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseReport {
    BackedUp {
        source: PathBuf,
        backup: PathBuf,
        /// Pages, bytes, elapsed time, restart count, and WAL growth.
        report: BackupReport,
    },
    Reset {
        path: PathBuf,
    },
    Compacted {
        path: PathBuf,
    },
    Inspected {
        path: PathBuf,
        state: SchemaState,
    },
    Upgraded {
        path: PathBuf,
        /// What the explicit, maintenance-fenced upgrade did.
        outcome: UpgradeOutcome,
    },
    Cutover {
        path: PathBuf,
        /// The observed pre-cutover schema state.
        state: SchemaState,
        outcome: CutoverOutcome,
    },
    Healed {
        path: PathBuf,
        report: HealReport,
    },
    /// A `--dry-run` observed the schema state and wrote nothing.
    DryRun {
        path: PathBuf,
        state: SchemaState,
        kind: DryRunKind,
    },
    ClearedUpdater {
        path: PathBuf,
        outcome: ClearUpdaterOutcome,
    },
    /// The read-only updater status snapshot (ADR-112 D11).
    Status {
        path: PathBuf,
        snapshot: UpdaterStatusSnapshot,
    },
    /// A `database migrate-pool-sync` plan, and its apply report when it ran.
    MigratePoolSync {
        path: PathBuf,
        dry_run: bool,
        accounts_for: usize,
        already_current: usize,
        needs_catch_up: usize,
        /// Pools holding NO cursor row at all — the only population a first snapshot
        /// serves. It is not the population the resnapshot figure below prices, so the
        /// two are named apart rather than left to look contradictory.
        needs_first_snapshot: usize,
        catch_up_blocks: u64,
        /// The second measurement, priced over EVERY pool needing work
        /// (`needs_catch_up + needs_first_snapshot`) at `resnapshot_unit`, so the
        /// operator sees both figures and not the winner.
        resnapshot_all_blocks: u64,
        /// The unit both figures were measured with.
        resnapshot_unit: u64,
        /// Whether the operator supplied that unit. A `false` names the policy
        /// constant, which is not calibrated against a live node.
        resnapshot_unit_calibrated: bool,
        recommended: String,
        written: Option<usize>,
        already_applied: Option<usize>,
    },
}

/// The acknowledgement `database clear-updater` wrote under the exclusive
/// maintenance fence (ADR-112 D10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearUpdaterOutcome {
    /// The projection whose record was acknowledged.
    pub projection: String,
    /// The stored acknowledgement: the `record_version` it pins, the reason,
    /// the predecessor identity, and the origin of the record it cleared.
    pub acknowledgement: ClearAck,
    /// The fence identity the clear validated, recreated, or re-recorded.
    pub fence: FenceIdentity,
}

impl DatabaseReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::BackedUp { backup, report, .. } => {
                let mut lines = vec![format!(
                    "Backed up SQLite database to {} ({} pages, {}, {:.2} s)",
                    backup.display(),
                    report.pages,
                    human_bytes(report.bytes),
                    report.elapsed.as_secs_f64(),
                )];
                if report.wal_growth_bytes > 0 {
                    lines.push(format!(
                        "The source WAL grew {} while the snapshot was pinned.",
                        human_bytes(report.wal_growth_bytes)
                    ));
                }
                if report.restarts > 0 {
                    lines.push(format!(
                        "Warning: the copy restarted {} time(s) — the snapshot pin did not hold.",
                        report.restarts
                    ));
                }
                lines
            }
            Self::Reset { path } => {
                vec![format!(
                    "Initialized new SQLite database at {}",
                    path.display()
                )]
            }
            Self::Compacted { path } => {
                vec![format!("Compacted SQLite database at {}", path.display())]
            }
            Self::Inspected { state, .. } => {
                vec![format!("Schema state: {}.", schema_state_label(state))]
            }
            Self::Upgraded { path, outcome } => match outcome {
                UpgradeOutcome::AlreadyCurrent => vec![format!(
                    "The database at {} is already at the current schema; upgrade was a no-op.",
                    path.display()
                )],
                UpgradeOutcome::CreatedFresh => vec![format!(
                    "Created a fresh database at {} at the current schema.",
                    path.display()
                )],
                UpgradeOutcome::HealedLegacy => vec![format!(
                    "Healed the legacy Alembic database at {} into Rust schema ownership \
                     (the prior file is preserved as *.bak).",
                    path.display()
                )],
                UpgradeOutcome::Migrated { from, to } => vec![format!(
                    "Migrated the database at {} from schema {from} to {to}.",
                    path.display()
                )],
            },
            Self::Cutover { path, outcome, .. } => match outcome {
                CutoverOutcome::Converted => vec![format!(
                    "Cut over database at {} from Alembic to Rust ownership (the \
                     `alembic_version` table was dropped and `_degenbot_db_schema_version` \
                     was stamped).",
                    path.display()
                )],
                CutoverOutcome::AlreadyRustOwned => {
                    vec!["The database is already Rust-owned; cutover was a no-op.".to_string()]
                }
            },
            Self::Healed { path, report } => healed_lines(path, report),
            Self::ClearedUpdater { path, outcome } => cleared_updater_lines(path, outcome),
            Self::MigratePoolSync {
                path,
                dry_run,
                accounts_for,
                already_current,
                needs_catch_up,
                needs_first_snapshot,
                catch_up_blocks,
                resnapshot_all_blocks,
                resnapshot_unit,
                resnapshot_unit_calibrated,
                recommended,
                written,
                already_applied,
            } => {
                let mode = if *dry_run { "dry-run" } else { "apply" };
                let mut lines = vec![
                    format!("migrate-pool-sync database={} mode={mode}", path.display()),
                    format!("accounts_for={accounts_for}"),
                    format!("already_current={already_current}"),
                    format!("needs_catch_up={needs_catch_up}"),
                    format!("needs_first_snapshot={needs_first_snapshot}"),
                    format!("catch_up_blocks={catch_up_blocks}"),
                    format!("resnapshot_all_blocks={resnapshot_all_blocks}"),
                    format!("resnapshot_unit={resnapshot_unit}"),
                    format!("resnapshot_unit_calibrated={resnapshot_unit_calibrated}"),
                    format!("recommend={recommended}"),
                ];
                if let (Some(written), Some(applied_count)) = (written, already_applied) {
                    lines.push(format!("written={written}"));
                    lines.push(format!("already_applied={applied_count}"));
                }
                lines
            }
            Self::Status { path, snapshot } => updater_status_lines(path, snapshot),
            Self::DryRun { state, kind, .. } => vec![match kind {
                DryRunKind::Cutover => cutover_dry_run_line(state),
                DryRunKind::Heal => heal_dry_run_line(state),
            }],
        }
    }
}

/// Whether an `exchange activate` flipped the row or found it already active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivateOutcome {
    /// The row was newly activated (or re-activated from inactive).
    Activated,
    /// The row was already active; nothing was written.
    AlreadyActive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeactivateOutcome {
    /// The row was newly deactivated.
    Deactivated,
    /// The row was already inactive.
    AlreadyDeactivated,
    /// The DB has no row for the pair.
    NoEntry,
}

/// Whether an `exchange list` row's DB entry exists, and its active state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeActiveState {
    /// The DB row exists with `active = true`.
    Active,
    /// The DB row exists with `active = false`.
    Inactive,
    /// The DB has no row for the pair (never activated).
    NoEntry,
}

impl ExchangeActiveState {
    /// The operator-facing state word in the `exchange list` lines.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
            Self::NoEntry => "not in database",
        }
    }
}

/// One `exchange list` row: a supported `(chain, DEX)` pair and its DB state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeListRow {
    pub chain_id: u64,
    pub chain_label: &'static str,
    pub display_name: &'static str,
    pub dex_slug: &'static str,
    /// The exchange factory (V4: the `PoolManager`), checksummed.
    pub factory: String,
    pub state: ExchangeActiveState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeReport {
    Activated {
        chain_id: u64,
        chain_label: &'static str,
        display_name: &'static str,
        dex_slug: &'static str,
        outcome: ActivateOutcome,
    },
    Deactivated {
        chain_id: u64,
        chain_label: &'static str,
        display_name: &'static str,
        dex_slug: &'static str,
        outcome: DeactivateOutcome,
    },
    Listed {
        /// One row per supported `(chain, DEX)` pair, in declaration order.
        rows: Vec<ExchangeListRow>,
    },
}

impl ExchangeReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Activated {
                chain_id,
                chain_label,
                display_name,
                outcome,
                ..
            } => match outcome {
                ActivateOutcome::Activated => vec![format!(
                    "Activated {display_name} on {chain_label} (chain ID {chain_id})."
                )],
                ActivateOutcome::AlreadyActive => {
                    vec!["Exchange is already activated.".to_string()]
                }
            },
            Self::Deactivated {
                chain_id,
                chain_label,
                display_name,
                outcome,
                ..
            } => match outcome {
                DeactivateOutcome::Deactivated => vec![format!(
                    "Deactivated {display_name} on {chain_label} (chain ID {chain_id})."
                )],
                DeactivateOutcome::AlreadyDeactivated => {
                    vec!["Exchange is already deactivated.".to_string()]
                }
                DeactivateOutcome::NoEntry => vec![format!(
                    "The database has no entry for {display_name} on {chain_label} \
                     (chain ID {chain_id})."
                )],
            },
            Self::Listed { rows } => rows
                .iter()
                .map(|row| {
                    format!(
                        "{} on {} (chain ID {}): {}",
                        row.display_name,
                        row.chain_label,
                        row.chain_id,
                        row.state.as_str()
                    )
                })
                .collect(),
        }
    }
}

/// The facts `pool reset` renders: what the exchange-lifecycle capability read
/// back from the reset transaction — the cold-boot substrate it left and the
/// acknowledgement it wrote for the exchange's run record. They are read, never
/// assumed, and the command runs no update: the next run cold-boots from the
/// cursor this states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolReinit {
    /// The exchange row's `active` flag after the reset.
    pub exchange_activated: bool,
    /// The `pool_managers` rows the exchange holds after the reset: the V4 cold
    /// boot's fetch anchor reads pool ids through them.
    pub managers_retained: i64,
    /// The cursor origin the reset left — the bootstrap claim, read back.
    pub cursor_origin: CursorOrigin,
    /// The numeric marker the reset left: absent, because a cold boot claims no
    /// position.
    pub last_update_block: Option<i64>,
    /// What the same transaction did about the exchange's run record.
    pub clear: PoolResetClearOutcome,
}

/// One committed snapshot batch, named with the exchange it advanced.
///
/// The pin is the coordinate every pool in the batch was read at (ADR-119 D2),
/// so two batches of one run may legitimately name different heights: a target
/// is a ceiling to reach, not a pin the whole registry shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatedBatch {
    /// The exchange the batch advanced.
    pub exchange: String,
    /// The batch's pin.
    pub pin: u64,
    /// How many pools the batch committed.
    pub subjects: usize,
    /// The batch's wall-clock cost.
    pub elapsed_ms: u64,
}

/// How one exchange's coordinated run stopped, and the state it left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatedExchange {
    /// The exchange name (the `exchanges.name` discriminator).
    pub name: String,
    /// The run's own terminal state, verbatim.
    pub stop: degenbot_pool_updater::RunStop,
    /// Pools of this exchange that are not `Ready`.
    pub pending: u64,
    /// The smallest synced-through block this exchange states, when it states one.
    pub coverage: Option<u64>,
}

/// How the coordinated update as a whole stopped.
///
/// Only [`Self::Complete`] claims the target; a cancelled run, an exhausted step
/// budget, and an unreconciled discovery census each say what they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatedOutcome {
    /// Every active exchange reached the target (or there was none to reach).
    Complete,
    /// The cooperative cancel was observed: the report is partial progress.
    Cancelled,
    /// No exchange is active on the chain, so no pool was advanced at all.
    NoActiveExchanges,
    /// A run spent its whole step budget without reaching the target.
    StepBudget {
        /// The steps the run spent.
        steps: usize,
    },
    /// Factory evidence names pools the store never saw, or the discovery scan
    /// did not cover the history it needed: the registry is unreconciled.
    DiscoveryIncomplete {
        /// Factory-reported pools with no committed row.
        candidates: u64,
        /// Whether the discovery scan covered the whole creation history.
        covered_history: bool,
        /// Whether the node refused the creation range the scan needed.
        range_unavailable: bool,
    },
}

/// The derived coordinator state one `pool update` reports (ADR-119 D8).
///
/// Every count is read from per-pool rows, so the report states the registry the
/// contract creates rather than an exchange-wide stamp: `pending` is the pools
/// that are not `Ready`, and `min_synced_through` is the coverage floor that
/// decides completeness beside the pending count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatedSync {
    /// The target ceiling the run drove at; `None` when the request named none.
    pub target: Option<u64>,
    /// Every managed pool across the run's active exchanges.
    pub total: u64,
    /// Pools with no snapshot committed.
    pub discovered: u64,
    /// Pools inside an in-flight snapshot batch.
    pub snapshotting: u64,
    /// Pools committed but not yet caught up to the target.
    pub catching_up: u64,
    /// Pools at the target.
    pub ready: u64,
    /// Pools whose committed evidence is no longer usable.
    pub resnapshot_required: u64,
    /// The smallest synced-through block any pool states; `None` when some pool
    /// states no coverage at all (the completeness floor is then unknown).
    pub min_synced_through: Option<u64>,
    /// The freshest pin any committed batch used in this run.
    pub fresh_pin: Option<u64>,
    /// Every batch that committed, with its own pin and wall-clock cost.
    pub batches: Vec<CoordinatedBatch>,
    /// Batches that aborted uncommitted (a pruning or persist retry).
    pub aborted_batches: u64,
    /// Pools marked `ResnapshotRequired` during the run.
    pub resnapshot_marks: u64,
    /// Per-exchange terminal states.
    pub exchanges: Vec<CoordinatedExchange>,
    /// How the update as a whole stopped.
    pub outcome: CoordinatedOutcome,
}

impl CoordinatedSync {
    /// An all-zero report at `target`, still complete until an outcome says
    /// otherwise.
    #[must_use]
    pub const fn empty(target: Option<u64>) -> Self {
        Self {
            target,
            total: 0,
            discovered: 0,
            snapshotting: 0,
            catching_up: 0,
            ready: 0,
            resnapshot_required: 0,
            min_synced_through: None,
            fresh_pin: None,
            batches: Vec::new(),
            aborted_batches: 0,
            resnapshot_marks: 0,
            exchanges: Vec::new(),
            outcome: CoordinatedOutcome::Complete,
        }
    }

    /// A report for a chain with no active exchange: nothing was advanced.
    #[must_use]
    pub const fn no_active_exchanges(target: Option<u64>) -> Self {
        Self {
            target,
            total: 0,
            discovered: 0,
            snapshotting: 0,
            catching_up: 0,
            ready: 0,
            resnapshot_required: 0,
            min_synced_through: None,
            fresh_pin: None,
            batches: Vec::new(),
            aborted_batches: 0,
            resnapshot_marks: 0,
            exchanges: Vec::new(),
            outcome: CoordinatedOutcome::NoActiveExchanges,
        }
    }

    /// A report for a run the operator cancelled before any exchange ran.
    #[must_use]
    pub const fn cancelled(target: Option<u64>) -> Self {
        Self {
            target,
            total: 0,
            discovered: 0,
            snapshotting: 0,
            catching_up: 0,
            ready: 0,
            resnapshot_required: 0,
            min_synced_through: None,
            fresh_pin: None,
            batches: Vec::new(),
            aborted_batches: 0,
            resnapshot_marks: 0,
            exchanges: Vec::new(),
            outcome: CoordinatedOutcome::Cancelled,
        }
    }

    /// Pools that block completeness: every registered pool that is not `Ready`.
    #[must_use]
    pub const fn pending(&self) -> u64 {
        self.discovered + self.snapshotting + self.catching_up + self.resnapshot_required
    }

    /// Whether no pending work remains AND the minimum coverage reaches the
    /// target — the two-sided predicate of ADR-119 D8, never one alone.
    #[must_use]
    pub const fn coverage_reaches_target(&self) -> bool {
        if self.pending() != 0 {
            return false;
        }
        match (self.target, self.min_synced_through) {
            (None, _) => true,
            (Some(target), Some(coverage)) => coverage >= target,
            (Some(_), None) => false,
        }
    }

    /// Whether the run may render as complete: the outcome claims the target and
    /// the derived predicate agrees, so a cancelled or budget-exhausted run can
    /// never read as a finished one.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        match self.outcome {
            CoordinatedOutcome::Complete => self.coverage_reaches_target(),
            CoordinatedOutcome::NoActiveExchanges => true,
            CoordinatedOutcome::Cancelled
            | CoordinatedOutcome::StepBudget { .. }
            | CoordinatedOutcome::DiscoveryIncomplete { .. } => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolReport {
    Updated {
        chain_id: i64,
        from_block: u64,
        to_block: u64,
        /// The blocks the run's own request named above the observed finalized
        /// watermark: follow-phase work, never advanced journal-free
        /// (ADR-111 D2). `None` when the request sat at or below it.
        deferred_above: Option<u64>,
        chunks_committed: usize,
        total_pools_written: usize,
        total_liquidity_applies: usize,
        /// The chain's durable trust mark, when the run's first pass over
        /// inherited data recorded one (ADR-111 D13/Q16). `None` means no pass
        /// was owed: a cold boot, or a map that was already verified.
        verified: Option<degenbot_db::VerificationPass>,
    },
    /// `pool update` stopped at a chunk boundary on a cooperative cancel —
    /// a terminal outcome, not a failure. The committed chunks stay durable and
    /// the counts are the progress the run reached.
    UpdateCancelled {
        chain_id: i64,
        /// The highest committed chunk end (`0` when nothing committed).
        committed_through: u64,
        chunks_committed: usize,
        total_pools_written: usize,
        total_liquidity_applies: usize,
    },
    /// `pool sync`: the branch the follower advanced and why it stopped. The run
    /// recorded the same reason, so the report and the record cannot disagree.
    Synced {
        chain_id: i64,
        /// The lowest block the run had to process.
        from_block: u64,
        /// The block the run's last committed chunk reached.
        to_block: u64,
        /// The blocks the run's own request named above the observed finalized
        /// watermark, which are follow-phase work rather than a journal-free
        /// advance. Always `None` for the unbounded policy.
        deferred_above: Option<u64>,
        /// The common terminal height of the last committed chunk.
        committed_through: Option<u64>,
        chunks_committed: usize,
        total_pools_written: usize,
        total_liquidity_applies: usize,
        /// Why the follow loop stopped.
        outcome: StopReason,
    },
    /// `pool update` driven through the coordinator (ADR-119 D8): the derived
    /// per-pool state — counts, coverage floor, committed batch pins and timings
    /// — rather than one exchange-wide stamp.
    UpdatedCoordinated {
        chain_id: i64,
        sync: CoordinatedSync,
        /// The chain's durable trust mark, when the run's first pass over
        /// inherited data recorded one (ADR-111 D13/Q16).
        verified: Option<degenbot_db::VerificationPass>,
    },
    /// `pool reset`: ONE exchange's purge and cold-boot re-seed.
    Reset {
        chain_id: i64,
        exchange_id: i64,
        name: String,
        /// The per-relation row counts the purge removed, or would remove on a
        /// preview.
        counts: Vec<degenbot_db::PoolExchangePurgeCount>,
        /// `true` when the arm previewed the purge and touched nothing.
        dry_run: bool,
        /// The facts the reset transaction verified; `None` on a preview.
        reinit: Option<PoolReinit>,
    },
    Verified {
        pool: String,
        family: PoolFamily,
        /// The block the truth was read at.
        block_number: u64,
        /// The named divergences (empty = GREEN).
        divergences: Vec<degenbot_pool_updater::LiquidityDivergence>,
    },
}

impl PoolReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Updated {
                chain_id,
                from_block,
                to_block,
                deferred_above,
                chunks_committed,
                total_pools_written,
                total_liquidity_applies,
                verified,
            } => {
                let first = if *chunks_committed == 0 && from_block > to_block {
                    format!(
                        "Chain {chain_id}: already covered through block {to_block}; no update chunks \
                         committed ({total_pools_written} pools written, {total_liquidity_applies} \
                         liquidity applies)."
                    )
                } else {
                    format!(
                        "Chain {chain_id}: advanced {from_block}->{to_block} in {chunks_committed} \
                         chunks ({total_pools_written} pools written, {total_liquidity_applies} \
                         liquidity applies)."
                    )
                };
                let mut lines = vec![first];
                if let Some(requested) = deferred_above {
                    lines.push(format!(
                        "  the request named blocks through {requested}, above the observed \
                         finalized watermark; those blocks are follow-phase work and were not \
                         advanced journal-free."
                    ));
                }
                if let Some(pass) = verified {
                    lines.push(format!(
                        "Liquidity map verified against chain truth: {} at block {} over {} \
                         (recorded {} ms after the epoch) — the inherited map is trustworthy.",
                        pass.kind.as_str(),
                        pass.block_number,
                        pass.scope,
                        pass.verified_at_ms
                    ));
                }
                lines
            }
            Self::UpdateCancelled {
                chain_id,
                committed_through,
                chunks_committed,
                total_pools_written,
                total_liquidity_applies,
            } => vec![format!(
                "Chain {chain_id}: cancelled — {}; committed chunks stay durable.",
                if *chunks_committed == 0 {
                    "no chunk committed".to_string()
                } else {
                    format!(
                        "{chunks_committed} chunks committed through block \
                         {committed_through} ({total_pools_written} pools written, \
                         {total_liquidity_applies} liquidity applies)"
                    )
                }
            )],
            Self::Synced {
                chain_id,
                from_block,
                to_block,
                deferred_above,
                committed_through,
                chunks_committed,
                total_pools_written,
                total_liquidity_applies,
                outcome,
            } => {
                let mut lines = vec![format!(
                    "Chain {chain_id}: followed {from_block}->{to_block} in {chunks_committed}                      chunks ({total_pools_written} pools written, {total_liquidity_applies}                      liquidity applies), committed through {}: {outcome} ({}); committed blocks                      stay durable.",
                    render_block(*committed_through),
                    outcome.disposition().as_str()
                )];
                if let Some(requested) = deferred_above {
                    lines.push(format!(
                        "  blocks above the observed finalized watermark, through {requested},                          are follow-phase work and were not advanced journal-free."
                    ));
                }
                lines
            }
            Self::UpdatedCoordinated {
                chain_id,
                sync,
                verified,
            } => updated_coordinated_lines(*chain_id, sync, verified.as_ref()),
            Self::Reset {
                chain_id,
                exchange_id,
                name,
                counts,
                dry_run,
                reinit,
            } => pool_reset_lines(
                *chain_id,
                *exchange_id,
                name,
                counts,
                *dry_run,
                reinit.as_ref(),
            ),
            Self::Verified {
                pool,
                family,
                block_number,
                divergences,
            } => verification_lines(pool, *family, *block_number, divergences),
        }
    }
}

/// The lines for a coordinator-driven `pool update`: the derived per-pool state
/// (counts, coverage floor, committed pins and batch timings), with the terminal
/// line stating truthfully whether the target was reached.
fn coordinated_lines(chain_id: i64, sync: &CoordinatedSync) -> Vec<String> {
    let mut lines = Vec::with_capacity(6 + sync.batches.len() + sync.exchanges.len());
    let pending = sync.pending();
    let coverage = render_block(sync.min_synced_through);
    let coverage = coverage.as_str();
    // The derived predicate, not the run's own claim, decides what this report
    // may say: a run that reports completion while a pool is pending or while the
    // coverage floor sits below the target renders as INCOMPLETE with the
    // disagreement named (ADR-119 D8).
    if sync.outcome == CoordinatedOutcome::Complete && !sync.is_complete() {
        lines.push(format!(
            "Chain {chain_id}: INCOMPLETE — the run claimed completion but the derived predicate \
             disagrees: target {}, minimum synced-through coverage {coverage}, {pending} pool(s) \
             pending.",
            render_block(sync.target)
        ));
        push_coordinated_body(&mut lines, sync, &coverage, pending);
        return lines;
    }
    match &sync.outcome {
        CoordinatedOutcome::NoActiveExchanges => {
            lines.push(format!(
                "Chain {chain_id}: no active exchange; no pool was advanced."
            ));
            return lines;
        }
        CoordinatedOutcome::Complete => lines.push(format!(
            "Chain {chain_id}: complete — target {} reached with no pending pool; \
             minimum synced-through coverage {coverage}.",
            render_block(sync.target)
        )),
        CoordinatedOutcome::Cancelled => lines.push(format!(
            "Chain {chain_id}: cancelled — target {} NOT reached; {pending} pool(s) pending \
             and minimum synced-through coverage {coverage}; committed batches stay durable.",
            render_block(sync.target)
        )),
        CoordinatedOutcome::StepBudget { steps } => lines.push(format!(
            "Chain {chain_id}: INCOMPLETE — the step budget ({steps} steps) was spent before \
             target {}; {pending} pool(s) pending, minimum synced-through coverage {coverage}.",
            render_block(sync.target)
        )),
        CoordinatedOutcome::DiscoveryIncomplete {
            candidates,
            covered_history,
            range_unavailable,
        } => lines.push(format!(
            "Chain {chain_id}: INCOMPLETE — the discovery census is unreconciled: {candidates} \
             factory-reported pool(s) have no committed row, creation history covered: \
             {covered_history}, creation range unavailable: {range_unavailable}; {pending} \
             pool(s) pending, minimum synced-through coverage {coverage} (target {}).",
            render_block(sync.target)
        )),
    }
    push_coordinated_body(&mut lines, sync, coverage, pending);
    lines
}

/// The coordinated report plus the trust mark a run's first pass recorded.
fn updated_coordinated_lines(
    chain_id: i64,
    sync: &CoordinatedSync,
    verified: Option<&degenbot_db::VerificationPass>,
) -> Vec<String> {
    let mut lines = coordinated_lines(chain_id, sync);
    if let Some(pass) = verified {
        lines.push(format!(
            "Liquidity map verified against chain truth: {} at block {} over {} \
             (recorded {} ms after the epoch) — the inherited map is trustworthy.",
            pass.kind.as_str(),
            pass.block_number,
            pass.scope,
            pass.verified_at_ms
        ));
    }
    lines
}

/// The derived state every coordinated report states beside its terminal line:
/// the per-state counts, the target/pin/coverage triple, the committed batches
/// with their own pins and costs, each exchange's terminal state, and the
/// mixed-heights note that keeps differing pins from reading as a fault.
fn push_coordinated_body(
    lines: &mut Vec<String>,
    sync: &CoordinatedSync,
    coverage: &str,
    pending: u64,
) {
    lines.push(format!(
        "  pools: {} registered — pending {pending} ({} discovered, {} snapshotting, \
         {} catching up, {} resnapshot required), ready {}",
        sync.total,
        sync.discovered,
        sync.snapshotting,
        sync.catching_up,
        sync.resnapshot_required,
        sync.ready
    ));
    lines.push(format!(
        "  target {}; fresh pin {}; minimum synced-through coverage {coverage}",
        render_block(sync.target),
        render_block(sync.fresh_pin)
    ));
    lines.push(format!(
        "  batches: {} committed, {} aborted (pruning or persist retry), \
         {} pool(s) marked resnapshot required",
        sync.batches.len(),
        sync.aborted_batches,
        sync.resnapshot_marks
    ));
    for batch in &sync.batches {
        lines.push(format!(
            "    {} at pin {}: {} pool(s) in {} ms",
            batch.exchange, batch.pin, batch.subjects, batch.elapsed_ms
        ));
    }
    for exchange in &sync.exchanges {
        lines.push(format!(
            "  {}: {} ({} pool(s) pending, coverage {})",
            exchange.name,
            coordinated_stop_text(&exchange.stop),
            exchange.pending,
            render_block(exchange.coverage)
        ));
    }
    if distinct_pins(sync) > 1 {
        lines.push(
            "  pools legitimately sit at different snapshot heights: each batch commits at its \
             own pin, and coverage — not one exchange-wide stamp — derives completeness."
                .to_string(),
        );
    }
}

/// How many distinct snapshot pins the run's committed batches named.
fn distinct_pins(sync: &CoordinatedSync) -> usize {
    let mut pins: Vec<u64> = sync.batches.iter().map(|batch| batch.pin).collect();
    pins.sort_unstable();
    pins.dedup();
    pins.len()
}

/// The one-line spelling of an exchange's coordinator terminal state.
fn coordinated_stop_text(stop: &degenbot_pool_updater::RunStop) -> &'static str {
    match stop {
        degenbot_pool_updater::RunStop::Complete => "complete",
        degenbot_pool_updater::RunStop::Cancelled => "cancelled",
        degenbot_pool_updater::RunStop::StepBudget { .. } => "step budget spent",
        degenbot_pool_updater::RunStop::DiscoveryIncomplete { .. } => "discovery incomplete",
    }
}

/// The lines for a `pool reset`: the purge plan the operator sees BEFORE anything
/// is written, then the facts the reset transaction read back.
fn pool_reset_lines(
    chain_id: i64,
    exchange_id: i64,
    name: &str,
    counts: &[degenbot_db::PoolExchangePurgeCount],
    dry_run: bool,
    reinit: Option<&PoolReinit>,
) -> Vec<String> {
    let mut lines = Vec::with_capacity(counts.len() + 3);
    if dry_run {
        lines.push(format!(
            "Dry run: would reset chain {chain_id} exchange {exchange_id} ({name}); nothing              deleted."
        ));
    } else {
        lines.push(format!(
            "Reset chain {chain_id} exchange {exchange_id} ({name})."
        ));
    }
    for count in counts {
        lines.push(format!("  {}: {} row(s)", count.table, count.rows));
    }
    match reinit {
        Some(reinit) => {
            lines.push(format!(
                "  re-seeded via the cold-boot substrate: exchange row active = {},                  pool_managers rows retained = {}, cursor_origin = {}, last_update_block = {}",
                reinit.exchange_activated,
                reinit.managers_retained,
                reinit.cursor_origin.as_str(),
                render_opt_block(reinit.last_update_block.map(|b| u64::try_from(b).unwrap_or(0)))
            ));
            lines.push(format!("  {}", pool_reset_clear_line(&reinit.clear)));
        }
        None if dry_run => lines.push(
            "  re-seed skipped: the purge was previewed, so the exchange's state is unchanged."
                .to_string(),
        ),
        None => {}
    }
    lines
}

/// The `pool reset` line for the record the same transaction cleared.
fn pool_reset_clear_line(clear: &PoolResetClearOutcome) -> String {
    match clear {
        PoolResetClearOutcome::Acknowledged { record_version } => {
            format!("cleared the updater run record: acknowledged record version {record_version}.")
        }
        PoolResetClearOutcome::NoRecord => {
            "no updater run record to clear: the exchange carries no blocked outcome.".to_string()
        }
        PoolResetClearOutcome::NotBlocked { disposition } => {
            format!("no clear owed: the updater run record's disposition is {disposition}.")
        }
        PoolResetClearOutcome::OtherClear { declared } => format!(
            "no acknowledgement written: the updater run record declares the {} clear.",
            declared.as_str()
        ),
        PoolResetClearOutcome::HistoricalCleared { record_version } => format!(
            "cleared the updater run record: acknowledged record version {record_version} \
             (a pre-cutover record no run can advance under)."
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetReport {
    /// The live posture echo: the six `cordon_*` values plus `posture`,
    /// rendered as one compact JSON object with sorted keys.
    Posture {
        /// The rendered effective policy (`{}` when the host echoed none).
        effective: String,
    },
}

impl FleetReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Posture { effective } => vec![effective.clone()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathReport {
    Added { detail: String },
    Discovered { detail: String },
}

impl PathReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Added { detail } | Self::Discovered { detail } => vec![detail.clone()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrategyReport {
    Listed {
        /// One descriptor per facet, in declaration order.
        rows: Vec<StrategyFacetDescriptor>,
    },
    Shown {
        descriptor: StrategyFacetDescriptor,
        /// The facet's activation + endpoint posture (`None` when no config
        /// file could be read).
        activation: Option<crate::strategy::EndpointSummary>,
    },
    Activated {
        facet: crate::strategy::StrategyFacet,
        summary: crate::strategy::EndpointSummary,
        outcome: crate::strategy::MutationOutcome,
    },
    Deactivated {
        facet: crate::strategy::StrategyFacet,
        outcome: crate::strategy::MutationOutcome,
    },
    Set {
        facet: crate::strategy::StrategyFacet,
        key: &'static str,
        outcome: crate::strategy::MutationOutcome,
    },
    /// `strategy default`: the override was dropped so the
    /// schema default applies again.
    Defaulted {
        facet: crate::strategy::StrategyFacet,
        key: &'static str,
    },
}

impl StrategyReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Listed { rows } => rows
                .iter()
                .map(|descriptor| {
                    format!(
                        "{} ({}) -> {} [{} declared key(s)]",
                        descriptor.facet.as_str(),
                        descriptor.trigger_kind,
                        descriptor.config_section,
                        descriptor.fields.len()
                    )
                })
                .collect(),
            Self::Shown {
                descriptor,
                activation,
            } => {
                let mut lines = vec![format!(
                    "{}: {} strategy",
                    descriptor.config_section, descriptor.trigger_kind
                )];
                lines.push(format!("  selector: {}", descriptor.facet.as_str()));
                if let Some(summary) = activation {
                    lines.push(format!("  posture: {}", posture_line(summary)));
                }
                if descriptor.fields.is_empty() {
                    lines.push("  declared keys: (none yet)".to_string());
                } else {
                    for (field, env) in descriptor.fields.iter().zip(&descriptor.envs) {
                        lines.push(format!("  {field} ({env})"));
                    }
                }
                lines
            }
            Self::Activated {
                facet,
                summary,
                outcome,
            } => vec![
                format!("activated strategy {}", facet.as_str()),
                format!("  endpoints: {}", posture_line(summary)),
                shadow_line(outcome),
            ],
            Self::Deactivated { facet, outcome } => vec![
                format!(
                    "deactivated strategy {} (recorded endpoints kept)",
                    facet.as_str()
                ),
                shadow_line(outcome),
            ],
            Self::Set {
                facet,
                key,
                outcome,
            } => vec![
                format!("set {}.{}", facet.config_section(), key),
                shadow_line(outcome),
            ],
            Self::Defaulted { facet, key } => vec![format!(
                "restored {}.{} to its declared default",
                facet.config_section(),
                key
            )],
        }
    }
}

/// One line describing a facet's settled endpoint posture.
fn posture_line(summary: &crate::strategy::EndpointSummary) -> String {
    match summary {
        crate::strategy::EndpointSummary::Inactive => "inactive".to_string(),
        crate::strategy::EndpointSummary::Unset => {
            "UNSET (activation requires --endpoints or --endpoints-default)".to_string()
        }
        crate::strategy::EndpointSummary::Default(urls) => {
            format!("default ({})", urls.join(", "))
        }
        crate::strategy::EndpointSummary::Explicit(urls) => urls.join(", "),
    }
}

/// The loud line when the env layer shadows a written key.
fn shadow_line(outcome: &crate::strategy::MutationOutcome) -> String {
    match outcome {
        crate::strategy::MutationOutcome::Applied => "  applies at load time".to_string(),
        crate::strategy::MutationOutcome::Shadowed { env } => {
            format!("  WARNING: {env} is set in the environment and will shadow this write")
        }
    }
}

/// The green / red `pool verify` text.
fn verification_lines(
    pool: &str,
    family: PoolFamily,
    block_number: u64,
    divergences: &[degenbot_pool_updater::LiquidityDivergence],
) -> Vec<String> {
    use degenbot_pool_updater::LiquidityDivergence;
    if divergences.is_empty() {
        return vec![format!(
            "GREEN: {} pool {pool} matches on-chain truth at block {block_number}.",
            family.as_str()
        )];
    }
    let mut lines = vec![format!(
        "RED: {} divergence(s) for {} pool {pool} at block {block_number}:",
        divergences.len(),
        family.as_str()
    )];
    for divergence in divergences {
        lines.push(match divergence {
            LiquidityDivergence::TickGross {
                tick,
                expected,
                actual,
            } => format!("  tick {tick}: TickGross expected={expected} actual={actual}"),
            LiquidityDivergence::TickNet {
                tick,
                expected,
                actual,
            } => format!("  tick {tick}: TickNet expected={expected} actual={actual}"),
            LiquidityDivergence::BitmapWord {
                word,
                expected,
                actual,
            } => format!("  word {word}: BitmapWord expected={expected} actual={actual}"),
            LiquidityDivergence::TickPresence {
                tick,
                stored,
                observed,
            } => format!("  tick {tick}: TickPresence stored={stored} observed={observed}"),
        });
    }
    lines
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AaveUpdateOutcome {
    Advanced {
        /// The branch position the run started from; `None` when it held none
        /// (a cold-boot catch-up's first commits).
        from_block: Option<u64>,
        /// The branch position it stopped at.
        to_block: Option<u64>,
        chunks_committed: usize,
        total_events_applied: usize,
        /// The checkpoint heights the follow phase captured, in order.
        checkpoints: Vec<u64>,
    },
    /// A cooperative cancel: the caller's interrupt ended the run at a block
    /// boundary. The figures are the progress it reached; the committed blocks
    /// stay durable.
    Cancelled {
        from_block: Option<u64>,
        to_block: Option<u64>,
        chunks_committed: usize,
        total_events_applied: usize,
        checkpoints: Vec<u64>,
    },
    /// The market has no `last_update_block`; it is skipped (must be bootstrapped).
    NeedsBootstrap,
    /// `--dry-run`: the would-be advance, with nothing committed.
    DryRun {
        last_update_block: i64,
        /// The block the run would stop at; `None` when the request names the head
        /// the run would observe at its own start.
        to_block: Option<u64>,
    },
    /// The run stopped short of its target on a disposition a supervisor acts
    /// on. The committed chunks stay durable and the record carries the
    /// disposition until the operator, a retry, or the declared clear resolves
    /// it.
    Stopped {
        /// Why the run stopped; its disposition is this reason's own.
        reason: StopReason,
        from_block: Option<u64>,
        /// The branch position the run reached.
        to_block: Option<u64>,
        chunks_committed: usize,
        total_events_applied: usize,
    },
}

impl AaveUpdateOutcome {
    /// The supervisor consequence this market's outcome carries (ADR-112 D7).
    #[must_use]
    pub const fn disposition(&self) -> TerminalDisposition {
        match self {
            Self::Advanced { .. }
            | Self::Cancelled { .. }
            | Self::NeedsBootstrap
            | Self::DryRun { .. } => TerminalDisposition::Clean,
            Self::Stopped { reason, .. } => reason.disposition(),
        }
    }
}

/// The facts `aave reset` renders: what the market-reset module read back
/// from the reset transaction — the market row's `active` flag, the
/// `POOL_ADDRESS_PROVIDER` contract row's presence, the cursor the reset
/// left, and the acknowledgement the same transaction wrote. They are read,
/// never assumed. The command does NOT run an update; the next `aave update`
/// cold-boots from this cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveReinit {
    /// The market row's `active` flag after the reset, read from the row.
    pub market_activated: bool,
    /// Whether the `POOL_ADDRESS_PROVIDER` contract row is present after the
    /// reset (the bootstrap's fetch anchor).
    pub contract_row_present: bool,
    /// The `last_update_block` the reset left — the bootstrap block on the
    /// shipped mainnet deployment.
    pub last_update_block: Option<i64>,
    /// What the same transaction did about the market's run record.
    pub clear: AaveResetClearOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveUpdateEntry {
    pub chain_id: i64,
    pub market_id: i64,
    pub market_name: String,
    pub outcome: AaveUpdateOutcome,
}

/// One position row (scaled balance + token symbol).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AavePositionLine {
    /// The underlying token symbol (`Unknown` when unresolved).
    pub symbol: String,
    /// The scaled balance.
    pub balance: U256,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AaveReport {
    Activated {
        chain_id: u64,
        chain_label: &'static str,
        market_id: i64,
        /// The on-chain market name.
        market_name: String,
        created: bool,
    },
    Deactivated {
        chain_id: u64,
        /// The market id, when a row was found.
        market_id: Option<i64>,
        outcome: DeactivateOutcome,
    },
    Digest {
        /// The typed completed-market record; the facade renders its
        /// canonical manifest bytes (one JSON document the operator
        /// redirects stdout to pin).
        manifest: CompletedMarketManifest,
    },
    Updated {
        entries: Vec<AaveUpdateEntry>,
    },
    Reset {
        chain_id: u64,
        market_id: i64,
        market_name: String,
        /// The per-relation row counts the purge removed, or would remove on a
        /// preview.
        counts: Vec<AaveMarketPurgeCount>,
        /// `true` when the arm previewed the purge and touched nothing.
        dry_run: bool,
        /// The facts the reset transaction verified; `None` on a preview.
        reinit: Option<AaveReinit>,
    },
    Position {
        /// The user address (checksummed).
        user_address: String,
        market: String,
        chain_id: u64,
        collateral: Vec<AavePositionLine>,
        debt: Vec<AavePositionLine>,
    },
    /// `aave verify`: the market's committed positions compared against chain
    /// truth at `block_number`, read-only (ADR-111 D13/Q31 — the sibling of
    /// `pool verify`).
    Verified {
        chain_id: u64,
        market_id: i64,
        market_name: String,
        /// The block the truth was read at.
        block_number: u64,
        /// The scaled-token positions (collateral + debt) the pass compared.
        positions: usize,
        /// The stkAAVE holders it compared (`0` when the market carries no
        /// discount token).
        stk_aave: usize,
        /// The GHO discount holders it compared (`0` when the market carries no
        /// GHO target).
        gho_discount: usize,
        /// The named divergences (empty = GREEN).
        divergences: Vec<degenbot_aave::verify::VerificationDivergence>,
    },
    /// `aave verify` found no market for the pair.
    VerifyNoMarket {
        market: String,
        chain_id: u64,
    },
    /// `aave position show` found no market.
    PositionNoMarket {
        market: String,
        chain_id: u64,
    },
    /// `aave position show` found no user row.
    PositionNoUser {
        /// The user address (checksummed).
        user_address: String,
        market: String,
        chain_id: u64,
    },
}

/// `aave verify`'s operator lines: GREEN (one line naming what matched) or the
/// named divergences, one per fact.
fn aave_verification_lines(report: &AaveReport) -> Vec<String> {
    let AaveReport::Verified {
        chain_id,
        market_id,
        market_name,
        block_number,
        positions,
        stk_aave,
        gho_discount,
        divergences,
    } = report
    else {
        let AaveReport::VerifyNoMarket { market, chain_id } = report else {
            return Vec::new();
        };
        return vec![format!(
            "No Aave market {market} is registered on chain {chain_id}."
        )];
    };
    let scope = format!(
        "{positions} scaled-token position(s), {stk_aave} stkAAVE balance(s), {gho_discount} \
         GHO discount(s)"
    );
    if divergences.is_empty() {
        return vec![format!(
            "Market {market_name} (chain {chain_id}, id {market_id}): {scope} match chain truth at \
             block {block_number}."
        )];
    }
    let mut lines = vec![format!(
        "Market {market_name} (chain {chain_id}, id {market_id}): {} divergence(s) from chain \
         truth at block {block_number} over {scope}:",
        divergences.len()
    )];
    lines.extend(divergences.iter().map(|d| format!("  {d}")));
    lines
}

impl AaveReport {
    /// The operator-facing lines for this report.
    #[must_use]
    pub fn render_lines(&self) -> Vec<String> {
        match self {
            Self::Activated {
                chain_id,
                chain_label,
                market_id,
                market_name,
                created,
            } => vec![
                format!("Activated Aave V3 on {chain_label} (chain ID {chain_id})."),
                format!("  Market: {market_name} (id={market_id}, created={created})."),
            ],
            Self::Deactivated {
                chain_id, outcome, ..
            } => match outcome {
                DeactivateOutcome::Deactivated => vec![format!(
                    "Deactivated Aave V3 on {} (chain ID {chain_id}).",
                    chain_label_for(*chain_id)
                )],
                DeactivateOutcome::AlreadyDeactivated => Vec::new(),
                DeactivateOutcome::NoEntry => {
                    vec![format!(
                        "The database has no entry for Aave V3 on {} (chain ID {chain_id}).",
                        chain_label_for(*chain_id)
                    )]
                }
            },
            // The digest arm's payload IS the operator-facing output: the
            // typed record's canonical bytes, printed verbatim (the drive
            // pins it by redirecting stdout).
            Self::Digest { manifest } => vec![render_completed_market_manifest(manifest)],
            Self::Updated { entries } => entries.iter().flat_map(entry_lines).collect(),
            Self::Reset {
                chain_id,
                market_id,
                market_name,
                counts,
                dry_run,
                reinit,
            } => reset_lines(
                *chain_id,
                *market_id,
                market_name,
                counts,
                *dry_run,
                reinit.as_ref(),
            ),
            Self::Verified { .. } | Self::VerifyNoMarket { .. } => aave_verification_lines(self),
            Self::Position {
                user_address,
                market,
                chain_id,
                collateral,
                debt,
            } => position_lines(user_address, market, *chain_id, collateral, debt),
            Self::PositionNoMarket { market, chain_id } => {
                vec![format!(
                    "No market found with name '{market}' on chain {chain_id}."
                )]
            }
            Self::PositionNoUser {
                user_address,
                market,
                chain_id,
            } => vec![format!(
                "No Aave user found for address {user_address} in market '{market}' on chain \
                 {chain_id}."
            )],
        }
    }
}

/// The human chain label used in the aave report lines.
fn chain_label_for(chain_id: u64) -> String {
    match chain_id {
        1 => "Ethereum".to_string(),
        8453 => "Base".to_string(),
        other => other.to_string(),
    }
}

/// The lines for one `aave update` market.
fn entry_lines(entry: &AaveUpdateEntry) -> Vec<String> {
    let AaveUpdateEntry {
        chain_id,
        market_id,
        market_name,
        outcome,
    } = entry;
    match outcome {
        AaveUpdateOutcome::Advanced {
            from_block,
            to_block,
            chunks_committed,
            total_events_applied,
            checkpoints,
        } => vec![format!(
            "Chain {chain_id} market {market_id} ({market_name}): advanced {}-> {} in \
             {chunks_committed} chunks ({total_events_applied} events applied, {} \
             checkpoints); committed blocks stay durable.",
            render_block(*from_block),
            render_block(*to_block),
            checkpoints.len()
        )],
        AaveUpdateOutcome::Cancelled {
            from_block,
            to_block,
            chunks_committed,
            total_events_applied,
            ..
        } => vec![format!(
            "Chain {chain_id} market {market_id} ({market_name}): cancelled after {}->{} in \
             {chunks_committed} chunks ({total_events_applied} events applied), committed blocks \
             stay durable.",
            render_block(*from_block),
            render_block(*to_block)
        )],
        AaveUpdateOutcome::NeedsBootstrap => vec![format!(
            "Chain {chain_id} market {market_id} ({market_name}): needs bootstrapping \
             (last_update_block is None); skipping. Bootstrap the stamp before running."
        )],
        AaveUpdateOutcome::DryRun {
            last_update_block,
            to_block,
        } => vec![format!(
            "Dry run: would advance chain {chain_id} market {market_id} ({market_name}) from \
             block {last_update_block} to {} (no changes committed).",
            to_block.map_or_else(
                || "the head observed at run start".to_string(),
                |block| block.to_string()
            )
        )],
        AaveUpdateOutcome::Stopped {
            reason,
            from_block,
            to_block,
            chunks_committed,
            total_events_applied,
        } => vec![format!(
            "Chain {chain_id} market {market_id} ({market_name}): stopped {}->{} in \
             {chunks_committed} chunks ({total_events_applied} events applied): {reason} ({}); \
             committed chunks stay durable.",
            render_block(*from_block),
            render_block(*to_block),
            reason.disposition().as_str()
        )],
    }
}

/// The lines for an `aave reset`: the purge plan the operator sees BEFORE
/// anything is written, then the verified facts the reset transaction left.
fn reset_lines(
    chain_id: u64,
    market_id: i64,
    market_name: &str,
    counts: &[AaveMarketPurgeCount],
    dry_run: bool,
    reinit: Option<&AaveReinit>,
) -> Vec<String> {
    let mut lines = Vec::with_capacity(counts.len() + 3);
    if dry_run {
        lines.push(format!(
            "Dry run: would reset chain {chain_id} market {market_id} ({market_name}); \
             nothing deleted."
        ));
    } else {
        lines.push(format!(
            "Reset chain {chain_id} market {market_id} ({market_name})."
        ));
    }
    for count in counts {
        lines.push(format!("  {}: {} row(s)", count.table, count.rows));
    }
    match reinit {
        Some(reinit) => {
            lines.push(format!(
                "  re-initialized via the activate seam: market row active = {}, \
                 POOL_ADDRESS_PROVIDER row = {}, last_update_block = {}",
                reinit.market_activated,
                reinit.contract_row_present,
                render_opt_block(
                    reinit
                        .last_update_block
                        .map(|b| u64::try_from(b).unwrap_or(0))
                )
            ));
            lines.push(format!("  {}", reset_clear_line(&reinit.clear)));
        }
        None if dry_run => lines.push(
            "  re-init skipped: the purge was previewed, so the market's state is unchanged."
                .to_string(),
        ),
        None => {}
    }
    lines
}

/// The `aave reset` line for the record the same transaction cleared: the
/// acknowledgement's pinned version, or why no acknowledgement was owed.
fn reset_clear_line(clear: &AaveResetClearOutcome) -> String {
    match clear {
        AaveResetClearOutcome::Acknowledged { record_version } => {
            format!("cleared the updater run record: acknowledged record version {record_version}.")
        }
        AaveResetClearOutcome::NoRecord => {
            "no updater run record to clear: the market carries no blocked outcome.".to_string()
        }
        AaveResetClearOutcome::NotBlocked { disposition } => {
            format!("no clear owed: the updater run record's disposition is {disposition}.")
        }
        AaveResetClearOutcome::OtherClear { declared } => format!(
            "no acknowledgement written: the updater run record declares the {} clear.",
            declared.as_str()
        ),
        AaveResetClearOutcome::HistoricalCleared { record_version } => format!(
            "cleared the updater run record: acknowledged record version {record_version} \
             (a pre-cutover record no run can advance under)."
        ),
    }
}

fn render_block(block: Option<u64>) -> String {
    block.map_or_else(|| "no block".to_string(), |block| block.to_string())
}

fn render_opt_block(block: Option<u64>) -> String {
    block.map_or_else(|| "None".to_string(), |n| n.to_string())
}

/// The `aave position show` body.
fn position_lines(
    user_address: &str,
    market: &str,
    chain_id: u64,
    collateral: &[AavePositionLine],
    debt: &[AavePositionLine],
) -> Vec<String> {
    let mut lines = vec![
        format!("Aave V3 Positions for {user_address}"),
        format!("Market: {market} (Chain: {chain_id})"),
        "=".repeat(60),
    ];
    if collateral.is_empty() {
        lines.push("No collateral positions found.".to_string());
    } else {
        lines.push("Collateral Positions:".to_string());
        lines.push("-".repeat(60));
        lines.extend(
            collateral
                .iter()
                .map(|p| format!("  {}: {} (scaled)", p.symbol, p.balance)),
        );
    }
    if debt.is_empty() {
        lines.push("No debt positions found.".to_string());
    } else {
        lines.push("Debt Positions:".to_string());
        lines.push("-".repeat(60));
        lines.extend(
            debt.iter()
                .map(|p| format!("  {}: {} (scaled)", p.symbol, p.balance)),
        );
    }
    lines
}

/// The `database clear-updater` success text: the acknowledgement the registry
/// pinned, and the fence it reconciled.
fn cleared_updater_lines(path: &std::path::Path, outcome: &ClearUpdaterOutcome) -> Vec<String> {
    let ClearUpdaterOutcome {
        projection,
        acknowledgement,
        fence,
    } = outcome;
    let predecessor = acknowledgement.predecessor_run_id.map_or_else(
        || "no predecessor run".to_string(),
        |id| format!("predecessor {}", RunId::from_raw(id)),
    );
    let version = acknowledgement.record_version;
    let origin = acknowledgement.record_origin.as_str();
    let reason = &acknowledgement.reason;
    let device = fence.device;
    let inode = fence.inode;
    vec![
        format!("Cleared {projection} on {}.", path.display()),
        format!(
            "  acknowledged record version {version} ({origin} record, {predecessor}); fence device {device} inode {inode}."
        ),
        format!("  reason: {reason}"),
    ]
}

/// The `database status` report (ADR-112 D11): every projection's cursor state,
/// continuous eligibility, current run record, and fence-derived health, closed
/// by the folded supervisor verdict and the read-only contract the snapshot
/// honoured.
///
/// Two rules the wording keeps: a stored eligibility claim without its
/// observation renders as unavailable, never as eligible, and health that
/// cannot be judged renders as such — a live verdict never implies a chain
/// observation this read did not take.
fn updater_status_lines(path: &std::path::Path, snapshot: &UpdaterStatusSnapshot) -> Vec<String> {
    let mut lines = vec![format!(
        "Updater status for {}: {} projection(s), {} with a run record; snapshot at {} ms.",
        path.display(),
        snapshot.len(),
        snapshot.recorded(),
        snapshot.taken_at_ms()
    )];
    for entry in snapshot.entries() {
        lines.push(updater_status_entry_line(entry));
        lines.push(updater_cursor_line(entry));
        lines.push(updater_continuous_line(entry));
        lines.extend(updater_record_lines(entry));
        lines.push(updater_health_line(entry));
    }
    lines.push(snapshot.disposition().map_or_else(
        || "No updater run records.".to_string(),
        |disposition| {
            format!(
                "Most severe outstanding disposition: {} ({} record(s)).",
                disposition.as_str(),
                snapshot.recorded()
            )
        },
    ));
    lines.push(
        "Read-only: projection rows, registry records, and fence probes only; no chain \
         observation, no maintenance hold."
            .to_string(),
    );
    lines
}

fn updater_status_entry_line(entry: &UpdaterStatus) -> String {
    let key = entry.key();
    entry.registration().map_or_else(
        || format!("{key} (no projection row)"),
        |registered| {
            format!(
                "{key} ({}, chain {}, {})",
                registered.name(),
                registered.chain_id(),
                if registered.active() {
                    "active"
                } else {
                    "inactive"
                }
            )
        },
    )
}

fn updater_cursor_line(entry: &UpdaterStatus) -> String {
    entry.cursor().map_or_else(
        || "  cursor: none (no projection row)".to_string(),
        |cursor| {
            format!(
                "  cursor: origin {}, block {}, hash {}",
                cursor.origin().map_or("unclassified", CursorOrigin::as_str),
                cursor
                    .block()
                    .map_or_else(|| "none".to_string(), |block| block.to_string()),
                cursor.hash().unwrap_or("none")
            )
        },
    )
}

fn updater_continuous_line(entry: &UpdaterStatus) -> String {
    const PREFIX: &str = "  continuous eligibility: ";
    let Some(evidence) = entry.evidence() else {
        return format!("{PREFIX}none (no projection row)");
    };
    let verdict = match evidence {
        ContinuousEvidence::NotEvaluated => {
            "not_evaluated (no continuous evaluation recorded)".to_string()
        }
        ContinuousEvidence::Eligible {
            observed_finalized,
            observed_at_ms,
        } => format!("eligible (observed finalized {observed_finalized} at {observed_at_ms} ms)"),
        ContinuousEvidence::ResetRequired {
            observed_finalized,
            observed_at_ms,
        } => format!(
            "continuous_reset_required (observed finalized {observed_finalized} at \
             {observed_at_ms} ms)"
        ),
        ContinuousEvidence::Unavailable { .. } => {
            "unavailable (the stored claim records no finalized observation, so it proves nothing)"
                .to_string()
        }
    };
    format!("{PREFIX}{verdict}")
}

fn updater_record_lines(entry: &UpdaterStatus) -> Vec<String> {
    let Some(record) = entry.record() else {
        return vec!["  record: none".to_string()];
    };
    let mut lines = vec![format!(
        "  record: lifecycle {}, disposition {}, stop reason {}, version {}, origin {}, mode {}",
        record.lifecycle.as_str(),
        record.disposition.as_str(),
        record.stop_reason.map_or("none", StopReason::as_str),
        record.record_version,
        record.origin.as_str(),
        recorded_mode(record.mode.as_ref())
    )];
    if let Some(refused) = record.refused.as_ref() {
        lines.push(format!(
            "  refused request: target {:?}, family {:?}",
            refused.target_spec, refused.family
        ));
    }
    if record.disposition == TerminalDisposition::OperatorActionRequired {
        let action = record
            .stop_reason
            .map_or(PendingAction::TargetSelection, StopReason::pending_action);
        lines.push(format!("  pending action: {action}"));
    }
    if record.predecessor_run_id.is_some() || record.superseded_origin.is_some() {
        lines.push(format!(
            "  predecessor: {} (superseded {})",
            record
                .predecessor_run_id
                .map_or_else(|| "none".to_string(), |id| id.to_string()),
            record
                .superseded_origin
                .map_or("none", RecordOrigin::as_str)
        ));
    }
    if record.disposition == TerminalDisposition::InterventionRequired {
        let guidance = match record.declared_clear() {
            Ok(declared) => format!(
                "  declared clear: {} ({})",
                declared.as_str(),
                declared_clear_command(declared, &entry.key())
            ),
            Err(_) => format!(
                "  declared clear: unknown (projection {:?} names no family)",
                record.projection
            ),
        };
        lines.push(guidance);
    }
    if let Some(ack) = record.clear_ack.as_ref() {
        let state = if ack.record_version == record.record_version {
            "satisfied".to_string()
        } else {
            format!("invalidated by record version {}", record.record_version)
        };
        lines.push(format!(
            "  clear ack: version {} at {} ms, reason {} ({state})",
            ack.record_version, ack.cleared_at_ms, ack.reason
        ));
    }
    let evidence = &record.evidence;
    if evidence.rows.is_some() || evidence.bytes.is_some() || evidence.checkpoint.is_some() {
        lines.push(format!(
            "  evidence: {} rows, {} bytes, checkpoint {}",
            evidence
                .rows
                .map_or_else(|| "none".to_string(), |rows| rows.to_string()),
            evidence
                .bytes
                .map_or_else(|| "none".to_string(), |bytes| bytes.to_string()),
            evidence.checkpoint.as_deref().unwrap_or("none")
        ));
    }
    if let Some(error) = record.last_error.as_deref() {
        lines.push(format!("  last error: {error}"));
    }
    lines
}

/// The mode a record stores, as the row spells it. A value this binary cannot
/// run is rendered as the historical rendering it is, so an operator reading one
/// status line sees both the stored fact and why a run refuses it.
fn recorded_mode(mode: Option<&RecordedMode>) -> String {
    mode.map_or_else(
        || "none".to_string(),
        |mode| match mode.historical() {
            Some(_) => format!("{mode} (historical)"),
            None => mode.to_string(),
        },
    )
}

fn declared_clear_command(declared: DeclaredClear, projection: &str) -> String {
    match declared {
        DeclaredClear::ClearUpdater => {
            format!("degenbot database clear-updater --projection {projection}")
        }
        DeclaredClear::AaveReset => "degenbot aave reset".to_string(),
        DeclaredClear::PoolReset => "degenbot pool reset".to_string(),
    }
}

fn updater_health_line(entry: &UpdaterStatus) -> String {
    const PREFIX: &str = "  health: ";
    let Some(record) = entry.record() else {
        return format!("{PREFIX}not applicable (no run record)");
    };
    if !record.is_active() {
        return format!("{PREFIX}not applicable (no active run)");
    }
    let heartbeat_age_ms = entry.heartbeat_age_ms();
    let verdict = match (entry.health(), entry.fence()) {
        (Health::Compromised, FenceProbe::Missing) => {
            "compromised (no fence file exists while the record says the run is active)".to_string()
        }
        (Health::Compromised, _) => {
            "compromised (the fence file is not the identity the record captured)".to_string()
        }
        (Health::Stale, FenceProbe::Free(_)) => {
            "stale (the fence is free under an active record)".to_string()
        }
        (Health::Stale, _) => match heartbeat_age_ms {
            Some(age) => {
                format!("stale (heartbeat {age} ms old, past the {HEARTBEAT_STALE_MS} ms grace)")
            }
            None => String::from("stale (no heartbeat on the record)"),
        },
        (Health::Live, _) => format!(
            "live (fence held, {}; cursor lag not evaluated, this read takes no chain observation)",
            heartbeat_age_text(heartbeat_age_ms)
        ),
        (Health::Lagging, _) => "lagging (the cursor trails the last observed head)".to_string(),
        (Health::NotApplicable, _) => "not applicable".to_string(),
    };
    format!("{PREFIX}{verdict}")
}

/// A recorded heartbeat's age, as the health line spells it: a record that
/// carries no heartbeat says so rather than reading as `0 ms old`.
fn heartbeat_age_text(heartbeat_age_ms: Option<i64>) -> String {
    heartbeat_age_ms.map_or_else(
        || String::from("heartbeat unknown"),
        |age| format!("heartbeat {age} ms old"),
    )
}

/// The `heal` success / no-op text.
fn healed_lines(path: &std::path::Path, report: &HealReport) -> Vec<String> {
    if matches!(report.old_state, SchemaState::RustOwned { .. }) {
        return vec![format!(
            "Database at {} is already Rust-owned; heal is a no-op (no copy, no .bak).",
            path.display()
        )];
    }
    let total_rows: u64 = report.rows_copied.values().sum();
    let n_tables = report.rows_copied.len();
    let mut lines = vec![format!(
        "Healed database at {}: {total_rows} rows across {n_tables} tables copied; old DB \
         preserved at {}; new state: {}.",
        path.display(),
        report.bak_path.display(),
        schema_state_label(&report.new_state)
    )];
    if !report.warnings.is_empty() {
        lines.push(format!("Warnings: {}", report.warnings.join("; ")));
    }
    lines
}

/// The `database cutover --dry-run` line for `state`.
#[must_use]
pub fn cutover_dry_run_line(state: &SchemaState) -> String {
    let label = schema_state_label(state);
    match state {
        SchemaState::LegacyAlembic => format!(
            "Schema state: {label}. Would cutover from Alembic to Rust ownership (drop \
             `alembic_version`, stamp `_degenbot_db_schema_version`)."
        ),
        SchemaState::RustOwned { .. } => {
            format!("Schema state: {label}. Already Rust-owned — cutover is a no-op.")
        }
        SchemaState::FreshStandalone { .. } => {
            format!("Schema state: {label}. No legacy history — nothing to cutover.")
        }
        SchemaState::Unrecognized => {
            format!("Schema state: {label}. Unrecognized database (foreign file).")
        }
    }
}

/// The `database heal --dry-run` line for `state`.
#[must_use]
pub fn heal_dry_run_line(state: &SchemaState) -> String {
    let label = schema_state_label(state);
    match state {
        SchemaState::LegacyAlembic => format!(
            "Schema state: {label}. Would heal: rebuild at the Rust head schema, copy all \
             rows, drop alembic_version, stamp _degenbot_db_schema_version, atomic-swap with \
             a *.bak backup."
        ),
        SchemaState::RustOwned { .. } => {
            format!("Schema state: {label}. Already Rust-owned — heal is a no-op.")
        }
        SchemaState::FreshStandalone { .. } => format!(
            "Schema state: {label}. Empty file — heal produces a fresh RustOwned DB (0 rows \
             copied)."
        ),
        SchemaState::Unrecognized => {
            format!(
                "Schema state: {label}. Unrecognized database (foreign file) — heal would \
                 refuse."
            )
        }
    }
}

/// Render a byte count with one decimal in the largest fitting unit.
#[must_use]
pub fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    let (unit, divisor) = if bytes >= GIB {
        ("GiB", GIB)
    } else if bytes >= MIB {
        ("MiB", MIB)
    } else if bytes >= KIB {
        ("KiB", KIB)
    } else {
        return format!("{bytes} B");
    };
    let whole = bytes / divisor;
    let tenths = (bytes % divisor) * 10 / divisor;
    format!("{whole}.{tenths} {unit}")
}

/// The Python-compatible label for a [`SchemaState`] (mirrors the
/// `db_inspect_schema_state` return values).
#[must_use]
pub fn schema_state_label(state: &SchemaState) -> &'static str {
    match state {
        SchemaState::LegacyAlembic => "legacy_alembic",
        SchemaState::FreshStandalone { .. } => "fresh_standalone",
        SchemaState::RustOwned { .. } => "rust_owned",
        SchemaState::Unrecognized => "unrecognized",
    }
}

#[cfg(test)]
mod heartbeat_rendering_tests {
    use super::heartbeat_age_text;

    #[test]
    fn a_record_with_no_heartbeat_renders_unknown_not_zero_ms() {
        assert_eq!(heartbeat_age_text(None), "heartbeat unknown");
        assert_eq!(heartbeat_age_text(Some(0)), "heartbeat 0 ms old");
        assert_eq!(heartbeat_age_text(Some(250)), "heartbeat 250 ms old");
    }
}
