//! The coordinator-driven run entry: ONE call assembles a family's
//! adapter, the durable cursor store and the serialized coordinator, drives the
//! loop toward a target, and returns the derived report a surface renders.
//!
//! The family match is exhaustive: V4, every V3 subclass and every V2 family are
//! assembled here, so a cutover through this entry serves all three families and
//! cannot silently skip one.
//!
//! The ceiling is a TARGET, never a pin: one header read resolves it and each
//! pool reaches it through its own coverage. Batch pins stay per batch (ADR-119
//! D2), so a run can legitimately report different snapshot heights per pool.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::Address;
use degenbot_core::runtime::bridged_block_on;
use degenbot_db::pool_updater::V4PoolBootstrapState;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_rpc::chain_evidence::{resolve_anchor_at, ChainEvidenceError};
use degenbot_rpc::factory_enumeration::{enumerate_factory_pools, FactoryEnumerator};
use degenbot_rpc::provider::AlloyProvider;
use hashbrown::HashMap;
use thiserror::Error;

use crate::coordinator::{
    CoordinatorError, CoordinatorTrace, DbPoolSyncStore, PoolSyncAdapter, PoolSyncCoordinator,
    PoolSyncStore, SyncReportView,
};
use crate::family_sync::{V2AdapterSpec, V2PoolAdapter, V3AdapterSpec, V3PoolAdapter};
use crate::fetch::PoolFamily;
use crate::spec::ExchangeSpec;
use crate::v4_events::key_from_row;
use crate::v4_events::V4PoolEvents;
use crate::v4_read::{V4ChainAdapter, V4ReadIdentity, V4SnapshotReadPlan};

/// How many blocks one log request may cover. The Base node caps
/// `eth_getLogs` at 20,000 results; 2,000 blocks of dense V4 manager logs
/// stay under that cap.
const MAX_BLOCKS_PER_REQUEST: u64 = 2_000;

/// How many serialized steps one run may spend before it reports the budget.
pub const MAX_STEPS: usize = 256;

/// The production snapshot batch width for a coordinated exchange run.
///
/// 8,192 pools gives bounded, more frequent snapshot commits: a 95k-pool live
/// backlog takes ~12 snapshot batches (80k takes 10), leaving the 65 bounded
/// 100k-block catch-up chunks plus snapshot batches well inside the 256-step
/// run budget. Each batch's bitmap waves stream up to the full in-flight bound
/// inside the 1,024-block pin-age budget.
pub const DEFAULT_SNAPSHOT_BATCH_SIZE: usize = 8_192;

