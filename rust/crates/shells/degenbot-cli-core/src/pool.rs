//! The `pool` command arms (ADR-051 D1).
//!
//! - `pool update` — the coordinator-driven hand-off to
//!   [`run_coordinated_update`](crate::coordinated::run_coordinated_update),
//!   with `--to-block` as a one-shot target ceiling or `--follow` for
//!   continuous following until cooperative cancel. The run commits per-batch
//!   pins and performs no pre-commit market-wide verification. A cooperative
//!   cancel returns a friendly cancelled/partial report (exit 0).
//! - `pool reset` — the disaster door (ADR-111 D15): ONE exchange named
//!   explicitly by `--chain`/`--name`, purged and re-seeded in one transaction
//!   under the exclusive maintenance fence, with a `--dry-run` purge plan.
//! - `pool verify` — the read-only, ad-hoc sibling: fetch the COMMITTED
//!   liquidity map, compare against on-chain truth at `--block`, and render
//!   GREEN / the named divergence list.

use std::future::Future;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::{Address, B256};
use degenbot_core::runtime::get_runtime;
use degenbot_db::discovery_coverage::{CanonicalVerification, LegacyBaselineSource};
use degenbot_db::read_session::{PoolChainScope, ReadError};
use degenbot_db::sync::pool_sync::PoolSyncError;
use degenbot_db::sync::pool_sync_migration::{
    apply_adoption_on_conn, apply_resnapshot_resolution_on_conn, load_adoption_snapshot_on_conn,
    preview_resnapshot_resolution_on_conn, read_exchange_by_id_on_conn,
    read_exchange_by_name_on_conn,
};
use degenbot_db::sync::{ProjectionId, ProjectionWriterGuard};
use degenbot_db::{
    ComputedLiquidityUpdate, DegenbotDb, PoolExchangeReset, PoolLifecycleWriter, PoolResetError,
    PoolUpdaterDb,
};
use degenbot_pool_updater::migration::adoption::{
    canonical_refusal, decide_admission, lookback_refusal, marker_from_backup,
    marker_from_operator, marker_from_staged, read_legacy_backup, resolution_no_evidence_report,
    resolution_report, validate_marker, verify_marker_canonical, whole_run_report, AdoptionReport,
    Refusal, ResolutionReportCounts,
};
use degenbot_pool_updater::{
    progress, verify_liquidity_map_on_chain, RunError, DEFAULT_FOLLOW_POLL_MS,
};
use degenbot_rpc::liquidity_verifier::LiquidityMapTarget;

use crate::block::{resolve_block_target, BlockTag, BlockTargetRequest, ToBlockSpec};
use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::{CliError, PoolUpdateFailure};
use crate::prompt::{PromptPlan, Prompter};
use crate::report::{
    AdoptionBaselineReport, AdoptionRefusalReport, AdoptionResolutionReport,
    CoordinatedChainUpdate, PoolAdoptLegacyReport, PoolReinit, PoolReport,
};

/// The RPC retry budget the verify arm's spot reads use.
const RPC_MAX_RETRIES: u32 = 5;

/// Idle polling cadence for `pool update --follow`.
const POOL_FOLLOW_POLL_INTERVAL: Duration = Duration::from_millis(DEFAULT_FOLLOW_POLL_MS);

/// The pool family `--family` selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolFamily {
    /// V3 (`ticks()`/`tickBitmap()`).
    V3,
    /// V4 (`PoolManager` `extsload`).
    V4,
}

impl PoolFamily {
    /// The wire spelling (`v3` / `v4`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V3 => "v3",
            Self::V4 => "v4",
        }
    }
}

/// The `pool` command group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolCommand {
    /// Advance every active exchange's liquidity state: all chains with active
    /// exchanges by default, or only the chain named by an explicit
    /// `--chain-id` CLI option.
    Update {
        /// Follow every active exchange until cooperative cancellation.
        follow: bool,
        /// The raw `--to-block` identifier (tag / tag:offset / integer);
        /// `None` drives a one-shot coordinator run until no incomplete pool remains.
        /// Mutually exclusive with `follow`.
        to_block: Option<String>,
    },
    /// Reset ONE exchange: purge it and re-seed its cold-boot substrate.
    Reset {
        /// The chain selector (a chain slug or a numeric chain id).
        chain: String,
        /// The DEX name slug stored in the database.
        name: String,
        /// Preview the purge's per-relation counts without deleting anything.
        dry_run: bool,
    },
    /// Show the derived discovery, liquidity, and run status for one chain's
    /// pool exchanges, including orphan registry records.
    Status {
        /// The chain selector (a chain slug or a numeric chain id).
        chain: String,
        /// Restrict to one DEX name slug stored in the database.
        name: Option<String>,
        /// Render the status as one deterministic JSON object.
        json: bool,
    },
    /// Adoption/recovery of a legacy-synced exchange (ADR-119 W1-W10).
    AdoptLegacy {
        chain: String,
        name: String,
        legacy_db: Option<std::path::PathBuf>,
        anchor_block: Option<u64>,
        anchor_hash: Option<String>,
        rpc_url: Option<String>,
        resnapshot_unresolved: bool,
        dry_run: bool,
        force: bool,
    },
    /// Verify a committed pool's liquidity map against on-chain truth.
    Verify {
        rpc_url: String,
        chain_id: i64,
        /// The block number to read on-chain truth at.
        block_number: u64,
        /// V3 pool address, or V4 `PoolId` (bytes32 hex).
        pool: String,
        family: PoolFamily,
        /// (V4 only) the `PoolManager` singleton.
        pool_manager: Option<String>,
    },
}

impl PoolCommand {
    #[must_use]
    pub const fn prompt_plan(&self, _ctx: &CliContext<'_>) -> PromptPlan {
        match self {
            Self::AdoptLegacy { .. } => PromptPlan::UnlessForce,
            _ => PromptPlan::None,
        }
    }
}

