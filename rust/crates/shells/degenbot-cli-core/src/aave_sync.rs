//! `aave sync`: the foreground continuous block driver.
//!
//! The arm is a thin console over the committed [`ContinuousSyncRunner`]. It owns
//! the invocation's configuration and nothing else: validate the flags, resolve
//! the market and the endpoint, acquire the run's fence and identity through
//! [`StartingWriter`], build the runner's spec (the production observation adapter,
//! the injected provider, the cooperative cancel, the production poll policy, and
//! the report's sink), and render the runner's typed report or refusal.
//!
//! The runner owns the supervision loop — startup classification, the
//! journal-free catch-up handoff, the branch proof and recovery, the bounded
//! observation rounds, the reap watermark, and the one terminal epilogue that
//! records the run's disposition and releases its fence. Cancellation is observed
//! at pass and block boundaries and during every wait; it records
//! `AdministrativeStop` and releases the fence, so external supervision owns the
//! restart. The run records the same reason the report states, so the record and
//! the exit code cannot disagree.

use std::sync::Arc;

use degenbot_aave::{
    CheckpointCadence, ContinuousSyncError, ContinuousSyncReport, ContinuousSyncRunner,
    ContinuousSyncSpec, NoProgress, PollPolicy, RunError,
};
use degenbot_core::runtime::get_runtime;
use degenbot_db::sync::{
    EvidenceLimits, Mode, ProjectionId, ProjectionWriterGuard, RunRegistry, RunStart,
    StartingWriter, SyncError, WriterError,
};
use degenbot_db::AaveUpdaterDb;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;

use crate::aave::{acquisition_ms, map_market_run_error, RPC_MAX_RETRIES};
use crate::cancel::CancelHandle;
use crate::context::CliContext;
use crate::error::CliError;
use crate::pool::shared_runtime_block_on;
use crate::report::AaveReport;

/// The `aave sync` flags, projected onto the run's specs.
pub(crate) struct SyncArgs {
    /// Catch-up chunk width in blocks.
    pub(crate) chunk_size: u64,
    /// The widest block range one `eth_getLogs` request may span.
    pub(crate) max_block_range: u64,
    /// The block cadence a checkpoint is captured at.
    pub(crate) checkpoint_cadence: u64,
    /// The most unfinalized blocks one candidate block may leave above the
    /// observed finalized watermark.
    pub(crate) max_unfinalized_blocks: u64,
    /// The most recovery-evidence storage, in bytes, one market may retain.
    pub(crate) max_evidence_bytes: u64,
    /// The per-block touched-position verify.
    pub(crate) verify_chunk: bool,
    /// The market-wide interval verify.
    pub(crate) verify_all: bool,
    /// The interval for the market-wide gate.
    pub(crate) verify_all_interval: u64,
}

