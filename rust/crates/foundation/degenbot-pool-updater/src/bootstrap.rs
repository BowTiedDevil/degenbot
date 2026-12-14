//! The pool snapshot bootstrap: enumerate a factory's pools, read each pool's state
//! at ONE pinned block, and commit them as synthesized chunks under the EXISTING
//! marker contract (ADR-111 D2/D7, card OUB6B7, fix wave FW1).
//!
//! [`run_pool_bootstrap`] is the pruned-node path. A factory that keeps an
//! append-only pool array answers its pool set as a READ
//! (`degenbot_rpc::factory_enumeration`), and each enumerated pool's state is read at
//! ONE block through the storage read leafs (`degenbot_rpc::read_v2_pool_state` for
//! the reserve pairs, `degenbot_rpc::fetch_tick_map` for a V3-family pool's complete
//! map, plus the pool's own immutable identity reads). The bootstrap issues ZERO
//! `eth_getLogs` requests.
//!
//! # ONE read block, and the marker claims only that block
//!
//! The run resolves its read block ONCE - the caller's pin, refused above the
//! observed finalized watermark, else the journal-free ceiling itself - and every
//! enumeration and state read in the run happens at that block. The exchange marker
//! then claims exactly what was read: it is written ONCE, in the FINAL batch's
//! transaction, as `last_update_block = H`, `cursor_origin = 'continuous'`, and
//! `last_update_block_hash = hash(block H)`.
//!
//! No earlier batch states a marker. Each one commits its rows and maps through
//! [`PoolChunkEvidence::staged`], which writes no cursor at all, so an interrupt
//! leaves the exchange row exactly as it was (a cold-boot row keeps its null marker)
//! and the next run continues over the rows already committed. A marker that claimed
//! an intermediate batch's block would be a completeness claim over pool creations
//! and liquidity events the remaining batches never read - the hole ADR-111's
//! journal-free rule exists to prevent.
//!
//! A resumed run re-reads only what it must: a committed row's CREATION is never
//! repeated - its identity is immutable, so the row is skipped as creation work.
//! What a held row may still owe is a REFRESH, and refreshes are a different
//! arrangement from staged creations: a dynamic row (a reserve pair, a dynamic
//! V3 pool) has its identity/fee - and, for V3, its whole map - re-read at the
//! new run's block during the run, but the refreshed values are written ONLY
//! inside the final anchored commit, bound to the marker that claims them. An
//! interrupted or capped rerun therefore binds nothing mutable: the old fee
//! stays with the old map under the old marker, and the only durable partial
//! state an interruption leaves is staged creation rows, which the downgrade
//! gate refuses ordinary sync over until a completing bootstrap claims them.
//!
//! # The V3-family arm creates its rows
//!
//! A V3-family pool has no creation event on this path, so the bootstrap reads the
//! pool's own identity - `token0()`, `token1()`, `tickSpacing()`, and the family's
//! fee accessor (the factory's `getSwapFee(pool)` for Aerodrome CL, else the pool's
//! `fee()`) - in ONE Multicall3 batch per wave, writes the row, and hydrates the pool's
//! complete map at the read block. An enumerated pool the run could not process is
//! [`BootstrapStop::Unprocessed`] and never a zero-remaining `Complete`.
//!
//! # Rows-only batches are storage work, not progress claims
//!
//! `batch_size` is a TOTAL budget: one transaction carries at most that many pools
//! across every exchange the run holds, so the documented pools-per-transaction
//! contract is the transaction's real width.
//!
//! # The terminal epilogue always runs
//!
//! Once the run is admitted, every failure path - the chain binding, an enumeration,
//! a state read, a chunk commit - returns through ONE terminal stop, mirroring the
//! unified engine's own epilogue, so the run registry never stays active.

use std::num::NonZeroUsize;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::{Address, Bytes, B256, U128, U256};
use alloy::sol_types::SolCall;
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_core::runtime::get_runtime;
use degenbot_db::pool_updater::V4PoolBootstrapState;
use degenbot_db::sync::{
    ChunkCommitError, FinalizedWatermark, JournalFreeTarget, Mode, PoolChunkApply,
    PoolChunkEvidence, PoolChunkWriter, ProjectionId, ProjectionWriterGuard, RunOutcome, RunRecord,
    RunRegistry, RunStart, StopReason, SyncError,
};
use degenbot_db::v4_replay_sidecar::V4ReplaySidecar;
use degenbot_db::{
    ApplyLiquidityAtTick, BlockLog, DbError, LiquidityWriteSet, PoolUpdaterDb, V2PoolRowInput,
    V3PoolRowInput, V4PoolRowInput,
};
use degenbot_pools::V4PoolKey;
use degenbot_rpc::block_target::{observe_target_ceiling, BlockTargetError, TargetObservations};
use degenbot_rpc::chain_evidence::{resolve_anchor_at, ChainEvidenceError};
use degenbot_rpc::factory_enumeration::{
    enumerate_factory_pools_with_concurrency, EnumerationOutcome, EnumerationProgress,
    FactoryEnumerator,
};
use degenbot_rpc::multicall3::{multicall3_batch, MulticallOutcome};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_rpc::{
    fetch_tick_maps, fetch_v4_scalars, fetch_v4_snapshots, read_v2_pool_states, V2PairFamily,
    V2PoolState, V4PoolSnapshotSpec,
};
use hashbrown::HashMap as BrownMap;

use crate::fetch::PoolFamily;
use crate::registry::{
    DiscoveredIdentitySet, DiscoveredPoolIdentity, DiscoveredPoolSets, RegistryError,
};
use crate::spec::{load_active_exchange_specs, ExchangeSpec, RpcFeeCall};
use crate::v4_replay_verify::{
    check_replayed_pool, replay_pool_ticks, replayed_tick_map,
    verify_v4_replay_sidecar_with_controls, V4ReplayVerifyError, V4ReplayVerifyProgress,
    V4ReplayVerifySink, V4_REPLAY_SCALAR_BATCH,
};

alloy::sol! {
    /// The V3-family pool reads a bootstrap needs to CREATE a row without a creation
    /// event. Factory, tokens, and spacing bind the pool to the activated exchange;
    /// `fee` is the canonical-V3 per-pool numerator and is left unread for a family
    /// whose fee lives on its factory.
    interface IBootstrapV3Pool {
        function factory() external view returns (address);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function tickSpacing() external view returns (int24);
        function fee() external view returns (uint24);
    }

    /// Aerodrome's CL factory: the authoritative per-pool swap fee.
    interface IBootstrapClFactory {
        function getSwapFee(address pool) external view returns (uint24);
    }
}

/// The pools one transaction commits, counted ACROSS every exchange the run holds:
/// the batch is the transaction's real width, not a per-exchange allowance.
pub const BOOTSTRAP_BATCH_SIZE: usize = 1024;

/// The command family a bootstrap's run records, so the registry's repeated-request
/// comparison names the bootstrap rather than the pool sync.
pub const POOL_BOOTSTRAP_FAMILY: &str = "pool-bootstrap";

/// The first block a cold-boot exchange's first chunk starts: block 1, one past the
/// genesis marker an `exchanges` row cannot state as "processed".
const BOOTSTRAP_START: u64 = 1;

const V2_SNAPSHOT_READ_CONCURRENCY: NonZeroUsize = match NonZeroUsize::new(16) {
    Some(value) => value,
    None => NonZeroUsize::MIN,
};

/// The in-flight V4 snapshot read count used unless a measurement requests another.
const V4_SNAPSHOT_READ_CONCURRENCY_DEFAULT: usize = 64;

/// The configured V4 read concurrency: zero means the default. Kept settable so the
/// cost of a wave can be observed at more than one setting rather than assumed.
static V4_SNAPSHOT_READ_CONCURRENCY: AtomicUsize = AtomicUsize::new(0);

/// The in-flight read count a V4 snapshot wave uses.
#[must_use]
pub fn v4_snapshot_read_concurrency() -> NonZeroUsize {
    let configured = V4_SNAPSHOT_READ_CONCURRENCY.load(Ordering::Relaxed);
    let value = if configured == 0 {
        V4_SNAPSHOT_READ_CONCURRENCY_DEFAULT
    } else {
        configured
    };
    NonZeroUsize::new(value).unwrap_or(NonZeroUsize::MIN)
}

/// Set the V4 snapshot read concurrency; `0` restores the default. A caller measures
/// the cost of a wave at two settings and compares, so the value is evidence-gated
/// rather than a constant nobody questioned.
pub fn set_v4_snapshot_read_concurrency(concurrency: usize) {
    V4_SNAPSHOT_READ_CONCURRENCY.store(concurrency, Ordering::Relaxed);
}

/// The cadence of the operator-facing enumeration line. A leg is 1024 entries, so a
/// 3M-pair scan would otherwise print 3000 lines; the throttle keeps the console readable
/// while still proving forward progress inside the enumeration (the final leg always logs).
const ENUMERATION_LOG_INTERVAL: Duration = Duration::from_secs(2);

/// A bootstrap's refusal.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// The observed head could not name a snapshot block.
    #[error("block target: {0}")]
    Target(#[from] BlockTargetError),
    /// The injected endpoint is not the run's chain, or the read block's anchor could
    /// not be resolved.
    #[error("chain evidence: {0}")]
    Chain(#[from] ChainEvidenceError),
    /// An externally discovered registry is malformed or names another snapshot.
    #[error("pool registry: {0}")]
    Registry(#[from] RegistryError),
    /// The fence hierarchy, the typed chunk capability, or the run registry refused.
    /// The refused chunk rolled back, so nothing advanced.
    #[error("coordination: {0}")]
    Sync(#[from] SyncError),
    /// A state, identity, or enumeration read failed.
    #[error("{0}")]
    Provider(#[from] ProviderError),
    /// A row read or the relational apply failed; the chunk's transaction rolled back.
    #[error("{0}")]
    Db(#[from] DbError),
    /// A zero batch size would commit no progress and never terminate the loop.
    #[error("a pool bootstrap needs a non-zero batch size")]
    InvalidBatchSize,
    /// The caller's signed database chain id cannot name an RPC chain.
    #[error("chain id {chain_id} cannot be represented as an RPC chain id")]
    InvalidChainId {
        /// The unrepresentable chain id.
        chain_id: i64,
    },
    /// The observed head names no block a snapshot could read (a chain at genesis, or
    /// a pin of block 0).
    #[error("the observed head names no snapshot block (ceiling {ceiling})")]
    NoSnapshotBlock {
        /// The block the run could pin (the observed journal-free ceiling).
        ceiling: u64,
    },
    /// The caller pinned a block above the journal-free ceiling: a snapshot may not
    /// claim a block this run cannot prove finalized.
    #[error(
        "the pinned block {pinned} sits above the observed journal-free ceiling {ceiling}: a \
         snapshot reads only finalized blocks"
    )]
    PinAboveCeiling {
        /// The caller's pin.
        pinned: u64,
        /// The lower of the observed tip and the finalized watermark.
        ceiling: u64,
    },
    /// The observed head does not clear the marker the run's first batch would have to
    /// sit above.
    #[error(
        "the snapshot block {observed} does not advance past the stored marker {marker}: a \
         bootstrap reads above the claim it will publish"
    )]
    Unadvanced {
        /// The block the run could pin.
        observed: u64,
        /// The stored marker it must exceed.
        marker: u64,
    },
    /// An enumerated pool answered a shape the exchange does not declare.
    #[error(
        "pool {pool} ({exchange}) answered {answered}; the exchange enumerates {declared:?} pools \
         from {factory}"
    )]
    ShapeMismatch {
        /// The exchange row's name.
        exchange: String,
        /// The factory the pool was enumerated from.
        factory: Address,
        /// The pool whose answers disagree.
        pool: Address,
        /// The family the exchange declares.
        declared: PoolFamily,
        /// What the pool's own answers named instead.
        answered: String,
    },
    /// The registry/exchange manager is not the manager configured for the exchange.
    #[error(
        "V4 PoolManager mismatch on {exchange}: registry and exchange name {expected}, \
         pool_managers names {configured:?}"
    )]
    V4ManagerMismatch {
        exchange: String,
        expected: Address,
        configured: Option<Address>,
    },
    /// The V4 replay pre-phase refused the sidecar: it does not describe this
    /// registry at the pinned block. Every such refusal precedes writer acquisition.
    #[error("v4 replay verification: {0}")]
    Replay(#[from] V4ReplayVerifyError),
    /// A stored row does not match the complete immutable registry identity.
    #[error(
        "V4 pool {pool_id} at PoolManager {manager} on {exchange} has an immutable identity \
         mismatch: {answered}"
    )]
    V4IdentityMismatch {
        exchange: String,
        manager: Address,
        pool_id: B256,
        answered: String,
    },
}

impl From<ChunkCommitError<DbError>> for BootstrapError {
    fn from(error: ChunkCommitError<DbError>) -> Self {
        match error {
            ChunkCommitError::Sync(error) => Self::Sync(error),
            ChunkCommitError::Apply(error) => Self::Db(error),
        }
    }
}

/// Why a bootstrap run stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapStop {
    /// Every enumerated pool is committed AND the exchange markers state the run's
    /// read block.
    Complete,
    /// The caller's batch limit stopped the run at a batch boundary. No marker was
    /// written, so the next run continues over the committed rows.
    BatchLimit,
    /// The caller's cooperative cancel stopped the run at a batch boundary. No marker
    /// was written.
    Cancelled,
    /// Pools remain unprocessed with no limit or cancel to explain it: never reported
    /// as complete, and no marker was written.
    Unprocessed,
}

/// One batch's progress, reported at the batch boundary (after the commit).
#[derive(Debug, Clone, Copy)]
pub struct BootstrapBatch {
    /// The chain the batch advanced.
    pub chain_id: i64,
    /// The run's read block.
    pub block: u64,
    /// Pool rows this batch committed.
    pub pools_committed: usize,
    /// Pool rows this run has committed through this batch.
    pub pools_committed_total: usize,
    /// Liquidity maps this batch committed.
    pub liquidity_maps_committed: usize,
    /// Chunks this run has committed through this batch.
    pub batches_committed: usize,
    /// Pools this run has still to process after this batch.
    pub pools_remaining: usize,
    /// Wall time since the run started.
    pub elapsed: Duration,
}