/// Execute a `pool` command.
///
/// # Errors
///
/// [`CliError::InvalidBlockTag`] / [`CliError::InvalidArgument`] /
/// [`CliError::InvalidAddress`] for malformed inputs, [`CliError::Config`] for
/// an unresolved driver-domain value, and [`CliError::PoolCoordinated`] for a
/// coordinator failure.
#[expect(clippy::result_large_err)]
pub(crate) fn execute(
    command: &PoolCommand,
    ctx: &CliContext<'_>,
    prompter: &dyn Prompter,
    cancel: &CancelHandle,
) -> Result<PoolReport, CliError> {
    match command {
        PoolCommand::Update { follow, to_block } => {
            update(ctx, cancel, *follow, to_block.as_deref())
        }
        PoolCommand::Reset {
            chain,
            name,
            dry_run,
        } => reset(ctx, chain, name, *dry_run),
        PoolCommand::Status { chain, name, json } => status(ctx, chain, name.as_deref(), *json),
        PoolCommand::AdoptLegacy {
            chain,
            name,
            legacy_db,
            anchor_block,
            anchor_hash,
            rpc_url,
            resnapshot_unresolved,
            dry_run,
            force,
        } => adopt_legacy(
            ctx,
            prompter,
            chain,
            name,
            legacy_db.as_deref(),
            *anchor_block,
            anchor_hash.as_deref(),
            rpc_url.as_deref(),
            *resnapshot_unresolved,
            *dry_run,
            *force,
        ),
        PoolCommand::Verify {
            rpc_url,
            chain_id,
            block_number,
            pool,
            family,
            pool_manager,
        } => verify(
            ctx,
            rpc_url,
            *chain_id,
            *block_number,
            pool,
            *family,
            pool_manager.as_deref(),
        ),
    }
}

fn adoption_pool_error(error: PoolSyncError) -> CliError {
    match error {
        PoolSyncError::Db(error) => CliError::from(error),
        PoolSyncError::Sqlite(error) => CliError::from(degenbot_db::DbError::Sqlite(error)),
        other => CliError::from(degenbot_db::DbError::Decode(other.to_string())),
    }
}

fn map_adoption_report(report: AdoptionReport) -> PoolAdoptLegacyReport {
    let refusals = report
        .refusals
        .into_iter()
        .map(|refusal| AdoptionRefusalReport {
            subject: refusal.subject,
            class: refusal.class,
            reason: refusal.reason,
            scope: refusal.scope,
        })
        .collect();
    let baseline = report.baseline.map(|baseline| AdoptionBaselineReport {
        block: baseline.block,
        hash: baseline.hash.to_string(),
        source: baseline.source.as_str(),
        already_present: baseline.already_present,
    });
    let resolution = report
        .resolution
        .map(|resolution| AdoptionResolutionReport {
            preserved_count: resolution.preserved_count,
            reset_count: resolution.reset_count,
            cleared_staged_evidence: resolution.cleared_staged_evidence,
            cleared_baseline: resolution.cleared_baseline,
        });
    PoolAdoptLegacyReport {
        mode: report.mode,
        dry_run: report.dry_run,
        chain_id: report.chain_id,
        exchange_id: report.exchange_id,
        name: report.name,
        evidence_source: report.evidence_source.map(LegacyBaselineSource::as_str),
        marker_block: report.marker_block,
        marker_hash: report.marker_hash,
        canonical_verification: report
            .canonical_verification
            .map(CanonicalVerification::as_str),
        adoptable_count: report.adoptable_count,
        pending_count: report.pending_count,
        resnapshot_required_count: report.resnapshot_required_count,
        refusals,
        baseline,
        resolution,
    }
}

fn adoption_prompt(path: &Path, name: &str, block: u64, hash: &str, adoptable: u64) -> String {
    format!(
        "Adopt legacy baseline at block {block} ({hash}) for exchange {name:?} in {}? This seeds {adoptable} subject cursor(s) and records the baseline atomically.",
        path.display()
    )
}