/// Why a coordinator-driven run refused or failed.
#[derive(Debug, Error)]
pub enum CoordinatorRunError {
    /// The coordinator refused (store, adapter, pin or hash failure).
    #[error(transparent)]
    Coordinator(#[from] CoordinatorError),
    /// A census read failed.
    #[error("reading the exchange's committed state failed: {0}")]
    Db(#[from] degenbot_db::DbError),
    /// The node could not state the ceiling's block.
    #[error("the node could not resolve the run's ceiling: {0}")]
    Ceiling(#[from] ChainEvidenceError),
    /// A V4 exchange has no configured `PoolManager`.
    #[error("exchange {exchange_id} has no configured PoolManager on chain {chain_id}")]
    MissingPoolManager {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// The chain.
        chain_id: i64,
    },
    /// The factory census could not be read.
    #[error("reading the factory census for exchange {exchange_id} failed: {reason}")]
    Census {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// Why the census failed.
        reason: String,
    },
    /// The family's adapter could not be assembled from the census.
    #[error("assembling exchange {exchange_id}'s adapter failed: {reason}")]
    Assembly {
        /// The `exchanges.id`.
        exchange_id: i64,
        /// Why assembly failed.
        reason: String,
    },
    /// A committed V4 row could not be projected onto a read identity.
    #[error("managed pool {managed_pool_id} has a malformed committed row: {reason}")]
    MalformedPool {
        /// The `managed_pools.id`.
        managed_pool_id: i64,
        /// Why the row could not be used.
        reason: String,
    },
}

/// One snapshot batch's wall-clock cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTiming {
    /// The batch's pin.
    pub pin: BlockCoordinate,
    /// How many pools the batch committed.
    pub subjects: usize,
    /// How long the step took.
    pub elapsed: Duration,
}

/// How the run stopped. Only [`RunStop::Complete`] claims the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStop {
    /// The derived report reached the target (or the exchange manages no pool).
    Complete,
    /// The cooperative cancel flag was observed between steps: the report is the
    /// partial state and the target was NOT reached.
    Cancelled,
    /// Factory (or PoolManager) evidence names pools the store has never seen, and
    /// no creation event was delivered for them: the exchange is UNRECONCILED, so
    /// the run is not complete and says why instead of pretending an empty registry
    /// is a finished one.
    DiscoveryIncomplete {
        /// How many factory-reported pools have no committed row. Zero for a
        /// family whose manager does not enumerate its pools.
        candidates: u64,
        /// Whether the discovery scan covered the whole creation history it
        /// needed: false when the lookback window truncated it.
        covered_history: bool,
        /// Whether the discovery scan was REFUSED because the node no longer
        /// serves the creation range (a family whose manager enumerates no
        /// candidates has only this signal).
        range_unavailable: bool,
    },
    /// The step budget ran out before the target was reached.
    StepBudget {
        /// The steps spent.
        steps: usize,
        /// The target the run was driving at, when a ceiling named one.
        target: Option<BlockCoordinate>,
    },
}

/// What a coordinator-driven run reports: the derived view plus the evidence a
/// surface renders beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorRunReport {
    /// The derived per-pool report (ADR-119 D8), read from the rows.
    pub view: SyncReportView,
    /// How the run stopped.
    pub stop: RunStop,
    /// One entry per snapshot batch that committed.
    pub batches: Vec<BatchTiming>,
    /// Snapshot batches that aborted uncommitted (pruning or a persist failure).
    pub aborted_batches: u64,
    /// How many registered pools exceed the factory candidates (`view.total()`
    /// minus `reported`). Non-zero means a pool entered the store from evidence
    /// outside the factory census: a reconciliation contradiction, recorded
    /// rather than hidden by a saturating subtraction.
    pub reconciliation_overshoot: u64,
    /// Pools marked `ResnapshotRequired` during the run.
    pub resnapshot_marks: u64,
    /// The factory's candidate addresses still without a committed row when the run
    /// stopped. Identities, so an operator sees WHICH pools were not reconciled.
    pub unreconciled: Vec<Address>,
}

impl CoordinatorRunReport {
    /// Whether the run reached the target it was driving at. A cancelled or
    /// budget-exhausted run is never complete, whatever its counters say.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.stop == RunStop::Complete
    }
}

/// Drive one exchange through the coordinator: assemble its family's adapter,
/// then catch up and snapshot until the target is reached, the cancel flag is
/// observed, or the step budget runs out.
///
/// # Errors
///
/// [`CoordinatorRunError::MissingPoolManager`] when a V4 exchange has no configured
/// `PoolManager`, [`CoordinatorRunError::MalformedPool`] when a committed row
/// cannot be projected onto a read identity, [`CoordinatorRunError::Census`] when
/// the factory enumeration or a census read fails,
/// [`CoordinatorRunError::Assembly`] when the family adapter cannot be built from
/// the census, [`CoordinatorRunError::Ceiling`] when the node cannot resolve the
/// ceiling's block, [`CoordinatorRunError::Db`] for a store read failure, and
/// [`CoordinatorRunError::Coordinator`] for any coordinator refusal.
pub fn run_exchange_sync(
    db: &PoolUpdaterDb<'_>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    match exchange.family {
        PoolFamily::V4 => run_v4(db, provider, exchange, ceiling, cancel, plan),
        PoolFamily::V2 => run_v2(
            db,
            provider,
            exchange,
            ceiling,
            cancel,
            plan,
            FactoryEnumerator::AllPairs,
        ),
        PoolFamily::AerodromeV2 => run_v2(
            db,
            provider,
            exchange,
            ceiling,
            cancel,
            plan,
            FactoryEnumerator::AllPools,
        ),
        PoolFamily::V3 | PoolFamily::AerodromeV3 => {
            run_v3(db, provider, exchange, ceiling, cancel, plan)
        }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the entry point owns the provider and hands a clone to the adapter, which consumes it"
)]
fn run_v4(
    db: &PoolUpdaterDb<'_>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let manager = db
        .pool_manager_for_exchange(exchange.chain_id, exchange.id)?
        .ok_or(CoordinatorRunError::MissingPoolManager {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
        })?;
    // ONE manager-scoped committed-row load feeds both the census and the
    // event half; later agent steps never reload the chain's V4 table.
    let states = db.v4_pool_bootstrap_states_for_manager(exchange.chain_id, manager)?;
    let identities = v4_census(&states, manager)?;
    let known: Vec<PoolSubject> = identities
        .iter()
        .map(|identity| PoolSubject::ManagedPool {
            id: identity.managed_pool_id(),
        })
        .collect();
    let events = V4PoolEvents::from_manager_states(
        db,
        Arc::new(provider.clone()),
        exchange.id,
        exchange.chain_id,
        manager,
        exchange.fee_denominator,
        MAX_BLOCKS_PER_REQUEST,
        &states,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 event half could not be built: {error}"),
    })?;
    let adapter = V4ChainAdapter::new(
        provider.clone(),
        exchange.chain_id.cast_unsigned(),
        plan,
        identities,
        events,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 read half could not be built: {error}"),
    })?;
    let store = DbPoolSyncStore::new(db, exchange.id);
    // The ceiling is a TARGET, resolved by ONE header read; no pin is forced.
    let target = resolve_target(&provider, ceiling)?;
    // No enumeration-based reconciliation for V4: the `PoolManager` singleton does
    // not list its pools, so the only discovery evidence is the `Initialize` scan.
    // The uniform rule therefore leans on `covered_history` here: a V4 run whose
    // scan window was truncated cannot claim an empty registry is complete.
    let coordinator = assemble(adapter, store, exchange.id, &plan, &known)?;
    drive_assembled(
        coordinator,
        RunContext {
            target,
            reported: 0,
            cancel,
            candidates: Vec::new(),
            recheck: Box::new(empty_recheck),
            durable_coverage: Box::new(durable_coverage_reader(db, exchange.chain_id, exchange.id)),
        },
    )
}

