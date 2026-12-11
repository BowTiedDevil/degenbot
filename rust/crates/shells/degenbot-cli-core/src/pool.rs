//! The `pool` command arms (ADR-051 D1).
//!
//! - `pool update` — the chunk-loop hand-off to
//!   [`run_pool_update`](degenbot_pool_updater::run_pool_update), with the
//!   `--chunk` / `--to-block` / `--verify-all` / `--verify-all-interval` flags
//!   1:1. The per-chunk on-chain-truth gate is not a flag: every chunk is
//!   verified before its persist commits. Progress stays a no-op sink here
//!   (ADR-051 D9: the bin paints it); a cooperative cancel returns a friendly
//!   cancelled report (exit 0).
//! - `pool sync` — the same unified engine under its unbounded stopping
//!   policy: catch up to the finalized baseline, then follow the observed head
//!   one block at a time until interrupted (ADR-111 D1/D4).
//! - `pool reset` — the disaster door (ADR-111 D15): ONE exchange named
//!   explicitly by `--chain`/`--name`, purged and re-seeded in one transaction
//!   under the exclusive maintenance fence, with a `--dry-run` purge plan.
//! - `pool verify` — the read-only, ad-hoc sibling: fetch the COMMITTED
//!   liquidity map, compare against on-chain truth at `--block`, and render
//!   GREEN / the named divergence list.

use std::future::Future;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_core::runtime::get_runtime;
use degenbot_db::read_session::{PoolChainScope, ReadError};
use degenbot_db::sync::{RunStop, StoppingPolicy, TerminalDisposition};
use degenbot_db::{
    ComputedLiquidityUpdate, DegenbotDb, PoolExchangeReset, PoolLifecycleWriter, PoolResetError,
    PoolUpdaterDb,
};
use degenbot_pool_updater::{
    run_pool_bootstrap, run_pool_sync, verify_liquidity_map_on_chain, BootstrapBatch,
    BootstrapError, BootstrapSink, BootstrapStop, NoProgress, PoolBootstrapSpec, PoolSyncError,
    PoolSyncReport, PoolSyncSpec, RunError,
};
use degenbot_rpc::liquidity_verifier::LiquidityMapTarget;

use crate::block::{resolve_block_target, BlockTag, BlockTargetRequest, ToBlockSpec};
use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::{CliError, ExchangeResumeState, PoolUpdateFailure};
use crate::prompt::{PromptPlan, Prompter};
use crate::report::{PoolBootstrapExchange, PoolReinit, PoolReport};

/// The RPC retry budget the verify arm's spot reads use.
const RPC_MAX_RETRIES: u32 = 5;

