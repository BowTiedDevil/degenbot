//! The one Aave supervisor: `update` and `sync` over one engine (ADR-111 D1).
//!
//! Both commands select the SAME scope — every active market on the chain, with
//! `--name` narrowing that set rather than adding a second supervisor (Q25) —
//! and drive each selected market through the engine's own entry,
//! [`run_aave_sync`]. The stopping policy is data: `update` stops at the block it
//! names (default: the head the run observes at its start) and `sync` stops only
//! on the caller's interrupt, and both travel through the same terminal path.
//!
//! The console owns the invocation's configuration and the rendering, never the
//! supervision loop: the fence, the startup classification, the journal-free
//! catch-up, the per-block follow, the bounded observation rounds, and the one
//! terminal epilogue are the engine's.

use std::sync::Arc;

use degenbot_aave::{
    run_aave_sync, AaveSyncSpec, CheckpointCadence, ContinuousSyncError, ContinuousSyncReport,
    NoProgress, PollPolicy, RunError,
};
use degenbot_db::sync::{EvidenceLimits, RunStop, StoppingPolicy, TargetSpec, WriterError};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;

use crate::aave::{map_market_run_error, verify_all_interval, RPC_MAX_RETRIES};
use crate::block::{resolve_block_target, BlockTag, BlockTargetRequest, ToBlockSpec};
use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::CliError;
use crate::pool::shared_runtime_block_on;
use crate::report::{AaveReport, AaveUpdateEntry, AaveUpdateOutcome};

/// Which stopping policy the invocation runs. `update` is bounded at the block it
/// names, `sync` at the caller's interrupt (ADR-111 D1/D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    /// Bounded catch-up to the target, then a clean stop.
    Update,
    /// Catch up and follow the observed head until interrupted.
    Sync,
}

/// The flags the two policies share, projected onto the engine's spec.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the console's flag surface is booleans by construction"
)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunArgs<'a> {
    /// Catch-up chunk width in blocks.
    pub(crate) chunk_size: u64,
    /// The widest block range one `eth_getLogs` request may span.
    pub(crate) max_block_range: u64,
    /// The block cadence a checkpoint is captured at.
    pub(crate) checkpoint_cadence: u64,
    /// The most unfinalized blocks one candidate may leave above the watermark.
    pub(crate) max_unfinalized_blocks: u64,
    /// The most recovery-evidence storage one market may retain.
    pub(crate) max_evidence_bytes: u64,
    /// The per-block touched-position verify.
    pub(crate) verify_chunk: bool,
    /// The market-wide interval verify.
    pub(crate) verify_all: bool,
    /// The interval for the market-wide gate.
    pub(crate) verify_all_interval: u64,
    /// The raw `--to-block` text; `None` is the head observed at run start.
    pub(crate) to_block: Option<&'a str>,
    /// Stop the catch-up after one chunk.
    pub(crate) one_chunk: bool,
    /// Preview the would-be advance; nothing is acquired and nothing written.
    pub(crate) dry_run: bool,
    /// Back up the database once per market when the run finishes.
    pub(crate) backup: bool,
}

impl RunArgs<'_> {
    /// Refuse a zero width before anything is acquired: each width is a block
    /// count, and zero selects no block at all. The evidence policy this returns
    /// is the typed form of the two cap flags, so a run's limits are stated once
    /// and judged by the engine.
    ///
    /// # Errors
    ///
    /// [`CliError::InvalidArgument`] naming the flag.
    fn limits(&self) -> Result<EvidenceLimits, CliError> {
        for (flag, width) in [
            ("--chunk", self.chunk_size),
            ("--max-block-range", self.max_block_range),
            ("--checkpoint-cadence", self.checkpoint_cadence),
            ("--max-unfinalized-blocks", self.max_unfinalized_blocks),
        ] {
            if width == 0 {
                return Err(CliError::InvalidArgument(format!(
                    "{flag} must be at least one block"
                )));
            }
        }
        if self.max_evidence_bytes == 0 {
            return Err(CliError::InvalidArgument(
                "--max-evidence-bytes must be at least one byte".to_string(),
            ));
        }
        EvidenceLimits::new(self.max_unfinalized_blocks, self.max_evidence_bytes)
            .map_err(|refusal| CliError::InvalidArgument(refusal.to_string()))
    }

    /// The pre-commit gates these flags select.
    ///
    /// # Errors
    ///
    /// The interval refusal [`verify_all_interval`] states.
    fn verify(&self) -> Result<degenbot_aave::VerifyPolicy, CliError> {
        Ok(degenbot_aave::VerifyPolicy {
            verify_chunk: self.verify_chunk,
            verify_all_interval: if self.verify_all {
                Some(verify_all_interval(self.verify_all_interval)?)
            } else {
                None
            },
            verify_all_at_completion: self.verify_all,
        })
    }
}

