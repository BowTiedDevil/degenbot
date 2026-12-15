//! The V4 EVENT half of the coordinator's catch-up (ADR-119 D4/D5/D6/D9):
//! the shared scan that turns `PoolManager` logs into the coordinator's
//! [`PoolSyncEvent`] stream, the fold that turns a decoded movement into the
//! `LiquidityWriteSet` the family write half persists, and the `Initialize`
//! creation carve-out.
//!
//! The coordinator owns sequencing ([`crate::coordinator::PoolSyncCoordinator`]):
//! it decides from the durable cursors and receipts whether a delivery is
//! applied, skipped as already-reflected, skipped as a duplicate, refused as a
//! late arrival, or discarded because the pool is still pending. This half never
//! makes those decisions. What it does own:
//!
//! - **One scan for the whole exchange.** Every snapshotted pool is caught up by
//!   a single `eth_getLogs` pass over the manager's own event stream, so cost
//!   scales with the chain range rather than with the pool count (D5/D10).
//! - **The fold.** A decoded `ModifyLiquidity` movement enters the pool's tick
//!   map through [`LiquidityMap::apply_canonical`], the workspace's one tick-map
//!   kernel and its ordering state machine: a movement that does not strictly
//!   postdate the map's stamp is refused there (`MapRefusal::Position`), so a
//!   rewind or a duplicate can never be folded twice.
//! - **The creation carve-out (D6).** An `Initialize` whose pool this exchange
//!   has not registered is applied: the family row, the `Discovered` cursor and
//!   the event's receipt commit in ONE transaction, and the pool is snapshotted
//!   by a later fresh batch.
//! - **Scope.** The scan is manager-wide; the registry is the exchange's scope.
//!   A pool of another manager or another exchange is skipped, never applied.
//! - **Evidence the node withdrew or the decoder refused is never absorbed.** A
//!   log the node marks `removed` came from a branch it has abandoned, so the
//!   range is refused as `EventRangeUnavailable` (D9) and the pools it served
//!   resnapshot; a log whose signature matches but whose body does not decode
//!   refuses the chunk with its position and kind. Neither silently skips a
//!   movement coverage would then certify as covered.
//! - **The fold's base is fenced.** The map a chunk folds onto is read before
//!   the commit, so every write is checked against the family marker that base
//!   was read with: a concurrent writer that moved the rows makes the chunk
//!   abort (nothing written, coverage unadvanced, the position redelivered)
//!   rather than lose its work under a cursor that claims the position was
//!   applied.
//! - **The registry is rebuilt from committed rows on every scan**, never
//!   extended speculatively from inside the commit, so a rolled-back creation
//!   leaves the instance exactly as the database is and the retry writes the
//!   row instead of skipping it.
//!
//! The base tick map a fold starts from is READ BEFORE the commit, at the pool's
//! own committed cursor: [`crate::v4_batch`] documents why a family write must not
//! re-enter the store handle inside the coordinator's transaction, and the same
//! rule holds for reads. The scan is the one adapter call the coordinator makes
//! outside that transaction, so it loads every map a chunk's applies will need.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::bridged_block_on;
use degenbot_db::discovery::V4PoolRowInput;
use degenbot_db::pool_updater::V4PoolBootstrapState;
use degenbot_db::sync::{BlockCoordinate, PoolSubject, PoolSyncError};
use degenbot_db::{BlockLog, LiquidityWriteSet, PoolUpdaterDb};
use degenbot_math::concentrated_liquidity::liquidity_map::{
    ChainPosition, Feeder, LiquidityDelta, LiquidityMap,
};
use degenbot_pools::{v4_pool_id, V4PoolKey};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};
use hashbrown::HashMap;
use rusqlite::Connection;
use rusqlite::OptionalExtension;

use crate::coordinator::{AdapterError, PoolSyncEvent, ScanReceipt};
use crate::fetch::fetch_v4_state_change_logs;
use crate::v4_batch::apply_v4_delta;
use crate::v4_read::{V4EventHalf, V4ReadIdentity};

/// Explicit historical log-range refusals a node states on the wire. Transport
/// failures, timeouts, rate limits, and retry budgets never match these, even
/// when their own text quotes a historical phrase.
const UNAVAILABLE_RANGE_MARKERS: [&str; 6] = [
    "block range is not available",
    "block range not available",
    "log range is not available",
    "logs pruned",
    "missing trie node",
    "state has been pruned",
];

/// The V4 pool id in the form the database stores it (canonical lowercase
/// `B256` text).
fn pool_hash_text(pool_id: B256) -> String {
    pool_id.to_string()
}

/// The immutable key a committed `uniswap_v4_pools` row states.
pub(crate) fn key_from_row(row: &V4PoolRowInput) -> Option<V4PoolKey> {
    Some(V4PoolKey {
        currency0: row.currency0_address,
        currency1: row.currency1_address,
        fee: u32::try_from(row.fee).ok()?,
        tick_spacing: i32::try_from(row.tick_spacing).ok()?,
        hooks: row.hooks,
    })
}

/// The coverage position a block-stated coordinate stands for.
///
/// ADR-119 D3: a snapshot committed at block `H` covers every event in blocks
/// `<= H`, so the pool's coverage position is the END of block `H` — the greatest
/// log index inside it. A map restored with this stamp therefore refuses any
/// event the coordinator classifies as already covered and admits the first
/// event of the next block.
pub(crate) fn end_of_block(block: u64) -> ChainPosition {
    ChainPosition::at_log(block, u64::MAX)
}

/// A log's canonical `(block_number, log_index)` position, when the node stated
/// one: the ordering the coordinator sequences by.
fn log_position(log: &alloy::rpc::types::Log) -> Option<(u64, u64)> {
    Some((log.block_number?, log.log_index?))
}

/// The three V4 state-change kinds this family scans, keyed by signature.
///
/// The discriminator exists so the scan can separate "a log of a kind this
/// family certifies coverage for" from "a log of some other kind": only the
/// former may be refused for a defect, and only the former makes a claim about
/// the range's evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum V4ScannedKind {
    /// `Initialize`: the creation carve-out.
    Initialize,
    /// `ModifyLiquidity`: the liquidity transition the fold applies.
    ModifyLiquidity,
    /// `Swap`: sequenced coverage evidence with no family effect.
    Swap,
}