/// One exchange's enumeration progress: `read` of `total` entries read, emitted at each
/// 1024-entry leg boundary, before any batch commits.
#[derive(Debug, Clone)]
pub struct BootstrapEnumeration {
    /// The chain the enumeration reads.
    pub chain_id: i64,
    /// The `exchanges.id` being enumerated.
    pub exchange_id: i64,
    /// The exchange `name` discriminator.
    pub name: String,
    /// Entries read so far (a partial final leg still reports `read == total`).
    pub read: u64,
    /// The count the factory answered at the start of the enumeration.
    pub total: u64,
    /// Wall time since the run started.
    pub elapsed: Duration,
}

/// The sink a bootstrap reports its progress to: one call per enumeration leg and one
/// per committed batch.
///
/// Both are synchronous (called off the async path). `report_enumeration` is defaulted so
/// a sink that renders only committed batches needs no arm for it - the driver passes its
/// own cancel flag to the enumerator regardless, so cancellation works whether or not a
/// sink observes the legs.
pub trait BootstrapSink: Send + Sync {
    /// Report one committed batch.
    fn report_batch(&self, batch: &BootstrapBatch);

    /// Report one enumeration leg boundary.
    fn report_enumeration(&self, _progress: &BootstrapEnumeration) {}
    /// Report one V4 replay verification progress snapshot (pools verified,
    /// deltas visited, bitmap samples completed). Defaulted to a no-op so a
    /// sink that renders neither verification nor enumeration needs no arm;
    /// the bootstrap passes its real cancel flag to verification regardless.
    fn report_replay_verification(&self, _progress: &V4ReplayVerifyProgress) {}
}

/// A no-op [`BootstrapSink`] - the silent default.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoBootstrapProgress;

impl BootstrapSink for NoBootstrapProgress {
    fn report_batch(&self, _batch: &BootstrapBatch) {}
}

/// Forwards replay-verification progress to the run's [`BootstrapSink`]: the
/// verification pre-phase speaks [`V4ReplayVerifySink`], the bootstrap sink is
/// what every driver already renders.
struct ReplayVerificationProgressSink<'a>(&'a Arc<dyn BootstrapSink>);

impl V4ReplayVerifySink for ReplayVerificationProgressSink<'_> {
    fn report(&self, progress: V4ReplayVerifyProgress) {
        self.0.report_replay_verification(&progress);
    }
}

/// Every knob one bootstrap run is parameterized by.
pub struct PoolBootstrapSpec {
    /// The chain whose exchanges this run populates.
    pub chain_id: i64,
    /// The read block the run pins for every enumeration and state read. `None` pins
    /// the observed journal-free ceiling. A pin above that ceiling is refused rather
    /// than committed above finality.
    pub block: Option<u64>,
    /// The pools ONE transaction commits, summed across every held exchange. Must be
    /// non-zero.
    pub batch_size: usize,
    /// Stop after committing this many batches; `None` runs to completion.
    pub max_batches: Option<usize>,
    /// The cooperative cancel flag, checked at each batch boundary.
    pub cancel: Arc<AtomicBool>,
    /// The per-batch progress sink.
    pub progress: Arc<dyn BootstrapSink>,
    /// The injected provider (ADR-068 D5), carrying the caller's retry posture.
    pub provider: AlloyProvider,
    /// When the run's acquisition happens, in Unix milliseconds.
    pub now_ms: i64,
}

/// The boundary a cancelled enumeration reached: `read` of the factory's `total` entries.
///
/// A cancelled enumeration carries NO pool set (`EnumerationOutcome::Cancelled` has none),
/// so this is the only thing a run can say about it: the interruption point, never a
/// partial set dressed as the whole set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumerationBoundary {
    /// Entries read before the cancel was observed.
    pub read: u64,
    /// The count the factory answered when the enumeration started.
    pub total: u64,
}

/// One exchange's share of a bootstrap run's report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapExchangeReport {
    /// The `exchanges.id` this exchange's scope names.
    pub exchange_id: i64,
    /// The exchange `name` discriminator.
    pub name: String,
    /// The append-only array the factory answers, or `None` for a discovered registry.
    pub enumerator: Option<FactoryEnumerator>,
    /// The count the factory reported at this run's read block: the size of the pool set,
    /// not a claim about how many this run read (a cancelled enumeration still names it).
    pub enumerated: usize,
    /// The pool rows this run committed.
    pub committed: usize,
    /// The liquidity maps this run committed.
    pub liquidity_maps: usize,
    /// The enumerated pools a previous run had already committed at this block's
    /// identity: never re-created, though dynamic rows among them are still
    /// re-read for the final commit's fee/map refresh.
    pub already_committed: usize,
    /// The enumerated pools this run has still to process.
    ///
    /// `0` for a run cancelled BEFORE its enumeration, because that run never read the
    /// factory's count: it has nothing it could name as owed. An enumeration that starts and
    /// is then cancelled reports the factory's whole count here (and its boundary in
    /// [`Self::interrupted_at`]), never the prefix it read.
    pub remaining: usize,
    /// The boundary a cancelled enumeration reached, when this exchange's enumeration was
    /// interrupted. `None` for an enumeration that completed.
    pub interrupted_at: Option<EnumerationBoundary>,
    /// The marker the exchange row states when the run ends.
    pub marker: Option<u64>,
}

/// The final report from one bootstrap run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolBootstrapReport {
    /// The chain the run processed.
    pub chain_id: i64,
    /// The run's read block: every row it committed was read at this block. `None`
    /// when the chain named no exchange this crate can enumerate (no read happened).
    pub block: Option<u64>,
    /// The batches this run committed.
    pub batches_committed: usize,
    /// The pool rows this run committed.
    pub pools_committed: usize,
    /// The pools this run has still to process; non-zero is never `Complete`, and `0` is
    /// only meaningful beside a [`PoolBootstrapReport::block`] whose enumeration actually
    /// ran (a run cancelled before enumerating has no count to owe).
    pub pools_remaining: usize,
    /// The liquidity maps this run committed.
    pub liquidity_maps_committed: usize,
    /// The block the exchange markers state; `Some` only when the final batch wrote
    /// them.
    pub committed_through: Option<u64>,
    /// Why the run stopped.
    pub outcome: BootstrapStop,
    /// Per-exchange facts, in the writer's sorted acquisition order.
    pub exchanges: Vec<BootstrapExchangeReport>,
}

/// The append-only array an exchange's factory answers, or `None` for a family with
/// no enumerator: the canonical V3 factories answer neither accessor, and a V4 pool
/// is named by its manager's `Initialize` event and nothing else.
pub(crate) fn enumerator_for(name: &str) -> Option<FactoryEnumerator> {
    match name.as_bytes() {
        b"uniswap_v2" | b"pancakeswap_v2" | b"sushiswap_v2" | b"swapbased_v2" => {
            Some(FactoryEnumerator::AllPairs)
        }
        b"aerodrome_v2" | b"aerodrome_v3" => Some(FactoryEnumerator::AllPools),
        _ => None,
    }
}

/// Whether a family carries a tick map (a V3-family pool) rather than reserves.
const fn is_v3_family(family: PoolFamily) -> bool {
    matches!(family, PoolFamily::V3 | PoolFamily::AerodromeV3)
}

/// What one enumerated pool still needs from this run.
#[derive(Debug, Clone, Copy)]
enum PoolWork {
    /// A reserve pair with no row: read its reserves/identity and write the row.
    V2Create,
    /// A V3-family pool with no row: read its identity, write the row, hydrate its map.
    V3Create,
    /// A V3-family pool whose map this run must re-read at its read block (a row a
    /// previous run committed at an earlier block).
    V3Refresh,
    /// A reserve pair a previous run committed: this run re-reads its fee at the read
    /// block and refreshes the fee columns inside the final anchored commit - never
    /// in a staged batch, so an interrupted rerun cannot bind a fresh fee under an
    /// earlier marker.
    V2Dynamic,
    /// A V3-family pool this run refreshes at the final anchored commit: fee columns
    /// AND a rebuilt map, bound to one read.
    V3Dynamic,
    /// A registry V4 identity with no row: create it and hydrate its complete map.
    V4Create,
    /// An identical V4 row whose map belongs to another block.
    V4Refresh,
}

#[derive(Debug, Clone)]
enum PoolTarget {
    Address(Address),
    V4 {
        manager: Address,
        pool_id: B256,
        key: V4PoolKey,
    },
}

/// One enumerated pool and the work this run owes it.
#[derive(Debug, Clone)]
struct Pending {
    pool: PoolTarget,
    work: PoolWork,
}

impl Pending {
    fn address(&self) -> Address {
        match &self.pool {
            PoolTarget::Address(pool) => *pool,
            PoolTarget::V4 { .. } => unreachable!("V4 targets have no pool address"),
        }
    }
}

enum PoolRegistry {
    Factory(FactoryEnumerator),
    Discovered {
        identities: Arc<DiscoveredIdentitySet>,
    },
}

impl PoolRegistry {
    fn discovered(identities: Arc<DiscoveredIdentitySet>) -> Self {
        Self::Discovered { identities }
    }
}

/// One enumerable exchange's bootstrap state.
struct Enumerable {
    spec: ExchangeSpec,
    registry: PoolRegistry,
    projection: ProjectionId,
    /// The enumerated pools this run has still to process, in index order.
    pending: Vec<Pending>,
    /// Dynamic-fee pools whose rows already exist: re-read and refreshed only inside
    /// this run's final anchored commit, never staged.
    dynamic: Vec<Address>,
    /// How many of `pending` this run has processed.
    next: usize,
    enumerated: usize,
    already_committed: usize,
    committed: usize,
    liquidity_maps: usize,
    /// The `(read, total)` boundary a cancelled enumeration reached. The factory's own
    /// `total` is the work this exchange still owes: a partial read set is NEVER the
    /// enumerated set, so the report names the boundary and the whole count, never the
    /// prefix it happened to read.
    interrupted: Option<(u64, u64)>,
}

/// One batch's planned writes, grouped by the exchange that owns each row.
#[derive(Default)]
struct BatchPlan {
    v2: Vec<(i64, String, i64, Vec<V2PoolRowInput>)>,
    v3: Vec<(i64, String, i64, Vec<V3PoolRowInput>)>,
    v4: Vec<(i64, String, i64, Vec<V4PoolRowInput>)>,
    /// The maps to persist; `pool_id` 0 is the sentinel for a pool row the chunk's own
    /// upsert creates.
    maps: Vec<(PoolMapKey, LiquidityWriteSet)>,
    pools: usize,
    remaining_after: usize,
}

#[derive(Debug, Clone, Copy)]
enum PoolMapKey {
    V3(Address),
    V4 { manager: Address, pool_id: B256 },
}

/// One dynamic pool's final-commit refresh, read and validated outside the
/// transaction and applied inside the anchored chunk: a V2 fee (and Aerodrome
/// `stable`), or a V3 fee beside its rebuilt map.
enum FinalRefresh {
    /// A reserve pair's refreshed fee columns.
    V2 {
        kind: String,
        pool_id: i64,
        fee_token0: i64,
        fee_token1: i64,
        stable: Option<bool>,
    },
    /// A V3-family pool's refreshed fee beside the map rebuilt at the read block.
    V3 {
        kind: String,
        pool_id: i64,
        fee: i64,
        map: LiquidityWriteSet,
    },
}

/// Apply one run's dynamic refreshes inside its final anchored commit; returns how
/// many rebuilt V3 maps were persisted.
fn apply_final_refreshes(
    apply: &PoolChunkApply<'_>,
    refreshes: &[FinalRefresh],
) -> Result<usize, DbError> {
    let mut maps = 0_usize;
    for refresh in refreshes {
        match refresh {
            FinalRefresh::V2 {
                kind,
                pool_id,
                fee_token0,
                fee_token1,
                stable,
            } => apply.refresh_v2_pool_fees(kind, *pool_id, *fee_token0, *fee_token1, *stable)?,
            FinalRefresh::V3 {
                kind,
                pool_id,
                fee,
                map,
            } => {
                apply.refresh_v3_pool_fees(kind, *pool_id, *fee)?;
                apply.persist_v3_liquidity_delta(map)?;
                maps += 1;
            }
        };
    }
    Ok(maps)
}

/// What one run's drive committed.
struct Body {
    block: u64,
    batches: usize,
    pools: usize,
    maps: usize,
    outcome: BootstrapStop,
}

/// Where a bootstrap's V4 initialized-tick rows come from.
///
/// The bitmap reader is the per-run default and the rollback path: it reads every
/// spacing-bounded bitmap word and tick slot at the pinned block. A replay source
/// reconstructs the same rows from a completed archive-delta sidecar, whose
/// whole-registry pre-phase verification runs before the writer is acquired.
#[derive(Debug, Clone, Copy)]
pub enum V4TickSource<'a> {
    /// Read the complete map from the node's storage (the default).
    Bitmap,
    /// Reconstruct the map from a completed archive-delta replay sidecar.
    Replay(&'a V4ReplaySidecar),
}

impl Default for V4TickSource<'_> {
    fn default() -> Self {
        Self::Bitmap
    }
}

/// Run one bootstrap over the chain's enumerable exchanges.
///
/// # Errors
///
/// The chain-binding refusal, the read-block refusals
/// ([`BootstrapError::PinAboveCeiling`], [`BootstrapError::Unadvanced`]), a state or
/// enumeration read failure, a pool whose answers contradict the exchange it was
/// enumerated from ([`BootstrapError::ShapeMismatch`]), and the coordination or
/// relational refusals of the chunk capability. Target refusals precede writer
/// acquisition; every later error terminates the run registry without a marker.
pub fn run_pool_bootstrap(
    db: &PoolUpdaterDb<'_>,
    spec: PoolBootstrapSpec,
) -> Result<PoolBootstrapReport, BootstrapError> {
    run_pool_bootstrap_impl(
        db,
        spec,
        None,
        false,
        &DiscoveredPoolSets::default(),
        ColdBootSelection::All,
        V4TickSource::Bitmap,
    )
}

/// Run one bootstrap over factory enumeration and a verified discovered registry.
/// This direct entry point exposes the same capped/resumable controls as
/// [`run_pool_bootstrap`] while allowing V4 Initialize identities to be supplied.
pub fn run_pool_bootstrap_with_registry(
    db: &PoolUpdaterDb<'_>,
    spec: PoolBootstrapSpec,
    registry: &DiscoveredPoolSets,
) -> Result<PoolBootstrapReport, BootstrapError> {
    run_pool_bootstrap_impl(
        db,
        spec,
        None,
        false,
        registry,
        ColdBootSelection::All,
        V4TickSource::Bitmap,
    )
}