/// Execute one Aave run arm: every selected market through the one engine.
///
/// # Errors
///
/// [`CliError::InvalidArgument`] for a zero width, an inactive named market, or
/// an out-of-range chain; [`CliError::UnknownAaveMarket`] when `--name` names no
/// row; [`CliError::NoActiveAaveMarkets`] when the chain holds none;
/// [`CliError::AaveUpdate`] / [`CliError::AaveSync`] for a typed run refusal; and
/// the console's acquisition taxonomy for a held fence or a blocked record.
#[expect(
    clippy::too_many_lines,
    reason = "one supervisor's whole scope: resolve, preview, drive, and clean up"
)]
pub(crate) fn run_markets(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    chain_id: u64,
    market_name: Option<&str>,
    policy: Policy,
    args: &RunArgs<'_>,
) -> Result<AaveReport, CliError> {
    require_no_runtime()?;
    let limits = args.limits()?;
    let cadence = CheckpointCadence::every(args.checkpoint_cadence).map_err(|error| {
        map_market_run_error(error, i64::try_from(chain_id).unwrap_or(i64::MAX), None)
    })?;
    let verify = args.verify()?;
    let database_path = ctx.database_path()?.value;
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let markets = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        match market_name {
            Some(name) => {
                let Some(market) = handle.market(chain, name)? else {
                    return Err(CliError::UnknownAaveMarket {
                        chain_id,
                        market_name: name.to_string(),
                    });
                };
                if !market.active {
                    return Err(CliError::InvalidArgument(format!(
                        "Aave market {:?} on chain {chain_id} is not active; run `degenbot aave \
                         activate`",
                        market.name
                    )));
                }
                vec![market]
            }
            None => handle
                .active_markets()?
                .into_iter()
                .filter(|market| market.chain_id == chain)
                .collect(),
        }
    };
    if markets.is_empty() {
        return Err(CliError::NoActiveAaveMarkets);
    }
    let rpc_url = ctx.node_request_uri_for(chain_id)?.value;
    let stopping = match policy {
        Policy::Sync => StoppingPolicy::sync(),
        Policy::Update => requested_stop(args.to_block, &rpc_url)?,
    };
    let preview = args.dry_run.then(|| preview_target(stopping));
    let provider = build_provider(&rpc_url)?;
    let mut entries: Vec<AaveUpdateEntry> = Vec::with_capacity(markets.len());
    for market in &markets {
        if cancel.is_cancelled() {
            break;
        }
        if let Some(preview) = preview {
            let outcome = match market.last_update_block {
                None => AaveUpdateOutcome::NeedsBootstrap,
                Some(last_update_block) => AaveUpdateOutcome::DryRun {
                    last_update_block,
                    to_block: preview,
                },
            };
            entries.push(entry(market, outcome));
            continue;
        }
        let (db, _state) = AaveUpdaterDb::open(&database_path)?;
        let spec = AaveSyncSpec {
            chain_id: chain,
            market_id: market.id,
            stopping,
            observe: Arc::new(AlloyObservationProvider::new(provider.clone())),
            provider: provider.clone(),
            cancel: cancel.flag(),
            poll: PollPolicy::production(),
            chunk_size: args.chunk_size,
            max_block_range: args.max_block_range,
            max_chunks: args.one_chunk.then_some(1),
            cadence,
            limits,
            verify,
            progress: Arc::new(NoProgress),
            now_ms: crate::database::now_ms()?,
        };
        let report = run_aave_sync(&db, spec).map_err(|error| map_failure(error, market.id))?;
        let stop = RunStop::of(report.outcome);
        entries.push(entry(market, outcome_of(&report, stop)));
        if stop.is_cancelled() {
            break;
        }
        if policy == Policy::Update {
            crate::aave::cleanup_zero_balance_positions(&database_path, market.id)?;
            match (args.backup, report.to_block) {
                (true, Some(to_block)) => {
                    let backup = crate::aave::backup_for_block(&database_path, to_block)?;
                    tracing::info!(
                        chain_id = chain,
                        to_block,
                        backup = %backup.display(),
                        "created Aave database backup at block"
                    );
                }
                (true, None) => tracing::warn!(
                    chain_id = chain,
                    market = market.id,
                    "skipped the requested Aave database backup: the run reported no stop \
                     block, and a backup named for a block the run never reached is not a backup"
                ),
                (false, _) => {}
            }
        }
    }
    Ok(AaveReport::Updated { entries })
}