impl V4ScannedKind {
    /// The kind `topic0` names, when this family scans it.
    fn of(topic0: B256) -> Option<Self> {
        if topic0 == degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC {
            Some(Self::Initialize)
        } else if topic0
            == degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC
        {
            Some(Self::ModifyLiquidity)
        } else if topic0 == degenbot_decoders::v4_swap_decoder::V4_SWAP_TOPIC {
            Some(Self::Swap)
        } else {
            None
        }
    }

    /// The kind's name, for refusals.
    const fn name(self) -> &'static str {
        match self {
            Self::Initialize => "Initialize",
            Self::ModifyLiquidity => "ModifyLiquidity",
            Self::Swap => "Swap",
        }
    }
}

/// A log of a scanned kind that states no complete position.
///
/// The coordinator sequences by `(block_number, log_index)`; a log without them
/// cannot be placed, and dropping it would let coverage certify a range whose
/// movement was never sequenced, so the chunk is refused with the log named
/// (B3-C7).
fn missing_position(kind: V4ScannedKind, log: &alloy::rpc::types::Log) -> AdapterError {
    AdapterError::Other(format!(
        "the V4 {} log from {} matches its signature but states no complete position (blockNumber present: {}, logIndex present: {}); refusing the chunk instead of advancing coverage over a log it cannot place",
        kind.name(),
        log.address(),
        log.block_number.is_some(),
        log.log_index.is_some()
    ))
}

/// A matching signature whose body did not decode.
///
/// The distinction matters: an unrelated topic is not an event of this family and
/// is skipped, while a matching topic whose body fails the decoder is malformed
/// evidence. Skipping it would let coverage certify a range whose movement was
/// silently dropped, so the chunk is refused with the position and the kind named
/// (B3-C4).
fn decode_failure(kind: &str, position: (u64, u64)) -> AdapterError {
    AdapterError::Other(format!(
        "the V4 {kind} log at ({}, {}) matches its signature but does not decode as a canonical event; refusing the chunk instead of advancing coverage over a dropped movement",
        position.0, position.1
    ))
}

/// The committed family marker a pool's row holds, read through the coordinator's
/// own transaction connection so the fence and the write share one snapshot.
fn stored_marker(
    connection: &Connection,
    managed_pool_id: i64,
) -> Result<Option<BlockLog>, AdapterError> {
    let row: Option<(Option<i64>, Option<i64>)> = connection
        .query_row(
            "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
            [managed_pool_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| {
            AdapterError::Other(format!(
                "reading managed pool {managed_pool_id}'s committed marker failed: {error}"
            ))
        })?;
    let Some((Some(block), Some(log_index))) = row else {
        return Ok(None);
    };
    Ok(Some(BlockLog {
        block: u64::try_from(block).map_err(|_| {
            AdapterError::Other(format!(
                "managed pool {managed_pool_id}'s stored marker block {block} is negative"
            ))
        })?,
        log_index: u64::try_from(log_index).map_err(|_| {
            AdapterError::Other(format!(
                "managed pool {managed_pool_id}'s stored marker log index {log_index} is negative"
            ))
        })?,
    }))
}

/// One `Initialize` that creates its pool's family row (ADR-119 D6).
#[derive(Debug, Clone)]
pub struct V4Creation {
    manager: Address,
    row: V4PoolRowInput,
    fee_denominator: i64,
    row_exists: bool,
    identity: V4ReadIdentity,
}

impl V4Creation {
    /// The `PoolManager` that emitted the creation.
    #[must_use]
    pub const fn manager(&self) -> Address {
        self.manager
    }

    /// The family row the creation writes (or that already exists).
    #[must_use]
    pub const fn row(&self) -> &V4PoolRowInput {
        &self.row
    }

    /// Whether the row was already committed, so the chunk only registers the
    /// cursor and the receipt.
    #[must_use]
    pub const fn row_exists(&self) -> bool {
        self.row_exists
    }

    /// The identity the snapshot read needs to read this pool at a pin.
    #[must_use]
    pub const fn identity(&self) -> &V4ReadIdentity {
        &self.identity
    }
}

/// One decoded `ModifyLiquidity` movement the fold applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4LiquidityMovement {
    managed_pool_id: i64,
    delta: LiquidityDelta,
}

impl V4LiquidityMovement {
    /// The `managed_pools.id` the movement belongs to.
    #[must_use]
    pub const fn managed_pool_id(&self) -> i64 {
        self.managed_pool_id
    }

    /// The canonical movement.
    #[must_use]
    pub const fn delta(&self) -> LiquidityDelta {
        self.delta
    }
}

/// A state-change event that is sequenced as coverage evidence and moves no
/// committed family state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4Observed {
    managed_pool_id: i64,
    kind: V4ObservedKind,
    block_number: u64,
    log_index: u64,
}

/// Why an event carries no family effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V4ObservedKind {
    /// A `Swap` moved the pool's price and active liquidity; a swap never
    /// changes a tick row's `liquidityGross`/`liquidityNet`.
    Swap,
    /// A `ModifyLiquidity` for a pool this coordinator has not snapshotted: it
    /// is discarded as a pending-pool event and the snapshot taken later already
    /// includes it (ADR-119 D6).
    PendingPoolMovement,
    /// A `ModifyLiquidity` that states no movement (a zero delta).
    EmptyMovement,
}

impl V4Observed {
    /// The `managed_pools.id` the event names.
    #[must_use]
    pub const fn managed_pool_id(&self) -> i64 {
        self.managed_pool_id
    }

    /// Why it carries no family effect.
    #[must_use]
    pub const fn kind(&self) -> V4ObservedKind {
        self.kind
    }

    /// The block the event sits in.
    #[must_use]
    pub const fn block_number(&self) -> u64 {
        self.block_number
    }

