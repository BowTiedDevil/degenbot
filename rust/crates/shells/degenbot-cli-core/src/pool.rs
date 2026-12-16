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
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use alloy::primitives::{Address, B256};
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::{PoolChainScope, ReadError};
use degenbot_db::{
    ComputedLiquidityUpdate, DegenbotDb, PoolExchangeReset, PoolLifecycleWriter, PoolResetError,
    PoolUpdaterDb,
};
use degenbot_pool_updater::{verify_liquidity_map_on_chain, RunError, DEFAULT_FOLLOW_POLL_MS};
use degenbot_rpc::liquidity_verifier::LiquidityMapTarget;

use crate::block::{resolve_block_target, BlockTag, BlockTargetRequest, ToBlockSpec};
use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::{CliError, PoolUpdateFailure};
use crate::prompt::{PromptPlan, Prompter};
use crate::report::{PoolReinit, PoolReport};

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
    /// Advance every active exchange's liquidity state.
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
        PromptPlan::None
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
pub(crate) fn execute(
    command: &PoolCommand,
    ctx: &CliContext<'_>,
    _prompter: &dyn Prompter,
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

/// `pool update`.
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
    let database_path = ctx.database_path()?.value;
    let chain_id = ctx.chain_id()?.value;
    let rpc_url = ctx.node_request_uri()?.value;
    // Self-serve registration: every supported exchange pair not found in the
    // DB registers inactive, so the update never depends on prior CREATEs.
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let requested = if follow {
        None
    } else {
        requested_stop(to_block, &rpc_url)?
    };
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    // The thin live-provider wrapper (ADR-068 D5): the CLI owns the transport
    // construction — ONE build per run on the shared runtime — and the driver
    // only injects it. A build failure is the coordinated run's own transport
    // failure report.
    let provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => {
            let error = RunError::from(err);
            return Err(CliError::PoolCoordinated {
                chain_id: chain,
                rpc_url: rpc_url.clone(),
                message: format!(
                    "the run's transport could not be built: {error}{}",
                    crate::coordinated::read_only_state_lines(&database_path, chain)
                ),
            });
        }
        Err(cli_err) => return Err(cli_err),
    };
    let (database, _schema_state) = PoolUpdaterDb::open(&database_path)?;
    let sync = crate::coordinated::run_coordinated_update(
        &database,
        provider,
        chain,
        &rpc_url,
        requested,
        follow,
        POOL_FOLLOW_POLL_INTERVAL,
        &cancel.flag(),
    )?;
    match sync.outcome {
        // A cancel is a terminal outcome the operator asked for, not a failure:
        // the committed batches stay durable and the report says what is left.
        crate::report::CoordinatedOutcome::Cancelled => Ok(PoolReport::UpdatedCoordinated {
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
            Ok(PoolReport::UpdatedCoordinated {
                chain_id: chain,
                sync,
                verified,
            })
        }
    }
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
    match error {
        ReadError::Db(error) => CliError::from(error),
        ReadError::Sync(error) => CliError::Sync(error),
        other => CliError::from(degenbot_db::DbError::Decode(other.to_string())),
    }
}

/// The console mapping for a chain-scoped read session's refusal: the database's
/// own failure keeps its class, and any other refusal is the read surface's.
fn session_failure(error: ReadError) -> CliError {
    match error {
        ReadError::Db(error) => CliError::from(error),
        other => CliError::from(degenbot_db::DbError::Decode(other.to_string())),
    }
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
