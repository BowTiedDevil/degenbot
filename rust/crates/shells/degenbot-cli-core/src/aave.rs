//! The `aave` command arms (ADR-051 D1).
//!
//! - `aave activate` — [`activate_aave_market`] (the one-time market seed).
//! - `aave deactivate` — the `(chain, name)` market read + the
//!   [`deactivate_aave_market`] row flip.
//! - `aave sync` — the foreground continuous driver
//!   ([`crate::aave_sync`]): one market's classified startup, journal-free
//!   catch-up, and per-block following loop over the committed continuous
//!   engine.
//! - `aave update` — the active-market walk over the continuous
//!   [`run_aave_sync`] driver, with the post-run zero-balance
//!   cleanup and the opt-in completion backup. The arm takes no fence of its
//!   own: the driver's projection fence is that advisory path, so a nested
//!   acquisition would refuse itself.
//! - `aave position show` — the market/user scalar row reads over the
//!   `degenbot-db::aave` read surface.
//! - `aave reset` — the market-scoped purge and the cold-boot substrate
//!   re-seed committed in ONE transaction through the market-reset capability
//!   (which owns the exclusive global maintenance fence, so no reader, preview,
//!   or run is active while it writes), so the NEXT update run takes the
//!   cold-boot path an empty database takes.
//! - `aave digest` — one market's completed-market record: per-table row
//!   counts + digests over the market tables, rendered as the manifest
//!   JSON a drive pins.

use std::num::NonZeroU64;

use alloy::primitives::{address, Address};
use degenbot_aave::verify::{
    acquire_verification_truth_at, compare_verification_truth, load_verification_truth_rows,
};
use degenbot_aave::{
    activate_aave_market, deactivate_aave_market, reset_aave_market, MarketReset, RunError,
};
use degenbot_db::sync::SyncError;
use degenbot_db::{
    ops, parse_completed_market_manifest, AavePositionLookup, AaveUpdaterDb, BackupGuard,
    CompletedMarketDrive, CompletedMarketManifest, DbError,
};
use degenbot_rpc::provider::AlloyProvider;

use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::CliError;
use crate::prompt::{PromptPlan, Prompter};
use crate::report::{AavePositionLine, AaveReinit, AaveReport, DeactivateOutcome};

/// The RPC retry budget the update and sync arms' per-run transport builds use
/// (mirrors `crate::pool`'s budget).
pub(crate) const RPC_MAX_RETRIES: u32 = 5;

/// An Aave V3 deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AaveDeployment {
    pub chain_id: u64,
    pub chain_label: &'static str,
    /// The on-chain `getMarketId()` return — the name the auto-registration
    /// seam keys the bare inactive row on (and `aave activate` resolves via
    /// RPC; the two must match for the completion path to reuse the row).
    pub market_name: &'static str,
    pub pool_address_provider: Address,
    pub gho_token_address: Address,
}

/// The shipped Aave V3 deployments (Ethereum mainnet only).
pub const AAVE_DEPLOYMENTS: &[AaveDeployment] = &[AaveDeployment {
    chain_id: 1,
    chain_label: "Ethereum",
    market_name: "Aave Ethereum Market",
    pool_address_provider: address!("2f39d218133AFaB8F2B819B1066c7E434Ad94E9e"),
    gho_token_address: address!("40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f"),
}];