fn adoption_resolution_prompt(path: &Path, exchange_id: i64, name: &str) -> String {
    format!(
        "Record resolved_by_resnapshot for exchange {exchange_id} ({name:?}) in {}? Unresolved legacy evidence or the legacy baseline is cleared while independent cursors and discovery are preserved.",
        path.display()
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per adopt-legacy flag keeps the arm's argv mapping explicit"
)]
#[expect(clippy::result_large_err, clippy::too_many_lines)]
fn adopt_legacy(
    ctx: &CliContext<'_>,
    prompter: &dyn Prompter,
    chain_selector: &str,
    name: &str,
    legacy_db: Option<&Path>,
    anchor_block: Option<u64>,
    anchor_hash: Option<&str>,
    rpc_url: Option<&str>,
    resnapshot_unresolved: bool,
    dry_run: bool,
    force: bool,
) -> Result<PoolReport, CliError> {
    if resnapshot_unresolved {
        if legacy_db.is_some() || anchor_block.is_some() || anchor_hash.is_some() {
            return Err(CliError::InvalidArgument(
                "--resnapshot-unresolved is mutually exclusive with --legacy-db and --anchor-*"
                    .to_string(),
            ));
        }
    } else {
        if legacy_db.is_some() && (anchor_block.is_some() || anchor_hash.is_some()) {
            return Err(CliError::InvalidArgument(
                "--legacy-db and --anchor-* are mutually exclusive".to_string(),
            ));
        }
        if anchor_block.is_some() != anchor_hash.is_some() {
            return Err(CliError::InvalidArgument(
                "--anchor-block and --anchor-hash must be supplied together".to_string(),
            ));
        }
        if rpc_url.is_none() {
            return Err(CliError::InvalidArgument(
                "--rpc-url is required for pool adopt-legacy adoption modes".to_string(),
            ));
        }
    }
    let resolved = crate::block::resolve_chain_selector(chain_selector)?;
    let chain_id = i64::try_from(resolved)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {resolved} is out of range")))?;
    let database_path = ctx.database_path()?.value;
    if resnapshot_unresolved {
        return adopt_legacy_resolution(&database_path, chain_id, name, dry_run, force, prompter);
    }
    let source = if legacy_db.is_some() {
        LegacyBaselineSource::LegacyBackup
    } else if anchor_block.is_some() {
        LegacyBaselineSource::OperatorAttestation
    } else {
        LegacyBaselineSource::V25Staging
    };
    let rpc_url_scalar = rpc_url.unwrap_or_default();
    let (db_ro, _state) = PoolUpdaterDb::open_read_only(&database_path)?;
    let exchange = db_ro
        .pool_sync_transaction(
            0,
            |tx| -> Result<
                Option<degenbot_db::sync::pool_sync_migration::AdoptionExchange>,
                PoolSyncError,
            > {
                read_exchange_by_name_on_conn(tx.connection(), chain_id, name)
                    .map_err(PoolSyncError::from)
            },
        )
        .map_err(adoption_pool_error)?;
    let Some(exchange) = exchange else {
        let refusal = Refusal::whole_run(
            "exchange_evidence_conflict",
            format!("no exchange named {name:?} on chain {chain_id}"),
        );
        let report = whole_run_report(
            None, dry_run, chain_id, name, source, None, None, None, refusal,
        );
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(report)));
    };
    let snapshot = db_ro
        .pool_sync_transaction(
            exchange.id,
            |tx| -> Result<
                Option<degenbot_db::sync::pool_sync_migration::AdoptionSnapshot>,
                PoolSyncError,
            > {
                load_adoption_snapshot_on_conn(tx.connection(), chain_id, exchange.id)
                    .map_err(PoolSyncError::from)
            },
        )
        .map_err(adoption_pool_error)?;
    let Some(snapshot) = snapshot else {
        let refusal = Refusal::whole_run(
            "exchange_evidence_conflict",
            format!(
                "exchange named {name:?} on chain {chain_id} could not be read back for adoption"
            ),
        );
        let report = whole_run_report(
            None, dry_run, chain_id, name, source, None, None, None, refusal,
        );
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(report)));
    };
    let pre_evidence = if let Some(path) = legacy_db {
        marker_from_backup(&exchange, &read_legacy_backup(path, chain_id, name))
    } else if let Some(block) = anchor_block {
        marker_from_operator(block, anchor_hash.unwrap_or_default())
    } else {
        marker_from_staged(&exchange, snapshot.staged_evidence.as_ref())
    };
    let validation = validate_marker(pre_evidence.clone());
    if let Some(refusal) = validation.refusal {
        let report = whole_run_report(
            Some(&snapshot),
            dry_run,
            chain_id,
            &exchange.name,
            source,
            validation.marker_block,
            validation.marker_hash,
            validation.canonical_verification,
            refusal,
        );
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(report)));
    }
    let Some((marker_block, marker_hash)) = validation.verified else {
        return Err(CliError::InvalidArgument(
            "the marker evidence carried no verified coordinate".to_string(),
        ));
    };
    let marker_hash_text = validation
        .marker_hash
        .unwrap_or_else(|| marker_hash.to_string());
    let (canonical_verification, detail) = shared_runtime_block_on(async {
        match degenbot_rpc::provider::AlloyProvider::new(rpc_url_scalar, RPC_MAX_RETRIES).await {
            Ok(provider) => {
                verify_marker_canonical(&provider, chain_id, marker_block, marker_hash).await
            }
            Err(error) => (
                CanonicalVerification::Unavailable,
                format!("RPC transport could not be built: {error}"),
            ),
        }
    })?;
    if canonical_verification != CanonicalVerification::Verified {
        let refusal = canonical_refusal(canonical_verification, &detail)
            .unwrap_or_else(|| Refusal::whole_run("canonical_unavailable", detail.clone()));
        let report = whole_run_report(
            Some(&snapshot),
            dry_run,
            chain_id,
            &exchange.name,
            source,
            Some(marker_block),
            Some(marker_hash_text),
            Some(canonical_verification),
            refusal,
        );
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(report)));
    }
    if let Some(refusal) = lookback_refusal(&exchange.name, marker_block) {
        let report = whole_run_report(
            Some(&snapshot),
            dry_run,
            chain_id,
            &exchange.name,
            source,
            Some(marker_block),
            Some(marker_hash_text),
            Some(CanonicalVerification::Verified),
            refusal,
        );
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(report)));
    }
    let pre_decision = decide_admission(
        &snapshot,
        dry_run,
        marker_block,
        marker_hash,
        marker_hash_text.clone(),
        source,
        CanonicalVerification::Verified,
    );
    if dry_run || pre_decision.plan.is_none() {
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(
            pre_decision.report,
        )));
    }
    drop(db_ro);
    if !force
        && !prompter.confirm(
            &adoption_prompt(
                &database_path,
                &exchange.name,
                marker_block,
                &marker_hash_text,
                pre_decision.report.adoptable_count,
            ),
            false,
        )
    {
        return Err(CliError::Aborted);
    }
    let projection = ProjectionId::pool_exchange(&database_path, chain_id, exchange.id)
        .map_err(CliError::from)?;
    let guard = ProjectionWriterGuard::acquire(&database_path, std::slice::from_ref(&projection))
        .map_err(CliError::from)?;
    let (db_write, _write_state) = PoolUpdaterDb::open(&database_path)?;
    let final_report = db_write
        .pool_sync_transaction(exchange.id, |tx| -> Result<degenbot_pool_updater::migration::adoption::AdoptionReport, PoolSyncError> {
            let connection = tx.connection();
            let live_exchange = read_exchange_by_id_on_conn(connection, chain_id, exchange.id)?;
            let Some(live_exchange) = live_exchange else {
                return Ok(whole_run_report(
                    None,
                    dry_run,
                    chain_id,
                    &exchange.name,
                    source,
                    Some(marker_block),
                    Some(marker_hash_text.clone()),
                    Some(CanonicalVerification::Verified),
                    Refusal::whole_run(
                        "exchange_evidence_conflict",
                        format!(
                            "exchange {} disappeared between the pre-read and the fenced transaction",
                            exchange.id
                        ),
                    ),
                ));
            };
            if live_exchange.name != exchange.name || live_exchange.chain_id != chain_id {
                return Ok(whole_run_report(
                    None,
                    dry_run,
                    chain_id,
                    &exchange.name,
                    source,
                    Some(marker_block),
                    Some(marker_hash_text.clone()),
                    Some(CanonicalVerification::Verified),
                    Refusal::whole_run(
                        "exchange_evidence_conflict",
                        "exchange identity diverged between the pre-read and the fenced transaction"
                            .to_string(),
                    ),
                ));
            }
            let live_snapshot = load_adoption_snapshot_on_conn(connection, chain_id, exchange.id)?;
            let Some(live_snapshot) = live_snapshot else {
                return Ok(whole_run_report(
                    None,
                    dry_run,
                    chain_id,
                    &exchange.name,
                    source,
                    Some(marker_block),
                    Some(marker_hash_text.clone()),
                    Some(CanonicalVerification::Verified),
                    Refusal::whole_run(
                        "exchange_evidence_conflict",
                        "exchange snapshot disappeared inside the fenced transaction".to_string(),
                    ),
                ));
            };
            let live_evidence = if let Some(path) = legacy_db {
                marker_from_backup(&live_exchange, &read_legacy_backup(path, chain_id, name))
            } else if let Some(block) = anchor_block {
                marker_from_operator(block, anchor_hash.unwrap_or_default())
            } else {
                marker_from_staged(&live_exchange, live_snapshot.staged_evidence.as_ref())
            };
            if live_evidence != pre_evidence {
                return Ok(whole_run_report(
                    Some(&live_snapshot),
                    dry_run,
                    chain_id,
                    &live_exchange.name,
                    source,
                    Some(marker_block),
                    Some(marker_hash_text.clone()),
                    Some(CanonicalVerification::Verified),
                    Refusal::whole_run(
                        "exchange_evidence_conflict",
                        "marker evidence diverged from the pre-RPC read inside the fenced transaction"
                            .to_string(),
                    ),
                ));
            }
            let decision = decide_admission(
                &live_snapshot,
                dry_run,
                marker_block,
                marker_hash,
                marker_hash_text.clone(),
                source,
                CanonicalVerification::Verified,
            );
            let Some(plan) = decision.plan.as_ref() else {
                return Ok(decision.report);
            };
            apply_adoption_on_conn(
                connection,
                chain_id,
                exchange.id,
                plan.baseline_block,
                plan.baseline_hash,
                plan.source,
                plan.already_present,
                &plan.new_membership,
                &plan.insert_cursors,
                &plan.reseed_cursors,
                &plan.evidence_behind_live,
            )
            .map_err(PoolSyncError::from)?;
            Ok(decision.report)
        })
        .map_err(adoption_pool_error)?;
    drop(guard);
    Ok(PoolReport::AdoptLegacy(map_adoption_report(final_report)))
}

