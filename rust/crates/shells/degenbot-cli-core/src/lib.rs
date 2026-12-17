//! `degenbot-cli-core` — the clap-free semantics home for the degenbot console
//! (ADR-051 D1/D2).
//!
//! The console has two first-class front ends: the pure-Rust argv facade
//! (`degenbot-cli`, clap) and the Python passthrough (`src/degenbot/_cli.py`).
//! Both map argv into the SAME command model declared here, so command
//! semantics — prompt policy, dry-run text, exit-code mapping — exist exactly
//! once. This crate is deliberately **pyo3-free** (so the pure-Rust consumer can
//! depend on it) and **clap-free/indicatif-free** (argv spelling and progress
//! rendering are the facade's job; asserted by `just check-cli-core-purity`).
//!
//! # Shape
//!
//! - [`Command`] + the per-group enums: the constructor-parsed command model.
//! - [`Command::execute`] / [`run_with_cancel`]: the execution entries,
//!   returning a typed [`CommandReport`].
//! - [`CliError`] → [`ExitCode`]: declared at exactly one `From` site; the
//!   workspace `exit = "deny"` lint stands, so `run` returns codes and never
//!   aborts the process. The typed fleet boot refusal maps to `EX_CONFIG` 78.
//! - [`PromptPlan`] + [`Prompter`]: interactive policy is declared data
//!   (ADR-051 D4).
//! - [`CancelHandle`]: the cooperative cancel carrier the updater arms thread
//!   into `the pool coordinator` / `run_aave_update` (the facade owns the SIGINT
//!   policy, ADR-051 D7).
//!
//! # Groups
//!
//! - `database` ([`DatabaseCommand`]): the template group.
//! - `exchange` ([`ExchangeCommand`]): one data-driven command resolving
//!   `(chain, name)` through the `degenbot-uniswap` deployments registry
//!   (ADR-051 D5).
//! - `pool` ([`PoolCommand`]): the `degenbot-pool-updater` chunk loop +
//!   on-chain-truth verify.
//! - `aave` ([`AaveCommand`]): the `degenbot-aave` market run + row flips.
//! - `fleet` ([`FleetCommand`]): the live cordon posture over the
//!   operator command channel (ADR-051 D6).
//! - `path` ([`PathCommand`]): live add-path / bounded discovery over
//!   the same operator command channel.
//! - `config` ([`ConfigCommand`]): the read-only view of the operator file
//!   (ADR-062 D6) — the values, the winning layer per value, and the file the
//!   mutating arms write.

pub mod aave;
mod aave_sync;
pub mod block;
pub mod cancel;
pub mod command;
pub mod config;
pub mod context;
mod coordinated;
pub mod database;
pub mod error;
pub mod exchange;
pub mod fleet;
pub mod operator;
pub mod path;
pub mod pool;
pub mod prompt;
pub mod registrations;
pub mod report;
pub mod strategy;

pub use aave::{resolve_aave_deployment, AaveCommand, AaveDeployment, AAVE_DEPLOYMENTS};
pub use block::{
    parse_to_block, resolve_block_target, resolve_chain_selector, BlockTag, BlockTargetError,
    BlockTargetRequest, ResolvedTarget, TargetObservations, ToBlockSpec,
    DEFAULT_CHECKPOINT_CADENCE, DEFAULT_CHUNK_SIZE, DEFAULT_MAX_BLOCK_RANGE,
    DEFAULT_MAX_EVIDENCE_BYTES, DEFAULT_MAX_UNFINALIZED_BLOCKS, DEFAULT_REORG_HORIZON,
    DEFAULT_VERIFY_ALL_INTERVAL,
};
pub use cancel::CancelHandle;
pub use command::{Command, DatabaseCommand};
pub use config::ConfigCommand;
pub use context::CliContext;
pub use coordinated::{COORDINATED_BATCH_SIZE, COORDINATED_MAX_IN_FLIGHT};
pub use database::database_backup_path;
pub use degenbot_pool_updater::progress as pool_progress;
pub use error::{CliError, ExitCode};
pub use exchange::{
    resolve_deployment, ExchangeCommand, ExchangeDeployment, PoolManagerDeployment,
    RETIRED_EXCHANGES,
};
pub use fleet::FleetCommand;
pub use operator::{
    parse_hop_token, parse_sim_intake_floor, render_json_sorted, resolve_socket,
    validate_posture_patch, PathDirection, PathFamily, PathStep, PosturePatchEntry,
    PosturePatchValue, WireRequest, WireResponse, FLEET_POSTURE_THRESHOLD_KEYS,
    SIM_INTAKE_FLOOR_RESTORE, SOCKET_DEFAULT, SOCKET_ENV,
};
pub use path::PathCommand;
pub use pool::{PoolCommand, PoolFamily};
pub use prompt::{PromptPlan, Prompter};
pub use registrations::{ensure_supported_registrations, RegistrationReport};
pub use report::{
    schema_state_label, AavePositionLine, AaveReinit, AaveReport, AaveUpdateEntry,
    AaveUpdateOutcome, ActivateOutcome, AdoptionBaselineReport, AdoptionRefusalReport,
    AdoptionResolutionReport, ClearUpdaterOutcome, CommandOutcome, CommandReport, ConfigReport,
    ConfigValue, CoordinatedBatch, CoordinatedChainUpdate, CoordinatedExchange, CoordinatedOutcome,
    CoordinatedPolicy, CoordinatedSync, CutoverOutcome, DatabaseReport, DeactivateOutcome,
    DryRunKind, ExchangeActiveState, ExchangeListRow, ExchangeReport, FleetReport, PathReport,
    PoolAdoptLegacyReport, PoolReinit, PoolReport, StrategyReport,
};
pub use strategy::{
    descriptor, descriptors, EndpointSummary, MutationOutcome, StrategyCommand, StrategyFacet,
    StrategyFacetDescriptor,
};

/// The ONE execution entry: run `command` against `ctx`, asking `prompter` when
/// the command's [`PromptPlan`] requires it.
///
/// Returns a [`CommandOutcome`] carrying the typed [`CommandReport`] (on
/// success) and the [`ExitCode`]: a failure's through the single
/// `From<&CliError>` site, a completed run's through its report's own terminal
/// disposition — so a stopped market never exits success.
/// A fresh [`CancelHandle`] is created (no SIGINT wiring); use
/// [`run_with_cancel`] to share the facade's handle.
#[must_use]
pub fn run(command: &Command, ctx: &CliContext<'_>, prompter: &dyn Prompter) -> CommandOutcome {
    run_with_cancel(command, ctx, prompter, &CancelHandle::new())
}

/// The cancellable execution entry (ADR-051 D7).
#[must_use]
pub fn run_with_cancel(
    command: &Command,
    ctx: &CliContext<'_>,
    prompter: &dyn Prompter,
    cancel: &CancelHandle,
) -> CommandOutcome {
    let result = command.execute_with_cancel(ctx, prompter, cancel);
    let exit_code = match &result {
        Ok(report) => report
            .disposition()
            .map_or(ExitCode::Success, ExitCode::from),
        Err(err) => ExitCode::from(err),
    };
    CommandOutcome::new(result, exit_code)
}