/// The `aave` command group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AaveCommand {
    Activate {
        chain_id: u64,
    },
    Deactivate {
        chain_id: u64,
        /// The `aave_v3_markets.name` to flip.
        market_name: String,
    },
    Digest {
        chain_id: u64,
        /// The `aave_v3_markets.name` to digest; `None` resolves the
        /// chain's only registered market.
        market_name: Option<String>,
        /// A previous completed-market record whose `market.drive` block is
        /// carried into the output verbatim (the drive facts are the
        /// drive's own bookkeeping, not DB state).
        drive_manifest: Option<std::path::PathBuf>,
    },
    Sync {
        chain_id: u64,
        /// The `aave_v3_markets.name` narrowing the run's scope; `None` covers
        /// every active market on the chain.
        market_name: Option<String>,
        /// The catch-up chunk width, in blocks.
        chunk_size: u64,
        /// The widest block range a single `eth_getLogs` request may span.
        max_block_range: u64,
        /// The block cadence a checkpoint is captured at.
        checkpoint_cadence: u64,
        /// The most unfinalized blocks one candidate block may leave above the
        /// observed finalized watermark.
        max_unfinalized_blocks: u64,
        /// The most recovery-evidence storage, in bytes, one market may retain.
        max_evidence_bytes: u64,
        /// The per-block touched-position verify.
        verify_chunk: bool,
        /// The market-wide interval verify.
        verify_all: bool,
        /// The interval for the market-wide gate.
        verify_all_interval: u64,
    },
    Update {
        chain_id: u64,
        /// The `aave_v3_markets.name` narrowing the run's scope; `None` covers
        /// every active market on the chain.
        market_name: Option<String>,
        /// Max blocks per chunk before committing.
        chunk_size: u64,
        /// The widest block range a single `eth_getLogs` request may
        /// span (independent of `chunk_size`).
        max_block_range: u64,
        /// The raw `--to-block` identifier; `None` when the operator supplied
        /// none, which selects the finalized-bounded default target.
        to_block: Option<String>,
        /// The per-chunk touched-position verify.
        verify_chunk: bool,
        /// The market-wide interval + completion verify.
        verify_all: bool,
        /// The interval for the market-wide gate.
        verify_all_interval: u64,
        /// Stop after the first committed chunk.
        stop_after_one_chunk: bool,
        /// Preview only (skips the Rust call entirely).
        dry_run: bool,
        /// Back up the DB once per market at the end of the run.
        enable_backup: bool,
    },
    Reset {
        chain_id: u64,
        /// The `aave_v3_markets.name` to reset; `None` resolves the chain's
        /// only registered market.
        market_name: Option<String>,
        /// Preview the purge's per-relation counts and re-init without writing.
        dry_run: bool,
    },
    PositionShow {
        address: String,
        market: String,
        chain_id: u64,
    },
    /// Verify the market's committed positions against on-chain truth
    /// (read-only; the sibling of `pool verify`, ADR-111 D13/Q31).
    Verify {
        chain_id: u64,
        /// The `aave_v3_markets.name` to verify.
        market_name: String,
        /// The block to read chain truth at; `None` verifies at the market's
        /// committed cursor.
        block_number: Option<u64>,
    },
}

impl AaveCommand {
    /// No aave arm prompts.
    #[must_use]
    pub const fn prompt_plan(&self, _ctx: &CliContext<'_>) -> PromptPlan {
        PromptPlan::None
    }
}

/// Resolve the Aave V3 deployment for `chain_id`.
///
/// # Errors
///
/// [`CliError::UnknownDeployment`] when the chain has no shipped deployment.
#[expect(clippy::result_large_err)]
pub fn resolve_aave_deployment(chain_id: u64) -> Result<&'static AaveDeployment, CliError> {
    AAVE_DEPLOYMENTS
        .iter()
        .find(|d| d.chain_id == chain_id)
        .ok_or_else(|| CliError::UnknownDeployment {
            chain_id,
            name: "ethereum_aave_v3".to_string(),
        })
}