#[expect(clippy::result_large_err)]
fn adopt_legacy_resolution(
    database_path: &Path,
    chain_id: i64,
    name: &str,
    dry_run: bool,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<PoolReport, CliError> {
    let (db_ro, _state) = PoolUpdaterDb::open_read_only(database_path)?;
    let exchange = db_ro
        .pool_sync_transaction(0, |tx| -> Result<_, PoolSyncError> {
            read_exchange_by_name_on_conn(tx.connection(), chain_id, name)
                .map_err(PoolSyncError::from)
        })
        .map_err(adoption_pool_error)?;
    let Some(exchange) = exchange else {
        return Err(CliError::from(degenbot_db::DbError::MissingRow(format!(
            "exchanges chain={chain_id} name={name:?} (legacy adoption resolution)"
        ))));
    };
    let preview = db_ro
        .pool_sync_transaction(
            exchange.id,
            |tx| -> Result<
                degenbot_db::sync::pool_sync_migration::ResolutionPreview,
                PoolSyncError,
            > {
                preview_resnapshot_resolution_on_conn(tx.connection(), chain_id, exchange.id)
                    .map_err(PoolSyncError::from)
            },
        )
        .map_err(adoption_pool_error)?;
    drop(db_ro);
    if !preview.has_legacy_state {
        let report = resolution_no_evidence_report(
            dry_run,
            chain_id,
            exchange.id,
            exchange.name.clone(),
            preview.pending_count,
            preview.resnapshot_required_count,
            format!(
                "exchange {} ({:?}) has no legacy adoption evidence or baseline to resolve; nothing to clear",
                exchange.id, exchange.name
            ),
        );
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(report)));
    }
    if dry_run || preview.already_resolved {
        let counts = ResolutionReportCounts::from(preview);
        let report = resolution_report(dry_run, chain_id, exchange.id, exchange.name, counts);
        return Ok(PoolReport::AdoptLegacy(map_adoption_report(report)));
    }
    if !force
        && !prompter.confirm(
            &adoption_resolution_prompt(database_path, exchange.id, &exchange.name),
            false,
        )
    {
        return Err(CliError::Aborted);
    }
    let projection = ProjectionId::pool_exchange(database_path, chain_id, exchange.id)
        .map_err(CliError::from)?;
    let guard = ProjectionWriterGuard::acquire(database_path, std::slice::from_ref(&projection))
        .map_err(CliError::from)?;
    let (db_write, _write_state) = PoolUpdaterDb::open(database_path)?;
    let (counts, pending, resnapshot) = db_write
        .pool_sync_transaction(
            exchange.id,
            |tx| -> Result<
                (
                    degenbot_db::discovery_coverage::LegacyResolutionCounts,
                    u64,
                    u64,
                ),
                PoolSyncError,
            > {
                let connection = tx.connection();
                let live = read_exchange_by_id_on_conn(connection, chain_id, exchange.id)?;
                let Some(live) = live else {
                    return Err(PoolSyncError::Db(degenbot_db::DbError::MissingRow(
                        format!(
                            "exchange {} disappeared before the resolution transaction",
                            exchange.id
                        ),
                    )));
                };
                if live.name != exchange.name {
                    return Err(PoolSyncError::Db(degenbot_db::DbError::Decode(
                        "exchange identity diverged before the resolution transaction".to_string(),
                    )));
                }
                apply_resnapshot_resolution_on_conn(connection, chain_id, exchange.id)
                    .map_err(PoolSyncError::from)
            },
        )
        .map_err(adoption_pool_error)?;
    drop(guard);
    let counts = ResolutionReportCounts {
        preserved_count: counts.preserved_count,
        reset_count: counts.reset_count,
        cleared_staged_evidence: counts.cleared_staged_evidence,
        cleared_baseline: counts.cleared_baseline,
        pending_count: pending,
        resnapshot_required_count: resnapshot,
    };
    let report = resolution_report(false, chain_id, exchange.id, exchange.name, counts);
    Ok(PoolReport::AdoptLegacy(map_adoption_report(report)))
}