/// Assemble the V4 run WITHOUT driving it.
///
/// The same split as [`assemble_v2_run`]: each family is monomorphic, so the adapter
/// trait's associated payload types never have to be unified.
///
/// # Errors
///
/// [`CoordinatorRunError::MissingPoolManager`] when the exchange has no manager,
/// [`CoordinatorRunError::MalformedPool`] when a read half cannot be built, and the
/// census, target or store failures the run entry reports.
pub fn assemble_v4_run<'a>(
    db: &'a PoolUpdaterDb<'a>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    plan: V4SnapshotReadPlan,
    cancel: &'a AtomicBool,
) -> Result<
    (
        PoolSyncCoordinator<V4ChainAdapter<V4PoolEvents<'a>>, DbPoolSyncStore<'a>>,
        RunContext<'a>,
    ),
    CoordinatorRunError,
> {
    let manager = db
        .pool_manager_for_exchange(exchange.chain_id, exchange.id)?
        .ok_or(CoordinatorRunError::MissingPoolManager {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
        })?;
    // ONE manager-scoped committed-row load feeds both the census and the
    // event half; later agent steps never reload the chain's V4 table.
    let states = db.v4_pool_bootstrap_states_for_manager(exchange.chain_id, manager)?;
    let identities = v4_census(&states, manager)?;
    let known: Vec<PoolSubject> = identities
        .iter()
        .map(|identity| PoolSubject::ManagedPool {
            id: identity.managed_pool_id(),
        })
        .collect();
    let events = V4PoolEvents::from_manager_states(
        db,
        Arc::new(provider.clone()),
        exchange.id,
        exchange.chain_id,
        manager,
        exchange.fee_denominator,
        MAX_BLOCKS_PER_REQUEST,
        &states,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 event half could not be built: {error}"),
    })?;
    let adapter = V4ChainAdapter::new(
        provider.clone(),
        exchange.chain_id.cast_unsigned(),
        plan,
        identities,
        events,
    )
    .map_err(|error| CoordinatorRunError::MalformedPool {
        managed_pool_id: 0,
        reason: format!("the V4 read half could not be built: {error}"),
    })?;
    let store = DbPoolSyncStore::new(db, exchange.id);
    let target = resolve_target(&provider, ceiling)?;
    let coordinator = assemble(adapter, store, exchange.id, &plan, &known)?;
    Ok((
        coordinator,
        RunContext {
            target,
            reported: 0,
            cancel,
            candidates: Vec::new(),
            recheck: Box::new(empty_recheck),
            durable_coverage: Box::new(durable_coverage_reader(db, exchange.chain_id, exchange.id)),
        },
    ))
}