/// Execute an `aave` command.
///
/// # Errors
///
/// [`CliError::UnknownDeployment`] / [`CliError::InvalidAddress`] /
/// [`CliError::InvalidArgument`] for bad inputs, [`CliError::Config`] for an
/// unresolved driver-domain value, [`CliError::NoActiveAaveMarkets`] when
/// `aave update` finds nothing, and [`CliError::AaveUpdate`] for a core
/// failure.
#[expect(clippy::result_large_err)]
pub(crate) fn execute(
    command: &AaveCommand,
    ctx: &CliContext<'_>,
    _prompter: &dyn Prompter,
    cancel: &CancelHandle,
) -> Result<AaveReport, CliError> {
    match command {
        AaveCommand::Activate { chain_id } => activate(ctx, *chain_id),
        AaveCommand::Deactivate {
            chain_id,
            market_name,
        } => deactivate(ctx, *chain_id, market_name),
        AaveCommand::Digest {
            chain_id,
            market_name,
            drive_manifest,
        } => digest(
            ctx,
            *chain_id,
            market_name.as_deref(),
            drive_manifest.as_deref(),
        ),
        AaveCommand::Sync {
            chain_id,
            market_name,
            chunk_size,
            max_block_range,
            checkpoint_cadence,
            max_unfinalized_blocks,
            max_evidence_bytes,
            verify_chunk,
            verify_all,
            verify_all_interval,
        } => crate::aave_sync::run_markets(
            ctx,
            cancel,
            *chain_id,
            market_name.as_deref(),
            crate::aave_sync::Policy::Sync,
            &crate::aave_sync::RunArgs {
                chunk_size: *chunk_size,
                max_block_range: *max_block_range,
                checkpoint_cadence: *checkpoint_cadence,
                max_unfinalized_blocks: *max_unfinalized_blocks,
                max_evidence_bytes: *max_evidence_bytes,
                verify_chunk: *verify_chunk,
                verify_all: *verify_all,
                verify_all_interval: *verify_all_interval,
                to_block: None,
                one_chunk: false,
                dry_run: false,
                backup: false,
            },
        ),
        AaveCommand::Update {
            chain_id,
            market_name,
            chunk_size,
            max_block_range,
            to_block,
            verify_chunk,
            verify_all,
            verify_all_interval,
            stop_after_one_chunk,
            dry_run,
            enable_backup,
        } => crate::aave_sync::run_markets(
            ctx,
            cancel,
            *chain_id,
            market_name.as_deref(),
            crate::aave_sync::Policy::Update,
            &crate::aave_sync::RunArgs {
                chunk_size: *chunk_size,
                max_block_range: *max_block_range,
                checkpoint_cadence: crate::block::DEFAULT_CHECKPOINT_CADENCE,
                max_unfinalized_blocks: crate::block::DEFAULT_MAX_UNFINALIZED_BLOCKS,
                max_evidence_bytes: crate::block::DEFAULT_MAX_EVIDENCE_BYTES,
                verify_chunk: *verify_chunk,
                verify_all: *verify_all,
                verify_all_interval: *verify_all_interval,
                to_block: to_block.as_deref(),
                one_chunk: *stop_after_one_chunk,
                dry_run: *dry_run,
                backup: *enable_backup,
            },
        ),
        AaveCommand::Reset {
            chain_id,
            market_name,
            dry_run,
        } => reset(ctx, cancel, *chain_id, market_name.as_deref(), *dry_run),
        AaveCommand::PositionShow {
            address,
            market,
            chain_id,
        } => position_show(ctx, address, market, *chain_id),
        AaveCommand::Verify {
            chain_id,
            market_name,
            block_number,
        } => verify(ctx, *chain_id, market_name, *block_number),
    }
}

/// `aave activate`.
#[expect(clippy::result_large_err)]
fn activate(ctx: &CliContext<'_>, chain_id: u64) -> Result<AaveReport, CliError> {
    let deployment = resolve_aave_deployment(chain_id)?;
    let database_path = ctx.database_path()?.value;
    let rpc_url = ctx.node_request_uri_for(chain_id)?.value;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    // The thin live-provider wrapper (ADR-068 D5): one build per activation on
    // the shared runtime, and the core only injects it. Mirrors the update
    // arm's per-market build below.
    let result = match crate::pool::shared_runtime_block_on(async {
        AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => activate_aave_market(
            &database_path,
            chain,
            &deployment.pool_address_provider.to_checksum(None),
            &deployment.gho_token_address.to_checksum(None),
            &provider,
        ),
        Ok(Err(err)) => Err(RunError::from(err)),
        Err(cli_err) => return Err(cli_err),
    }
    .map_err(CliError::AaveUpdate)?;
    tracing::info!(
        chain_id,
        market_id = result.market_id,
        "activated Aave V3 market"
    );
    Ok(AaveReport::Activated {
        chain_id,
        chain_label: deployment.chain_label,
        market_id: result.market_id,
        market_name: result.market_name,
        created: result.created,
    })
}

/// `aave deactivate`.
#[expect(clippy::result_large_err)]
fn deactivate(
    ctx: &CliContext<'_>,
    chain_id: u64,
    market_name: &str,
) -> Result<AaveReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let market = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        handle.market(chain, market_name)?
    };
    let Some(market) = market else {
        return Ok(AaveReport::Deactivated {
            chain_id,
            market_id: None,
            outcome: DeactivateOutcome::NoEntry,
        });
    };
    if !market.active {
        return Ok(AaveReport::Deactivated {
            chain_id,
            market_id: Some(market.id),
            outcome: DeactivateOutcome::AlreadyDeactivated,
        });
    }
    deactivate_aave_market(&database_path, market.id).map_err(CliError::AaveUpdate)?;
    tracing::info!(
        chain_id,
        market_id = market.id,
        "deactivated Aave V3 market"
    );
    Ok(AaveReport::Deactivated {
        chain_id,
        market_id: Some(market.id),
        outcome: DeactivateOutcome::Deactivated,
    })
}