    /// The log index inside its block.
    #[must_use]
    pub const fn log_index(&self) -> u64 {
        self.log_index
    }
}

/// One decoded V4 state-change event, as the coordinator sequences it.
#[derive(Debug, Clone)]
pub enum V4EventPayload {
    /// An `Initialize`: the creation carve-out.
    Creation(Box<V4Creation>),
    /// A `ModifyLiquidity` the fold applies.
    Liquidity(V4LiquidityMovement),
    /// An event sequenced without a family effect.
    Observed(V4Observed),
}

/// One decoded `Initialize`: either its identity is already known, or naming
/// is deferred to the scan's single batch transaction.
enum DecodedCreation {
    Event(PoolSyncEvent<V4EventPayload>),
    Deferred { pool_id: B256, key: V4PoolKey },
}

/// One scanned log, with a new creation deferred until the scan's single
/// naming transaction assigns its managed-pool id.
enum ScanItem {
    Event(PoolSyncEvent<V4EventPayload>),
    DeferredCreation {
        pool_id: B256,
        key: V4PoolKey,
        position: (u64, u64),
    },
}

/// The V4 event half over one exchange's `PoolManager`.
///
/// Construct it with the store handle the coordinator's cursors live in and a
/// provider for the shared log scan; the [`crate::V4ChainAdapter`] then composes
/// this half with its pinned snapshot reads.
pub struct V4PoolEvents<'db> {
    db: &'db PoolUpdaterDb<'db>,
    fetcher: LogFetcher,
    provider: Arc<AlloyProvider>,
    exchange_id: i64,
    chain_id: i64,
    manager: Address,
    fee_denominator: i64,
    /// Committed identities for this exchange's manager, loaded ONCE at startup
    /// and extended only when a creation candidate is verified present in the
    /// database.
    identities: HashMap<B256, V4ReadIdentity>,
    /// Creations named during scans that are not yet verified as committed rows.
    /// A rolled-back creation stays only here and never becomes committed
    /// evidence until a single-row DB check finds its detail row.
    candidates: HashMap<B256, V4ReadIdentity>,
    /// The committed family marker each movement pool's row held when its tick
    /// map was loaded this scan: the fence a fold's write is checked against at
    /// apply time (B3-C5).
    markers: BTreeMap<i64, Option<BlockLog>>,
    /// The fold cache of ONE scan: the tick map each chunk folds onto, cleared
    /// and re-read at every scan. A rolled-back chunk therefore cannot leave a
    /// map advanced past the rows it failed to commit — the next scan rebuilds
    /// both from the committed rows.
    maps: BTreeMap<i64, LiquidityMap>,
    /// The lowest block a scan has started at: the fact coverage is judged on.
    scanned_from: Option<u64>,
}

impl<'db> V4PoolEvents<'db> {
    /// The lowest block a scan has started at, or `None` before the first scan.
    #[must_use]
    pub const fn scanned_from(&self) -> Option<u64> {
        self.scanned_from
    }
    /// The event half for `exchange_id` over the `manager` `PoolManager` on
    /// `chain_id`, reading `max_blocks_per_request` blocks per log request.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the committed V4 rows cannot be read; the registry
    /// starts from them so a pool whose row exists is caught up without a
    /// discovery.
    pub fn new(
        db: &'db PoolUpdaterDb<'db>,
        provider: Arc<AlloyProvider>,
        exchange_id: i64,
        chain_id: i64,
        manager: Address,
        fee_denominator: i64,
        max_blocks_per_request: u64,
    ) -> Result<Self, AdapterError> {
        let states = db
            .v4_pool_bootstrap_states_for_manager(chain_id, manager)
            .map_err(|error| {
                AdapterError::Other(format!("reading V4 pool rows failed: {error}"))
            })?;
        Self::from_manager_states(
            db,
            provider,
            exchange_id,
            chain_id,
            manager,
            fee_denominator,
            max_blocks_per_request,
            &states,
        )
    }

    /// Build the event half from an already-loaded manager-scoped committed-row
    /// map, so coordinator assembly and the event half share ONE startup load.
    pub(crate) fn from_manager_states(
        db: &'db PoolUpdaterDb<'db>,
        provider: Arc<AlloyProvider>,
        exchange_id: i64,
        chain_id: i64,
        manager: Address,
        fee_denominator: i64,
        max_blocks_per_request: u64,
        states: &HashMap<(Address, B256), V4PoolBootstrapState>,
    ) -> Result<Self, AdapterError> {
        let mut identities = HashMap::with_capacity(states.len());
        for ((row_manager, pool_id), state) in states {
            if *row_manager != manager {
                continue;
            }
            let Some(key) = key_from_row(&state.key) else {
                continue;
            };
            identities.insert(
                *pool_id,
                V4ReadIdentity::new(state.state.pool_id, *row_manager, key, *pool_id),
            );
        }
        Ok(Self {
            db,
            fetcher: LogFetcher::new(Arc::clone(&provider), max_blocks_per_request),
            provider,
            exchange_id,
            chain_id,
            manager,
            fee_denominator,
            identities,
            candidates: HashMap::new(),
            markers: BTreeMap::new(),
            maps: BTreeMap::new(),
            scanned_from: None,
        })
    }

    /// The provider the shared log scan reads through (the snapshot half shares
    /// the same endpoint).
    #[must_use]
    pub const fn provider(&self) -> &Arc<AlloyProvider> {
        &self.provider
    }

    /// How many pools of this manager this exchange can name.
    #[must_use]
    pub fn known_pools(&self) -> usize {
        self.identities.len()
    }

    /// The fold's tick map for one pool, when the current scan loaded it.
    #[must_use]
    pub fn map_for(&self, managed_pool_id: i64) -> Option<&LiquidityMap> {
        self.maps.get(&managed_pool_id)
    }