/// The serialized loop every family shares: build the coordinator over the
/// adapter and the cursor store, then catch up and snapshot toward `target`,
/// stopping on the cancel flag or the step budget.
///
/// Family-specific assembly stops at the adapter, so this function names no
/// family type.
///
/// # Errors
///
/// [`CoordinatorRunError`] for any coordinator refusal (store, adapter, pin or
/// hash failure).
/// What a run needs once its coordinator exists: the target it drives toward, the
/// candidate count it reconciles against, whether the discovery scan covered all
/// history, and the cancel latch it observes.
pub struct RunContext<'a> {
    pub target: Option<BlockCoordinate>,
    pub reported: u64,
    pub cancel: &'a AtomicBool,
    /// The factory's candidate addresses with no committed row at assembly time.
    /// Completion requires EACH to hold a row, so a pool gained elsewhere cannot
    /// cancel an unreconciled candidate the way a count could.
    pub candidates: Vec<Address>,
    /// Re-reads those addresses and answers the ones still without a row.
    pub recheck: Box<dyn Fn(&[Address]) -> Result<Vec<Address>, CoordinatorRunError> + 'a>,
    /// The DURABLE coverage predicate: given whether this scan began at block 0, it
    /// records that fact when true and returns what the database says the exchange's
    /// discovery has ever covered. This — not a process-local scan bound — decides
    /// completion, so a resumed run can finish (ADR-120 P2).
    pub durable_coverage: Box<dyn Fn(bool) -> Result<bool, CoordinatorRunError> + 'a>,
}

/// The durable coverage closure for one exchange: records the claim when a scan
/// really began at block 0, then answers what the database holds. The answer is
/// cached for the run, so a multi-step run issues at most one claim write and one
/// read instead of UPDATE+SELECT on every step.
fn durable_coverage_reader<'a>(
    db: &'a PoolUpdaterDb<'a>,
    chain_id: i64,
    exchange_id: i64,
) -> impl Fn(bool) -> Result<bool, CoordinatorRunError> + 'a {
    let recorded = Cell::new(false);
    let covered = Cell::new(None::<bool>);
    move |scan_from_genesis| {
        if scan_from_genesis && !recorded.get() {
            if covered.get() != Some(true) {
                db.mark_exchange_discovered_from_genesis(chain_id, exchange_id)
                    .map_err(|error| CoordinatorRunError::Census {
                        exchange_id,
                        reason: format!("recording discovery coverage failed: {error}"),
                    })?;
                covered.set(Some(true));
            }
            recorded.set(true);
        }
        if let Some(answer) = covered.get() {
            return Ok(answer);
        }
        let answer = db
            .exchange_discovered_from_genesis(chain_id, exchange_id)
            .map_err(|error| CoordinatorRunError::Census {
                exchange_id,
                reason: format!("reading discovery coverage failed: {error}"),
            })?;
        covered.set(Some(answer));
        Ok(answer)
    }
}

/// A recheck for a family that enumerates no candidates: there is nothing to answer.
fn empty_recheck(_addresses: &[Address]) -> Result<Vec<Address>, CoordinatorRunError> {
    Ok(Vec::new())
}

/// Assemble a run's coordinator and stop there, so a caller that needs the step loop
/// (an interruption-aware driver, a fault campaign) composes exactly what the run
/// entry composes instead of rebuilding it.
///
/// # Errors
///
/// [`CoordinatorRunError`] from the composition, as the run entry reports it.
fn assemble<A: PoolSyncAdapter, S: PoolSyncStore>(
    adapter: A,
    store: S,
    exchange_id: i64,
    plan: &V4SnapshotReadPlan,
    known: &[PoolSubject],
) -> Result<PoolSyncCoordinator<A, S>, CoordinatorRunError> {
    PoolSyncCoordinator::new(adapter, store, exchange_id, plan.batch_size(), known)
        .map_err(CoordinatorRunError::Coordinator)
}