/// One chain's resolved inputs for a `pool update` run.
#[derive(Debug, Clone)]
struct PreparedChainUpdate {
    chain_id: i64,
    rpc_url: String,
    requested: Option<u64>,
    mode: &'static str,
    target: String,
}

/// One chain's completed `pool update` result, before report assembly.
struct ChainUpdate {
    chain_id: i64,
    sync: crate::report::CoordinatedSync,
    verified: Option<degenbot_db::VerificationPass>,
}

/// `pool update`: every chain with an active exchange by default, or exactly the
/// chain named by an explicit `--chain-id` CLI option.
#[expect(clippy::result_large_err)]
fn update(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    follow: bool,
    to_block: Option<&str>,
) -> Result<PoolReport, CliError> {
    if follow && to_block.is_some() {
        return Err(CliError::InvalidArgument(
            concat!(
                "--follow and --to-block are mutually exclusive: --follow runs until ",
                "cooperative cancellation and has no target ceiling"
            )
            .to_string(),
        ));
    }
    if to_block.is_some() {
        // Validate the request syntax before any chain resolution or RPC read.
        let _ = BlockTargetRequest::parse(to_block)?;
    }
    let database_path = ctx.database_path()?.value;
    // Self-serve registration: every supported exchange pair not found in the
    // DB registers inactive, so the update never depends on prior CREATEs.
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let cancel_flag = cancel.flag();
    let mode = if follow { "follow" } else { "one-shot" };
    let target_label = update_target_label(follow, to_block);

    if ctx.has_explicit_chain_id() {
        let chain_id = ctx.chain_id()?.value;
        let chain = i64::try_from(chain_id).map_err(|_| {
            CliError::InvalidArgument(format!("chain id {chain_id} is out of range"))
        })?;
        progress::run_start(mode, &target_label, &[chain]);
        progress::chain_prepare(chain, &target_label);
        let prepared = prepare_chain_update(ctx, chain_id, follow, to_block)?;
        progress::chain_prepared(chain);
        let update =
            execute_prepared_chain(&prepared, &database_path, follow, cancel_flag.as_ref())?;
        return Ok(PoolReport::UpdatedCoordinated {
            chain_id: update.chain_id,
            sync: update.sync,
            verified: update.verified,
        });
    }

    let (database, _schema_state) = PoolUpdaterDb::open_read_only(&database_path)?;
    let chain_ids = database.active_exchange_chain_ids()?;
    drop(database);
    if chain_ids.is_empty() {
        return Ok(PoolReport::UpdatedAllChains { chains: Vec::new() });
    }
    progress::run_start(mode, &target_label, &chain_ids);
    let mut prepared = Vec::with_capacity(chain_ids.len());
    for chain_id in chain_ids {
        let chain_id_u64 = chain_u64(chain_id)?;
        progress::chain_prepare(chain_id, &target_label);
        prepared.push(prepare_chain_update(ctx, chain_id_u64, follow, to_block)?);
        progress::chain_prepared(chain_id);
    }
    if prepared.len() == 1 {
        let update =
            execute_prepared_chain(&prepared[0], &database_path, follow, cancel_flag.as_ref())?;
        return Ok(PoolReport::UpdatedCoordinated {
            chain_id: update.chain_id,
            sync: update.sync,
            verified: update.verified,
        });
    }

    let results = if follow {
        execute_prepared_chains_follow(&prepared, &database_path, &cancel_flag)
    } else {
        prepared
            .iter()
            .map(|chain| execute_prepared_chain(chain, &database_path, false, cancel_flag.as_ref()))
            .collect()
    };
    let mut chains = Vec::with_capacity(results.len());
    let mut first_error = None;
    for result in results {
        match result {
            Ok(update) => chains.push(CoordinatedChainUpdate {
                chain_id: update.chain_id,
                sync: update.sync,
                verified: update.verified,
            }),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(PoolReport::UpdatedAllChains { chains })
}

/// Convert a DB chain id back to the resolved console chain id type.
#[expect(clippy::result_large_err)]
fn chain_u64(chain_id: i64) -> Result<u64, CliError> {
    u64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))
}

/// Resolve one chain's node URI and one-shot target — both before any provider
/// build or DB write, so a malformed target or missing endpoint fails first.
#[expect(clippy::result_large_err)]
fn prepare_chain_update(
    ctx: &CliContext<'_>,
    chain_id: u64,
    follow: bool,
    to_block: Option<&str>,
) -> Result<PreparedChainUpdate, CliError> {
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let rpc_url = ctx.node_request_uri_for(chain_id)?.value;
    let requested = if follow {
        None
    } else {
        requested_stop(to_block, &rpc_url)?
    };
    Ok(PreparedChainUpdate {
        chain_id: chain,
        rpc_url,
        requested,
        mode: if follow { "follow" } else { "one-shot" },
        target: update_target_label(follow, to_block),
    })
}