    /// Verify each creation candidate against the database by its indexed
    /// single row and promote only rows that are actually committed. A rolled
    /// back creation stays a candidate (so retry still reports
    /// `row_exists == false`); a committed duplicate `Initialize` is promoted
    /// and reports `row_exists == true` (B3-C2).
    fn reconcile_candidates(&mut self) -> Result<(), AdapterError> {
        if self.candidates.is_empty() {
            return Ok(());
        }
        let candidates: Vec<(B256, V4ReadIdentity)> = self
            .candidates
            .iter()
            .map(|(pool_id, identity)| (*pool_id, identity.clone()))
            .collect();
        for (pool_id, candidate) in candidates {
            let managed_pool_id = candidate.managed_pool_id();
            let state = self
                .db
                .v4_pool_bootstrap_state_for_managed_pool(
                    self.chain_id,
                    self.manager,
                    managed_pool_id,
                )
                .map_err(|error| {
                    AdapterError::Other(format!(
                        "verifying committed V4 pool {managed_pool_id} failed: {error}"
                    ))
                })?;
            let Some(state) = state else {
                continue;
            };
            let Some(key) = key_from_row(&state.key) else {
                return Err(AdapterError::Other(format!(
                    "committed V4 pool {managed_pool_id} has a malformed key"
                )));
            };
            let committed_pool_id = state.key.pool_hash.parse::<B256>().map_err(|error| {
                AdapterError::Other(format!(
                    "committed V4 pool {managed_pool_id} has an invalid pool hash: {error}"
                ))
            })?;
            if committed_pool_id != pool_id {
                return Err(AdapterError::Other(format!(
                    "committed V4 pool {managed_pool_id} states hash {committed_pool_id}, expected {pool_id}"
                )));
            }
            self.identities.insert(
                pool_id,
                V4ReadIdentity::new(managed_pool_id, self.manager, key, pool_id),
            );
            self.candidates.remove(&pool_id);
        }
        Ok(())
    }

    /// The committed identity of `pool_id`, when this scan's verified map has
    /// one. A miss means the pool has no committed family row: only a creation
    /// may name it.
    fn resolve(&self, pool_id: B256) -> Option<V4ReadIdentity> {
        self.identities.get(&pool_id).cloned()
    }

    /// The id the family NAMES for a creating event, and whether the door
    /// created it.
    ///
    /// The door resolves on the pool identity record, so the id is stated
    /// truthfully BEFORE the detail row exists and a duplicate `Initialize`
    /// answers the same id with `created == false` (ADR-119 D6).
    /// Name every new creation of one scan inside ONE transaction: the
    /// per-Initialize door remains idempotent and commits the base row before
    /// any detail write (IN5VQV/B3-C2), but its transaction overhead is paid
    /// once per scan rather than once per discovered pool.
    fn name_creation_rows(&self, pool_hashes: &[String]) -> Result<Vec<(i64, bool)>, AdapterError> {
        if pool_hashes.is_empty() {
            return Ok(Vec::new());
        }
        let manager = self.manager.to_checksum(None);
        self.db
            .pool_sync_transaction::<Vec<(i64, bool)>, PoolSyncError>(self.exchange_id, |tx| {
                let mut named = Vec::with_capacity(pool_hashes.len());
                for pool_hash in pool_hashes {
                    named.push(
                        degenbot_db::sync::pool_sync_family::find_or_create_v4_managed_pool(
                            tx.connection(),
                            self.chain_id,
                            &manager,
                            pool_hash,
                        )?,
                    );
                }
                Ok(named)
            })
            .map_err(|error| {
                AdapterError::Other(format!("naming the creation row failed: {error}"))
            })
    }
    /// Every managed pool's committed coverage block, for the fold's floor.
    fn coverage_floors(&self) -> Result<BTreeMap<i64, u64>, AdapterError> {
        let cursors = self
            .db
            .pool_sync_cursors(self.exchange_id)
            .map_err(|error| {
                AdapterError::Other(format!("reading pool sync cursors failed: {error}"))
            })?;
        Ok(cursors
            .into_iter()
            .filter_map(|cursor| match cursor.subject() {
                PoolSubject::ManagedPool { id } => cursor
                    .synced_through()
                    .map(|coordinate| (id, coordinate.block_number())),
                PoolSubject::Pool { .. } => None,
            })
            .collect())
    }

    /// Load the tick map a chunk's fold starts from: the pool's committed rows at
    /// its own coverage coordinate, stamped at the end of that block.
    ///
    /// The committed marker is refreshed for this touched pool at the same time
    /// (one indexed single-row read), so the marker fence is evidence about the
    /// map this scan actually loaded — never a whole-table snapshot reused
    /// across scans or surviving a rolled-back chunk.
    ///
    /// A map restored with a stamp is at the head, and [`LiquidityMap`] admits
    /// both feeders there, so the fold's ordering refusal is the coverage floor:
    /// a movement that does not strictly postdate the coverage it is applied at
    /// is refused rather than counted twice.
    fn load_map(
        &mut self,
        identity: &V4ReadIdentity,
        floor_block: u64,
    ) -> Result<(), AdapterError> {
        let managed_pool_id = identity.managed_pool_id();
        if self.maps.contains_key(&managed_pool_id) {
            return Ok(());
        }
        let committed = self
            .db
            .v4_pool_bootstrap_state_for_managed_pool(self.chain_id, self.manager, managed_pool_id)
            .map_err(|error| {
                AdapterError::Other(format!(
                    "reading managed pool {managed_pool_id}'s committed marker failed: {error}"
                ))
            })?;
        self.markers.insert(
            managed_pool_id,
            committed.and_then(|state| state.state.last_update),
        );
        let tick_data = self
            .db
            .v4_liquidity_map(managed_pool_id, floor_block)
            .map_err(|error| {
                AdapterError::Other(format!(
                    "reading managed pool {managed_pool_id}'s committed V4 map failed: {error}"
                ))
            })?;
        self.maps.insert(
            managed_pool_id,
            LiquidityMap::restored(
                identity.key().tick_spacing,
                tick_data,
                Some(end_of_block(floor_block)),
            ),
        );
        Ok(())
    }