/// Drive an already-assembled coordinator to its stop condition.
///
/// # Errors
///
/// [`CoordinatorRunError`] when a step fails.
pub fn drive_assembled<A: PoolSyncAdapter, S: PoolSyncStore>(
    mut coordinator: PoolSyncCoordinator<A, S>,
    context: RunContext<'_>,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let RunContext {
        target,
        reported,
        cancel,
        candidates,
        recheck,
        durable_coverage,
    } = context;
    coordinator.recover_stale_snapshotting()?;
    let mut batches: Vec<BatchTiming> = Vec::new();
    let mut aborted_batches: u64 = 0;
    let mut resnapshot_marks: u64 = 0;
    let mut counted: usize = 0;
    let mut discovery_refused = false;
    let mut head_unverified = false;
    let mut stop = RunStop::StepBudget {
        steps: MAX_STEPS,
        target,
    };
    let mut unreconciled: Vec<Address> = Vec::new();
    for step_index in 0..MAX_STEPS {
        if cancel.load(Ordering::Acquire) {
            stop = RunStop::Cancelled;
            break;
        }
        let started = Instant::now();
        coordinator.step()?;
        let elapsed = started.elapsed();
        // The trace is append-only across steps: count only what this step added.
        let trace = coordinator.trace();
        for entry in &trace[counted..] {
            match entry {
                CoordinatorTrace::DiscoveryRangeUnavailable { .. } => discovery_refused = true,
                CoordinatorTrace::CatchUpHeadUnverified { .. } => head_unverified = true,
                CoordinatorTrace::SnapshotBatchAborted { .. } => aborted_batches += 1,
                CoordinatorTrace::PoolsMarkedResnapshotRequired { subjects, .. } => {
                    resnapshot_marks += u64::try_from(subjects.len()).unwrap_or(0);
                }
                CoordinatorTrace::SnapshotCommitted { pin, subjects } => {
                    batches.push(BatchTiming {
                        pin: *pin,
                        subjects: subjects.len(),
                        elapsed,
                    });
                }
                _ => {}
            }
        }
        counted = trace.len();
        let view = coordinator.report()?;
        // An empty registry is complete ONLY when the factory names no candidate
        // either: a factory address with no committed row is evidence the run has
        // not reconciled, so `total() == 0` alone is not success.
        // Discovery evidence is INDEPENDENT of how many pools were found: a
        // truncated or refused scan cannot be complete however many pools it
        // discovered, and every factory candidate must be reconciled.
        // Coverage is the fact the VERIFIED scan receipt produced: did its ACTUAL
        // scanned interval begin at block 0? A receipt stays provisional until the
        // coordinator verifies the scanned head and the apply commits; a refused
        // range or an unverified head can neither seed a claim nor permit
        // completion.
        let scan_from_genesis = coordinator.verified_scanned_from() == Some(0);
        let covered_from_scan =
            (durable_coverage)(scan_from_genesis && !discovery_refused && !head_unverified)?;
        // The decision is made of IDENTITIES, not counts: `missing` names every
        // factory candidate that still has no row, so no subtraction can absorb one.
        let missing = (recheck)(candidates.as_slice())?;
        let unreconciled_count = u64::try_from(missing.len()).unwrap_or(0);
        // Identities gate completion: every factory candidate must hold a row. An
        // overshoot (a row outside the census) is disclosure only and is recomputed on
        // the final report below, never a refusal by itself.
        if !covered_from_scan || discovery_refused || head_unverified || !missing.is_empty() {
            unreconciled = missing;
            stop = RunStop::DiscoveryIncomplete {
                candidates: unreconciled_count,
                covered_history: covered_from_scan,
                range_unavailable: discovery_refused,
            };
            break;
        }
        let reached = target.map_or_else(
            || view.total() == 0 || view.pending_count() == 0,
            |target| view.is_complete_for(target),
        );
        if reached {
            stop = RunStop::Complete;
            break;
        }
        if step_index + 1 == MAX_STEPS {
            stop = RunStop::StepBudget {
                steps: MAX_STEPS,
                target,
            };
        }
    }
    let final_view = coordinator.report()?;
    let reconciliation_overshoot = final_view.total().saturating_sub(reported);
    Ok(CoordinatorRunReport {
        view: final_view,
        reconciliation_overshoot,
        stop,
        batches,
        aborted_batches,
        resnapshot_marks,
        unreconciled,
    })
}
/// The exchange's committed V4 pools as read identities, projected from the
/// one manager-scoped committed-row load the run already owns.
fn v4_census(
    rows: &HashMap<(Address, alloy::primitives::B256), V4PoolBootstrapState>,
    manager: Address,
) -> Result<Vec<V4ReadIdentity>, CoordinatorRunError> {
    let mut identities = Vec::with_capacity(rows.len());
    for ((row_manager, pool_id), state) in rows {
        if *row_manager != manager {
            continue;
        }
        let key = key_from_row(&state.key).ok_or(CoordinatorRunError::MalformedPool {
            managed_pool_id: state.state.pool_id,
            reason: String::from("its fee or tick spacing does not fit the key widths"),
        })?;
        identities.push(V4ReadIdentity::new(
            state.state.pool_id,
            *row_manager,
            key,
            *pool_id,
        ));
    }
    Ok(identities)
}