/// The pools one `pool bootstrap` batch commits when `--batch-size` names none:
/// the driver's own default, and the width its Multicall3 state reads already
/// chunk at (one read wave, one write transaction).
pub const DEFAULT_BOOTSTRAP_BATCH_SIZE: usize = degenbot_pool_updater::BOOTSTRAP_BATCH_SIZE;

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
    /// Advance every active exchange's liquidity state to `to_block`.
    Update {
        /// Max blocks per chunk before committing.
        chunk_size: u64,
        /// The widest block range a single `eth_getLogs` request may
        /// span (independent of `chunk_size`).
        max_block_range: u64,
        /// The raw `--to-block` identifier (tag / tag:offset / integer);
        /// `None` when the operator supplied none, which selects the
        /// finalized-bounded default target.
        to_block: Option<String>,
        /// Run the pre-commit market-wide verification at the interval + completion.
        verify_all: bool,
        /// The block interval for the `--verify-all` gate.
        verify_all_interval: u64,
    },
    /// Follow the activated exchanges' liquidity state until interrupted.
    Sync {
        /// Max blocks per chunk before committing.
        chunk_size: u64,
        /// The widest block range a single `eth_getLogs` request may span.
        max_block_range: u64,
        /// Capture a checkpoint every this many followed blocks.
        checkpoint_cadence: u64,
        /// Run the pre-commit market-wide verification at the interval + completion.
        verify_all: bool,
        /// The block interval for the `--verify-all` gate.
        verify_all_interval: u64,
    },
    /// Populate every enumerable exchange from a factory SNAPSHOT: enumerate
    /// its pools and read each pool's state at the pinned block, committing them
    /// as synthesized chunks under the existing marker contract. Never issues
    /// `eth_getLogs` — the pool set is an enumeration read and the maps are read
    /// at the block, not accumulated from deltas.
    Bootstrap {
        /// The pools ONE transaction commits, summed across every exchange the run
        /// holds.
        batch_size: usize,
        /// The raw `--block` identifier the snapshot pins (a tag, a tag with an
        /// offset, or a block number); `None` — the absent flag or a bare
        /// `latest` — is the block the run observes when it starts.
        block: Option<String>,
        /// Stop after committing this many batches (a batch boundary, never a
        /// partial batch).
        max_batches: Option<usize>,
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
/// an unresolved driver-domain value, and [`CliError::PoolUpdate`] for a core
/// failure.
pub(crate) fn execute(
    command: &PoolCommand,
    ctx: &CliContext<'_>,
    _prompter: &dyn Prompter,
    cancel: &CancelHandle,
) -> Result<PoolReport, CliError> {
    match command {
        PoolCommand::Update {
            chunk_size,
            max_block_range,
            to_block,
            verify_all,
            verify_all_interval,
        } => update(
            ctx,
            cancel,
            *chunk_size,
            *max_block_range,
            to_block.as_deref(),
            *verify_all,
            *verify_all_interval,
        ),
        PoolCommand::Sync {
            chunk_size,
            max_block_range,
            checkpoint_cadence,
            verify_all,
            verify_all_interval,
        } => sync(
            ctx,
            cancel,
            *chunk_size,
            *max_block_range,
            *checkpoint_cadence,
            *verify_all,
            *verify_all_interval,
        ),
        PoolCommand::Bootstrap {
            batch_size,
            block,
            max_batches,
        } => bootstrap(ctx, cancel, *batch_size, block.as_deref(), *max_batches),
        PoolCommand::Reset {
            chain,
            name,
            dry_run,
        } => reset(ctx, chain, name, *dry_run),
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
    chunk_size: u64,
    max_block_range: u64,
    to_block: Option<&str>,
    verify_all: bool,
    verify_all_interval: u64,
) -> Result<PoolReport, CliError> {
    for (flag, width) in [
        ("--chunk", chunk_size),
        ("--max-block-range", max_block_range),
    ] {
        if width == 0 {
            return Err(CliError::InvalidArgument(format!(
                "{flag} must be at least one block"
            )));
        }
    }
    let database_path = ctx.database_path()?.value;
    let chain_id = ctx.chain_id()?.value;
    let rpc_url = ctx.node_request_uri()?.value;
    // Self-serve registration: every supported exchange pair not found in the
    // DB registers inactive, so the update never depends on prior CREATEs.
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let requested = requested_stop(to_block, &rpc_url)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    // The pre-run resume snapshot, for the failure line's requested-range
    // bound: it mirrors the core's own `initial_start_block` (the minimum
    // `last_update_block + 1` across the active exchanges). Read-only, so a
    // failed diagnostic read must not fail the run — and it must not become an
    // empty cursor set either: the start block stays unknown and the failure
    // line says so.
    let cursors = read_exchange_cursors(database_path.as_path(), chain);
    let from_block = cursors
        .as_ref()
        .ok()
        .map(|rows| initial_run_start_block(rows, requested.unwrap_or_default()));
    // The thin live-provider wrapper (ADR-068 D5): the CLI owns the transport
    // construction — ONE build per run on the shared runtime — and the driver
    // only injects it. A build failure flows through the SAME
    // [`PoolUpdateFailure`] report as a mid-run failure (endpoint + chain +
    // the committed resume cursors), since it IS the run's transport dying.
    let provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => {
            return Err(pool_failure(
                PoolSyncError::from(RunError::from(err)),
                &rpc_url,
                chain,
                from_block,
                requested,
                &database_path,
            ))
        }
        Err(cli_err) => return Err(cli_err),
    };
    // The policy is DATA on the one engine: `update` stops at the block it names
    // and `sync` follows, and the run resolves that stop ONCE against the head it
    // observes at its start (ADR-111 D1/D4).
    let spec = PoolSyncSpec {
        chain_id: chain,
        stopping: requested.map_or_else(StoppingPolicy::update_now, StoppingPolicy::update_at),
        chunk_size,
        max_block_range,
        max_chunks: None,
        verify_all_interval: if verify_all {
            Some(verify_all_interval)
        } else {
            None
        },
        verify_all_at_completion: verify_all,
        cancel: cancel.flag(),
        progress: Arc::new(NoProgress),
        provider,
        now_ms: crate::database::now_ms()?,
        poll_ms: 0,
        checkpoint_cadence: 0,
    };
    let (database, _schema_state) = PoolUpdaterDb::open(&database_path)?;
    match run_pool_sync(&database, spec) {
        Ok(report) => {
            // The durable trust mark the run left behind (ADR-111 D13/Q16): the
            // first pass over an inherited map is what makes a previously
            // backfilled database trustworthy, and the operator sees it here.
            let verified = database.trust_mark(chain)?;
            let stop = RunStop::of(report.outcome);
            Ok(pool_update_report(report, stop, verified))
        }
        Err(error) => Err(match error {
            PoolSyncError::Target(error) => CliError::from(error),
            other => pool_failure(
                other,
                &rpc_url,
                chain,
                from_block,
                requested,
                &database_path,
            ),
        }),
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

/// The operator-facing failure for a refused or failed run: the endpoint, the
/// chain, the requested range, and the post-failure resume snapshot of every
/// exchange's committed cursor (read-only — the committed chunks stay durable
/// and a rerun resumes from exactly these).
fn pool_failure(
    error: PoolSyncError,
    rpc_url: &str,
    chain_id: i64,
    from_block: Option<u64>,
    to_block: Option<u64>,
    database_path: &Path,
) -> CliError {
    CliError::PoolUpdate(Box::new(PoolUpdateFailure {
        error,
        rpc_url: rpc_url.to_string(),
        chain_id,
        from_block,
        to_block,
        resume: read_exchange_cursors(database_path, chain_id).ok(),
    }))
}

/// The operator-facing report for a finished run: a run the operator's own
/// cancel stopped renders its committed progress as a SUCCESS (exit 0 —
/// [`ExitCode::Success`](crate::ExitCode::Success)) rather than as a failure.
/// Every other stop is the completion of the run's target.
pub(crate) fn pool_update_report(
    report: PoolSyncReport,
    stop: RunStop,
    verified: Option<degenbot_db::VerificationPass>,
) -> PoolReport {
    if stop.is_cancelled() {
        return PoolReport::UpdateCancelled {
            chain_id: report.chain_id,
            committed_through: report.committed_through.unwrap_or(0),
            chunks_committed: report.chunks_committed,
            total_pools_written: report.total_pools_written,
            total_liquidity_applies: report.total_liquidity_applies,
        };
    }
    PoolReport::Updated {
        chain_id: report.chain_id,
        from_block: report.from_block,
        to_block: report.committed_through.unwrap_or(report.to_block),
        deferred_above: report.deferred_above,
        chunks_committed: report.chunks_committed,
        total_pools_written: report.total_pools_written,
        total_liquidity_applies: report.total_liquidity_applies,
        verified,
    }
}

/// The idle poll a `pool sync` follower waits between head observations: one
/// second, the cadence the Aave runner's production poll policy states.
const POOL_SYNC_POLL_MS: u64 = 1_000;

/// `pool sync`.
///
/// The same unified engine `pool update` drives, under its unbounded stopping
/// policy (ADR-111 D1): the observed head bounds each pass and the run ends only
/// on the caller's interrupt. Every width is a block count, so zero selects no
/// block at all and is refused before anything is acquired.
fn sync(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    chunk_size: u64,
    max_block_range: u64,
    checkpoint_cadence: u64,
    verify_all: bool,
    verify_all_interval: u64,
) -> Result<PoolReport, CliError> {
    for (flag, width) in [
        ("--chunk", chunk_size),
        ("--max-block-range", max_block_range),
        ("--checkpoint-cadence", checkpoint_cadence),
    ] {
        if width == 0 {
            return Err(CliError::InvalidArgument(format!(
                "{flag} must be at least one block"
            )));
        }
    }
    let database_path = ctx.database_path()?.value;
    let chain_id = ctx.chain_id()?.value;
    let rpc_url = ctx.node_request_uri()?.value;
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => {
            return Err(CliError::PoolSync {
                chain_id: chain,
                rpc_url,
                message: PoolSyncError::from(RunError::from(err)).to_string(),
                resume: read_exchange_cursors(&database_path, chain).ok(),
            })
        }
        Err(cli_err) => return Err(cli_err),
    };
    let spec = PoolSyncSpec {
        chain_id: chain,
        stopping: StoppingPolicy::sync(),
        chunk_size,
        max_block_range,
        max_chunks: None,
        verify_all_interval: if verify_all {
            Some(verify_all_interval)
        } else {
            None
        },
        verify_all_at_completion: verify_all,
        cancel: cancel.flag(),
        progress: Arc::new(NoProgress),
        provider,
        now_ms: crate::database::now_ms()?,
        poll_ms: POOL_SYNC_POLL_MS,
        checkpoint_cadence,
    };
    let (database, _schema_state) = PoolUpdaterDb::open(&database_path)?;
    match run_pool_sync(&database, spec) {
        Ok(report) => Ok(pool_sync_report(report)),
        Err(error) => Err(sync_failure(error, &rpc_url, chain, &database_path)),
    }
}

/// The report one finished follow run renders: a cancel is its own terminal
/// outcome, not a failure, and the committed chunks stay durable. The reason the
/// run recorded is the reason the report states, so a caller's stale cancel latch
/// cannot relabel a run that ended on its own target.
fn pool_sync_report(report: PoolSyncReport) -> PoolReport {
    let PoolSyncReport {
        chain_id,
        from_block,
        to_block,
        deferred_above,
        committed_through,
        chunks_committed,
        total_pools_written,
        total_liquidity_applies,
        outcome,
    } = report;
    PoolReport::Synced {
        chain_id,
        from_block,
        to_block,
        deferred_above,
        committed_through,
        chunks_committed,
        total_pools_written,
        total_liquidity_applies,
        outcome,
    }
}

/// The console failure one follow run states: a target refusal keeps its typed
/// arm, a coordination refusal keeps its own class, and every pipeline failure
/// carries the endpoint, the chain, and the per-exchange resume state — the
/// same diagnostic `pool update` renders, without a requested range to name.
fn sync_failure(
    error: PoolSyncError,
    rpc_url: &str,
    chain_id: i64,
    database_path: &Path,
) -> CliError {
    match error {
        PoolSyncError::Target(error) => CliError::from(error),
        PoolSyncError::Sync(error) => CliError::from(error),
        other => CliError::PoolSync {
            chain_id,
            rpc_url: rpc_url.to_string(),
            message: other.to_string(),
            resume: read_exchange_cursors(database_path, chain_id).ok(),
        },
    }
}

/// `pool bootstrap`.
///
/// The operator's snapshot arm (ADR-111 D2/D7): every enumerable exchange's
/// factory is enumerated as a READ, each enumerated pool's state is read at ONE
/// pinned block, and the rows commit as synthesized chunks. ZERO `eth_getLogs`
/// requests: a 3,090,576 pair enumeration is a 3.09M-row write, not a 3.09M-block
/// log scan.
///
/// The marker contract is the existing one, but written ONCE: the pinned block H
/// is resolved before any enumeration and every read answers at it, every
/// intermediate batch commits rows and maps with NO marker and NO cursor advance,
/// and the FINAL batch's transaction states the position
/// (`last_update_block` = H, `cursor_origin` = continuous, and that block's
/// hash). A zero-remaining run finishes that marker through an empty anchored
/// chunk, so a run reporting complete always has a real position. An interrupted
/// run therefore leaves its rows durable and its exchange row stating nothing —
/// which is the resume point, since the next run enumerates again and skips
/// every pool already committed at that identity.
///
/// Progress is one line per committed batch plus the run's enumeration lines
/// ([`BootstrapProgress`]); the caller's cancel stops the run at a batch boundary
/// (or inside the enumeration, which reads the same flag before each 1024-entry
/// leg), and the report states the block it committed through and the pools the
/// enumeration still owes.
fn bootstrap(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    batch_size: usize,
    block: Option<&str>,
    max_batches: Option<usize>,
) -> Result<PoolReport, CliError> {
    bootstrap_with_sink(
        ctx,
        cancel,
        batch_size,
        block,
        max_batches,
        Arc::new(BootstrapProgress::default()),
    )
}

/// `pool bootstrap` with a caller-supplied per-batch sink.
///
/// The console sink ([`BootstrapProgress`]) is what an operator runs. This entry
/// exists because the batch boundary is where a cooperative cancel lands and
/// where progress is reported: a test pins both by supplying a sink that latches
/// the run's own cancel flag at a chosen batch.
///
/// # Errors
///
/// As [\`bootstrap\`].
#[doc(hidden)]
pub fn bootstrap_with_sink(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    batch_size: usize,
    block: Option<&str>,
    max_batches: Option<usize>,
    progress: Arc<dyn BootstrapSink>,
) -> Result<PoolReport, CliError> {
    if batch_size == 0 {
        return Err(CliError::InvalidArgument(
            "--batch-size must commit at least one pool".to_string(),
        ));
    }
    if max_batches == Some(0) {
        return Err(CliError::InvalidArgument(
            "--max-batches must commit at least one batch".to_string(),
        ));
    }
    let database_path = ctx.database_path()?.value;
    let chain_id = ctx.chain_id()?.value;
    let rpc_url = ctx.node_request_uri()?.value;
    // Self-serve registration, exactly as the update arms do it: every supported
    // exchange pair not in the DB registers inactive, so a bootstrap run never
    // depends on prior CREATEs and never invents an exchange.
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    // `--block` states the block the FIRST batch prefers; absent (or a bare
    // `latest`) pins the block the run observes at its start, exactly the
    // semantics `--to-block` carries for `pool update`.
    let pinned = requested_stop(block, &rpc_url)?;
    let provider = match shared_runtime_block_on(async {
        degenbot_rpc::provider::AlloyProvider::new(&rpc_url, RPC_MAX_RETRIES).await
    }) {
        Ok(Ok(provider)) => provider,
        Ok(Err(err)) => {
            return Err(bootstrap_failure(
                BootstrapError::Provider(err),
                &rpc_url,
                chain,
                &database_path,
            ))
        }
        Err(cli_err) => return Err(cli_err),
    };
    let spec = PoolBootstrapSpec {
        chain_id: chain,
        block: pinned,
        batch_size,
        max_batches,
        cancel: cancel.flag(),
        progress,
        provider,
        now_ms: crate::database::now_ms()?,
    };
    let (database, _schema_state) = PoolUpdaterDb::open(&database_path)?;
    match run_pool_bootstrap(&database, spec) {
        Ok(report) => Ok(bootstrap_report(report)),
        Err(error) => Err(bootstrap_failure(error, &rpc_url, chain, &database_path)),
    }
}

/// The per-batch progress surface for `pool bootstrap` (ADR-051 D9: the console
/// paints progress; this crate only emits the events).
///
/// ONE event per COMMITTED batch on the pool domain target the argv facade's
/// progress layer already owns, carrying what this batch committed, the run's
/// running total, what the enumeration still owes, and the elapsed wall time. A
/// batch has no percentage — the run's whole work is not known until the
/// enumeration answers — so the facade renders it as one line.
///
/// The ENUMERATION's console line is not this sink's: the driver already emits
/// `pool bootstrap: enumerating` on the same target (throttled, and always on the
/// final leg) while it calls `report_enumeration`, whose defaulted body this arm
/// leaves alone. Emitting a second event here would print two lines for one
/// boundary, so the arm keeps exactly one home per progress fact: the core owns
/// the enumeration line, the facade paints it, and the sink is the programmatic
/// channel a Rust consumer can implement.
///
/// The cooperative `cancel` flag rides the same [`PoolBootstrapSpec`] into the
/// enumerator, which reads it before each 1024-entry leg — so Ctrl-C interrupts
/// inside the scan, not at the next batch boundary.
#[derive(Debug, Default, Clone, Copy)]
pub struct BootstrapProgress;

impl BootstrapSink for BootstrapProgress {
    fn report_batch(&self, batch: &BootstrapBatch) {
        degenbot_core::op_info!(
            domain = ingest,
            block = batch.block,
            pools_committed = batch.pools_committed,
            pools_committed_total = batch.pools_committed_total,
            liquidity_maps_committed = batch.liquidity_maps_committed,
            batches_committed = batch.batches_committed,
            pools_remaining = batch.pools_remaining,
            elapsed_ms = u64::try_from(batch.elapsed.as_millis()).unwrap_or(u64::MAX),
            "pool bootstrap: batch committed"
        );
    }
}

/// The console report one finished bootstrap renders: the batches and pools the
/// run committed, the single block every row was read at, the marker the exchange
/// rows state, and — the number a cancelled 3.09M-pair run exists to state — how
/// many enumerated pools are still owed.
///
/// Every count is the driver's own: this arm states what the run reported rather
/// than re-deriving it, so the console and the run cannot disagree about what was
/// processed.
fn bootstrap_report(report: degenbot_pool_updater::PoolBootstrapReport) -> PoolReport {
    let exchanges: Vec<PoolBootstrapExchange> = report
        .exchanges
        .iter()
        .map(|exchange| PoolBootstrapExchange {
            name: exchange.name.clone(),
            enumerated: exchange.enumerated,
            committed: exchange.committed,
            already_committed: exchange.already_committed,
            liquidity_maps: exchange.liquidity_maps,
            remaining: exchange.remaining,
            marker: exchange.marker,
            interrupted_at: exchange.interrupted_at,
        })
        .collect();
    PoolReport::Bootstrapped {
        chain_id: report.chain_id,
        block: report.block,
        batches_committed: report.batches_committed,
        pools_committed: report.pools_committed,
        liquidity_maps_committed: report.liquidity_maps_committed,
        committed_through: report.committed_through,
        remaining: report.pools_remaining,
        outcome: report.outcome,
        exchanges,
    }
}

/// The supervisor consequence of a finished bootstrap (ADR-112 D7/D11).
///
/// A cancelled or capped run is the caller's own stop — a terminal outcome, never
/// a failure, exactly as `pool update` states it, and each states how much is
/// still owed. A run that ends with pools UNPROCESSED is a different thing: the
/// snapshot is incomplete and nothing a rerun alone can settle if the cause is
/// this database's state, so a supervisor must not read it as clean.
#[must_use]
pub fn bootstrap_disposition(outcome: BootstrapStop) -> Option<TerminalDisposition> {
    match outcome {
        BootstrapStop::Complete | BootstrapStop::BatchLimit | BootstrapStop::Cancelled => None,
        BootstrapStop::Unprocessed => Some(TerminalDisposition::InterventionRequired),
    }
}

/// The console failure one bootstrap run states: a target refusal keeps its
/// typed arm, a coordination refusal keeps its own class and disposition, and
/// every pipeline failure carries the endpoint, the chain, and the per-exchange
/// resume state — the same diagnostic the update arms render.
fn bootstrap_failure(
    error: BootstrapError,
    rpc_url: &str,
    chain_id: i64,
    database_path: &Path,
) -> CliError {
    match error {
        BootstrapError::Target(error) => CliError::from(error),
        BootstrapError::Sync(error) => CliError::from(error),
        other => CliError::PoolBootstrap {
            chain_id,
            rpc_url: rpc_url.to_string(),
            message: other.to_string(),
            resume: read_exchange_cursors(database_path, chain_id).ok(),
        },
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
        cursor = facts.last_update_block.unwrap_or_default(),
        clear = ?clear,
        "reset pool exchange and re-seeded its cold-boot substrate"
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
            cursor_origin: facts.cursor_origin,
            last_update_block: facts
                .last_update_block
                .map(|block| i64::try_from(block).unwrap_or(i64::MAX)),
            clear,
        }),
    })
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