/// `aave digest`.
#[expect(clippy::result_large_err)]
fn digest(
    ctx: &CliContext<'_>,
    chain_id: u64,
    market_name: Option<&str>,
    drive_manifest: Option<&std::path::Path>,
) -> Result<AaveReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let drive = drive_manifest.map(carried_drive).transpose()?;
    let digest = {
        // The read handle locks down at open (`query_only=on`), and the
        // digest's ten table reads run in the one snapshot the door opens: the
        // arm observes the DB, it never writes it.
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        handle.market_digest(chain, market_name)?
    };
    Ok(AaveReport::Digest {
        manifest: CompletedMarketManifest { digest, drive },
    })
}

/// Parse a previous completed-market record with the typed reader and carry
/// its `market.drive` block — the one content the record has that the DB
/// cannot yield.
///
/// The record must be one this writer emitted (the serialization stamp is
/// the version discriminant) and must carry a drive block; a record without
/// one has nothing to carry.
#[expect(clippy::result_large_err)]
fn carried_drive(path: &std::path::Path) -> Result<CompletedMarketDrive, CliError> {
    let raw = std::fs::read_to_string(path).map_err(CliError::Io)?;
    let manifest = parse_completed_market_manifest(&raw)
        .map_err(|error| CliError::InvalidArgument(format!("{}: {error}", path.display())))?;
    manifest.drive.ok_or_else(|| {
        CliError::InvalidArgument(format!("{} carries no market.drive block", path.display()))
    })
}

/// The `--verify-all-interval` block count as the non-zero type the run's policy
/// states.
///
/// # Errors
///
/// [`CliError::InvalidArgument`] naming the flag: zero would disable the
/// market-wide gate for a whole run while reading like a cadence.
#[expect(clippy::result_large_err)]
pub(crate) fn verify_all_interval(blocks: u64) -> Result<NonZeroU64, CliError> {
    NonZeroU64::new(blocks).ok_or_else(|| {
        CliError::InvalidArgument("--verify-all-interval must be at least one block".to_string())
    })
}