/// The factory's pools as the census the address-keyed adapters take:
/// `(pools.id, address)` for every enumerated pool that already has a committed
/// row whose exchange and kind match this run.
///
/// A pool the factory reports but the database does not hold is deliberately
/// ABSENT: it is discovered later by its own creation event (ADR-119 D6), which
/// keeps the naming door the only id source here.
fn factory_census(
    db: &PoolUpdaterDb<'_>,
    exchange: &ExchangeSpec,
    provider: &AlloyProvider,
    enumerator: FactoryEnumerator,
) -> Result<(Vec<(i64, Address)>, Vec<Address>), CoordinatorRunError> {
    // The census is read at ONE stated height, not `latest`: a discovery
    // enumeration still names where it read, so no read outs this run bypasses
    // an explicit block.
    let head = bridged_block_on(provider.get_block_number()).map_err(|error| {
        CoordinatorRunError::Census {
            exchange_id: exchange.id,
            reason: format!("the head read failed: {error}"),
        }
    })?;
    let addresses = bridged_block_on(enumerate_factory_pools(
        provider,
        exchange.factory,
        enumerator,
        Some(head),
    ))
    .map_err(|error| CoordinatorRunError::Census {
        exchange_id: exchange.id,
        reason: format!("the factory enumeration failed: {error}"),
    })?;
    // Scope-corrected: an address whose committed row belongs to ANOTHER exchange
    // or family is not a candidate for this run and must not inflate the
    // reconciliation count, or a shared factory leaves this exchange
    // perpetually incomplete.
    let mut row_less: Vec<Address> = Vec::new();
    let mut census = Vec::with_capacity(addresses.len());
    for address in addresses {
        let row = db
            .pool_by_address(address, exchange.chain_id)
            .map_err(|error| CoordinatorRunError::Census {
                exchange_id: exchange.id,
                reason: format!("reading pool {address}'s row failed: {error}"),
            })?;
        let Some(row) = row else {
            // No committed row: the factory that enumerated it IS this exchange's
            // factory, so it is a genuine unregistered candidate.
            row_less.push(address);
            continue;
        };
        if row.exchange_id != exchange.id || row.kind != exchange.name {
            // Another exchange's or family's pool: out of scope, never a candidate.
            continue;
        }
        census.push((row.id, address));
    }
    // The factory-reported total travels with the census instead of a pre-run
    // "candidates" count: the run reconciles EVERY candidate against the rows,
    // so a subset discovery cannot mask an unreconciled one.
    Ok((census, row_less))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the entry point owns the provider and hands a clone to the adapter, which consumes it"
)]
fn run_v3(
    db: &PoolUpdaterDb<'_>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let (census, candidates) =
        factory_census(db, exchange, &provider, FactoryEnumerator::AllPools)?;
    let known: Vec<PoolSubject> = census
        .iter()
        .map(|(pool_id, _)| PoolSubject::Pool { id: *pool_id })
        .collect();
    let adapter = V3PoolAdapter::new(
        db,
        Arc::new(provider.clone()),
        V3AdapterSpec {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
            factory: exchange.factory,
            // `exchange.name` IS the `pools.kind` discriminator, so the marker
            // fence keeps resolving from the pool's own committed kind.
            kind: exchange.name.clone(),
            fee_denominator: exchange.fee_denominator,
        },
        &census,
    )
    .map_err(|error| CoordinatorRunError::Assembly {
        exchange_id: exchange.id,
        reason: format!("the V3 adapter could not be built: {error}"),
    })?;
    let store = DbPoolSyncStore::new(db, exchange.id);
    let target = resolve_target(&provider, ceiling)?;
    let reconciled = u64::try_from(known.len()).unwrap_or(0);
    let recheck = |addresses: &[Address]| -> Result<Vec<Address>, CoordinatorRunError> {
        let mut missing = Vec::new();
        for address in addresses {
            if db.pool_by_address(*address, exchange.chain_id)?.is_none() {
                missing.push(*address);
            }
        }
        Ok(missing)
    };
    let reported = reconciled.saturating_add(u64::try_from(candidates.len()).unwrap_or(0));
    let coordinator = assemble(adapter, store, exchange.id, &plan, &known)?;
    drive_assembled(
        coordinator,
        RunContext {
            target,
            reported,
            cancel,
            candidates,
            recheck: Box::new(recheck),
            durable_coverage: Box::new(durable_coverage_reader(db, exchange.chain_id, exchange.id)),
        },
    )
}

