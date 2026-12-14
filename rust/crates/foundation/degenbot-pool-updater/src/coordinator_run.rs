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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::Address;
use degenbot_core::runtime::bridged_block_on;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::PoolUpdaterDb;
use degenbot_rpc::chain_evidence::{resolve_anchor_at, ChainEvidenceError};
use degenbot_rpc::factory_enumeration::{enumerate_factory_pools, FactoryEnumerator};
use degenbot_rpc::provider::AlloyProvider;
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

/// How many blocks one log request may cover.
const MAX_BLOCKS_PER_REQUEST: u64 = 10_000;

/// How many serialized steps one run may spend before it reports the budget.
const MAX_STEPS: usize = 256;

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
    let identities = v4_census(db, exchange.chain_id, manager)?;
    let known: Vec<PoolSubject> = identities
        .iter()
        .map(|identity| PoolSubject::ManagedPool {
            id: identity.managed_pool_id(),
        })
        .collect();
    let events = V4PoolEvents::new(
        db,
        Arc::new(provider.clone()),
        exchange.id,
        exchange.chain_id,
        manager,
        exchange.fee_denominator,
        MAX_BLOCKS_PER_REQUEST,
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
    drive(
        adapter,
        store,
        exchange.id,
        &known,
        &plan,
        target,
        cancel,
        0,
        discovery_covers_history(&provider)?,
    )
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
fn drive<A: PoolSyncAdapter, S: PoolSyncStore>(
    adapter: A,
    store: S,
    exchange_id: i64,
    known: &[PoolSubject],
    plan: &V4SnapshotReadPlan,
    target: Option<BlockCoordinate>,
    cancel: &AtomicBool,
    reported: u64,
    covered_history: bool,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
    let mut coordinator =
        PoolSyncCoordinator::new(adapter, store, exchange_id, plan.batch_size(), known)?;
    coordinator.recover_stale_snapshotting()?;
    let mut batches: Vec<BatchTiming> = Vec::new();
    let mut aborted_batches: u64 = 0;
    let mut resnapshot_marks: u64 = 0;
    let mut counted: usize = 0;
    let mut discovery_refused = false;
    let mut stop = RunStop::StepBudget {
        steps: MAX_STEPS,
        target,
    };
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
        let outstanding = reported.saturating_sub(view.total());
        if !covered_history || discovery_refused || outstanding > 0 {
            stop = RunStop::DiscoveryIncomplete {
                candidates: outstanding,
                covered_history,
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
    })
}
/// The exchange's committed V4 pools as read identities (the census).
fn v4_census(
    db: &PoolUpdaterDb<'_>,
    chain_id: i64,
    manager: Address,
) -> Result<Vec<V4ReadIdentity>, CoordinatorRunError> {
    let rows = db.v4_pool_bootstrap_states(chain_id)?;
    let mut identities = Vec::with_capacity(rows.len());
    for ((row_manager, pool_id), state) in rows {
        if row_manager != manager {
            continue;
        }
        let key = key_from_row(&state.key).ok_or(CoordinatorRunError::MalformedPool {
            managed_pool_id: state.state.pool_id,
            reason: String::from("its fee or tick spacing does not fit the key widths"),
        })?;
        identities.push(V4ReadIdentity::new(
            state.state.pool_id,
            row_manager,
            key,
            pool_id,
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
) -> Result<(Vec<(i64, Address)>, u64), CoordinatorRunError> {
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
    let mut reconciled: u64 = 0;
    let mut row_less: u64 = 0;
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
            row_less += 1;
            continue;
        };
        if row.exchange_id != exchange.id || row.kind != exchange.name {
            // Another exchange's or family's pool: out of scope, never a candidate.
            continue;
        }
        census.push((row.id, address));
        reconciled += 1;
    }
    // The factory-reported total travels with the census instead of a pre-run
    // "candidates" count: the run reconciles EVERY candidate against the rows,
    // so a subset discovery cannot mask an unreconciled one.
    Ok((census, reconciled + row_less))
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
    drive(
        adapter,
        store,
        exchange.id,
        &known,
        &plan,
        target,
        cancel,
        candidates,
        discovery_covers_history(&provider)?,
    )
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the entry point owns the provider and hands a clone to the adapter, which consumes it"
)]
fn run_v2(
    db: &PoolUpdaterDb<'_>,
    provider: AlloyProvider,
    exchange: &ExchangeSpec,
    ceiling: Option<u64>,
    cancel: &AtomicBool,
    plan: V4SnapshotReadPlan,
    enumerator: FactoryEnumerator,
) -> Result<CoordinatorRunReport, CoordinatorRunError> {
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
    drive(
        adapter,
        store,
        exchange.id,
        &known,
        &plan,
        target,
        cancel,
        candidates,
        discovery_covers_history(&provider)?,
    )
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

/// Whether the discovery scan interval actually included the chain start.
///
/// The empty-live scan looks back `DISCOVERY_LOOKBACK_BLOCKS`; history is covered/// only when that window reaches GENESIS, i.e. when the scan begins at block 0.
/// Stated over the scanned interval rather than the head height, because the
/// two are only equal while the interval is inclusive of block 0.
fn discovery_covers_history(provider: &AlloyProvider) -> Result<bool, CoordinatorRunError> {
    let head = bridged_block_on(provider.get_block_number()).map_err(|error| {
        CoordinatorRunError::Census {
            exchange_id: 0,
            reason: format!("the head read failed: {error}"),
        }
    })?;
    let scanned_from = head.saturating_sub(crate::coordinator::DISCOVERY_LOOKBACK_BLOCKS);
    Ok(scanned_from == 0)
}