/// Run one bootstrap over factory enumeration and a verified discovered registry,
/// taking V4 initialized-tick rows from [V4TickSource].
///
/// A [V4TickSource::Replay] adds one pre-phase: before the run acquires a writer,
/// the sidecar must be complete, pinned at this run's read block, bound to the
/// chain/manager/ModifyLiquidity topic and to the registry's target block and hash,
/// and it must account for EVERY registry V4 pool. Any refusal leaves the database
/// untouched, so no batch commits a partial book.
///
/// # Errors
///
/// Everything [run_pool_bootstrap_with_registry] refuses, plus the replay
/// pre-phase refusals ([BootstrapError::Replay]) and a sidecar whose stored rows
/// change between verification and the batch that reads them.
pub fn run_pool_bootstrap_with_registry_and_source(
    db: &PoolUpdaterDb<'_>,
    spec: PoolBootstrapSpec,
    registry: &DiscoveredPoolSets,
    source: V4TickSource<'_>,
) -> Result<PoolBootstrapReport, BootstrapError> {
    run_pool_bootstrap_impl(
        db,
        spec,
        None,
        false,
        registry,
        ColdBootSelection::All,
        source,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColdBootSelection {
    All,
    DiscoveredOnly,
}

pub(crate) fn run_cold_bootstrap(
    db: &PoolUpdaterDb<'_>,
    spec: PoolBootstrapSpec,
    observations: TargetObservations,
    registry: &DiscoveredPoolSets,
    selection: ColdBootSelection,
) -> Result<PoolBootstrapReport, BootstrapError> {
    run_pool_bootstrap_impl(
        db,
        spec,
        Some(observations),
        true,
        registry,
        selection,
        V4TickSource::Bitmap,
    )
}

fn run_pool_bootstrap_impl(
    db: &PoolUpdaterDb<'_>,
    spec: PoolBootstrapSpec,
    observations: Option<TargetObservations>,
    automatic_cold: bool,
    registry: &DiscoveredPoolSets,
    selection: ColdBootSelection,
    source: V4TickSource<'_>,
) -> Result<PoolBootstrapReport, BootstrapError> {
    let PoolBootstrapSpec {
        chain_id,
        block: pin,
        batch_size,
        max_batches,
        cancel,
        progress,
        provider,
        now_ms,
    } = spec;
    if batch_size == 0 {
        return Err(BootstrapError::InvalidBatchSize);
    }
    let Some(database) = db.main_database_file() else {
        return Err(BootstrapError::Db(DbError::Decode(
            "a pool bootstrap needs a file-backed database: its fences name a path".to_string(),
        )));
    };
    let specs = load_active_exchange_specs(db, chain_id)?;
    let mut exchanges = Vec::new();
    for spec in specs {
        if automatic_cold
            && (spec.last_update_block.is_some()
                || spec.cursor_origin.as_deref() != Some("cold_boot"))
        {
            continue;
        }
        let registry = if let Some(enumerator) = enumerator_for(&spec.name) {
            PoolRegistry::Factory(enumerator)
        } else if let Some(discovered) = registry.shared_identities_for_factory(spec.factory) {
            PoolRegistry::discovered(discovered)
        } else {
            continue;
        };
        if selection == ColdBootSelection::DiscoveredOnly
            && !matches!(registry, PoolRegistry::Discovered { .. })
        {
            continue;
        }
        let projection = ProjectionId::pool_exchange(database, chain_id, spec.id)?;
        exchanges.push(Enumerable {
            spec,
            registry,
            projection,
            pending: Vec::new(),
            dynamic: Vec::new(),
            next: 0,
            enumerated: 0,
            already_committed: 0,
            committed: 0,
            liquidity_maps: 0,
            interrupted: None,
        });
    }
    if exchanges.is_empty() {
        return Ok(PoolBootstrapReport {
            chain_id,
            block: None,
            batches_committed: 0,
            pools_committed: 0,
            pools_remaining: 0,
            liquidity_maps_committed: 0,
            committed_through: None,
            outcome: BootstrapStop::Complete,
            exchanges: Vec::new(),
        });
    }
    let started = Instant::now();
    let mut run = BootstrapRun {
        db,
        provider: &provider,
        chain_id,
        pin,
        batch_size,
        max_batches,
        cancel: &cancel,
        progress: &progress,
        now_ms,
        started,
        v4_states: std::cell::RefCell::new(None),
        verified_replay_exchanges: std::cell::RefCell::new(std::collections::HashSet::new()),
        source,
    };
    let chain = u64::try_from(chain_id).map_err(|_| BootstrapError::InvalidChainId { chain_id })?;
    let observations = match observations {
        Some(observations) => observations,
        None => {
            get_runtime().block_on(run.provider.bind_to_chain(chain))?;
            get_runtime().block_on(observe_target_ceiling(&run.provider.provider_arc()))?
        }
    };
    let marker = exchanges.iter().filter_map(spec_marker).max();
    let block = match run.read_block(ceiling_of(&observations), marker) {
        Ok(block) => block,
        Err(BootstrapError::Unadvanced { observed, .. })
            if exchanges
                .iter()
                .any(|exchange| spec_marker(exchange).is_none_or(|marker| marker < observed)) =>
        {
            observed
        }
        Err(error) => return Err(error),
    };
    // A completed marker constrains only that exchange's rerun. It takes no
    // fence and no part in a chunk another exchange still owes at this block.
    exchanges.retain(|exchange| spec_marker(exchange).is_none_or(|marker| marker < block));

    // The replay pre-phase runs BEFORE the run registry or the writer guard is
    // acquired: a sidecar that does not account for this registry at this exact
    // block must leave no run row, no fence, and no committed batch behind.
    if let V4TickSource::Replay(sidecar) = source {
        if let Some(report) = run.replay_pre_phase_report(sidecar, &exchanges, chain, block)? {
            return Ok(report);
        }
    }

    let projections: Vec<ProjectionId> = exchanges
        .iter()
        .map(|exchange| exchange.projection.clone())
        .collect();
    let registry = RunRegistry::new(database)?;
    let guard = ProjectionWriterGuard::acquire(database, &projections)?;
    let mut writer = PoolChunkWriter::acquire(
        db,
        &registry,
        guard,
        &RunStart {
            mode: Mode::Continuous,
            target_spec: Some(match pin {
                Some(block) => format!("bootstrap:{block}"),
                None => "bootstrap:finalized".to_string(),
            }),
            family: Some(POOL_BOOTSTRAP_FAMILY.to_string()),
            pending_action_resolved: false,
            now_ms,
        },
    )?;
    let outcome = run.drive(&mut writer, &mut exchanges, block, observations.latest);
    let markers: Vec<Option<u64>> = exchanges
        .iter()
        .map(|exchange| {
            writer
                .cursor(&exchange.projection)
                .and_then(|cursor| cursor.height())
        })
        .collect();
    let reason = match &outcome {
        Ok(body) => match body.outcome {
            BootstrapStop::Complete | BootstrapStop::Unprocessed => StopReason::TargetComplete,
            BootstrapStop::BatchLimit => StopReason::TargetComplete,
            BootstrapStop::Cancelled => StopReason::Cancelled,
        },
        Err(error) => stop_reason(error),
    };
    let last_error = outcome.as_ref().err().map(ToString::to_string);
    let stopped = writer.stop(
        RunOutcome { reason, last_error },
        elapsed_clock(now_ms, started),
    );
    let body = terminal_exit(outcome, stopped, chain_id)?;
    let remaining: usize = exchanges
        .iter()
        .map(|exchange| {
            exchange
                .pending
                .len()
                .saturating_sub(exchange.next)
                .saturating_add(
                    exchange
                        .interrupted
                        .map_or(0, |(_, total)| usize::try_from(total).unwrap_or(usize::MAX)),
                )
        })
        .sum();
    Ok(PoolBootstrapReport {
        chain_id,
        block: Some(body.block),
        batches_committed: body.batches,
        pools_committed: body.pools,
        pools_remaining: remaining,
        liquidity_maps_committed: body.maps,
        committed_through: (body.outcome == BootstrapStop::Complete).then_some(body.block),
        outcome: if remaining > 0 && body.outcome == BootstrapStop::Complete {
            BootstrapStop::Unprocessed
        } else {
            body.outcome
        },
        exchanges: exchanges
            .iter()
            .zip(markers)
            .map(|(exchange, marker)| BootstrapExchangeReport {
                exchange_id: exchange.spec.id,
                name: exchange.spec.name.clone(),
                enumerator: match &exchange.registry {
                    PoolRegistry::Factory(enumerator) => Some(*enumerator),
                    PoolRegistry::Discovered { .. } => None,
                },
                enumerated: exchange.enumerated,
                committed: exchange.committed,
                liquidity_maps: exchange.liquidity_maps,
                already_committed: exchange.already_committed,
                interrupted_at: exchange
                    .interrupted
                    .map(|(read, total)| EnumerationBoundary { read, total }),
                remaining: exchange
                    .pending
                    .len()
                    .saturating_sub(exchange.next)
                    .saturating_add(
                        exchange
                            .interrupted
                            .map_or(0, |(_, total)| usize::try_from(total).unwrap_or(usize::MAX)),
                    ),
                marker,
            })
            .collect(),
    })
}

/// One bootstrap run's flow: the read block it pinned, the batch budget, and the
/// cooperative controls it observes at each batch boundary.
struct BootstrapRun<'db, 'source> {
    db: &'db PoolUpdaterDb<'db>,
    provider: &'db AlloyProvider,
    chain_id: i64,
    pin: Option<u64>,
    batch_size: usize,
    max_batches: Option<usize>,
    cancel: &'db AtomicBool,
    progress: &'db Arc<dyn BootstrapSink>,
    now_ms: i64,
    started: Instant,
    v4_states: std::cell::RefCell<Option<BrownMap<(Address, B256), V4PoolBootstrapState>>>,
    /// Exchanges (by id, PoolManager, and block) whose replay the pre-phase
    /// verified in this run. The replay read path refuses any exchange absent
    /// here, so read order alone never has to carry the invariant.
    verified_replay_exchanges: std::cell::RefCell<std::collections::HashSet<(i64, Address, u64)>>,
    /// Where the V4 initialized-tick rows come from for every batch of this run.
    source: V4TickSource<'source>,
}

impl BootstrapRun<'_, '_> {
    /// Every observable step after the snapshot block is pinned, through the last batch.
    ///
    /// # Errors
    ///
    /// The refusals [`run_pool_bootstrap`] documents; each one leaves no marker
    /// written by this run.
    fn drive(
        &mut self,
        writer: &mut PoolChunkWriter,
        exchanges: &mut [Enumerable],
        block: u64,
        head: u64,
    ) -> Result<Body, BootstrapError> {
        let mut body = Body {
            block,
            batches: 0,
            pools: 0,
            maps: 0,
            outcome: BootstrapStop::Complete,
        };
        // A cancel raised before the run starts buys no chain read beyond the one
        // observation the block itself needed.
        if self.cancel.load(Ordering::Acquire) {
            body.outcome = BootstrapStop::Cancelled;
            return Ok(body);
        }
        for exchange in exchanges.iter_mut() {
            if !self.enumerate(exchange, block)? {
                body.outcome = BootstrapStop::Cancelled;
                return Ok(body);
            }
        }
        loop {
            if self.max_batches.is_some_and(|limit| body.batches >= limit) {
                body.outcome = BootstrapStop::BatchLimit;
                return Ok(body);
            }
            if self.cancel.load(Ordering::Acquire) {
                body.outcome = BootstrapStop::Cancelled;
                return Ok(body);
            }
            let read_started = Instant::now();
            let Some((plan, startings)) = self.plan(writer, exchanges, block)? else {
                // Nothing remains to write, but the marker this run reports must be a
                // marker this run committed: an empty factory, a fully precommitted
                // enumeration, and a run whose last staged batch took the final pool all
                // reach here with the row work done and the marker still behind the read
                // block (`read_block` refuses a block at or below the marker).
                let refreshed_maps = self.finalize(writer, exchanges, block, head)?;
                body.batches += 1;
                body.maps += refreshed_maps;
                self.progress.report_batch(&BootstrapBatch {
                    chain_id: self.chain_id,
                    block,
                    pools_committed: 0,
                    pools_committed_total: body.pools,
                    liquidity_maps_committed: refreshed_maps,
                    batches_committed: body.batches,
                    pools_remaining: 0,
                    elapsed: self.started.elapsed(),
                });
                return Ok(body);
            };
            let final_batch = plan.remaining_after == 0;
            // Read (never write) the dynamic refreshes only when this batch is the
            // run's final anchored commit; a capped or cancelled run never reads
            // them, and never leaves a fresh fee stamped under an earlier marker.
            let refreshes = if final_batch {
                self.read_final_refreshes(exchanges, block)?
            } else {
                Vec::new()
            };
            let mut evidence = if final_batch {
                let anchor = get_runtime().block_on(resolve_anchor_at(self.provider, block))?;
                PoolChunkEvidence::anchored(anchor)
            } else {
                PoolChunkEvidence::staged(block)
            }
            .placed_against(head);
            for (projection, first) in startings {
                evidence = evidence.starting(projection, first);
            }
            let commit_started = Instant::now();
            let committed = writer.chunk(evidence)?.commit_with(
                |apply| -> Result<(usize, usize), DbError> {
                    let mut pools = 0_usize;
                    for (exchange_id, name, fee_denominator, rows) in &plan.v2 {
                        apply.upsert_v2_pools(
                            self.chain_id,
                            name,
                            *exchange_id,
                            *fee_denominator,
                            rows,
                        )?;
                        pools += rows.len();
                    }
                    for (exchange_id, name, fee_denominator, rows) in &plan.v3 {
                        apply.upsert_v3_pools(
                            self.chain_id,
                            name,
                            *exchange_id,
                            *fee_denominator,
                            rows,
                        )?;
                        pools += rows.len();
                    }
                    for (exchange_id, manager, fee_denominator, rows) in &plan.v4 {
                        let _ = exchange_id;
                        apply.upsert_v4_pools(
                            self.chain_id,
                            manager,
                            *fee_denominator,
                            rows,
                        )?;
                        pools += rows.len();
                    }
                    for (key, map) in &plan.maps {
                        match key {
                            PoolMapKey::V3(pool) => {
                                let keyed = if map.pool_id == 0 {
                                    let Some(row) = apply.pool_row(*pool, self.chain_id)? else {
                                        return Err(DbError::MissingRow(format!(
                                            "the chunk's own upsert left pool {pool} without a row"
                                        )));
                                    };
                                    map.with_pool_id(row.id)
                                } else {
                                    map.clone()
                                };
                                apply.persist_v3_liquidity_delta(&keyed)?;
                            }
                            PoolMapKey::V4 { manager, pool_id } => {
                                let pool_hash = pool_id.to_string();
                                let keyed = if map.pool_id == 0 {
                                                    let Some(row) = apply
                                        .v4_pool_update_state_for_manager(
                                            &pool_hash,
                                            self.chain_id,
                                            *manager,
                                        )?
                                    else {
                                        return Err(DbError::MissingRow(format!(
                                            "the chunk's own upsert left V4 pool {pool_id} at {manager} without a row"
                                        )));
                                    };
                                    map.with_pool_id(row.pool_id)
                                } else {
                                    map.clone()
                                };
                                apply.persist_v4_liquidity_delta(&keyed)?;
                            }
                        }
                    }
                    // Dynamic refreshes ride ONLY this final anchored commit: an
                    // interrupted run's staged chunks never bind a fresh fee or a
                    // future-stamped map under an earlier marker.
                    let refreshed_maps = if final_batch {
                        apply_final_refreshes(apply, &refreshes)?
                    } else {
                        0
                    };
                    Ok((pools, plan.maps.len() + refreshed_maps))
                },
                elapsed_clock(self.now_ms, self.started),
            )?;
            let (pools, maps) = *committed.output();
            degenbot_core::op_info!(
                domain = ingest,
                chain_id = self.chain_id,
                block,
                pools = plan.pools,
                read_ms = read_started.elapsed().as_millis(),
                commit_ms = commit_started.elapsed().as_millis(),
                "pool bootstrap batch committed"
            );
            body.batches += 1;
            body.pools += pools;
            body.maps += maps;
            for exchange in exchanges.iter_mut() {
                let v2 = plan
                    .v2
                    .iter()
                    .find(|(exchange_id, ..)| *exchange_id == exchange.spec.id)
                    .map_or(0, |(.., rows)| rows.len());
                let v3 = plan
                    .v3
                    .iter()
                    .find(|(exchange_id, ..)| *exchange_id == exchange.spec.id)
                    .map_or(0, |(.., rows)| rows.len());
                let v4 = plan
                    .v4
                    .iter()
                    .find(|(exchange_id, ..)| *exchange_id == exchange.spec.id)
                    .map_or(0, |(.., rows)| rows.len());
                exchange.committed += v2 + v3 + v4;
            }
            self.progress.report_batch(&BootstrapBatch {
                chain_id: self.chain_id,
                block,
                pools_committed: pools,
                pools_committed_total: body.pools,
                liquidity_maps_committed: maps,
                batches_committed: body.batches,
                pools_remaining: plan.remaining_after,
                elapsed: self.started.elapsed(),
            });
            if final_batch {
                return Ok(body);
            }
        }
    }

    /// The zero-pending finalization: ONE anchored chunk over no pool row.
    ///
    /// The marker is a statement about history this run read, so it is committed by this
    /// run's own chunk instead of being assumed from the rows a database happens to hold:
    /// the chunk states the existing contract (`last_update_block = H`, `cursor_origin =
    /// continuous`, `last_update_block_hash = hash(H)`) over zero rows, which is also the
    /// only way a later run can adopt `H + 1` without re-reading history. Nothing may
    /// report `committed_through = Some(H)` before this chunk commits.
    fn finalize(
        &mut self,
        writer: &mut PoolChunkWriter,
        exchanges: &mut [Enumerable],
        block: u64,
        head: u64,
    ) -> Result<usize, BootstrapError> {
        let anchor = get_runtime().block_on(resolve_anchor_at(self.provider, block))?;
        let refreshes = self.read_final_refreshes(exchanges, block)?;
        let mut evidence = PoolChunkEvidence::anchored(anchor).placed_against(head);
        for (projection, first) in startings(writer) {
            evidence = evidence.starting(projection, first);
        }
        let committed = writer.chunk(evidence)?.commit_with(
            |apply| apply_final_refreshes(apply, &refreshes),
            elapsed_clock(self.now_ms, self.started),
        )?;
        Ok(*committed.output())
    }

    /// Read every dynamic pool's fresh fee (and, for a V3 pool, its rebuilt map) at
    /// [`block`] and validate it against the stored row BEFORE any write: the stored
    /// token pair must still be the pool's on-chain identity, and a V3 pool's tick
    /// spacing must not have moved. A contradiction is a `ShapeMismatch` refusal -
    /// a refresh never re-points an existing row at different identity.
    fn read_final_refreshes(
        &self,
        exchanges: &mut [Enumerable],
        block: u64,
    ) -> Result<Vec<FinalRefresh>, BootstrapError> {
        let mut refreshes = Vec::new();
        for exchange in exchanges.iter_mut() {
            if exchange.dynamic.is_empty() {
                continue;
            }
            let pools = std::mem::take(&mut exchange.dynamic);
            if !is_v3_family(exchange.spec.family) {
                let spec = exchange.spec.clone();
                let states = get_runtime().block_on(read_v2_pool_states(
                    self.provider,
                    &pools,
                    block,
                    V2_SNAPSHOT_READ_CONCURRENCY,
                ))?;
                let rows = states
                    .iter()
                    .map(|state| v2_row(&spec, state))
                    .collect::<Result<Vec<_>, _>>()?;
                for row in rows {
                    let (pool_id, token0, token1) = self.stored_identity(exchange, row.address)?;
                    if (token0, token1) != (row.token0_address, row.token1_address) {
                        return Err(self.identity_mismatch(
                            exchange,
                            row.address,
                            token0,
                            token1,
                            row.token0_address,
                            row.token1_address,
                        ));
                    }
                    refreshes.push(FinalRefresh::V2 {
                        kind: exchange.spec.name.clone(),
                        pool_id,
                        fee_token0: row.fee_token0,
                        fee_token1: row.fee_token1,
                        stable: row.stable,
                    });
                }
            } else {
                for pools in pools.chunks(BOOTSTRAP_BATCH_SIZE) {
                    let identities = self.v3_identity(exchange, pools, block)?;
                    let mut reads = Vec::with_capacity(pools.len());
                    let mut stored = Vec::with_capacity(pools.len());
                    for pool in pools {
                        let Some(state) = self
                            .db
                            .v3_pool_update_state(self.chain_id, &pool.to_checksum(None))?
                        else {
                            return Err(BootstrapError::ShapeMismatch {
                                exchange: exchange.spec.name.clone(),
                                factory: exchange.spec.factory,
                                pool: *pool,
                                declared: exchange.spec.family,
                                answered: "no row exists for a dynamic V3 refresh".to_string(),
                            });
                        };
                        let (pool_id, token0, token1) = self.stored_identity(exchange, *pool)?;
                        reads.push((*pool, state.tick_spacing, pool_id));
                        stored.push((token0, token1, state.tick_spacing));
                    }
                    let maps = self.tick_maps(&reads, block)?;
                    exchange.liquidity_maps += maps.len();
                    for (index, ((pool, map), identity)) in
                        maps.into_iter().zip(&identities).enumerate()
                    {
                        let (token0, token1, tick_spacing) = stored[index];
                        if (token0, token1) != (identity.token0_address, identity.token1_address) {
                            return Err(self.identity_mismatch(
                                exchange,
                                pool,
                                token0,
                                token1,
                                identity.token0_address,
                                identity.token1_address,
                            ));
                        }
                        if identity.tick_spacing != i64::from(tick_spacing) {
                            return Err(BootstrapError::ShapeMismatch {
                                exchange: exchange.spec.name.clone(),
                                factory: exchange.spec.factory,
                                pool,
                                declared: exchange.spec.family,
                                answered: format!(
                                    "tick spacing moved from {} to {}",
                                    tick_spacing, identity.tick_spacing
                                ),
                            });
                        }
                        refreshes.push(FinalRefresh::V3 {
                            kind: exchange.spec.name.clone(),
                            pool_id: map.pool_id,
                            fee: identity.fee,
                            map,
                        });
                    }
                }
            }
        }
        Ok(refreshes)
    }

    /// The stored `(pools.id, token0, token1)` a dynamic refresh is keyed and
    /// validated by. A pool enumerated as existing must hold a row; its absence is a
    /// shape refusal, never a silent skip.
    fn stored_identity(
        &self,
        exchange: &Enumerable,
        pool: Address,
    ) -> Result<(i64, Address, Address), BootstrapError> {
        let mismatch = |answered: String| BootstrapError::ShapeMismatch {
            exchange: exchange.spec.name.clone(),
            factory: exchange.spec.factory,
            pool,
            declared: exchange.spec.family,
            answered,
        };
        let row = self
            .db
            .pool_by_address(pool, self.chain_id)?
            .ok_or_else(|| mismatch("no pool row exists for a dynamic refresh".to_string()))?;
        let (token0, token1) = self
            .db
            .pool_tokens(pool, self.chain_id)?
            .ok_or_else(|| mismatch("no stored token pair for an existing pool row".to_string()))?;
        Ok((row.id, token0, token1))
    }

    /// The refusal a dynamic refresh records when the chain's answered identity no
    /// longer matches the stored row it would refresh.
    fn identity_mismatch(
        &self,
        exchange: &Enumerable,
        pool: Address,
        stored0: Address,
        stored1: Address,
        answered0: Address,
        answered1: Address,
    ) -> BootstrapError {
        BootstrapError::ShapeMismatch {
            exchange: exchange.spec.name.clone(),
            factory: exchange.spec.factory,
            pool,
            declared: exchange.spec.family,
            answered: format!(
                "stored tokens {stored0}/{stored1}; the chain answers {answered0}/{answered1}"
            ),
        }
    }

    /// The run's one read block: the caller's pin when it is at or below the observed
    /// journal-free ceiling, else the ceiling itself. A pin above finality, a ceiling
    /// that names no block, and a block at or below the stored marker are all
    /// refusals - the run never reads a block it would then claim as unread.
    fn read_block(&self, ceiling: u64, marker: Option<u64>) -> Result<u64, BootstrapError> {
        let block = match self.pin {
            Some(pinned) if pinned > ceiling => {
                return Err(BootstrapError::PinAboveCeiling { pinned, ceiling });
            }
            Some(0) => return Err(BootstrapError::NoSnapshotBlock { ceiling }),
            Some(pinned) => pinned,
            None => ceiling,
        };
        if block == 0 {
            return Err(BootstrapError::NoSnapshotBlock { ceiling });
        }
        match marker {
            Some(marker) if block <= marker => Err(BootstrapError::Unadvanced {
                observed: block,
                marker,
            }),
            _ => Ok(block),
        }
    }

    /// Enumerate `exchange`'s factory at `block` and keep the pools this run owes work
    /// for, in the factory's index order.
    fn enumerate(&self, exchange: &mut Enumerable, block: u64) -> Result<bool, BootstrapError> {
        if let PoolRegistry::Discovered {
            identities: registry_identities,
        } = &exchange.registry
        {
            if registry_identities.target_block != block {
                return Err(RegistryError::Shape(format!(
                    "factory {} registry targets {}, snapshot is {block}",
                    exchange.spec.factory, registry_identities.target_block
                ))
                .into());
            }
            let anchor = get_runtime().block_on(resolve_anchor_at(self.provider, block))?;
            if anchor.hash() != registry_identities.target_hash {
                return Err(RegistryError::Shape(format!(
                    "factory {} registry hash {} does not match snapshot {}",
                    exchange.spec.factory,
                    registry_identities.target_hash,
                    anchor.hash()
                ))
                .into());
            }
            if exchange.spec.family == PoolFamily::V4 {
                let configured = self
                    .db
                    .pool_manager_for_exchange(self.chain_id, exchange.spec.id)?;
                if configured != Some(exchange.spec.factory) {
                    return Err(BootstrapError::V4ManagerMismatch {
                        exchange: exchange.spec.name.clone(),
                        expected: exchange.spec.factory,
                        configured,
                    });
                }
                let mut identities = Vec::new();
                for identity in &registry_identities.pools {
                    let DiscoveredPoolIdentity::V4 {
                        manager,
                        pool_id,
                        key,
                        created_block,
                    } = identity
                    else {
                        return Err(RegistryError::Shape(format!(
                            "exchange {} declares V4 but its registry contains V3",
                            exchange.spec.name
                        ))
                        .into());
                    };
                    if *manager != exchange.spec.factory {
                        return Err(BootstrapError::V4ManagerMismatch {
                            exchange: exchange.spec.name.clone(),
                            expected: exchange.spec.factory,
                            configured: Some(*manager),
                        });
                    }
                    if *created_block <= block {
                        identities.push((*manager, *pool_id, key.clone()));
                    }
                }
                exchange.enumerated = identities.len();
                self.progress.report_enumeration(&BootstrapEnumeration {
                    chain_id: self.chain_id,
                    exchange_id: exchange.spec.id,
                    name: exchange.spec.name.clone(),
                    read: identities.len() as u64,
                    total: identities.len() as u64,
                    elapsed: self.started.elapsed(),
                });
                return self.register_v4(exchange, identities, block);
            }
            let mut addresses = Vec::new();
            for identity in &registry_identities.pools {
                let DiscoveredPoolIdentity::V3 {
                    address,
                    created_block,
                } = identity
                else {
                    return Err(RegistryError::Shape(format!(
                        "exchange {} declares a V3 family but its registry contains V4",
                        exchange.spec.name
                    ))
                    .into());
                };
                if *created_block <= block {
                    addresses.push(*address);
                }
            }
            exchange.enumerated = addresses.len();
            self.progress.report_enumeration(&BootstrapEnumeration {
                chain_id: self.chain_id,
                exchange_id: exchange.spec.id,
                name: exchange.spec.name.clone(),
                read: addresses.len() as u64,
                total: addresses.len() as u64,
                elapsed: self.started.elapsed(),
            });
            return self.register_enumerated(exchange, addresses, block);
        }
        let PoolRegistry::Factory(enumerator) = &exchange.registry else {
            unreachable!("discovered registries returned before factory enumeration");
        };
        let sink = self.progress;
        let started = self.started;
        let chain_id = self.chain_id;
        let exchange_id = exchange.spec.id;
        let name = exchange.spec.name.clone();
        let last_log = std::cell::Cell::new(Instant::now());
        let outcome = get_runtime().block_on(enumerate_factory_pools_with_concurrency(
            self.provider,
            exchange.spec.factory,
            *enumerator,
            Some(block),
            V2_SNAPSHOT_READ_CONCURRENCY,
            self.cancel,
            &|progress: EnumerationProgress| {
                let elapsed = started.elapsed();
                sink.report_enumeration(&BootstrapEnumeration {
                    chain_id,
                    exchange_id,
                    name: name.clone(),
                    read: progress.read,
                    total: progress.total,
                    elapsed,
                });
                // Operator telemetry on the same cadence the chunk loop uses: a sink is a
                // programmatic consumer, this line is the console's, and both read one event.
                if progress.read >= progress.total
                    || last_log.get().elapsed() >= ENUMERATION_LOG_INTERVAL
                {
                    degenbot_core::op_info!(
                        domain = ingest,
                        chain_id = chain_id,
                        exchange_id = exchange_id,
                        exchange = %name,
                        read = progress.read,
                        total = progress.total,
                        progress_pct = progress
                            .read
                            .saturating_mul(100)
                            .checked_div(progress.total.max(1))
                            .unwrap_or(100),
                        "pool bootstrap: enumerating"
                    );
                    last_log.set(Instant::now());
                }
            },
        ))?;
        let EnumerationOutcome::Complete(enumerated) = outcome else {
            let EnumerationOutcome::Cancelled { read, total } = outcome else {
                unreachable!("the outcome is Complete or Cancelled");
            };
            exchange.enumerated = usize::try_from(total).unwrap_or(usize::MAX);
            exchange.interrupted = Some((read, total));
            return Ok(false);
        };
        self.register_enumerated(exchange, enumerated, block)
    }

    fn register_enumerated(
        &self,
        exchange: &mut Enumerable,
        pools: Vec<Address>,
        block: u64,
    ) -> Result<bool, BootstrapError> {
        exchange.enumerated = pools.len();
        exchange.pending.clear();
        exchange.dynamic.clear();
        exchange.next = 0;
        for pool in pools {
            let Some(work) = self.work_for(exchange, pool, block)? else {
                exchange.already_committed += 1;
                continue;
            };
            // Dynamic pools are not staged work: they ride the final anchored commit
            // (read + validated there), but their rows ARE already committed, so the
            // report counts them with the precommitted set.
            match work {
                PoolWork::V2Dynamic | PoolWork::V3Dynamic => {
                    exchange.dynamic.push(pool);
                    exchange.already_committed += 1;
                }
                PoolWork::V2Create
                | PoolWork::V3Create
                | PoolWork::V3Refresh
                | PoolWork::V4Create
                | PoolWork::V4Refresh => {
                    exchange.pending.push(Pending {
                        pool: PoolTarget::Address(pool),
                        work,
                    });
                }
            }
        }
        Ok(true)
    }

    fn register_v4(
        &self,
        exchange: &mut Enumerable,
        pools: Vec<(Address, B256, V4PoolKey)>,
        block: u64,
    ) -> Result<bool, BootstrapError> {
        if self.v4_states.borrow().is_none() {
            let states = self.db.v4_pool_bootstrap_states(self.chain_id)?;
            *self.v4_states.borrow_mut() = Some(states);
        }
        exchange.pending.clear();
        exchange.dynamic.clear();
        exchange.next = 0;
        for (manager, pool_id, key) in pools {
            let Some(work) = self.v4_work_for(exchange, manager, pool_id, &key, block)? else {
                exchange.already_committed += 1;
                continue;
            };
            exchange.pending.push(Pending {
                pool: PoolTarget::V4 {
                    manager,
                    pool_id,
                    key,
                },
                work,
            });
        }
        Ok(true)
    }

    fn v4_work_for(
        &self,
        exchange: &Enumerable,
        manager: Address,
        pool_id: B256,
        key: &V4PoolKey,
        block: u64,
    ) -> Result<Option<PoolWork>, BootstrapError> {
        // The committed-row map is keyed by the parsed `PoolId`, so a stored row is
        // found however its text was cased.
        let Some(stored) = self
            .v4_states
            .borrow()
            .as_ref()
            .and_then(|states| states.get(&(manager, pool_id)))
            .cloned()
        else {
            return Ok(Some(PoolWork::V4Create));
        };
        if !immutable_identity_matches(&stored, manager, pool_id, key) {
            return Err(BootstrapError::V4IdentityMismatch {
                exchange: exchange.spec.name.clone(),
                manager,
                pool_id,
                answered: format!(
                    "stored manager {}, pool id {}, currencies {}/{}, fee {}, spacing {}, hooks {}",
                    stored.manager,
                    stored.key.pool_hash,
                    stored.key.currency0_address,
                    stored.key.currency1_address,
                    stored.key.fee,
                    stored.key.tick_spacing,
                    stored.key.hooks,
                ),
            });
        }
        Ok(stored
            .state
            .last_update
            .is_none_or(|last| last.block != block)
            .then_some(PoolWork::V4Refresh))
    }

    /// What this run owes `pool`, or `None` when a previous run already committed it at
    /// a state this block's marker may claim.
    fn work_for(
        &self,
        exchange: &Enumerable,
        pool: Address,
        block: u64,
    ) -> Result<Option<PoolWork>, BootstrapError> {
        if !is_v3_family(exchange.spec.family) {
            // An existing reserve pair is dynamic work, not settled work: its fee is
            // factory-owned and may have moved since the row was committed, so the
            // rerun re-reads it at the read block (validation + write deferred to the
            // final anchored commit).
            return Ok(Some(
                if self.db.pool_by_address(pool, self.chain_id)?.is_none() {
                    PoolWork::V2Create
                } else {
                    PoolWork::V2Dynamic
                },
            ));
        }
        let Some(_row) = self.db.pool_by_address(pool, self.chain_id)? else {
            return Ok(Some(PoolWork::V3Create));
        };
        let state = self
            .db
            .v3_pool_update_state(self.chain_id, &pool.to_checksum(None))?;
        let map_stale = state
            .as_ref()
            .and_then(|state| state.last_update)
            .is_none_or(|last| last.block != block);
        let Some(_state) = state else {
            // A row with no subclass state: the map read refuses it in read_slice,
            // exactly as before the dynamic refresh existed.
            return Ok(map_stale.then_some(PoolWork::V3Refresh));
        };
        // Factory-owned fees stay mutable even when the map is current (R4-C-01).
        // Canonical V3 fees are immutable, so a current row owes no final refresh
        // and a stale row owes only its map rebuild.
        if exchange.spec.rpc_fee_call == Some(RpcFeeCall::AerodromeV3) {
            return Ok(Some(PoolWork::V3Dynamic));
        }
        Ok(map_stale.then_some(PoolWork::V3Refresh))
    }

    /// Take this batch's pools - at most `batch_size` ACROSS every exchange - and read
    /// their state outside the transaction. `None` when nothing remains.
    fn plan(
        &self,
        writer: &PoolChunkWriter<'_>,
        exchanges: &mut [Enumerable],
        block: u64,
    ) -> Result<Option<(BatchPlan, Vec<(ProjectionId, u64)>)>, BootstrapError> {
        let total: usize = exchanges
            .iter()
            .map(|exchange| exchange.pending.len().saturating_sub(exchange.next))
            .sum();
        if total == 0 {
            return Ok(None);
        }
        let mut plan = BatchPlan {
            remaining_after: total,
            ..BatchPlan::default()
        };
        let mut budget = self.batch_size;
        for exchange in exchanges.iter_mut() {
            if budget == 0 {
                break;
            }
            let end = (exchange.next + budget).min(exchange.pending.len());
            if exchange.next == end {
                continue;
            }
            let slice: Vec<Pending> = exchange.pending[exchange.next..end].to_vec();
            budget -= slice.len();
            exchange.next = end;
            plan.remaining_after -= slice.len();
            self.read_slice(exchange, &slice, block, &mut plan)?;
        }
        Ok(Some((plan, startings(writer))))
    }

    /// Read one exchange's slice of the batch: reserves and identity for a reserve
    /// pair, or the identity rows plus the complete map for a V3-family pool.
    fn read_slice(
        &self,
        exchange: &mut Enumerable,
        slice: &[Pending],
        block: u64,
        plan: &mut BatchPlan,
    ) -> Result<(), BootstrapError> {
        self.read_v4_slice(exchange, slice, block, plan)?;
        let v2_pools: Vec<Address> = slice
            .iter()
            .filter(|pending| matches!(pending.work, PoolWork::V2Create))
            .map(|pending| pending.address())
            .collect();
        if !v2_pools.is_empty() {
            let spec = exchange.spec.clone();
            let states = get_runtime().block_on(read_v2_pool_states(
                self.provider,
                &v2_pools,
                block,
                V2_SNAPSHOT_READ_CONCURRENCY,
            ))?;
            let rows = states
                .iter()
                .map(|state| v2_row(&spec, state))
                .collect::<Result<Vec<_>, _>>()?;
            plan.v2.push((
                exchange.spec.id,
                exchange.spec.name.clone(),
                exchange.spec.fee_denominator,
                rows,
            ));
            plan.pools += v2_pools.len();
        }
        let v3_creates: Vec<Address> = slice
            .iter()
            .filter(|pending| matches!(pending.work, PoolWork::V3Create))
            .map(|pending| pending.address())
            .collect();
        if !v3_creates.is_empty() {
            let rows = self.v3_identity(exchange, &v3_creates, block)?;
            plan.pools += rows.len();
            plan.v3.push((
                exchange.spec.id,
                exchange.spec.name.clone(),
                exchange.spec.fee_denominator,
                rows,
            ));
        }
        let created: BrownMap<Address, i32> = plan
            .v3
            .iter()
            .flat_map(|(.., rows)| rows.iter())
            .map(|row| {
                (
                    row.address,
                    i32::try_from(row.tick_spacing).unwrap_or_default(),
                )
            })
            .collect();
        let mut reads = Vec::new();
        for pending in slice {
            if !is_v3_family(exchange.spec.family) {
                continue;
            }
            let pool = pending.address();
            let (spacing, pool_id) = match pending.work {
                // A pool row this batch creates carries its spacing from the identity
                // wave; the chunk's own upsert assigns its id (the 0 sentinel).
                PoolWork::V3Create => {
                    let Some(spacing) = created.get(&pool) else {
                        return Err(BootstrapError::ShapeMismatch {
                            exchange: exchange.spec.name.clone(),
                            factory: exchange.spec.factory,
                            pool,
                            declared: exchange.spec.family,
                            answered: "the identity wave named no tick spacing".to_string(),
                        });
                    };
                    (*spacing, 0)
                }
                // A row a previous run committed: its spacing and id are the stored ones.
                PoolWork::V3Refresh => {
                    let Some(state) = self
                        .db
                        .v3_pool_update_state(self.chain_id, &pool.to_checksum(None))?
                    else {
                        return Err(BootstrapError::ShapeMismatch {
                            exchange: exchange.spec.name.clone(),
                            factory: exchange.spec.factory,
                            pool,
                            declared: exchange.spec.family,
                            answered: "no row exists for a V3-family map read".to_string(),
                        });
                    };
                    (state.tick_spacing, state.pool_id)
                }
                // Dynamic pools never enter a staged slice: the final anchored commit
                // owns their fee (and, for V3, map) refresh. V4 work was read above.
                PoolWork::V2Create
                | PoolWork::V2Dynamic
                | PoolWork::V3Dynamic
                | PoolWork::V4Create
                | PoolWork::V4Refresh => continue,
            };
            reads.push((pool, spacing, pool_id));
        }
        let maps = self.tick_maps(&reads, block)?;
        exchange.liquidity_maps += maps.len();
        plan.maps.extend(
            maps.into_iter()
                .map(|(pool, map)| (PoolMapKey::V3(pool), map)),
        );
        Ok(())
    }

    /// Plan one batch's V4 writes from whichever tick source this run selected.
    fn read_v4_slice(
        &self,
        exchange: &mut Enumerable,
        slice: &[Pending],
        block: u64,
        plan: &mut BatchPlan,
    ) -> Result<(), BootstrapError> {
        let reads: Vec<V4SliceRead> = slice
            .iter()
            .filter_map(|pending| match &pending.pool {
                PoolTarget::V4 {
                    manager,
                    pool_id,
                    key,
                } => Some(V4SliceRead {
                    manager: *manager,
                    pool_id: *pool_id,
                    key: key.clone(),
                    work: pending.work,
                }),
                PoolTarget::Address(_) => None,
            })
            .collect();
        if reads.is_empty() {
            return Ok(());
        }
        match self.source {
            V4TickSource::Bitmap => self.read_v4_slice_bitmap(exchange, &reads, block, plan),
            V4TickSource::Replay(sidecar) => {
                self.read_v4_slice_replay(exchange, sidecar, &reads, block, plan)
            }
        }
    }

    /// Read every requested pool's complete map from the node's storage: the
    /// per-run default, and the rollback path.
    fn read_v4_slice_bitmap(
        &self,
        exchange: &mut Enumerable,
        reads: &[V4SliceRead],
        block: u64,
        plan: &mut BatchPlan,
    ) -> Result<(), BootstrapError> {
        let specs: Vec<V4PoolSnapshotSpec> = reads.iter().map(V4SliceRead::spec).collect();
        let snapshots = get_runtime().block_on(fetch_v4_snapshots(
            self.provider,
            &specs,
            block,
            v4_snapshot_read_concurrency(),
        ))?;
        if snapshots.len() != reads.len() {
            return Err(BootstrapError::Provider(ProviderError::DecodingError {
                message: format!(
                    "the V4 snapshot wave answered {} of {} pools",
                    snapshots.len(),
                    reads.len()
                ),
            }));
        }
        let mut rows = Vec::new();
        for (read, snapshot) in reads.iter().zip(snapshots) {
            if snapshot.pool_manager != read.manager
                || snapshot.pool_id != read.pool_id
                || snapshot.pool_key != read.key
            {
                return Err(read
                    .identity_mismatch(exchange, "the snapshot reader returned another identity"));
            }
            let tick_data: BrownMap<i32, ApplyLiquidityAtTick> = snapshot
                .liquidity_map
                .ticks
                .iter()
                .map(|(tick, info)| {
                    (
                        *tick,
                        ApplyLiquidityAtTick {
                            liquidity_net: info.liquidity_net,
                            liquidity_gross: U128::from(info.liquidity_gross),
                            block,
                        },
                    )
                })
                .collect();
            if let Some(row) = self.push_v4_write(exchange, read, tick_data, block, plan)? {
                rows.push(row);
            }
        }
        push_v4_rows(exchange, rows, plan);
        Ok(())
    }

    /// Reconstruct every requested pool's map from the replay sidecar: Slot0 and
    /// active liquidity come from the grouped scalar read, the ticks from that
    /// pool's stored deltas. The pre-phase's sum/prefix/gross/spacing arithmetic is
    /// recomputed over exactly the rows this batch will write, so a sidecar mutated
    /// since verification is refused here rather than persisted.
    fn read_v4_slice_replay(
        &self,
        exchange: &mut Enumerable,
        sidecar: &V4ReplaySidecar,
        reads: &[V4SliceRead],
        block: u64,
        plan: &mut BatchPlan,
    ) -> Result<(), BootstrapError> {
        // Structural guard: this read may only reconstruct an exchange the
        // pre-phase verified at this block in this run. The marker is stamped
        // solely by a completed verification of this exchange, so no enumerator
        // shape or registry kind can let an unverified exchange reach the rows.
        if !self.verified_replay_exchanges.borrow().contains(&(
            exchange.spec.id,
            exchange.spec.factory,
            block,
        )) {
            return Err(BootstrapError::Replay(
                V4ReplayVerifyError::ReplayNotVerified {
                    manager: exchange.spec.factory,
                    block,
                },
            ));
        }
        let mut rows = Vec::new();
        for batch in reads.chunks(V4_REPLAY_SCALAR_BATCH) {
            let specs: Vec<V4PoolSnapshotSpec> = batch.iter().map(V4SliceRead::spec).collect();
            let scalars = get_runtime().block_on(fetch_v4_scalars(
                self.provider,
                &specs,
                block,
                v4_snapshot_read_concurrency(),
            ))?;
            if scalars.len() != batch.len() {
                return Err(BootstrapError::Provider(ProviderError::DecodingError {
                    message: format!(
                        "the V4 scalar wave answered {} of {} pools",
                        scalars.len(),
                        batch.len()
                    ),
                }));
            }
            for (read, scalar) in batch.iter().zip(scalars) {
                // Request-shape assertion, not independent identity proof: the
                // slot0/liquidity words carry no pool id and the reader copies
                // these fields from the request spec, so this catches a reader
                // that did not carry the request — value misassignment is bound
                // by the prefix check below and the pre-phase bitmap gate.
                if scalar.pool_manager != read.manager
                    || scalar.pool_id != read.pool_id
                    || scalar.pool_key != read.key
                {
                    return Err(read.identity_mismatch(
                        exchange,
                        "the scalar reader returned another identity",
                    ));
                }
                let current_tick = i32::try_from(scalar.slot0.tick).map_err(|_| {
                    BootstrapError::Replay(V4ReplayVerifyError::Slot0Tick {
                        pool_id: read.pool_id,
                    })
                })?;
                let ticks = replay_pool_ticks(sidecar, read.manager, read.pool_id)?;
                let replayed = check_replayed_pool(
                    read.pool_id,
                    read.key.tick_spacing,
                    current_tick,
                    scalar.liquidity,
                    &ticks,
                )?;
                let tick_data = replayed_tick_map(&replayed, block);
                if let Some(row) = self.push_v4_write(exchange, read, tick_data, block, plan)? {
                    rows.push(row);
                }
            }
        }
        push_v4_rows(exchange, rows, plan);
        Ok(())
    }

    /// Resolve one pool's managed id, read its committed map, and push the write set
    /// this batch persists; returns the row a creation owes.
    fn push_v4_write(
        &self,
        exchange: &mut Enumerable,
        read: &V4SliceRead,
        tick_data: BrownMap<i32, ApplyLiquidityAtTick>,
        block: u64,
        plan: &mut BatchPlan,
    ) -> Result<Option<V4PoolRowInput>, BootstrapError> {
        let managed_pool_id = match read.work {
            PoolWork::V4Create => 0,
            PoolWork::V4Refresh => {
                let states = self.v4_states.borrow();
                let Some(stored) = states
                    .as_ref()
                    .and_then(|states| states.get(&(read.manager, read.pool_id)))
                else {
                    return Err(read.identity_mismatch(
                        exchange,
                        "the stored row disappeared before its map refresh",
                    ));
                };
                stored.state.pool_id
            }
            _ => unreachable!("only V4 work enters a V4 slice"),
        };
        let existing = if managed_pool_id == 0 {
            BrownMap::new()
        } else {
            self.db.v4_liquidity_map(managed_pool_id, block)?
        };
        plan.maps.push((
            PoolMapKey::V4 {
                manager: read.manager,
                pool_id: read.pool_id,
            },
            v4_liquidity_write_set(
                managed_pool_id,
                read.key.tick_spacing,
                tick_data,
                &existing,
                block,
            ),
        ));
        exchange.liquidity_maps += 1;
        Ok(match read.work {
            PoolWork::V4Create => Some(v4_row(read.pool_id, &read.key)),
            _ => None,
        })
    }

    /// The replay pre-phase: verify every V4 exchange this run holds against the
    /// sidecar at the run's read block, before any writer exists. A V4 exchange
    /// without a discovered registry cannot be verified, so the run refuses it
    /// here rather than letting the replay read path reconstruct it unverified;
    /// each completed verification stamps this run's verified-exchange marker,
    /// which the read path asserts before it touches a sidecar row.
    /// The replay pre-phase outcome as the run entry consumes it: a completed
    /// verification is `None` (the run proceeds to writer acquisition), a typed
    /// cancellation is the normal cancelled report built before any writer
    /// exists — no run row, no fence, and no batch, the same shape a cancel
    /// raised at the drive boundary reports, minus the terminal stop record
    /// there is no writer to write it through — and every other refusal
    /// propagates. Keeping the mapping here is what lets the entry return the
    /// cancelled report before the run registry or the writer guard is touched.
    fn replay_pre_phase_report(
        &self,
        sidecar: &V4ReplaySidecar,
        exchanges: &[Enumerable],
        chain: u64,
        block: u64,
    ) -> Result<Option<PoolBootstrapReport>, BootstrapError> {
        match self.verify_replay_pre_phase(sidecar, exchanges, chain, block) {
            Ok(()) => Ok(None),
            Err(BootstrapError::Replay(V4ReplayVerifyError::Cancelled)) => Ok(Some(
                cancelled_bootstrap_report(self.chain_id, Some(block), exchanges),
            )),
            Err(error) => Err(error),
        }
    }

    fn verify_replay_pre_phase(
        &self,
        sidecar: &V4ReplaySidecar,
        exchanges: &[Enumerable],
        chain: u64,
        block: u64,
    ) -> Result<(), BootstrapError> {
        let sink = ReplayVerificationProgressSink(self.progress);
        for exchange in exchanges {
            if exchange.spec.family != PoolFamily::V4 {
                continue;
            }
            let PoolRegistry::Discovered { identities } = &exchange.registry else {
                return Err(BootstrapError::Replay(
                    V4ReplayVerifyError::ReplayNotVerified {
                        manager: exchange.spec.factory,
                        block,
                    },
                ));
            };
            let verification = get_runtime().block_on(verify_v4_replay_sidecar_with_controls(
                self.provider,
                sidecar,
                chain,
                block,
                exchange.spec.factory,
                identities,
                v4_snapshot_read_concurrency(),
                self.cancel,
                &sink,
            ))?;
            self.verified_replay_exchanges.borrow_mut().insert((
                exchange.spec.id,
                exchange.spec.factory,
                block,
            ));
            degenbot_core::op_info!(
                domain = ingest,
                chain_id = self.chain_id,
                block,
                pools = verification.pools_verified,
                ticks = verification.ticks_verified,
                deltas = verification.deltas_visited,
                bitmap_samples = verification.bitmap_samples_verified,
                "v4 replay pre-phase verified"
            );
        }
        Ok(())
    }

    /// The V3-family identity rows for `pools`, read in ONE Multicall3 wave and
    /// decoded as the row inputs the chunk's upsert takes.
    fn v3_identity(
        &self,
        exchange: &Enumerable,
        pools: &[Address],
        block: u64,
    ) -> Result<Vec<V3PoolRowInput>, BootstrapError> {
        let fee_on_factory = exchange.spec.rpc_fee_call == Some(RpcFeeCall::AerodromeV3);
        let mut calls: Vec<(Address, Bytes)> = Vec::with_capacity(pools.len() * 5);
        for pool in pools {
            calls.push((
                *pool,
                Bytes::from(IBootstrapV3Pool::factoryCall {}.abi_encode()),
            ));
            calls.push((
                *pool,
                Bytes::from(IBootstrapV3Pool::token0Call {}.abi_encode()),
            ));
            calls.push((
                *pool,
                Bytes::from(IBootstrapV3Pool::token1Call {}.abi_encode()),
            ));
            calls.push((
                *pool,
                Bytes::from(IBootstrapV3Pool::tickSpacingCall {}.abi_encode()),
            ));
            calls.push(if fee_on_factory {
                (
                    exchange.spec.factory,
                    Bytes::from(IBootstrapClFactory::getSwapFeeCall { pool: *pool }.abi_encode()),
                )
            } else {
                (
                    *pool,
                    Bytes::from(IBootstrapV3Pool::feeCall {}.abi_encode()),
                )
            });
        }
        let outcomes =
            get_runtime().block_on(multicall3_batch(self.provider, &calls, Some(block)))?;
        if outcomes.len() != calls.len() {
            return Err(BootstrapError::Provider(ProviderError::DecodingError {
                message: format!(
                    "the V3 identity wave answered {} of {} calls",
                    outcomes.len(),
                    calls.len()
                ),
            }));
        }
        let mut rows = Vec::with_capacity(pools.len());
        for (index, pool) in pools.iter().enumerate() {
            let base = index * 5;
            let factory = decode_address(&outcomes[base], *pool, "factory()")?;
            if factory != exchange.spec.factory {
                return Err(BootstrapError::ShapeMismatch {
                    exchange: exchange.spec.name.clone(),
                    factory: exchange.spec.factory,
                    pool: *pool,
                    declared: exchange.spec.family,
                    answered: format!("factory {}", factory.to_checksum(None)),
                });
            }
            let token0 = decode_address(&outcomes[base + 1], *pool, "token0()")?;
            let token1 = decode_address(&outcomes[base + 2], *pool, "token1()")?;
            let tick_spacing = decode_i24(&outcomes[base + 3], *pool, "tickSpacing()")?;
            let fee = decode_uint24_fee(&outcomes[base + 4], *pool, "the family's fee accessor")?;
            rows.push(V3PoolRowInput {
                address: *pool,
                token0_address: token0,
                token1_address: token1,
                fee: i64::from(fee),
                tick_spacing: i64::from(tick_spacing),
            });
        }
        Ok(rows)
    }

    fn tick_maps(
        &self,
        reads: &[(Address, i32, i64)],
        block: u64,
    ) -> Result<Vec<(Address, LiquidityWriteSet)>, BootstrapError> {
        let pools: Vec<(Address, i32)> = reads
            .iter()
            .map(|(pool, spacing, _)| (*pool, *spacing))
            .collect();
        let fetched = get_runtime().block_on(fetch_tick_maps(
            self.provider,
            &pools,
            block,
            V2_SNAPSHOT_READ_CONCURRENCY,
        ))?;
        let mut maps = Vec::with_capacity(reads.len());
        for ((pool, spacing, pool_id), fetched) in reads.iter().zip(fetched) {
            let existing = if *pool_id == 0 {
                BrownMap::new()
            } else {
                self.db.v3_liquidity_map(*pool_id, block)?
            };
            let tick_data: BrownMap<i32, ApplyLiquidityAtTick> = fetched
                .ticks
                .iter()
                .map(|(tick, info)| {
                    (
                        *tick,
                        ApplyLiquidityAtTick {
                            liquidity_net: info.liquidity_net,
                            liquidity_gross: U128::from(info.liquidity_gross),
                            block,
                        },
                    )
                })
                .collect();
            let drained_ticks: Vec<i32> = existing
                .keys()
                .filter(|tick| !tick_data.contains_key(*tick))
                .copied()
                .collect();
            maps.push((
                *pool,
                LiquidityWriteSet {
                    pool_id: *pool_id,
                    tick_spacing: *spacing,
                    drained_pool: tick_data.is_empty(),
                    tick_data,
                    drained_ticks,
                    last_event: Some(BlockLog {
                        block,
                        log_index: 0,
                    }),
                },
            ));
        }
        Ok(maps)
    }
}

/// One V4 pool a batch owes work for: the registry identity plus this run's work.
struct V4SliceRead {
    manager: Address,
    pool_id: B256,
    key: V4PoolKey,
    work: PoolWork,
}

impl V4SliceRead {
    /// The scalar read names the same identity the registry does, key included, so
    /// the reader re-derives the pool id from the key it was handed.
    fn spec(&self) -> V4PoolSnapshotSpec {
        V4PoolSnapshotSpec {
            pool_manager: self.manager,
            pool_id: self.pool_id,
            pool_key: self.key.clone(),
        }
    }

    /// The refusal a reader's answered identity records against this request.
    fn identity_mismatch(&self, exchange: &Enumerable, answered: &str) -> BootstrapError {
        BootstrapError::V4IdentityMismatch {
            exchange: exchange.spec.name.clone(),
            manager: self.manager,
            pool_id: self.pool_id,
            answered: answered.to_string(),
        }
    }
}

/// The write set one V4 pool's batch persists: the live rows (zero ticks already
/// dropped by the source) plus the committed keys this read drained.
fn v4_liquidity_write_set(
    pool_id: i64,
    tick_spacing: i32,
    tick_data: BrownMap<i32, ApplyLiquidityAtTick>,
    existing: &BrownMap<i32, ApplyLiquidityAtTick>,
    block: u64,
) -> LiquidityWriteSet {
    let drained_ticks: Vec<i32> = existing
        .keys()
        .filter(|tick| !tick_data.contains_key(*tick))
        .copied()
        .collect();
    LiquidityWriteSet {
        pool_id,
        tick_spacing,
        drained_pool: tick_data.is_empty(),
        tick_data,
        drained_ticks,
        last_event: Some(BlockLog {
            block,
            log_index: 0,
        }),
    }
}

/// Add this slice's V4 creation rows to the batch as ONE upsert wave.
fn push_v4_rows(exchange: &Enumerable, rows: Vec<V4PoolRowInput>, plan: &mut BatchPlan) {
    if rows.is_empty() {
        return;
    }
    plan.pools += rows.len();
    plan.v4.push((
        exchange.spec.id,
        exchange.spec.factory.to_checksum(None),
        exchange.spec.fee_denominator,
        rows,
    ));
}

/// The highest marker any held scope states: the floor a run's read block must clear.
/// Every held scope's own first height: the block after the cursor it states, so a chunk
/// that advances the marker also names the span it claims.
fn startings(writer: &PoolChunkWriter<'_>) -> Vec<(ProjectionId, u64)> {
    writer
        .scopes()
        .iter()
        .map(|scope| {
            (
                scope.projection().clone(),
                scope
                    .cursor()
                    .height()
                    .map_or(BOOTSTRAP_START, |height| height.saturating_add(1)),
            )
        })
        .collect()
}

/// The report a cancel raised during the replay pre-phase returns: the pinned
/// block, zero committed work, and every retained exchange still owing its full
/// (not yet enumerated) set, exactly as a drive-boundary cancel reports before
/// enumeration. Remaining counts pending work only, and nothing is pending yet.
fn cancelled_bootstrap_report(
    chain_id: i64,
    block: Option<u64>,
    exchanges: &[Enumerable],
) -> PoolBootstrapReport {
    PoolBootstrapReport {
        chain_id,
        block,
        batches_committed: 0,
        pools_committed: 0,
        pools_remaining: 0,
        liquidity_maps_committed: 0,
        committed_through: None,
        outcome: BootstrapStop::Cancelled,
        exchanges: exchanges
            .iter()
            .map(|exchange| BootstrapExchangeReport {
                exchange_id: exchange.spec.id,
                name: exchange.spec.name.clone(),
                enumerator: match &exchange.registry {
                    PoolRegistry::Factory(enumerator) => Some(*enumerator),
                    PoolRegistry::Discovered { .. } => None,
                },
                enumerated: exchange.enumerated,
                committed: exchange.committed,
                liquidity_maps: exchange.liquidity_maps,
                already_committed: exchange.already_committed,
                interrupted_at: exchange
                    .interrupted
                    .map(|(read, total)| EnumerationBoundary { read, total }),
                remaining: exchange
                    .pending
                    .len()
                    .saturating_sub(exchange.next)
                    .saturating_add(
                        exchange
                            .interrupted
                            .map_or(0, |(_, total)| usize::try_from(total).unwrap_or(usize::MAX)),
                    ),
                marker: spec_marker(exchange),
            })
            .collect(),
    }
}

fn spec_marker(exchange: &Enumerable) -> Option<u64> {
    exchange
        .spec
        .last_update_block
        .and_then(|marker| u64::try_from(marker).ok())
}

/// The last block a journal-free snapshot may pin: the lower of the observed tip and
/// the finalized watermark.
fn ceiling_of(observations: &TargetObservations) -> u64 {
    JournalFreeTarget::resolve(
        observations.latest,
        FinalizedWatermark::observed(observations.finalized),
    )
    .stop()
}

/// The registry write's clock: the acquisition time advanced by the run's elapsed
/// wall time, so every write states a monotonic time.
fn elapsed_clock(acquisition_ms: i64, started: Instant) -> i64 {
    acquisition_ms.saturating_add(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX))
}

/// The refusal a failed drive records in the registry.
pub(crate) fn stop_reason(error: &BootstrapError) -> StopReason {
    match error {
        BootstrapError::Sync(error) => error.stop_reason(),
        BootstrapError::Target(_)
        | BootstrapError::PinAboveCeiling { .. }
        | BootstrapError::NoSnapshotBlock { .. } => StopReason::TargetAboveAllowedCeiling,
        BootstrapError::Chain(_) => StopReason::AnchorUnavailable,
        _ => StopReason::InternalFailure,
    }
}

/// The run's ONE terminal epilogue: the report when the drive succeeded and the
/// registry terminated, the primary failure when the drive failed, and the
/// bookkeeping failure when only the stop failed (mirroring the unified engine's own
/// epilogue, ADR-111 D4/D8).
fn terminal_exit(
    outcome: Result<Body, BootstrapError>,
    stopped: Result<Vec<RunRecord>, SyncError>,
    chain_id: i64,
) -> Result<Body, BootstrapError> {
    match (outcome, stopped) {
        (Ok(body), Ok(_records)) => Ok(body),
        (Ok(_body), Err(bookkeeping)) => {
            degenbot_core::op_error!(
                domain = ingest,
                chain_id = chain_id,
                err = %bookkeeping,
                "POOL-BOOTSTRAP-STOP-FAIL"
            );
            Err(BootstrapError::Sync(bookkeeping))
        }
        (Err(error), Ok(_records)) => Err(error),
        (Err(error), Err(bookkeeping)) => {
            degenbot_core::op_error!(
                domain = ingest,
                chain_id = chain_id,
                err = %bookkeeping,
                "POOL-BOOTSTRAP-STOP-FAIL"
            );
            Err(error)
        }
    }
}

/// Whether a stored V4 row names the same immutable identity its registry entry does.
///
/// The pool hash is compared as a `PoolId`, not as text: a row written before the
/// writers canonicalized can carry mixed case, and refusing it as a mismatch would
/// disconnect a pool from its own committed row and map.
fn immutable_identity_matches(
    stored: &V4PoolBootstrapState,
    manager: Address,
    pool_id: B256,
    key: &V4PoolKey,
) -> bool {
    stored.manager == manager
        && stored
            .key
            .pool_hash
            .eq_ignore_ascii_case(&pool_id.to_string())
        && stored.key.currency0_address == key.currency0
        && stored.key.currency1_address == key.currency1
        && stored.key.fee == i64::from(key.fee)
        && stored.key.tick_spacing == i64::from(key.tick_spacing)
        && stored.key.hooks == key.hooks
}

fn v4_row(pool_id: B256, key: &V4PoolKey) -> V4PoolRowInput {
    V4PoolRowInput {
        pool_hash: pool_id.to_string(),
        hooks: key.hooks,
        currency0_address: key.currency0,
        currency1_address: key.currency1,
        fee: i64::from(key.fee),
        tick_spacing: i64::from(key.tick_spacing),
    }
}

/// The V2 row one enumerated pool's answers state.
fn v2_row(spec: &ExchangeSpec, state: &V2PoolState) -> Result<V2PoolRowInput, BootstrapError> {
    let pool = state.pool;
    if state.factory != spec.factory || state.pool != pool {
        return Err(BootstrapError::ShapeMismatch {
            exchange: spec.name.clone(),
            factory: spec.factory,
            pool,
            declared: spec.family,
            answered: format!("factory {}", state.factory.to_checksum(None)),
        });
    }
    let (stable, fee) = match (&spec.family, &state.family) {
        (PoolFamily::V2, V2PairFamily::UniswapV2) => (None, spec.v2_fee_token.unwrap_or(0)),
        (PoolFamily::AerodromeV2, V2PairFamily::Solidly { stable, fee }) => {
            if *fee > U256::from(0xFF_FFFF_u64) {
                return Err(BootstrapError::Provider(ProviderError::DecodingError {
                    message: format!("getFee on {pool} answered {fee}, above the uint24 fee bound"),
                }));
            }
            let fee = i64::try_from(*fee).map_err(|_| BootstrapError::ShapeMismatch {
                exchange: spec.name.clone(),
                factory: spec.factory,
                pool,
                declared: spec.family,
                answered: format!("a fee of {fee} outside i64"),
            })?;
            (Some(*stable), fee)
        }
        (declared, answered) => {
            return Err(BootstrapError::ShapeMismatch {
                exchange: spec.name.clone(),
                factory: spec.factory,
                pool,
                declared: *declared,
                answered: format!("{answered:?}"),
            });
        }
    };
    Ok(V2PoolRowInput {
        address: state.pool,
        token0_address: state.token0,
        token1_address: state.token1,
        fee_token0: fee,
        fee_token1: fee,
        stable,
    })
}

/// One sub-call's payload, or the refusal a revert is.
fn returned_data<'a>(
    outcome: &'a MulticallOutcome,
    pool: Address,
    read: &str,
) -> ProviderResult<&'a [u8]> {
    match outcome {
        MulticallOutcome::Returned(data) => Ok(data.as_ref()),
        MulticallOutcome::Reverted(_) => Err(ProviderError::RpcError {
            code: -1,
            message: format!("{read} on {pool} reverted at the read block"),
        }),
    }
}