    /// Refuse a movement whose boundary ticks cannot come from a canonical pool:
    /// the kernel's grid check is a `debug_assert!`, so the release path states
    /// it here instead of folding a misaligned row into a committed map.
    fn validate_bounds(spacing: i32, tick_lower: i32, tick_upper: i32) -> Result<(), AdapterError> {
        if tick_lower >= tick_upper {
            return Err(AdapterError::Other(format!(
                "V4 movement names ticks [{tick_lower}, {tick_upper}): a position's lower tick must be below its upper tick"
            )));
        }
        if tick_lower.rem_euclid(spacing) != 0 || tick_upper.rem_euclid(spacing) != 0 {
            return Err(AdapterError::Other(format!(
                "V4 movement names ticks [{tick_lower}, {tick_upper}) off a {spacing}-tick grid: a canonical pool cannot state those bounds"
            )));
        }
        Ok(())
    }

    /// The family write one applied movement certifies: the boundary ticks' post
    /// state (upserted) and the ones it drained to zero (deleted by key), stamped
    /// with the movement's own position.
    fn write_set(
        map: &LiquidityMap,
        managed_pool_id: i64,
        delta: &LiquidityDelta,
    ) -> LiquidityWriteSet {
        let mut tick_data: HashMap<i32, degenbot_db::ApplyLiquidityAtTick> = HashMap::new();
        let mut drained_ticks: Vec<i32> = Vec::new();
        for tick in [delta.tick_lower, delta.tick_upper] {
            match map.tick_data().get(&tick) {
                Some(info) => {
                    tick_data.insert(tick, info.clone());
                }
                None => {
                    if !drained_ticks.contains(&tick) {
                        drained_ticks.push(tick);
                    }
                }
            }
        }
        LiquidityWriteSet {
            pool_id: managed_pool_id,
            tick_spacing: map.tick_spacing(),
            tick_data,
            drained_ticks,
            drained_pool: map.tick_data().is_empty(),
            last_event: Some(BlockLog {
                block: delta.position.block(),
                log_index: delta.position.log_index().unwrap_or(0),
            }),
        }
    }