/// `aave verify` — the read-only, ad-hoc sibling of `pool verify` (ADR-111
/// D13/Q31): the market's committed positions compared against chain truth at
/// `--block` (default: the market's committed cursor).
///
/// The arm opens the database read-only, writes nothing, and reports GREEN or
/// the named divergences; the acquisition phase issues the chain reads AFTER the
/// diagnostic handle has released its one read transaction, so no snapshot and
/// no connection is pinned across an RPC.
///
/// # Errors
///
/// [`CliError::InvalidArgument`] for an unresolved chain id or a market with no
/// committed block and no `--block`, [`CliError::BlockResolution`] when the
/// endpoint serves another chain (the run-scoped binding refuses before any
/// comparison could report phantom divergences), and [`CliError::AaveUpdate`]
/// for a chain-read or evidence failure.
#[expect(clippy::result_large_err)]
fn verify(
    ctx: &CliContext<'_>,
    chain_id: u64,
    market_name: &str,
    block_number: Option<u64>,
) -> Result<AaveReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let (market_id, committed_block) = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        let Some(market) = handle.market(chain, market_name)? else {
            return Ok(AaveReport::VerifyNoMarket {
                market: market_name.to_string(),
                chain_id,
            });
        };
        (market.id, market.last_update_block)
    };
    let block_number = match (block_number, committed_block) {
        (Some(block), _) => block,
        (None, Some(cursor)) => u64::try_from(cursor).map_err(|_| {
            CliError::InvalidArgument(format!(
                "market {market_name} on chain {chain_id} states block {cursor}, which is not a \
                 valid height"
            ))
        })?,
        (None, None) => {
            return Err(CliError::InvalidArgument(format!(
                "market {market_name} on chain {chain_id} has never committed a block: pass \
                 --block to name the block to verify against"
            )))
        }
    };
    let rows = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        handle.verification(|tx| load_verification_truth_rows(tx, market_id, chain, None))?
    };
    let rpc_url = ctx.node_request_uri_for(chain_id)?.value;
    let divergences = crate::pool::shared_runtime_block_on(async {
        let provider = AlloyProvider::for_chain(&rpc_url, chain_id, RPC_MAX_RETRIES)
            .await
            .map_err(|err| CliError::BlockResolution(err.to_string()))?;
        let truth = acquire_verification_truth_at(&provider, chain_id, block_number, &rows)
            .await
            .map_err(CliError::AaveUpdate)?;
        Ok::<_, CliError>(compare_verification_truth(&rows, &truth, block_number))
    })??;
    Ok(AaveReport::Verified {
        chain_id,
        market_id,
        market_name: market_name.to_string(),
        block_number,
        positions: rows.position_count(),
        stk_aave: rows.stk_aave_count(),
        gho_discount: rows.gho_discount_count(),
        divergences,
    })
}