fn decode_address(
    outcome: &MulticallOutcome,
    pool: Address,
    read: &str,
) -> ProviderResult<Address> {
    let data = returned_data(outcome, pool, read)?;
    if data.len() != 32 {
        return Err(ProviderError::DecodingError {
            message: format!(
                "{read} on {pool} answered {} bytes, expected 32",
                data.len()
            ),
        });
    }
    // The high twelve bytes must be zero: truncating a dirty word would turn
    // one malformed read into a believable, DIFFERENT pool address (the class
    // boot-r1-09 removed from factory_enumeration).
    let (padded, address_bytes) = data.split_at(12);
    if padded.iter().any(|byte| *byte != 0) {
        return Err(ProviderError::DecodingError {
            message: format!(
                "{read} on {pool} answered a word with nonzero high bytes 0x{}: not a                  canonical address word",
                alloy::hex::encode(data)
            ),
        });
    }
    Ok(Address::from_slice(address_bytes))
}

/// Decode a family's fee accessor word. The accessors are declared `uint24`, so the
/// high 29 bytes must be zero: a word carrying bits above the low three bytes is a
/// malformed read, refused rather than truncated into a believable different fee.
fn decode_uint24_fee(outcome: &MulticallOutcome, pool: Address, read: &str) -> ProviderResult<u32> {
    let data = returned_data(outcome, pool, read)?;
    if data.len() != 32 {
        return Err(ProviderError::DecodingError {
            message: format!(
                "{read} on {pool} answered {} bytes, expected 32",
                data.len()
            ),
        });
    }
    if data[..29].iter().any(|byte| *byte != 0) {
        return Err(ProviderError::DecodingError {
            message: format!("{read} on {pool} carries bits above uint24"),
        });
    }
    let mut word = [0_u8; 4];
    word.copy_from_slice(&data[28..32]);
    Ok(u32::from_be_bytes(word))
}