    /// The shared scan (ADR-119 D5 step 2's read half): every state-change log of
    /// this manager in `(after_block, through]`, decoded into sequenced events.
    ///
    /// The scan is manager-wide and the registry is the exchange's scope, so a
    /// pool this exchange does not manage is skipped rather than applied. Every
    /// pool with a movement and a committed cursor has its fold map loaded here,
    /// before the coordinator's commit begins, together with the marker the fold
    /// will be fenced against.
    ///
    /// Three refusals are stated here rather than absorbed:
    ///
    /// - A log the node marks `removed` came from a branch the node has
    ///   abandoned. Its positions are no longer canonical evidence, so the range
    ///   is refused as [`AdapterError::EventRangeUnavailable`] — the typed D9
    ///   verdict, which resnapshots exactly the pools the range served and
    ///   advances no coverage. Dropping the log would let coverage certify a
    ///   movement this half refused to apply, and folding it would commit an
    ///   orphaned transition as canonical, which is the failure ADR-119 exists to
    ///   prevent.
    /// - A log whose signature matches but whose body does not decode is refused
    ///   with its position and kind: coverage must never advance over a movement
    ///   skipped as "not an event" (B3-C4).
    /// - A pool id this exchange does not manage is skipped: it belongs to
    ///   another exchange's registry, or to another manager entirely.
    #[expect(clippy::too_many_lines)]
    fn scan(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<V4EventPayload>, AdapterError> {
        self.maps.clear();
        self.markers.clear();
        self.reconcile_candidates()?;
        // Genesis is INSIDE the interval when the scan starts at the chain start:
        // `after_block == 0` means the window reaches block 0, and skipping it would
        // silently omit a creation at genesis.
        let from_block = if after_block == 0 {
            0
        } else {
            after_block.saturating_add(1)
        };
        let through_block = through.block_number();
        if from_block > through_block {
            self.record_scanned_from(after_block);
            return Ok(ScanReceipt::new(Vec::new(), Some(after_block)));
        }
        let logs = bridged_block_on(fetch_v4_state_change_logs(
            &self.fetcher,
            from_block,
            through_block,
            self.manager,
        ))
        .map_err(|error| classify_scan(&error))?;
        let floors = self.coverage_floors()?;
        let mut items: Vec<ScanItem> = Vec::with_capacity(logs.len());
        let mut pending_creations: BTreeMap<B256, V4ReadIdentity> = BTreeMap::new();
        let mut unnamed_seen: BTreeSet<B256> = BTreeSet::new();
        let mut unnamed_order: Vec<(B256, V4PoolKey)> = Vec::new();
        for log in logs {
            if log.address() != self.manager {
                continue;
            }
            // Checked before the position is read: a removed log's position is
            // evidence about a branch the node has abandoned.
            if log.removed {
                tracing::warn!(
                    manager = %self.manager,
                    block_number = log.block_number,
                    log_index = log.log_index,
                    "a V4 log was reported removed by a reorg; refusing the scanned range"
                );
                return Err(AdapterError::EventRangeUnavailable);
            }
            let Some(topic0) = log.topics().first().copied() else {
                // No signature at all: not this family's evidence.
                continue;
            };
            // The signature decides whether the log is evidence BEFORE its
            // position is trusted: an unrelated topic (a `Donate`, another
            // exchange's event) makes no claim this family certifies coverage
            // for, so a positionless one may be skipped. A log that matches one
            // of the scanned kinds is evidence, and a positionless one is
            // refused — dropping it would advance coverage over a log whose
            // movement was never sequenced (B3-C7).
            let Some(kind) = V4ScannedKind::of(topic0) else {
                continue;
            };
            let Some(position) = log_position(&log) else {
                return Err(missing_position(kind, &log));
            };
            match kind {
                V4ScannedKind::Initialize => {
                    if let Some(creation) = self.decode_creation(
                        &log,
                        position,
                        &mut pending_creations,
                        &mut unnamed_seen,
                        &mut unnamed_order,
                    )? {
                        match creation {
                            DecodedCreation::Event(event) => items.push(ScanItem::Event(event)),
                            DecodedCreation::Deferred { pool_id, key } => {
                                items.push(ScanItem::DeferredCreation {
                                    pool_id,
                                    key,
                                    position,
                                });
                            }
                        }
                    }
                }
                V4ScannedKind::ModifyLiquidity => {
                    if let Some(event) = self.decode_movement(&log, position, &floors)? {
                        items.push(ScanItem::Event(event));
                    }
                }
                V4ScannedKind::Swap => {
                    if let Some(event) = self.decode_swap(&log, position)? {
                        items.push(ScanItem::Event(event));
                    }
                }
            }
        }
        let mut named_by_pool: BTreeMap<B256, V4ReadIdentity> = BTreeMap::new();
        if !unnamed_order.is_empty() {
            let hashes: Vec<String> = unnamed_order
                .iter()
                .map(|(pool_id, _)| pool_hash_text(*pool_id))
                .collect();
            let named = self.name_creation_rows(&hashes)?;
            for ((pool_id, key), (managed_pool_id, _created)) in unnamed_order.iter().zip(named) {
                let identity =
                    V4ReadIdentity::new(managed_pool_id, self.manager, key.clone(), *pool_id);
                self.candidates.insert(*pool_id, identity.clone());
                pending_creations.insert(*pool_id, identity.clone());
                named_by_pool.insert(*pool_id, identity);
            }
        }
        let mut events = Vec::with_capacity(items.len());
        for item in items {
            match item {
                ScanItem::Event(event) => events.push(event),
                ScanItem::DeferredCreation {
                    pool_id,
                    key,
                    position,
                } => {
                    let identity = named_by_pool.get(&pool_id).cloned().ok_or_else(|| {
                        AdapterError::Other(format!(
                            "the deferred creation {} lost its named identity",
                            pool_hash_text(pool_id)
                        ))
                    })?;
                    events.push(self.creation_event(identity, key, pool_id, false, position));
                }
            }
        }
        self.record_scanned_from(after_block);
        Ok(ScanReceipt::new(events, Some(after_block)))
    }

    /// Record the cumulative lower bound of a scan that completed its fetch
    /// and decode, preserving the minimum across successful scans. The
    /// per-scan actual bound travels on the returned [`ScanReceipt`].
    fn record_scanned_from(&mut self, after_block: u64) {
        self.scanned_from = Some(
            self.scanned_from
                .map_or(after_block, |lowest| lowest.min(after_block)),
        );
    }

    /// The creation carve-out's event (D6): its subject is the managed pool id
    /// its own apply will write, resolved from the committed row when one exists
    /// and from the database's next allocation otherwise.
    fn decode_creation(
        &mut self,
        log: &alloy::rpc::types::Log,
        position: (u64, u64),
        pending: &mut BTreeMap<B256, V4ReadIdentity>,
        unnamed_seen: &mut BTreeSet<B256>,
        unnamed_order: &mut Vec<(B256, V4PoolKey)>,
    ) -> Result<Option<DecodedCreation>, AdapterError> {
        let (block_number, log_index) = position;
        let Some(decoded) = degenbot_decoders::pool_created_decoder::decode_v4_initialize_log(log)
        else {
            return Err(decode_failure("Initialize", position));
        };
        let key = V4PoolKey {
            currency0: decoded.currency0,
            currency1: decoded.currency1,
            fee: decoded.fee,
            tick_spacing: decoded.tick_spacing,
            hooks: decoded.hooks,
        };
        let pool_id = B256::from(decoded.pool_id);
        let derived = v4_pool_id(&key);
        if derived != pool_id {
            return Err(AdapterError::Other(format!(
                "V4 Initialize at ({block_number}, {log_index}) states pool id {pool_id} but its key hashes to {derived}"
            )));
        }
        if let Some(pending) = pending.get(&pool_id) {
            let identity = pending.clone();
            let event = self.creation_event(
                identity,
                key,
                pool_id,
                self.identities.contains_key(&pool_id),
                position,
            );
            return Ok(Some(DecodedCreation::Event(event)));
        }
        if let Some(committed) = self.resolve(pool_id) {
            let event = self.creation_event(
                committed,
                key,
                pool_id,
                self.identities.contains_key(&pool_id),
                position,
            );
            return Ok(Some(DecodedCreation::Event(event)));
        }
        if let Some(candidate) = self.candidates.get(&pool_id) {
            let identity = candidate.clone();
            let event = self.creation_event(
                identity,
                key,
                pool_id,
                self.identities.contains_key(&pool_id),
                position,
            );
            return Ok(Some(DecodedCreation::Event(event)));
        }
        if unnamed_seen.insert(pool_id) {
            unnamed_order.push((pool_id, key.clone()));
        }
        Ok(Some(DecodedCreation::Deferred { pool_id, key }))
    }

    fn creation_event(
        &self,
        identity: V4ReadIdentity,
        key: V4PoolKey,
        pool_id: B256,
        row_exists: bool,
        position: (u64, u64),
    ) -> PoolSyncEvent<V4EventPayload> {
        let subject = PoolSubject::ManagedPool {
            id: identity.managed_pool_id(),
        };
        let row = V4PoolRowInput {
            pool_hash: pool_hash_text(pool_id),
            hooks: key.hooks,
            currency0_address: key.currency0,
            currency1_address: key.currency1,
            fee: i64::from(key.fee),
            tick_spacing: i64::from(key.tick_spacing),
        };
        PoolSyncEvent::new(
            subject,
            position.0,
            position.1,
            V4EventPayload::Creation(Box::new(V4Creation {
                manager: self.manager,
                row,
                fee_denominator: self.fee_denominator,
                row_exists,
                identity,
            })),
        )
        .with_discovery(subject)
    }

    /// One decoded `ModifyLiquidity`: the fold's movement when the pool is live,
    /// and coverage evidence alone when it is pending (D6).
    fn decode_movement(
        &mut self,
        log: &alloy::rpc::types::Log,
        position: (u64, u64),
        floors: &BTreeMap<i64, u64>,
    ) -> Result<Option<PoolSyncEvent<V4EventPayload>>, AdapterError> {
        let (block_number, log_index) = position;
        let Some(decoded) =
            degenbot_decoders::v4_modify_liquidity_decoder::decode_v4_modify_liquidity_log(log)
        else {
            return Err(decode_failure("ModifyLiquidity", position));
        };
        let Some(identity) = self.resolve(B256::from(decoded.pool_id)) else {
            return Ok(None);
        };
        let managed_pool_id = identity.managed_pool_id();
        let payload = if let Some(floor_block) = floors.get(&managed_pool_id) {
            Self::validate_bounds(
                identity.key().tick_spacing,
                decoded.tick_lower,
                decoded.tick_upper,
            )?;
            self.load_map(&identity, *floor_block)?;
            if decoded.liquidity_delta.is_zero() {
                V4EventPayload::Observed(V4Observed {
                    managed_pool_id,
                    kind: V4ObservedKind::EmptyMovement,
                    block_number,
                    log_index,
                })
            } else {
                V4EventPayload::Liquidity(V4LiquidityMovement {
                    managed_pool_id,
                    delta: LiquidityDelta::range(
                        ChainPosition::at_log(block_number, log_index),
                        decoded.tick_lower,
                        decoded.tick_upper,
                        decoded.liquidity_delta,
                    ),
                })
            }
        } else {
            V4EventPayload::Observed(V4Observed {
                managed_pool_id,
                kind: V4ObservedKind::PendingPoolMovement,
                block_number,
                log_index,
            })
        };
        Ok(Some(PoolSyncEvent::new(
            PoolSubject::ManagedPool {
                id: managed_pool_id,
            },
            block_number,
            log_index,
            payload,
        )))
    }

    /// One decoded `Swap`: sequenced so coverage proves it was seen, with no
    /// family effect — a swap never moves a tick row's gross or net.
    fn decode_swap(
        &mut self,
        log: &alloy::rpc::types::Log,
        position: (u64, u64),
    ) -> Result<Option<PoolSyncEvent<V4EventPayload>>, AdapterError> {
        let (block_number, log_index) = position;
        let Some(decoded) = degenbot_decoders::v4_swap_decoder::decode_v4_swap_log(log) else {
            return Err(decode_failure("Swap", position));
        };
        let Some(identity) = self.resolve(B256::from(decoded.pool_id)) else {
            return Ok(None);
        };
        Ok(Some(PoolSyncEvent::new(
            PoolSubject::ManagedPool {
                id: identity.managed_pool_id(),
            },
            block_number,
            log_index,
            V4EventPayload::Observed(V4Observed {
                managed_pool_id: identity.managed_pool_id(),
                kind: V4ObservedKind::Swap,
                block_number,
                log_index,
            }),
        )))
    }

    /// Apply one sequenced event's family effect through the coordinator's
    /// transaction connection (ADR-119 D2/D6).
    fn apply(
        &mut self,
        event: &PoolSyncEvent<V4EventPayload>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        let subject = event.subject();
        match event.payload() {
            V4EventPayload::Creation(creation) => {
                let connection = family.ok_or_else(|| {
                    AdapterError::Other(String::from(
                        "a V4 creation needs the coordinator transaction's connection; this store has none",
                    ))
                })?;
                // Detail ONLY: the base row and its identity record were named
                // by the creation door at scan time, so this write can never
                // mint a second base row, and the id the cursor names is the
                // door's own answer. The write is idempotent
                // (ON CONFLICT DO UPDATE), which is also what a retry after a
                // rolled-back chunk needs.
                degenbot_db::sync::pool_sync_family::upsert_v4_pool_detail(
                    connection,
                    subject.id(),
                    self.chain_id,
                    creation.fee_denominator,
                    &creation.row,
                )
                .map_err(|error| {
                    AdapterError::Other(format!("the V4 creation detail write refused: {error}"))
                })?;
                // The identity is promoted by the NEXT scan's candidate
                // reconciliation after the committed detail row is verified,
                // never from here: this apply runs inside the coordinator's
                // transaction, and a rolled-back row must not leave a cache
                // entry that makes a retry skip the row write (B3-C2).
                Ok(())
            }
            V4EventPayload::Liquidity(movement) => {
                let managed_pool_id = movement.managed_pool_id;
                let connection = family.ok_or_else(|| {
                    AdapterError::Other(String::from(
                        "a V4 movement needs the coordinator transaction's connection; this store has none",
                    ))
                })?;
                // The fold's base was read OUTSIDE this transaction, so the
                // write is fenced against the marker that base was read with:
                // a family writer that moved the rows between the scan and now
                // makes the chunk abort (nothing written, coverage unadvanced,
                // the position redelivered) instead of overwriting its work
                // and certifying cover for a movement that is no longer in the
                // map (B3-C5).
                let fenced = self.markers.get(&managed_pool_id).copied().flatten();
                let stored = stored_marker(connection, managed_pool_id)?;
                if stored != fenced {
                    return Err(AdapterError::Other(format!(
                        "managed pool {managed_pool_id}'s family rows moved under the scan: the scan read marker {fenced:?}, the transaction holds {stored:?}; refusing to overwrite a concurrent write"
                    )));
                }
                let Some(map) = self.maps.get_mut(&managed_pool_id) else {
                    return Err(AdapterError::Other(format!(
                        "managed pool {managed_pool_id} has no V4 tick map read at its cursor for the applied movement at ({}, {})",
                        event.block_number(),
                        event.log_index()
                    )));
                };
                map.apply_canonical(&movement.delta, Feeder::Historical)
                    .map_err(|refusal| {
                        AdapterError::Other(format!(
                            "the V4 tick map of managed pool {managed_pool_id} refused the movement at ({}, {}): {refusal}",
                            event.block_number(),
                            event.log_index()
                        ))
                    })?;
                let write = Self::write_set(map, managed_pool_id, &movement.delta);
                apply_v4_delta(&write, family)?;
                self.markers.insert(
                    managed_pool_id,
                    Some(BlockLog {
                        block: movement.delta.position.block(),
                        log_index: movement.delta.position.log_index().unwrap_or(0),
                    }),
                );
                Ok(())
            }
            V4EventPayload::Observed(_) => Ok(()),
        }
    }
}

impl V4EventHalf for V4PoolEvents<'_> {
    type Event = V4EventPayload;