/// One market's report entry.
fn entry(market: &degenbot_db::AaveV3MarketRow, outcome: AaveUpdateOutcome) -> AaveUpdateEntry {
    AaveUpdateEntry {
        chain_id: market.chain_id,
        market_id: market.id,
        market_name: market.name.clone(),
        outcome,
    }
}

/// The block a bounded `update` stops at, resolved ONCE here when a tag needs the
/// chain: an absent target and a bare `latest` are the head the run observes at
/// its own start, and every other form is exact (ADR-111 D4).
fn requested_stop(to_block: Option<&str>, rpc_url: &str) -> Result<StoppingPolicy, CliError> {
    match BlockTargetRequest::parse(to_block)? {
        BlockTargetRequest::Default => Ok(StoppingPolicy::update_now()),
        BlockTargetRequest::Explicit(ToBlockSpec::Tag(BlockTag::Latest)) => {
            Ok(StoppingPolicy::update_now())
        }
        request @ BlockTargetRequest::Explicit(_) => Ok(StoppingPolicy::update_at(
            resolve_block_target(request, rpc_url)?.block,
        )),
    }
}

/// The dry run's would-be stop: the exact block a bounded run names, and `None`
/// for the head the run would observe at its own start, which no preview can know.
fn preview_target(stopping: StoppingPolicy) -> Option<u64> {
    match stopping {
        StoppingPolicy::Sync | StoppingPolicy::Update(TargetSpec::Now) => None,
        StoppingPolicy::Update(TargetSpec::At(block)) => Some(block),
    }
}

/// The report outcome one finished run states.
///
/// A cooperative cancel is a successful stop; a stop the record carries a
/// disposition for is reported as `Stopped`, so the console's exit code and the
/// record cannot disagree.
fn outcome_of(report: &ContinuousSyncReport, stop: RunStop) -> AaveUpdateOutcome {
    let ContinuousSyncReport {
        from_block,
        to_block,
        chunks_committed,
        total_events_applied,
        checkpoints,
        ..
    } = report.clone();
    match stop {
        RunStop::Cancelled => AaveUpdateOutcome::Cancelled {
            from_block,
            to_block,
            chunks_committed,
            total_events_applied,
            checkpoints,
        },
        RunStop::Completed => AaveUpdateOutcome::Advanced {
            from_block,
            to_block,
            chunks_committed,
            total_events_applied,
            checkpoints,
        },
        RunStop::Stopped(reason) => AaveUpdateOutcome::Stopped {
            reason,
            from_block,
            to_block,
            chunks_committed,
            total_events_applied,
        },
    }
}

/// The console failure one typed run refusal states, with the run's stop reason:
/// both travel together so the record and the exit code cannot disagree.
fn map_failure(error: ContinuousSyncError, market_id: i64) -> CliError {
    match error {
        ContinuousSyncError::Run { error, .. } => map_market_run_error(error, market_id, None),
        ContinuousSyncError::Startup { reason, error } => match error {
            WriterError::Sync(error) => {
                map_market_run_error(RunError::Sync(error), market_id, None)
            }
            error => CliError::AaveSync {
                market_id,
                reason,
                message: error.to_string(),
            },
        },
        ContinuousSyncError::Observation { reason, error } => CliError::AaveSync {
            market_id,
            reason,
            message: error.to_string(),
        },
        ContinuousSyncError::RecoveryUnavailable { reason, error } => CliError::AaveSync {
            market_id,
            reason,
            message: error.to_string(),
        },
        ContinuousSyncError::Refused { reason, message } => CliError::AaveSync {
            market_id,
            reason,
            message,
        },
    }
}