/// The operator-facing target spelling the progress header carries.
fn update_target_label(follow: bool, to_block: Option<&str>) -> String {
    if follow {
        "follow".to_string()
    } else {
        to_block.unwrap_or("head").to_string()
    }
}

/// The operator-facing outcome label for one finished chain.
fn progress_outcome_label(outcome: &crate::report::CoordinatedOutcome) -> &'static str {
    use crate::report::CoordinatedOutcome;
    match outcome {
        CoordinatedOutcome::Complete => "complete",
        CoordinatedOutcome::Cancelled => "cancelled",
        CoordinatedOutcome::NoActiveExchanges => "no_active_exchanges",
        CoordinatedOutcome::StepBudget { .. } => "step_budget",
        CoordinatedOutcome::DiscoveryIncomplete { .. } => "discovery_incomplete",
    }
}

/// Build the transport and run one chain's coordinated update.
///
/// The thin live-provider wrapper (ADR-068 D5): the CLI owns the transport
/// construction — ONE build per chain on the shared runtime — and the driver
/// only injects it. A build failure is the coordinated run's own transport
/// failure report.
#[expect(clippy::result_large_err)]
fn execute_prepared_chain(
    prepared: &PreparedChainUpdate,
    database_path: &Path,
    follow: bool,
    cancel_flag: &AtomicBool,
) -> Result<ChainUpdate, CliError> {
    let chain = prepared.chain_id;
    let started = Instant::now();
    progress::chain_start(chain, prepared.mode, &prepared.target);
    let result = run_prepared_chain(prepared, database_path, follow, cancel_flag);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(update) => progress::chain_done(
            chain,
            progress_outcome_label(&update.sync.outcome),
            elapsed_ms,
            update.sync.ready,
            update.sync.total,
            update.sync.incomplete_count(),
        ),
        Err(_) => progress::chain_done(chain, "failed", elapsed_ms, 0, 0, 0),
    }
    result
}

#[expect(clippy::result_large_err)]
fn run_prepared_chain(
    prepared: &PreparedChainUpdate,
    database_path: &Path,
    follow: bool,
    cancel_flag: &AtomicBool,
) -> Result<ChainUpdate, CliError> {
    let chain = prepared.chain_id;
    let rpc_url = &prepared.rpc_url;
    let provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => {
            let error = RunError::from(err);
            return Err(CliError::PoolCoordinated {
                chain_id: chain,
                rpc_url: rpc_url.clone(),
                message: format!(
                    "the run's transport could not be built: {error}{}",
                    crate::coordinated::read_only_state_lines(database_path, chain)
                ),
            });
        }
        Err(cli_err) => return Err(cli_err),
    };
    let (database, _schema_state) = PoolUpdaterDb::open(database_path)?;
    let sync = crate::coordinated::run_coordinated_update(
        &database,
        provider,
        chain,
        rpc_url,
        prepared.requested,
        follow,
        POOL_FOLLOW_POLL_INTERVAL,
        cancel_flag,
    )?;
    match sync.outcome {
        // A cancel is a terminal outcome the operator asked for, not a failure:
        // the committed batches stay durable and the report says what is left.
        crate::report::CoordinatedOutcome::Cancelled => Ok(ChainUpdate {
            chain_id: chain,
            sync,
            verified: None,
        }),
        // Every other stop that is not the two-sided completeness predicate is a
        // typed failure: rendering it as a successful report would exit success
        // on unfinished work. The message still names the derived state.
        _ if !sync.is_complete() => Err(CliError::PoolCoordinated {
            chain_id: chain,
            rpc_url: rpc_url.clone(),
            message: format!(
                "the update did not reach its target — {}; {} pool(s) incomplete, minimum \
                 synced-through coverage {}",
                coordinated_outcome_text(&sync),
                sync.incomplete_count(),
                sync.min_synced_through
                    .map_or_else(|| "unknown".to_string(), |block| block.to_string())
            ),
        }),
        _ => {
            let verified = database.trust_mark(chain)?;
            Ok(ChainUpdate {
                chain_id: chain,
                sync,
                verified,
            })
        }
    }
}

/// Follow every prepared chain concurrently until cooperative cancel. A chain
/// failure cancels its siblings so no follower outlives the failed invocation.
#[expect(clippy::result_large_err)]
fn execute_prepared_chains_follow(
    prepared: &[PreparedChainUpdate],
    database_path: &Path,
    cancel_flag: &Arc<AtomicBool>,
) -> Vec<Result<ChainUpdate, CliError>> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = prepared
            .iter()
            .map(|chain| {
                let chain = chain.clone();
                let database_path = database_path.to_path_buf();
                let cancel_flag = Arc::clone(cancel_flag);
                scope.spawn(move || {
                    let result =
                        execute_prepared_chain(&chain, &database_path, true, cancel_flag.as_ref());
                    if result.is_err() {
                        cancel_flag.store(true, Ordering::Release);
                    }
                    result
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(result) => result,
                Err(_) => Err(CliError::InvalidArgument(
                    "a multi-chain pool update worker thread panicked".to_string(),
                )),
            })
            .collect()
    })
}