/// `aave reset`.
///
/// Resolves the market by name, defaulting to the shipped deployment's market
/// when none is given; reads and prints the purge's per-relation counts as the
/// plan, then — under the database's exclusive maintenance fence — purges the
/// market and re-seeds its cold-boot substrate in ONE transaction
/// ([`reset_aave_market`]): the
/// purge and the activate seam's completion commit together, so nothing can
/// land between them. The report renders the facts that transaction read back.
/// No update run here: the command returns in seconds, and the next
/// `aave update` takes the cold-boot path from the stamped cursor.
#[expect(clippy::result_large_err)]
fn reset(
    ctx: &CliContext<'_>,
    _cancel: &CancelHandle,
    chain_id: u64,
    market_name: Option<&str>,
    dry_run: bool,
) -> Result<AaveReport, CliError> {
    let database_path = ctx.database_path()?.value;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    // The re-init completes the purged row through the shipped deployment's
    // substrate (the address provider + GHO constants), so the chain must be
    // one the deployment table names — the same precondition `aave
    // activate` has.
    let deployment = resolve_aave_deployment(chain_id)?;
    // The plan is read first and reported, so the operator sees the blast radius
    // before the purge: one door answers the market row and the counts a purge of
    // THAT market would remove, in one snapshot.
    let plan = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        // No name given: the chain's shipped deployment names the market.
        let name = market_name.unwrap_or(deployment.market_name);
        handle.purge_plan(chain, name)?
    };
    let Some(plan) = plan else {
        let requested =
            market_name.map_or_else(|| deployment.market_name.to_string(), ToString::to_string);
        return Err(CliError::UnknownAaveMarket {
            chain_id,
            market_name: requested,
        });
    };
    let market = plan.market().clone();
    let counts = plan.counts().to_vec();
    for count in &counts {
        tracing::info!(
            chain_id,
            market_id = market.id,
            table = count.table,
            rows = count.rows,
            dry_run,
            "aave reset plan"
        );
    }
    if dry_run {
        return Ok(AaveReport::Reset {
            chain_id,
            market_id: market.id,
            market_name: market.name,
            counts,
            dry_run: true,
            reinit: None,
        });
    }

    // The module's activation RPC needs a live transport; the shipped
    // deployment constants supply the two addresses it reads (the on-chain
    // market name + the GHO token's metadata). The build is the same thin
    // provider wrapper the activate and update arms use.
    let rpc_url = ctx.node_request_uri_for(chain_id)?.value;
    let provider = match crate::pool::shared_runtime_block_on(async {
        AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => return Err(CliError::AaveUpdate(RunError::from(err))),
        Err(cli_err) => return Err(cli_err),
    };

    // ONE capability + ONE transaction: it takes the exclusive global
    // maintenance fence, purges the market and re-seeds its cold-boot substrate
    // on one transaction — the rewind block is the shipped
    // deployment's bootstrap block, where `aave activate` stamps a fresh
    // market — and returns the facts it read back from it. A single commit is
    // what removes the old kill-between-transactions window; a failure drops
    // the transaction and the database stays byte-identical. The counts are
    // read on this transaction ahead of the write, so they are the rows the
    // purge removes. Both fences are released when the capability returns.
    let MarketReset {
        removed,
        facts,
        clear,
    } = reset_aave_market(
        &database_path,
        market.id,
        &deployment.pool_address_provider.to_checksum(None),
        &deployment.gho_token_address.to_checksum(None),
        &provider,
    )
    .map_err(|error| map_market_run_error(error, market.id, None))?;
    let last_update_block = facts
        .last_update_block
        .map(|block| {
            i64::try_from(block).map_err(|_| {
                CliError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "reset Aave market last_update_block {block} does not fit a signed 64-bit column"
                    ),
                ))
            })
        })
        .transpose()?;
    tracing::info!(
        chain_id,
        market_id = market.id,
        cursor = ?facts.last_update_block,
        clear = ?clear,
        "reset Aave V3 market and re-stamped the cold-boot substrate"
    );
    Ok(AaveReport::Reset {
        chain_id,
        market_id: market.id,
        market_name: market.name,
        counts: removed,
        dry_run: false,
        reinit: Some(AaveReinit {
            market_activated: facts.market_activated,
            contract_row_present: facts.contract_row_present,
            last_update_block,
            clear,
        }),
    })
}

/// The Aave run's CLI face.
///
/// The driver resolves its own target, so a target refusal arrives wrapped here
/// and keeps the console's typed target arm (its variant, message, and exit
/// code) rather than becoming an opaque core failure. A held fence — a run's
/// projection fence for the update arm, or the exclusive global maintenance
/// fence for the reset arm — is the operator-facing mid-update refusal, named
/// with this market and the held lock path. `request` is the update arm's
/// current raw target text (the reset arm has none): an ineligible repeat names
/// the request THIS invocation made, not the older one the record still holds.
pub(crate) fn map_market_run_error(
    err: RunError,
    market_id: i64,
    request: Option<&str>,
) -> CliError {
    match err {
        RunError::Sync(SyncError::MarketHeld { lock_path, .. })
        | RunError::Db(DbError::MaintenanceHeld { lock_path }) => CliError::AaveMarketMidUpdate {
            market_id,
            lock_path,
        },
        RunError::Sync(SyncError::OperatorActionPending {
            projection,
            pending,
        }) => CliError::OperatorActionPending {
            projection,
            pending,
            request: request.map(ToString::to_string),
        },
        RunError::Sync(
            error @ (SyncError::ClearRequired { .. }
            | SyncError::FenceCompromised { .. }
            | SyncError::StaleWriter { .. }
            | SyncError::RecordChanged { .. }),
        ) => CliError::from(error),
        other => CliError::AaveUpdate(other),
    }
}

/// Delete the market's zero-balance collateral + debt rows through the write
/// handle's own one-transaction sweep.
#[expect(clippy::result_large_err)]
pub(crate) fn cleanup_zero_balance_positions(
    database_path: &std::path::Path,
    market_id: i64,
) -> Result<(), CliError> {
    let (db, _state) = AaveUpdaterDb::open(database_path)?;
    db.cleanup_zero_balance_positions(market_id)?;
    Ok(())
}