    fn scanned_from(&self) -> Option<u64> {
        self.scanned_from
    }

    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<Self::Event>, AdapterError> {
        self.scan(after_block, through)
    }

    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<Self::Event>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        self.apply(event, family)
    }

    fn identity_for(&self, managed_pool_id: i64) -> Option<V4ReadIdentity> {
        let state = self
            .db
            .v4_pool_bootstrap_state_for_managed_pool(self.chain_id, self.manager, managed_pool_id)
            .ok()??;
        if state.manager != self.manager || state.state.pool_id != managed_pool_id {
            return None;
        }
        let key = key_from_row(&state.key)?;
        let pool_id = state.key.pool_hash.parse::<B256>().ok()?;
        Some(V4ReadIdentity::new(
            managed_pool_id,
            self.manager,
            key,
            pool_id,
        ))
    }
}

/// Classify a scan's provider failure: a range the node no longer serves is the
/// typed D9 refusal, everything else keeps its own text.
///
/// The markers name RANGE availability only, so an ordinary transport fault stays
/// a transport fault instead of being read as proof that history is gone.
fn classify_scan(error: &ProviderError) -> AdapterError {
    if matches!(error, ProviderError::InvalidBlockRange { .. }) {
        return AdapterError::EventRangeUnavailable;
    }
    // Only a JSON-RPC answer can state a historical-range refusal. Transport,
    // timeout, rate-limit, and retry-budget failures keep their own vocabulary
    // even when their text quotes a historical phrase.
    let ProviderError::RpcError { message, .. } = error else {
        return AdapterError::Other(format!("the V4 event scan failed: {error}"));
    };
    let text = message.to_ascii_lowercase();
    if UNAVAILABLE_RANGE_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
    {
        return AdapterError::EventRangeUnavailable;
    }
    AdapterError::Other(format!("the V4 event scan failed: {error}"))
}