fn run_v2(
    db: &PoolUpdaterDb<'_>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
    enumerator: FactoryEnumerator,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let (coordinator, context) =
        assemble_v2_run(db, provider, exchange, ceiling, &plan, cancel, enumerator)?;
    drive_assembled(coordinator, context)
}

/// Assemble the V2 run WITHOUT driving it.
///
/// This is the composition `run_v2` uses, named so a caller that needs the step loop
/// composes exactly what the run entry composes. A test that rebuilt this assembly
/// itself would drift the moment the real composition changed.
///
/// # Errors
///
/// [`CoordinatorRunError`] from the census, the adapter, the target or the store.
pub fn assemble_v2_run<'a>(
    db: &'a PoolUpdaterDb<'a>,
    provider: AlloyProvider,
    exchange: &'a ExchangeSpec,
    ceiling: Option<u64>,
    plan: &V4SnapshotReadPlan,
    cancel: &'a AtomicBool,
    enumerator: FactoryEnumerator,
) -> Result<
    (
        PoolSyncCoordinator<V2PoolAdapter<'a>, DbPoolSyncStore<'a>>,
        RunContext<'a>,
    ),
    CoordinatorRunError,
> {
    let (census, candidates) = factory_census(db, exchange, &provider, enumerator)?;
    let known: Vec<PoolSubject> = census
        .iter()
        .map(|(pool_id, _)| PoolSubject::Pool { id: *pool_id })
        .collect();
    let adapter = V2PoolAdapter::new(
        db,
        Arc::new(provider.clone()),
        V2AdapterSpec {
            exchange_id: exchange.id,
            chain_id: exchange.chain_id,
            factory: exchange.factory,
            kind: exchange.name.clone(),
            fee_denominator: exchange.fee_denominator,
            // `0` for `aerodrome_v2`, whose fee the factory answers per pool.
            fee_token: exchange.v2_fee_token.unwrap_or(0),
        },
        &census,
    )
    .map_err(|error| CoordinatorRunError::Assembly {
        exchange_id: exchange.id,
        reason: format!("the V2 adapter could not be built: {error}"),
    })?;
    let store = DbPoolSyncStore::new(db, exchange.id);
    let target = resolve_target(&provider, ceiling)?;
    let coordinator = assemble(adapter, store, exchange.id, plan, &known)?;
    let reconciled = u64::try_from(known.len()).unwrap_or(0);
    let recheck = |addresses: &[Address]| -> Result<Vec<Address>, CoordinatorRunError> {
        let mut missing = Vec::new();
        for address in addresses {
            if db.pool_by_address(*address, exchange.chain_id)?.is_none() {
                missing.push(*address);
            }
        }
        Ok(missing)
    };
    Ok((
        coordinator,
        RunContext {
            target,
            reported: reconciled.saturating_add(u64::try_from(candidates.len()).unwrap_or(0)),
            cancel,
            candidates,
            recheck: Box::new(recheck),
            durable_coverage: Box::new(durable_coverage_reader(db, exchange.chain_id, exchange.id)),
        },
    ))
}