/// The read-only per-exchange cursor snapshot for `chain_id` — the resume
/// state a mid-run failure leaves committed. The diagnostic handle reads it in
/// ONE read transaction, so it writes nothing; `None` cursors are the
/// never-updated exchanges.
fn read_exchange_cursors(
    database_path: &Path,
    chain_id: i64,
) -> Result<Vec<ExchangeResumeState>, degenbot_db::DbError> {
    let (database, _schema_state) = PoolUpdaterDb::open_read_only(database_path)?;
    database.exchange_resume_cursors(chain_id)
}

/// The run's intended start block, mirroring the core's own
/// `initial_start_block`: the minimum `last_update_block + 1` across the
/// active exchanges (a never-updated exchange starts at 1). An empty
/// registration set falls back to the requested target.
fn initial_run_start_block(cursors: &[ExchangeResumeState], to_block: u64) -> u64 {
    cursors
        .iter()
        .map(|row| {
            row.last_update_block
                .map_or(1, |block| u64::try_from(block).unwrap_or(0) + 1)
        })
        .min()
        .unwrap_or(to_block)
        .max(1)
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
    // shared runtime — the pattern `run_pool_update` uses for its chunk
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
                    error: PoolSyncError::Run(err),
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

#[cfg(test)]
mod tests {
    //! The finished run's verdict: one projection renders it, so a caller's
    //! stale latch can never relabel a report the run itself already stated.

    use degenbot_db::sync::StopReason;

    use super::*;

    fn sync_report(outcome: StopReason) -> PoolSyncReport {
        PoolSyncReport {
            chain_id: 1,
            from_block: 100,
            to_block: 200,
            deferred_above: None,
            committed_through: Some(200),
            chunks_committed: 2,
            total_pools_written: 4,
            total_liquidity_applies: 8,
            outcome,
        }
    }

    #[test]
    fn target_complete_is_completed_regardless_of_the_latch() {
        let synced = pool_sync_report(sync_report(StopReason::TargetComplete));
        assert!(
            matches!(
                &synced,
                PoolReport::Synced {
                    outcome: StopReason::TargetComplete,
                    ..
                }
            ),
            "the report states the reason the run recorded, whoever asked for the stop: {synced:?}"
        );
        let updated = pool_update_report(
            sync_report(StopReason::TargetComplete),
            RunStop::of(StopReason::TargetComplete),
            None,
        );
        assert!(
            matches!(&updated, PoolReport::Updated { .. }),
            "a completion is never relabelled a cancel: {updated:?}"
        );
    }

    #[test]
    fn a_cancelled_run_reports_the_reason_the_run_recorded() {
        let cancelled = StopReason::Cancelled;
        let synced = pool_sync_report(sync_report(cancelled));
        assert!(
            matches!(
                &synced,
                PoolReport::Synced {
                    outcome: StopReason::Cancelled,
                    ..
                }
            ),
            "the run's own terminal reason is the report's; the console never re-derives it: {synced:?}"
        );
        let stopped = pool_update_report(sync_report(cancelled), RunStop::of(cancelled), None);
        assert!(
            matches!(&stopped, PoolReport::UpdateCancelled { .. }),
            "the recorded cancel is the cancel arm: {stopped:?}"
        );
    }

    #[test]
    fn a_capped_update_is_the_completed_verdict_not_a_cancel() {
        let capped = StopReason::AdministrativeStop;
        assert!(
            matches!(
                pool_update_report(sync_report(capped), RunStop::of(capped), None),
                PoolReport::Updated { .. }
            ),
            "a cap that landed short is the run's completion, not a cancel"
        );
    }
}