impl SyncArgs {
    /// Refuse a zero width before anything is acquired: each width is a block
    /// count, and zero selects no block at all. The evidence policy this returns
    /// is the typed form of the two cap flags, so a run's limits are stated once
    /// and judged by the runner's engine.
    ///
    /// # Errors
    ///
    /// [`CliError::InvalidArgument`] naming the flag.
    fn validate(&self) -> Result<EvidenceLimits, CliError> {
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

    /// The pre-commit gates these flags select. The completion half never fires
    /// on an ordinary block, so it stays the run's own opt-in.
    ///
    /// # Errors
    ///
    /// The interval refusal [`crate::aave::verify_all_interval`] states.
    fn verify(&self) -> Result<degenbot_aave::VerifyPolicy, CliError> {
        Ok(degenbot_aave::VerifyPolicy {
            verify_chunk: self.verify_chunk,
            verify_all_interval: if self.verify_all {
                Some(crate::aave::verify_all_interval(self.verify_all_interval)?)
            } else {
                None
            },
            verify_all_at_completion: self.verify_all,
        })
    }
}

/// Execute `aave sync`: follow one market's continuous branch in the foreground.
///
/// # Errors
///
/// [`CliError::InvalidArgument`] for a zero width or an inactive market,
/// [`CliError::UnknownAaveMarket`] when the row does not exist, the console's
/// acquisition taxonomy for a held fence or a blocked record, and
/// [`CliError::AaveSync`] for every failure a run recorded a terminal outcome for.
pub(crate) fn sync(
    ctx: &CliContext<'_>,
    cancel: &CancelHandle,
    chain_id: u64,
    market_name: &str,
    args: &SyncArgs,
) -> Result<AaveReport, CliError> {
    require_no_runtime()?;
    let limits = args.validate()?;
    let cadence = CheckpointCadence::every(args.checkpoint_cadence).map_err(|error| {
        map_market_run_error(error, i64::try_from(chain_id).unwrap_or(i64::MAX), None)
    })?;
    let database_path = ctx.database_path()?.value;
    crate::registrations::ensure_supported_registrations(&database_path)?;
    let chain = i64::try_from(chain_id)
        .map_err(|_| CliError::InvalidArgument(format!("chain id {chain_id} is out of range")))?;
    let market = {
        let (handle, _state) = AaveUpdaterDb::open_read_only(&database_path)?;
        handle.market(chain, market_name)?
    };
    let Some(market) = market else {
        return Err(CliError::UnknownAaveMarket {
            chain_id,
            market_name: market_name.to_string(),
        });
    };
    if !market.active {
        return Err(CliError::InvalidArgument(format!(
            "Aave market {:?} on chain {chain_id} is not active; run `degenbot aave activate`",
            market.name
        )));
    }
    let rpc_url = ctx.node_request_uri_for(chain_id)?.value;
    let provider = build_provider(&rpc_url)?;
    let (db, _state) = AaveUpdaterDb::open(&database_path)?;
    let registry = RunRegistry::new(&database_path)?;
    let projection = ProjectionId::aave_market(&database_path, market.id)?;
    let guard = ProjectionWriterGuard::acquire(&database_path, std::slice::from_ref(&projection))
        .map_err(|error| map_sync_error(error, market.id))?;
    let now_ms = acquisition_ms()?;
    let starting = StartingWriter::acquire(
        &db,
        &registry,
        guard,
        &RunStart {
            mode: Mode::Continuous,
            target_spec: Some("finalized".to_string()),
            family: Some("aave".to_string()),
            pending_action_resolved: false,
            now_ms,
        },
    )
    .map_err(|error| map_sync_error(error, market.id))?;
    let spec = ContinuousSyncSpec {
        observe: Arc::new(AlloyObservationProvider::new(provider.clone())),
        provider,
        cancel: cancel.flag(),
        poll: PollPolicy::production(),
        chunk_size: args.chunk_size,
        max_block_range: args.max_block_range,
        max_chunks: None,
        cadence,
        limits,
        verify: args.verify()?,
        progress: Arc::new(NoProgress),
        now_ms,
    };
    let runner = ContinuousSyncRunner::new(&db, starting, spec);
    let report = get_runtime()
        .block_on(runner.run())
        .map_err(|error| map_sync_failure(error, market.id))?;
    Ok(rendered(report, &market.name))
}

/// The console report the runner's typed report renders into.
fn rendered(report: ContinuousSyncReport, market_name: &str) -> AaveReport {
    AaveReport::Synced {
        chain_id: report.chain_id,
        market_id: report.market_id,
        market_name: market_name.to_string(),
        from_block: report.from_block,
        to_block: report.to_block,
        chunks_committed: report.chunks_committed,
        total_events_applied: report.total_events_applied,
        checkpoints: report.checkpoints,
        outcome: report.outcome,
    }
}

/// The console failure one typed runner refusal states, with the run's stop
/// reason: both travel together so the run's record and the exit code cannot
/// disagree.
fn map_sync_failure(error: ContinuousSyncError, market_id: i64) -> CliError {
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
/// into a future: the shared runtime's `block_on` would refuse the call only
/// after its argument (and the writer inside it) had been constructed.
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

/// The console mapping for a coordination refusal: the held market is the
/// operator-facing mid-update refusal, every other class keeps its own type.
fn map_sync_error(error: SyncError, market_id: i64) -> CliError {
    map_market_run_error(RunError::Sync(error), market_id, None)
}

#[cfg(test)]
mod tests {
    //! The driver's pure decisions: the width validation and the verify-flag
    //! projection.
    #![expect(
        clippy::panic,
        clippy::expect_used,
        reason = "a fixture that misses its expected refusal must fail the test loudly"
    )]
    use std::num::NonZeroU64;

    use super::*;

    fn args(chunk: u64, max_block_range: u64, cadence: u64) -> SyncArgs {
        SyncArgs {
            chunk_size: chunk,
            max_block_range,
            checkpoint_cadence: cadence,
            max_unfinalized_blocks: 256,
            max_evidence_bytes: 256 * 1024 * 1024,
            verify_chunk: true,
            verify_all: false,
            verify_all_interval: 1_000_000,
        }
    }

    #[test]
    fn every_zero_width_is_refused_by_the_flag_that_carries_it() {
        assert_eq!(
            args(2, 10_000, 32)
                .validate()
                .expect("the width flags are all nonzero"),
            EvidenceLimits::new(256, 256 * 1024 * 1024).expect("both stated bounds are nonzero"),
            "the width flags state the run's typed evidence policy"
        );
        for (args, flag) in [
            (args(0, 10_000, 32), "--chunk"),
            (args(2, 0, 32), "--max-block-range"),
            (args(2, 10_000, 0), "--checkpoint-cadence"),
        ] {
            match args.validate() {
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
        match blocks.validate() {
            Err(CliError::InvalidArgument(message)) => assert!(
                message.contains("--max-unfinalized-blocks")
                    && message.contains("at least one block"),
                "{message}"
            ),
            other => panic!("a zero block cap must refuse: {other:?}"),
        }

        let mut bytes = args(2, 10_000, 32);
        bytes.max_evidence_bytes = 0;
        match bytes.validate() {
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

    /// Zero is not a cadence: it would silently disable the market-wide gate for
    /// the whole run, so the projection that states the policy refuses it.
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
}