fn decode_i24(outcome: &MulticallOutcome, pool: Address, read: &str) -> ProviderResult<i32> {
    let data = returned_data(outcome, pool, read)?;
    if data.len() != 32 {
        return Err(ProviderError::DecodingError {
            message: format!(
                "{read} on {pool} answered {} bytes, expected 32",
                data.len()
            ),
        });
    }
    let fill = if data[28] & 0x80 == 0 { 0x00 } else { 0xff };
    if data[..28].iter().any(|byte| *byte != fill) {
        return Err(ProviderError::DecodingError {
            message: format!("{read} on {pool} is not a sign-extended 24-bit word"),
        });
    }
    let mut word = [0_u8; 4];
    word.copy_from_slice(&data[28..32]);
    Ok(i32::from_be_bytes(word))
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::registry::{DiscoveredPool, DiscoveredPoolSet};
    use crate::v4_replay_verify::test_support as replay;
    use crate::v4_replay_verify::verify_v4_replay_sidecar;
    use std::sync::Arc;

    #[test]
    #[expect(clippy::panic)]
    fn discovered_pool_registry_shares_the_loaded_identity_set() {
        let factory = Address::repeat_byte(0x42);
        let sets = DiscoveredPoolSets::from_set(
            factory,
            DiscoveredPoolSet {
                target_block: 100,
                target_hash: B256::repeat_byte(0x24),
                pools: vec![DiscoveredPool {
                    address: Address::repeat_byte(0x84),
                    created_block: 50,
                }],
            },
        );
        let loaded = sets
            .shared_identities_for_factory(factory)
            .expect("the loaded identity set is shareable");

        let registry = PoolRegistry::discovered(Arc::clone(&loaded));

        let PoolRegistry::Discovered { identities } = registry else {
            panic!("the discovered constructor preserves its registry kind");
        };
        assert!(Arc::ptr_eq(&identities, &loaded));
        assert_eq!(identities.pools.len(), 1);
    }

    /// A stored row's pool hash is an identity, not text: the mixed-case spelling an
    /// earlier writer stored is the same `PoolId` the registry names.
    #[test]
    fn mixed_case_stored_pool_hash_is_the_same_immutable_identity() {
        let manager = Address::repeat_byte(0x42);
        let pool_id = B256::repeat_byte(0xab);
        let key = V4PoolKey {
            currency0: Address::repeat_byte(0x11),
            currency1: Address::repeat_byte(0x22),
            fee: 500,
            tick_spacing: 60,
            hooks: Address::ZERO,
        };
        let stored = V4PoolBootstrapState {
            manager,
            key: V4PoolRowInput {
                pool_hash: format!(
                    "0x{}",
                    pool_id
                        .to_string()
                        .get(2..)
                        .unwrap_or_default()
                        .to_uppercase()
                ),
                hooks: key.hooks,
                currency0_address: key.currency0,
                currency1_address: key.currency1,
                fee: i64::from(key.fee),
                tick_spacing: i64::from(key.tick_spacing),
            },
            state: degenbot_db::PoolUpdateState {
                pool_id: 7,
                tick_spacing: key.tick_spacing,
                last_update: None,
            },
        };

        assert!(immutable_identity_matches(&stored, manager, pool_id, &key));
        assert!(
            !immutable_identity_matches(&stored, manager, B256::repeat_byte(0xcd), &key),
            "another PoolId is still a mismatch"
        );
        assert!(
            !immutable_identity_matches(
                &stored,
                manager,
                pool_id,
                &V4PoolKey {
                    fee: 3000,
                    ..key.clone()
                }
            ),
            "another immutable key field is still a mismatch"
        );
    }

    #[test]
    fn decode_i24_accepts_canonical_signed_values() {
        for (value, expected) in [(200_i32, 200_i32), (3_000, 3_000), (-200, -200)] {
            let mut word = if value < 0 {
                vec![0xff_u8; 32]
            } else {
                vec![0_u8; 32]
            };
            word[29..].copy_from_slice(&value.to_be_bytes()[1..]);
            let outcome = MulticallOutcome::Returned(Bytes::from(word));
            assert_eq!(
                decode_i24(&outcome, Address::ZERO, "tickSpacing()").expect("test setup"),
                expected
            );
        }
    }

    #[test]
    fn decode_address_refuses_a_word_with_nonzero_high_bytes() {
        let mut word = vec![0_u8; 32];
        word[0] = 0xff;
        let outcome = MulticallOutcome::Returned(Bytes::from(word));
        let err = decode_address(&outcome, Address::ZERO, "read")
            .expect_err("a dirty high byte is refused");
        assert!(
            matches!(err, ProviderError::DecodingError { .. }),
            "the refusal is a typed DecodingError"
        );
    }

    #[test]
    fn decode_address_accepts_a_canonical_address_word() {
        let mut word = vec![0_u8; 32];
        let pool = Address::with_last_byte(0x11);
        word[12..].copy_from_slice(pool.as_slice());
        let outcome = MulticallOutcome::Returned(Bytes::from(word));
        assert_eq!(
            decode_address(&outcome, Address::ZERO, "read").expect("test setup"),
            pool
        );
    }

    #[test]
    fn the_v4_tick_source_defaults_to_the_bitmap_reader() {
        assert!(
            matches!(V4TickSource::default(), V4TickSource::Bitmap),
            "an unspecified source keeps reading the node's bitmaps"
        );
    }

    fn tick_row(net: i128, gross: u128, block: u64) -> ApplyLiquidityAtTick {
        ApplyLiquidityAtTick {
            liquidity_net: net,
            liquidity_gross: U128::from(gross),
            block,
        }
    }

    /// A refresh writes exactly the replayed rows and drains every committed key the
    /// replay omits, including the fully-drained pool's whole book.
    #[test]
    fn a_replayed_refresh_drains_the_committed_keys_the_replay_omits() {
        let existing: BrownMap<i32, ApplyLiquidityAtTick> =
            [(-60, tick_row(10, 10, 150)), (60, tick_row(-10, 10, 150))]
                .into_iter()
                .collect();
        let replayed: BrownMap<i32, ApplyLiquidityAtTick> =
            [(60, tick_row(-10, 10, 200))].into_iter().collect();

        let map = v4_liquidity_write_set(7, 60, replayed, &existing, 200);
        assert_eq!(map.pool_id, 7);
        assert_eq!(map.tick_spacing, 60);
        assert_eq!(map.drained_ticks, vec![-60]);
        assert!(!map.drained_pool);
        assert_eq!(map.tick_data.len(), 1);
        assert_eq!(
            map.tick_data.get(&60),
            Some(&tick_row(-10, 10, 200)),
            "the surviving row carries the read block as its stamp"
        );
        assert_eq!(
            map.last_event,
            Some(BlockLog {
                block: 200,
                log_index: 0
            })
        );

        let drained = v4_liquidity_write_set(7, 60, BrownMap::new(), &existing, 200);
        assert!(drained.drained_pool);
        assert!(drained.tick_data.is_empty());
        assert_eq!(drained.drained_ticks.len(), 2);
        assert!(drained.drained_ticks.contains(&-60));
        assert!(drained.drained_ticks.contains(&60));
    }

    /// A sidecar fixture, verified against the pinned scalars, reconstructed into the
    /// exact rows and maps a bootstrap batch would persist.
    #[tokio::test]
    async fn a_verified_replay_sidecar_reconstructs_the_bootstrap_rows_and_maps() {
        use crate::v4_replay_verify::test_support as replay;
        use degenbot_pools::v4_pool_id;

        let active = replay::pool_key(60, 3_000, 7);
        let quiet = replay::pool_key(10, 500, 9);
        let mut sidecar = replay::sidecar(replay::identity());
        replay::commit(
            &mut sidecar,
            replay::FROM_BLOCK,
            150,
            vec![
                replay::delta(&active, -120, 1_000, 1_000),
                replay::delta(&active, 120, -1_500, 1_500),
                // A position opened and closed inside the window leaves no row.
                replay::delta(&active, 60, 400, 400),
            ],
        );
        replay::commit(
            &mut sidecar,
            151,
            replay::PIN_BLOCK,
            vec![
                replay::delta(&active, 0, 500, 500),
                replay::delta(&active, 60, -400, -400),
            ],
        );
        sidecar
            .mark_complete()
            .expect("the fixture window is gapless");
        let identities = replay::registry(
            vec![
                (active.clone(), replay::FROM_BLOCK),
                (quiet.clone(), replay::FROM_BLOCK),
            ],
            replay::PIN_BLOCK,
            replay::pin_hash(),
        );
        let transport = replay::ScalarTransport::new()
            .with_pool(&replay::spec(&active), 30, 1_500)
            .with_pool(&replay::spec(&quiet), -30, 0)
            .with_ticks(
                &replay::spec(&active),
                &[(-120, 1_000, 1_000), (0, 500, 500), (120, -1_500, 1_500)],
            )
            .with_ticks(&replay::spec(&quiet), &[]);
        let verification = verify_v4_replay_sidecar(
            &transport,
            &sidecar,
            replay::CHAIN_ID,
            replay::PIN_BLOCK,
            replay::manager(),
            &identities,
            v4_snapshot_read_concurrency(),
        )
        .await
        .expect("the fixture books verify against the pinned scalars");
        assert_eq!(verification.pools_verified, 2);
        assert_eq!(verification.pools_without_deltas, 1);
        assert_eq!(verification.ticks_verified, 3);
        assert_eq!(
            verification.bitmap_samples_verified, 2,
            "both pools are sampled when the registry holds fewer than the sample size"
        );

        let active_id = v4_pool_id(&active);
        let ticks =
            replay_pool_ticks(&sidecar, replay::manager(), active_id).expect("fixture read");
        let rows = check_replayed_pool(active_id, active.tick_spacing, 30, 1_500, &ticks)
            .expect("the fixture book rechecks inside the slice too");
        assert_eq!(
            rows,
            vec![
                (-120, 1_000_i128, 1_000_u128),
                (0, 500, 500),
                (120, -1_500, 1_500)
            ]
        );
        let map = v4_liquidity_write_set(
            0,
            active.tick_spacing,
            replayed_tick_map(&rows, replay::PIN_BLOCK),
            &BrownMap::new(),
            replay::PIN_BLOCK,
        );
        assert_eq!(
            map.pool_id, 0,
            "a creation write carries the upsert sentinel"
        );
        assert_eq!(map.tick_spacing, 60);
        assert_eq!(map.tick_data.len(), 3);
        assert_eq!(
            map.tick_data.get(&-120),
            Some(&tick_row(1_000, 1_000, replay::PIN_BLOCK))
        );
        assert_eq!(
            map.tick_data.get(&0),
            Some(&tick_row(500, 500, replay::PIN_BLOCK))
        );
        assert_eq!(
            map.tick_data.get(&120),
            Some(&tick_row(-1_500, 1_500, replay::PIN_BLOCK))
        );
        assert!(map.drained_ticks.is_empty());
        assert!(!map.drained_pool);

        let row = v4_row(active_id, &active);
        assert_eq!(row.pool_hash, active_id.to_string());
        assert_eq!(row.hooks, active.hooks);
        assert_eq!(row.currency0_address, active.currency0);
        assert_eq!(row.currency1_address, active.currency1);
        assert_eq!(row.fee, i64::from(active.fee));
        assert_eq!(row.tick_spacing, i64::from(active.tick_spacing));

        // The pool with no deltas reconstructs an empty, fully-drained map.
        let quiet_id = v4_pool_id(&quiet);
        let quiet_ticks =
            replay_pool_ticks(&sidecar, replay::manager(), quiet_id).expect("fixture read");
        let quiet_rows = check_replayed_pool(quiet_id, quiet.tick_spacing, -30, 0, &quiet_ticks)
            .expect("an untouched pool is an empty book");
        assert!(quiet_rows.is_empty());
        let quiet_map = v4_liquidity_write_set(
            0,
            quiet.tick_spacing,
            replayed_tick_map(&quiet_rows, replay::PIN_BLOCK),
            &BrownMap::new(),
            replay::PIN_BLOCK,
        );
        assert!(quiet_map.drained_pool);
        assert!(quiet_map.tick_data.is_empty());
        assert!(quiet_map.drained_ticks.is_empty());
    }

    /// A discovered-registry V4 exchange over the replay fixture manager, with
    /// every counter at zero: the shape a run holds before enumeration. The
    /// projection names an existing file because a projection identity is the
    /// canonical database path.
    fn replay_exchange(identities: Arc<DiscoveredIdentitySet>) -> Enumerable {
        let chain_id = i64::try_from(replay::CHAIN_ID).expect("fixture chain fits i64");
        Enumerable {
            spec: ExchangeSpec {
                id: 7,
                chain_id,
                name: "uniswap_v4".to_string(),
                factory: replay::manager(),
                family: PoolFamily::V4,
                event_topic: PoolFamily::V4.topic0(),
                fee_denominator: 1_000_000,
                v2_fee_token: None,
                rpc_fee_call: None,
                last_update_block: None,
                cursor_origin: Some("cold_boot".to_string()),
            },
            registry: PoolRegistry::discovered(identities),
            projection: ProjectionId::pool_exchange(
                &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
                chain_id,
                7,
            )
            .expect("fixture projection"),
            pending: Vec::new(),
            dynamic: Vec::new(),
            next: 0,
            enumerated: 0,
            already_committed: 0,
            committed: 0,
            liquidity_maps: 0,
            interrupted: None,
        }
    }

    /// A bootstrap run over an in-memory fixture database and an unroutable
    /// dummy provider. The replay paths under test never reach the provider:
    /// a preset cancel refuses before the first scalar fetch, and the
    /// verified-marker guard refuses before any read is issued.
    fn replay_run<'a>(
        updater: &'a PoolUpdaterDb<'a>,
        provider: &'a AlloyProvider,
        cancel: &'a AtomicBool,
        progress: &'a Arc<dyn BootstrapSink>,
        sidecar: &'a V4ReplaySidecar,
    ) -> BootstrapRun<'a, 'a> {
        BootstrapRun {
            db: updater,
            provider,
            chain_id: i64::try_from(replay::CHAIN_ID).expect("fixture chain fits i64"),
            pin: None,
            batch_size: 1,
            max_batches: None,
            cancel,
            progress,
            now_ms: 0,
            started: Instant::now(),
            v4_states: std::cell::RefCell::new(None),
            verified_replay_exchanges: std::cell::RefCell::new(std::collections::HashSet::new()),
            source: V4TickSource::Replay(sidecar),
        }
    }

    fn replay_fixture_parts() -> (
        degenbot_db::fixture::FixtureDb,
        AlloyProvider,
        Arc<dyn BootstrapSink>,
    ) {
        let (fixture, _state) = degenbot_db::fixture::FixtureDb::open_in_memory_for_writes()
            .expect("in-memory fixture db");
        let provider = get_runtime()
            .block_on(AlloyProvider::new("http://127.0.0.1:1", 1))
            .expect("an unroutable dummy provider constructs without dialing");
        let progress: Arc<dyn BootstrapSink> = Arc::new(NoBootstrapProgress);
        (fixture, provider, progress)
    }

    fn replay_sidecar_with(key: &V4PoolKey) -> V4ReplaySidecar {
        let mut sidecar = replay::sidecar(replay::identity());
        replay::commit(
            &mut sidecar,
            replay::FROM_BLOCK,
            replay::PIN_BLOCK,
            vec![
                replay::delta(key, -60, 25, 25),
                replay::delta(key, 60, -25, 25),
            ],
        );
        sidecar
            .mark_complete()
            .expect("the fixture window is gapless");
        sidecar
    }

    /// R6: a typed Cancelled from the pre-phase maps to a normal cancelled
    /// report. The mapping the run entry consumes returns the report before
    /// any writer acquisition, so the run leaves no run row, no fence, and no
    /// committed batch, and stamps no verified marker.
    #[test]
    fn a_cancelled_replay_pre_phase_is_a_normal_cancelled_report_before_any_writer() {
        let key = replay::pool_key(60, 3_000, 31);
        let sidecar = replay_sidecar_with(&key);
        let identities = Arc::new(replay::registry(
            vec![(key.clone(), replay::FROM_BLOCK)],
            replay::PIN_BLOCK,
            replay::pin_hash(),
        ));
        let exchanges = vec![replay_exchange(identities)];

        let (fixture, provider, progress) = replay_fixture_parts();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let cancel = AtomicBool::new(true);
        let run = replay_run(&updater, &provider, &cancel, &progress, &sidecar);

        let report = run
            .replay_pre_phase_report(&sidecar, &exchanges, replay::CHAIN_ID, replay::PIN_BLOCK)
            .expect("a typed cancellation maps to a report, not an error")
            .expect("a typed cancellation yields the cancelled report");
        assert!(
            matches!(report.outcome, BootstrapStop::Cancelled),
            "got {:?}",
            report.outcome
        );
        assert_eq!(report.block, Some(replay::PIN_BLOCK));
        assert_eq!(report.batches_committed, 0);
        assert_eq!(report.pools_committed, 0);
        assert_eq!(report.liquidity_maps_committed, 0);
        assert_eq!(report.committed_through, None);
        assert_eq!(report.exchanges.len(), 1);
        assert_eq!(report.exchanges[0].exchange_id, 7);
        assert!(
            run.verified_replay_exchanges.borrow().is_empty(),
            "a cancelled verification stamps no verified marker"
        );
    }

    /// R6: the replay read path refuses an exchange the pre-phase never
    /// verified at this block, even when the sidecar and the requested read
    /// are otherwise valid: no marker, no rows planned, no read issued.
    #[test]
    fn an_unverified_replay_exchange_is_refused_before_any_row_is_read() {
        use degenbot_pools::v4_pool_id;

        let key = replay::pool_key(60, 3_000, 32);
        let sidecar = replay_sidecar_with(&key);
        let identities = Arc::new(replay::registry(
            vec![(key.clone(), replay::FROM_BLOCK)],
            replay::PIN_BLOCK,
            replay::pin_hash(),
        ));
        let mut exchange = replay_exchange(identities);
        let reads = vec![V4SliceRead {
            manager: replay::manager(),
            pool_id: v4_pool_id(&key),
            key: key.clone(),
            work: PoolWork::V4Create,
        }];

        let (fixture, provider, progress) = replay_fixture_parts();
        let updater = PoolUpdaterDb::borrow_fixture(fixture.handle());
        let cancel = AtomicBool::new(false);
        let run = replay_run(&updater, &provider, &cancel, &progress, &sidecar);
        assert!(
            run.verified_replay_exchanges.borrow().is_empty(),
            "no pre-phase ran, so no marker stands"
        );

        let mut plan = BatchPlan::default();
        let error = run
            .read_v4_slice_replay(
                &mut exchange,
                &sidecar,
                &reads,
                replay::PIN_BLOCK,
                &mut plan,
            )
            .expect_err("an unverified exchange is refused");
        assert!(
            matches!(
                error,
                BootstrapError::Replay(V4ReplayVerifyError::ReplayNotVerified {
                    manager,
                    block,
                }) if manager == replay::manager() && block == replay::PIN_BLOCK
            ),
            "got {error:?}"
        );
        assert!(
            plan.maps.is_empty() && plan.v4.is_empty(),
            "no row or map is planned for an unverified exchange"
        );
    }
}