/// The operator spelling of a coordinated outcome that stopped short.
fn coordinated_outcome_text(sync: &crate::report::CoordinatedSync) -> String {
    match &sync.outcome {
        crate::report::CoordinatedOutcome::Complete => "complete".to_string(),
        crate::report::CoordinatedOutcome::Cancelled => "cancelled".to_string(),
        crate::report::CoordinatedOutcome::NoActiveExchanges => "no active exchange".to_string(),
        crate::report::CoordinatedOutcome::StepBudget { steps } => {
            format!("the step budget ({steps} steps) was spent")
        }
        crate::report::CoordinatedOutcome::DiscoveryIncomplete {
            candidates,
            covered_history,
            range_unavailable,
        } => format!(
            "the discovery census is unreconciled ({candidates} factory pool(s) without a \
             committed row; creation history covered: {covered_history}; creation range \
             unavailable: {range_unavailable})"
        ),
    }
}

/// The block an `update` stops at. `--to-block` is absent or names a bare
/// `latest` — both are the head THIS run observes at its start, which needs no
/// read at all; every other form is exact and is resolved here, before the run,
/// so the request's own text still names the run's registry identity.
#[expect(clippy::result_large_err)]
fn requested_stop(to_block: Option<&str>, rpc_url: &str) -> Result<Option<u64>, CliError> {
    match BlockTargetRequest::parse(to_block)? {
        BlockTargetRequest::Default
        | BlockTargetRequest::Explicit(ToBlockSpec::Tag(BlockTag::Latest)) => Ok(None),
        request @ BlockTargetRequest::Explicit(_) => {
            Ok(Some(resolve_block_target(request, rpc_url)?.block))
        }
    }
}

/// `pool reset`.
///
/// The disaster door (ADR-111 D15) for a state no evidence can restore: ONE
/// exchange, named explicitly by its `(chain, name)` pair — the arm has no
/// batch form and no all-exchanges selection. The purge of that exchange's
/// pools, liquidity maps, managed pools, and continuous evidence and the
/// re-seed of the cold-boot substrate a fresh activation writes commit in ONE
/// transaction under the database's exclusive maintenance fence
/// ([`PoolLifecycleWriter`]), which reads back the facts this report renders. A
/// dry run states the per-relation counts and touches nothing.
#[expect(clippy::result_large_err)]
fn reset(
    ctx: &CliContext<'_>,
    chain_selector: &str,
    name: &str,
    dry_run: bool,
) -> Result<PoolReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let resolved = crate::block::resolve_chain_selector(chain_selector)?;
    let chain = i64::try_from(resolved)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {resolved} is out of range")))?;
    let target = {
        let (database, _schema_state) = DegenbotDb::open(&database_path)?;
        let scope = PoolChainScope::chain(&database_path, chain)?;
        database
            .read_pool_chain(&scope, |session| session.exchange_by_name(name))
            .map_err(session_failure)?
    };
    let Some(target) = target else {
        return Err(CliError::UnknownExchange {
            chain_id: chain,
            name: name.to_string(),
        });
    };
    let writer = PoolLifecycleWriter::open(&database_path)?;
    let held = writer.exchange_target(target.id)?;
    if held.chain_id != chain || held.name != name {
        return Err(CliError::UnknownExchange {
            chain_id: chain,
            name: name.to_string(),
        });
    }
    if dry_run {
        let plan = writer.plan(target.id)?;
        return Ok(PoolReport::Reset {
            chain_id: chain,
            exchange_id: target.id,
            name: held.name,
            counts: plan.counts().to_vec(),
            dry_run: true,
            reinit: None,
        });
    }
    let PoolExchangeReset {
        removed,
        facts,
        clear,
    } = writer
        .reset_exchange(target.id, "degenbot pool reset", crate::database::now_ms()?)
        .map_err(reset_failure)?;
    tracing::info!(
        chain_id = chain,
        exchange_id = target.id,
        pool_cursors_remaining = facts.pool_cursors_remaining,
        clear = ?clear,
        "reset pool exchange and re-seeded its configuration substrate"
    );
    Ok(PoolReport::Reset {
        chain_id: chain,
        exchange_id: target.id,
        name: held.name,
        counts: removed,
        dry_run: false,
        reinit: Some(PoolReinit {
            exchange_activated: facts.exchange_activated,
            managers_retained: facts.managers_retained,
            discovery_state_present: facts.discovery_state_present,
            discovery_covered_from_genesis: facts.discovery_covered_from_genesis,
            pool_cursors_remaining: facts.pool_cursors_remaining,
            receipts_remaining: facts.receipts_remaining,
            clear,
        }),
    })
}

/// `pool status`: the probe-backed discovery/liquidity/run status for one
/// chain's pool exchanges (plus orphan registry records).
#[expect(clippy::result_large_err)]
fn status(
    ctx: &CliContext<'_>,
    chain_selector: &str,
    name: Option<&str>,
    json: bool,
) -> Result<PoolReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let resolved = crate::block::resolve_chain_selector(chain_selector)?;
    let chain = i64::try_from(resolved)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {resolved} is out of range")))?;
    let snapshot =
        degenbot_db::read_exchange_status(&database_path, chain, name, crate::database::now_ms()?)
            .map_err(pool_status_failure)?;
    Ok(PoolReport::Status {
        chain_id: chain,
        name_filter: name.map(str::to_string),
        snapshot,
        json,
    })
}

fn pool_status_failure(error: ReadError) -> CliError {
    CliError::from(error)
}

/// The console mapping for a chain-scoped read session's refusal (the one
/// `From<ReadError>` classification): a coordination refusal keeps the
/// substrate's class, and other session faults stay distinct from a decode.
fn session_failure(error: ReadError) -> CliError {
    CliError::from(error)
}

/// The console mapping for the lifecycle capability's refusal: the database's
/// own failure keeps its class, and the coordination refusal keeps the
/// substrate's typed answer.
fn reset_failure(error: PoolResetError) -> CliError {
    match error {
        PoolResetError::Database(error) => CliError::from(error),
        PoolResetError::Coordination(error) => CliError::from(error),
    }
}