#[cfg(test)]
mod tests {
    use alloy::primitives::I256;

    use super::*;

    /// The fold's floor is END of the coverage block (ADR-119 D3): a movement in
    /// the covered block is refused by the map's ordering check, and the first
    /// movement of the next block is admitted.
    #[test]
    fn end_of_block_covers_the_whole_block() {
        let floor = end_of_block(100);
        assert!(floor.is_after(ChainPosition::at_log(100, 7)));
        assert!(!ChainPosition::at_log(100, 7).is_after(floor));
        assert!(!ChainPosition::at_log(100, u64::MAX).is_after(floor));
        assert!(ChainPosition::at_log(101, 0).is_after(floor));

        let mut map = LiquidityMap::restored(60, HashMap::new(), Some(floor));
        let covered = LiquidityDelta::range(ChainPosition::at_log(100, 7), -60, 60, I256::ONE);
        assert!(map.apply_canonical(&covered, Feeder::Historical).is_err());
        let next = LiquidityDelta::range(ChainPosition::at_log(101, 0), -60, 60, I256::ONE);
        assert!(map.apply_canonical(&next, Feeder::Historical).is_ok());
    }

    /// A movement off the pool's tick grid or with inverted bounds cannot come
    /// from a canonical pool, so the release path refuses it before the kernel's
    /// debug assertion could be the only check.
    #[test]
    fn off_grid_and_inverted_bounds_are_refused() {
        assert!(V4PoolEvents::validate_bounds(60, -120, 120).is_ok());
        assert!(V4PoolEvents::validate_bounds(60, -120, 90).is_err());
        assert!(V4PoolEvents::validate_bounds(60, 120, 120).is_err());
        assert!(V4PoolEvents::validate_bounds(60, 120, -120).is_err());
    }

    /// LG5YFP/HOJWVZ: a node result-cap error must stay an ordinary scan
    /// failure so the coordinator never mass-resnapshots live pools for a
    /// request the `LogFetcher` can split.
    #[test]
    fn result_cap_errors_are_not_event_range_unavailable() {
        for message in [
            "query exceeds max results 20000, retry with the range 100-1499",
            "query returned more than 20000 results",
            "too many results",
            "response size exceeds limit",
            "block range is too large",
            "range is too large",
        ] {
            let error = ProviderError::RpcError {
                code: -32_602,
                message: message.to_string(),
            };
            assert!(
                matches!(classify_scan(&error), AdapterError::Other(_)),
                "result-cap error must not classify EventRangeUnavailable: {message}"
            );
        }
    }

    #[test]
    fn transport_and_retry_exhaustion_failures_are_not_event_range_unavailable() {
        for error in [
            ProviderError::ConnectionFailed {
                message: "HTTP 503 Service Unavailable".to_string(),
            },
            ProviderError::Timeout {
                message: "eth_getLogs timed out".to_string(),
            },
            ProviderError::RateLimited {
                message: "rate limited".to_string(),
            },
            ProviderError::RetryBudgetExhausted {
                attempt: 3,
                elapsed_ms: 100,
                budget_ms: 100,
                last_error: "block range is not available; logs pruned".to_string(),
            },
        ] {
            assert!(
                matches!(classify_scan(&error), AdapterError::Other(_)),
                "transport/retry failure must not classify EventRangeUnavailable: {error:?}"
            );
        }
    }

    #[test]
    fn true_unavailable_range_errors_stay_event_range_unavailable() {
        for message in [
            "block range is not available; logs pruned",
            "requested block range not available",
            "missing trie node deadbeef",
            "state has been pruned",
            "logs pruned behind the requested range",
        ] {
            let error = ProviderError::RpcError {
                code: -32_000,
                message: message.to_string(),
            };
            assert!(
                matches!(classify_scan(&error), AdapterError::EventRangeUnavailable),
                "true unavailable range must stay typed: {message}"
            );
        }
    }
}