/// Resolve the ceiling to the ONE target coordinate, with one header read.
fn resolve_target(
    provider: &AlloyProvider,
    ceiling: Option<u64>,
) -> Result<Option<BlockCoordinate>, CoordinatorRunError> {
    match ceiling {
        Some(number) => {
            let anchor = bridged_block_on(resolve_anchor_at(provider, number))?;
            Ok(Some(BlockCoordinate::new(anchor.number(), anchor.hash())))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use std::rc::Rc;

    use alloy::primitives::B256;

    use super::*;
    use crate::coordinator::{AdapterError, PoolSyncEvent, ScanReceipt, SnapshotRead};
    use degenbot_db::fixture::FixtureDb;
    use tempfile::TempDir;

    pub(super) struct ReceiptedScanAdapter {
        head: BlockCoordinate,
        receipt_from: Option<u64>,
        requested: Rc<Cell<Option<u64>>>,
    }

    impl PoolSyncAdapter for ReceiptedScanAdapter {
        type EventPayload = ();
        type SnapshotPayload = ();

        fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
            Ok(self.head)
        }

        fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
            if block_number == self.head.block_number() {
                Ok(self.head.block_hash())
            } else {
                Ok(B256::ZERO)
            }
        }

        fn scan_events(
            &mut self,
            after_block: u64,
            _through: BlockCoordinate,
        ) -> Result<ScanReceipt<Self::EventPayload>, AdapterError> {
            self.requested.set(Some(after_block));
            Ok(ScanReceipt::new(Vec::new(), self.receipt_from))
        }

        fn scanned_from(&self) -> Option<u64> {
            Some(0)
        }

        fn read_snapshot(
            &mut self,
            _pin: BlockCoordinate,
            _subjects: &[PoolSubject],
        ) -> Result<Vec<SnapshotRead<Self::SnapshotPayload>>, AdapterError> {
            Ok(Vec::new())
        }

        fn persist_snapshot(
            &mut self,
            _pin: BlockCoordinate,
            _reads: &[SnapshotRead<Self::SnapshotPayload>],
            _family: Option<&rusqlite::Connection>,
        ) -> Result<(), AdapterError> {
            Ok(())
        }

        fn apply_event(
            &mut self,
            _event: &PoolSyncEvent<Self::EventPayload>,
            _family: Option<&rusqlite::Connection>,
        ) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    #[test]
    fn durable_coverage_records_at_most_one_claim_write_per_run() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("durable-coverage.db");
        let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
        let exchange_id = fixture
            .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
            .unwrap()
            .id;
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let durable_coverage = durable_coverage_reader(&updater, 1, exchange_id);

        assert!(
            !durable_coverage(false).unwrap(),
            "no claim exists before a genesis scan"
        );
        let before_mark = fixture.lock().total_changes();
        assert!(
            durable_coverage(true).unwrap(),
            "a genesis scan records the claim"
        );
        let after_mark = fixture.lock().total_changes();
        assert!(
            after_mark > before_mark,
            "the first genesis answer writes the claim"
        );
        assert!(
            durable_coverage(true).unwrap(),
            "the cached claim still answers true"
        );
        assert_eq!(
            fixture.lock().total_changes(),
            after_mark,
            "later steps issue no second claim write"
        );
    }

    #[test]
    fn a_custom_adapters_actual_scan_bound_gates_the_genesis_claim() {
        for receipt_from in [None, Some(80)] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("custom-scan-bound.db");
            let (fixture, _state) = FixtureDb::open_for_writes(&path).unwrap();
            let exchange_id = fixture
                .upsert_exchange(1, "uniswap_v2", Address::repeat_byte(0xf3), None)
                .unwrap()
                .id;
            let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
            let requested = Rc::new(Cell::new(None));
            let adapter = ReceiptedScanAdapter {
                head: BlockCoordinate::new(100, B256::repeat_byte(0xab)),
                receipt_from,
                requested: Rc::clone(&requested),
            };
            let coordinator = PoolSyncCoordinator::new(
                adapter,
                DbPoolSyncStore::new(&updater, exchange_id),
                exchange_id,
                4,
                &[],
            )
            .unwrap();
            let cancel = AtomicBool::new(false);
            let context = RunContext {
                target: None,
                reported: 0,
                cancel: &cancel,
                candidates: Vec::new(),
                recheck: Box::new(empty_recheck),
                durable_coverage: Box::new(durable_coverage_reader(&updater, 1, exchange_id)),
            };
            let report = drive_assembled(coordinator, context).unwrap();
            assert_eq!(
                requested.get(),
                Some(0),
                "the coordinator requested a block-0 scan"
            );
            assert!(
                !report.is_complete(),
                "actual bound {receipt_from:?} must not complete from requested block 0"
            );
            assert_eq!(
                report.stop,
                RunStop::DiscoveryIncomplete {
                    candidates: 0,
                    covered_history: false,
                    range_unavailable: false,
                }
            );
            let claim: Option<i64> = fixture
                .lock()
                .query_row(
                    "SELECT discovered_from_genesis FROM exchanges WHERE chain_id = 1 AND id = ?1",
                    [exchange_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                claim, None,
                "actual bound {receipt_from:?} writes no genesis claim"
            );
        }
    }
}