/// The `<stem>-<to_block>.db.bak` sibling the completion backup writes.
#[expect(clippy::result_large_err)]
pub(crate) fn backup_for_block(
    database_path: &std::path::Path,
    to_block: u64,
) -> Result<std::path::PathBuf, CliError> {
    let stem = database_path
        .file_stem()
        .map_or_default(|s| s.to_string_lossy().into_owned());
    let mut backup = database_path.to_path_buf();
    backup.set_file_name(format!("{stem}-{to_block}.db.bak"));
    ops::backup_database(&BackupGuard::acquire(database_path)?, &backup, &mut |_| {
        true
    })?;
    Ok(backup)
}

/// `aave position show`.
#[expect(clippy::result_large_err)]
fn position_show(
    ctx: &CliContext<'_>,
    raw_address: &str,
    market: &str,
    chain_id: u64,
) -> Result<AaveReport, CliError> {
    let address: Address = raw_address
        .parse()
        .map_err(|_| CliError::InvalidAddress(raw_address.to_string()))?;
    let user_address = address.to_checksum(None);
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let database_path = ctx.database_path()?.value;
    // One read-only handle answers the whole lookup: the market, the account, and
    // the account's positions are one snapshot, so a report cannot pair a user row
    // with another instant's balances.
    let lookup = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        handle.account_positions(chain, market, &user_address)?
    };
    let positions = match lookup {
        AavePositionLookup::NoMarket => {
            return Ok(AaveReport::PositionNoMarket {
                market: market.to_string(),
                chain_id,
            })
        }
        AavePositionLookup::NoAccount => {
            return Ok(AaveReport::PositionNoUser {
                user_address,
                market: market.to_string(),
                chain_id,
            })
        }
        AavePositionLookup::Account(positions) => positions,
    };
    let collateral = positions
        .collateral()
        .iter()
        .map(|position| position_line(position.underlying_symbol.as_deref(), position.balance))
        .collect();
    let debt = positions
        .debt()
        .iter()
        .map(|position| position_line(position.underlying_symbol.as_deref(), position.balance))
        .collect();
    Ok(AaveReport::Position {
        user_address,
        market: market.to_string(),
        chain_id,
        collateral,
        debt,
    })
}

/// The console's line for one position row: the underlying token's symbol, or
/// `Unknown` when the row carries none.
fn position_line(symbol: Option<&str>, balance: alloy::primitives::U256) -> AavePositionLine {
    AavePositionLine {
        symbol: symbol.unwrap_or("Unknown").to_string(),
        balance,
    }
}

#[cfg(test)]
mod tests {
    //! The update arm's pure decisions: the finished-run classification and the
    //! run-error taxonomy. Both are the seams the carded regressions pin; the
    //! chain-touching half lives in `tests/aave_arms.rs`.

    use super::*;
    use crate::ExitCode;

    #[test]
    fn a_held_projection_fence_is_the_named_mid_update_refusal() {
        let held = map_market_run_error(
            RunError::Sync(SyncError::MarketHeld {
                projection: "aave-market:7".to_string(),
                lock_path: "/tmp/degenbot.db.aave-market-7.lock".to_string(),
            }),
            7,
            None,
        );
        assert!(
            matches!(
                held,
                CliError::AaveMarketMidUpdate {
                    market_id: 7,
                    ref lock_path,
                } if lock_path == "/tmp/degenbot.db.aave-market-7.lock"
            ),
            "got {held:?}"
        );
        assert_eq!(
            ExitCode::from(&held),
            ExitCode::TempFail,
            "a held fence is the retryable refusal"
        );
    }

    #[test]
    fn any_other_coordination_refusal_stays_the_wrapped_core_failure() {
        let other = map_market_run_error(
            RunError::Sync(SyncError::Refused {
                projection: "aave-market:7".to_string(),
                refusal: degenbot_db::sync::ChunkRefusal::ResetRequired,
            }),
            7,
            None,
        );
        assert!(matches!(other, CliError::AaveUpdate(_)), "got {other:?}");
    }
}