/// Refuse to run from inside an existing runtime *before* any writer is moved
/// into a future: the engine's own `block_on` would refuse the call only after
/// its argument (and the writer inside it) had been constructed.
fn require_no_runtime() -> Result<(), CliError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(CliError::RuntimeNested);
    }
    Ok(())
}

/// The console's transport build: one thin provider wrapper over the resolved
/// endpoint, on the shared runtime.
fn build_provider(rpc_url: &str) -> Result<AlloyProvider, CliError> {
    match shared_runtime_block_on(AlloyProvider::new(rpc_url, RPC_MAX_RETRIES)) {
        Ok(Ok(provider)) => Ok(provider),
        Ok(Err(error)) => Err(CliError::AaveUpdate(RunError::from(error))),
        Err(cli) => Err(cli),
    }
}

#[cfg(test)]
mod tests {
    //! The supervisor's pure decisions: the width and evidence validation, the
    //! verify projection, the preview's would-be stop, and the finished run's
    //! classification.
    #![expect(
        clippy::expect_used,
        clippy::panic,
        reason = "a fixture that misses its expected refusal must fail loudly"
    )]

    use std::num::NonZeroU64;

    use degenbot_db::sync::StopReason;

    use super::*;

    fn args(chunk: u64, max_block_range: u64, cadence: u64) -> RunArgs<'static> {
        RunArgs {
            chunk_size: chunk,
            max_block_range,
            checkpoint_cadence: cadence,
            max_unfinalized_blocks: 256,
            max_evidence_bytes: 256 * 1024 * 1024,
            verify_chunk: true,
            verify_all: false,
            verify_all_interval: 1_000_000,
            to_block: None,
            one_chunk: false,
            dry_run: false,
            backup: false,
        }
    }

    #[test]
    fn every_zero_width_is_refused_by_the_flag_that_carries_it() {
        assert_eq!(
            args(2, 10_000, 32)
                .limits()
                .expect("the width flags are all nonzero"),
            EvidenceLimits::new(256, 256 * 1024 * 1024).expect("both stated bounds are nonzero"),
            "the width flags state the run's typed evidence policy"
        );
        for (args, flag) in [
            (args(0, 10_000, 32), "--chunk"),
            (args(2, 0, 32), "--max-block-range"),
            (args(2, 10_000, 0), "--checkpoint-cadence"),
        ] {
            match args.limits() {
                Err(CliError::InvalidArgument(message)) => assert!(
                    message.contains(flag) && message.contains("at least one block"),
                    "{message}"
                ),
                other => panic!("{flag} must refuse zero: {other:?}"),
            }
        }
    }

    #[test]
    fn a_zero_evidence_cap_is_refused_by_its_own_flag() {
        let mut blocks = args(2, 10_000, 32);
        blocks.max_unfinalized_blocks = 0;
        match blocks.limits() {
            Err(CliError::InvalidArgument(message)) => assert!(
                message.contains("--max-unfinalized-blocks")
                    && message.contains("at least one block"),
                "{message}"
            ),
            other => panic!("a zero block cap must refuse: {other:?}"),
        }

        let mut bytes = args(2, 10_000, 32);
        bytes.max_evidence_bytes = 0;
        match bytes.limits() {
            Err(CliError::InvalidArgument(message)) => assert!(
                message.contains("--max-evidence-bytes") && message.contains("at least one byte"),
                "{message}"
            ),
            other => panic!("a zero byte cap must refuse: {other:?}"),
        }
    }

    #[test]
    fn the_verify_flags_project_onto_one_policy() {
        let plain = args(2, 10_000, 32)
            .verify()
            .expect("an unset --verify-all states no interval");
        assert!(plain.verify_chunk);
        assert_eq!(plain.verify_all_interval, None);
        assert!(!plain.verify_all_at_completion);

        let mut full = args(2, 10_000, 32);
        full.verify_all = true;
        full.verify_all_interval = 7;
        let policy = full.verify().expect("a nonzero interval projects");
        assert_eq!(policy.verify_all_interval, NonZeroU64::new(7));
        assert!(policy.verify_all_at_completion);
    }

    #[test]
    fn a_zero_verify_all_interval_is_refused_by_its_own_flag() {
        let mut zero = args(2, 10_000, 32);
        zero.verify_all = true;
        zero.verify_all_interval = 0;
        match zero.verify() {
            Err(CliError::InvalidArgument(message)) => assert!(
                message.contains("--verify-all-interval") && message.contains("at least one block"),
                "{message}"
            ),
            other => panic!("a zero interval must refuse: {other:?}"),
        }
    }

    #[test]
    fn the_preview_names_only_an_exact_stop() {
        assert_eq!(preview_target(StoppingPolicy::sync()), None);
        assert_eq!(preview_target(StoppingPolicy::update_now()), None);
        assert_eq!(
            preview_target(StoppingPolicy::update_at(1_000)),
            Some(1_000),
            "an exact request is the only stop a preview can name"
        );
    }

    #[test]
    fn a_cancelled_administrative_stop_is_a_cancelled_outcome() {
        let report = ended(StopReason::Cancelled);
        assert!(matches!(
            outcome_of(&report, RunStop::of(report.outcome)),
            AaveUpdateOutcome::Cancelled {
                chunks_committed: 1,
                ..
            }
        ));
    }

    fn ended(outcome: StopReason) -> ContinuousSyncReport {
        ContinuousSyncReport {
            chain_id: 1,
            market_id: 1,
            from_block: Some(100),
            to_block: Some(101),
            chunks_committed: 1,
            total_events_applied: 0,
            checkpoints: Vec::new(),
            outcome,
        }
    }

    /// A chunk cap that landed short is the run's completion, not an operator
    /// cancel: the store states which cause ended the run, so the cap can no longer
    /// borrow the cancel's verdict from a process-local latch.
    #[test]
    fn administrative_stop_with_the_latch_clear_is_not_cancelled() {
        assert!(
            matches!(
                outcome_of(
                    &ended(StopReason::AdministrativeStop),
                    RunStop::of(StopReason::AdministrativeStop)
                ),
                AaveUpdateOutcome::Advanced { .. }
            ),
            "a cap stop completed its work"
        );
        assert!(matches!(
            outcome_of(
                &ended(StopReason::Cancelled),
                RunStop::of(StopReason::Cancelled)
            ),
            AaveUpdateOutcome::Cancelled { .. }
        ));
    }

    /// The pool door's verdict for the same run, stated through its own report.
    fn pool_verdict(outcome: StopReason, stop: RunStop) -> bool {
        matches!(
            crate::pool::pool_update_report(
                degenbot_pool_updater::PoolSyncReport {
                    chain_id: 1,
                    from_block: 100,
                    to_block: 101,
                    deferred_above: None,
                    committed_through: Some(101),
                    chunks_committed: 1,
                    total_pools_written: 0,
                    total_liquidity_applies: 0,
                    outcome,
                },
                stop,
                None,
            ),
            crate::report::PoolReport::UpdateCancelled { .. }
        )
    }

    /// Every door renders the one projection, so a capped run cannot read
    /// cancelled at one seam and completed at another.
    #[test]
    fn a_capped_aave_run_reports_one_verdict_through_every_door() {
        use degenbot_pool_updater::RunTerminal;

        for outcome in [
            StopReason::Cancelled,
            StopReason::AdministrativeStop,
            StopReason::TargetComplete,
            StopReason::FollowPhaseOwed,
            StopReason::FenceCompromised,
        ] {
            let stop = RunStop::of(outcome);
            let aave = matches!(
                outcome_of(&ended(outcome), stop),
                AaveUpdateOutcome::Cancelled { .. }
            );
            let pool = pool_verdict(outcome, stop);
            let terminal = matches!(RunTerminal::of(stop), RunTerminal::Cancelled);
            assert_eq!(
                (aave, pool, terminal),
                (aave, aave, aave),
                "{outcome:?}: the aave door, the pool door, and the terminal report \
                 state one verdict"
            );
        }
    }
}