/// `pool verify`.
#[expect(clippy::result_large_err)]
fn verify(
    ctx: &CliContext<'_>,
    rpc_url: &str,
    chain_id: i64,
    block_number: u64,
    pool: &str,
    family: PoolFamily,
    pool_manager: Option<&str>,
) -> Result<PoolReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let (computed, target) = {
        let (database, _schema_state) = PoolUpdaterDb::open_read_only(&database_path)?;
        resolve_verify_target(&database, chain_id, pool, family, pool_manager)?
    };
    // The arm verifies a row stored for `chain_id` against the node, so the
    // provider is bound to that chain: an endpoint serving another chain is
    // refused before any on-chain comparison reports phantom divergences.
    let chain = u64::try_from(chain_id).map_err(|_| {
        CliError::InvalidArgument(format!("chain id {chain_id} is not a valid chain"))
    })?;
    // ONE chain-verified provider for the whole arm, on the process-wide
    // shared runtime — the pattern `the pool coordinator` uses for its chunk
    // loop — NOT a fresh runtime + transport built inside `block::block_on`
    // per target family (a per-family, per-verification build with its
    // connection tasks destroyed alongside the ad-hoc runtime is the churn
    // that intermittently surfaces as alloy's
    // `TransportErrorKind::BackendGone`). The construction is lazy (the
    // node is dialed only after the committed row above is resolved), the
    // chain binding still runs exactly once (`for_chain` refuses a
    // foreign-chain endpoint before any comparison), and no retry layer is
    // added: a transport failure surfaces as the typed run failure.
    let divergences = shared_runtime_block_on(async {
        note_verify_provider_build();
        let provider =
            degenbot_rpc::provider::AlloyProvider::for_chain(rpc_url, chain, RPC_MAX_RETRIES)
                .await
                .map_err(|err| CliError::BlockResolution(err.to_string()))?;
        verify_liquidity_map_on_chain(&provider, target, &computed, block_number)
            .await
            .map_err(|err| {
                CliError::PoolUpdate(Box::new(PoolUpdateFailure {
                    error: err,
                    rpc_url: rpc_url.to_string(),
                    chain_id,
                    from_block: Some(block_number),
                    to_block: Some(block_number),
                    resume: None,
                }))
            })
    })??;
    Ok(PoolReport::Verified {
        pool: pool.to_string(),
        family,
        block_number,
        divergences,
    })
}

/// Drive `fut` on the process-wide shared runtime — the `&'static`
/// `degenbot_core::runtime::get_runtime()` singleton the updater cores
/// drive — instead of building a throwaway `Builder` runtime per call.
/// Same nesting constraint as [`crate::block::block_on`]: the arm must not
/// run from inside another runtime.
///
/// # Errors
///
/// [`CliError::RuntimeNested`] when called from inside an existing runtime.
#[expect(clippy::result_large_err)]
pub(crate) fn shared_runtime_block_on<F: Future>(fut: F) -> Result<F::Output, CliError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(CliError::RuntimeNested);
    }
    Ok(get_runtime().block_on(fut))
}

/// The process-lifetime count of `pool verify` transport builds (the
/// `for_chain` site above). The lifecycle contract to pin: ONE build per
/// verify run — zero when the arm fails before the node is needed, and
/// never one per target family.
static VERIFY_PROVIDER_BUILDS: AtomicU64 = AtomicU64::new(0);

fn note_verify_provider_build() {
    VERIFY_PROVIDER_BUILDS.fetch_add(1, Ordering::Relaxed);
}

/// The instrumented transport-build count — a test-visible seam so the
/// one-build-per-run contract is pinnable offline (see the crate's
/// `pool_verify_lifecycle` test).
#[doc(hidden)]
#[must_use]
pub fn verify_provider_build_count() -> u64 {
    VERIFY_PROVIDER_BUILDS.load(Ordering::Relaxed)
}

/// Reset the transport-build counter to zero, returning the previous value.
#[doc(hidden)]
#[must_use]
pub fn reset_verify_provider_build_count() -> u64 {
    VERIFY_PROVIDER_BUILDS.swap(0, Ordering::Relaxed)
}

/// Resolve the verify target and load the pool's committed state + full
/// liquidity map through ONE diagnostic read transaction.
#[expect(clippy::result_large_err)]
fn resolve_verify_target(
    database: &PoolUpdaterDb<'_>,
    chain_id: i64,
    pool: &str,
    family: PoolFamily,
    pool_manager: Option<&str>,
) -> Result<(ComputedLiquidityUpdate, LiquidityMapTarget), CliError> {
    match family {
        PoolFamily::V3 => {
            let address: Address = pool
                .parse()
                .map_err(|_| CliError::InvalidAddress(pool.to_string()))?;
            let key = address.to_checksum(None);
            let computed = database
                .verification(|tx| tx.v3_verification_state(chain_id, &key))?
                .ok_or_else(|| {
                    CliError::InvalidArgument(format!(
                        "v3 pool {key} not found on chain {chain_id}"
                    ))
                })?
                .into_update();
            Ok((computed, LiquidityMapTarget::V3(address)))
        }
        PoolFamily::V4 => {
            let manager = pool_manager.ok_or_else(|| {
                CliError::InvalidArgument(
                    "--pool-manager is required for --family v4 (the PoolManager singleton)."
                        .to_string(),
                )
            })?;
            let manager: Address = manager
                .parse()
                .map_err(|_| CliError::InvalidAddress(manager.to_string()))?;
            let pool_id =
                B256::from_str(pool).map_err(|_| CliError::InvalidAddress(pool.to_string()))?;
            let computed = database
                .for_v4_manager_verification(manager, true)
                .verification(|tx| tx.v4_verification_state(pool, chain_id))?
                .ok_or_else(|| {
                    CliError::InvalidArgument(format!(
                        "v4 pool {pool} not found on chain {chain_id}"
                    ))
                })?
                .into_update();
            Ok((
                computed,
                LiquidityMapTarget::V4 {
                    pool_manager: manager,
                    pool_id,
                },
            ))
        }
    }
}
