//! The V2 and V3 family adapters (ADR-119 D1/D2/D4/D5/D6/D9): both address-keyed
//! families behind the same coordinator and cursor semantics the V4 adapters use
//! — one fresh pin per batch, one shared catch-up scan per pass, per-pool
//! snapshot and synced-through coordinates, and every family read/decode behind
//! the adapter seam.
//!
//! What is shared and what is not:
//!
//! - **Shared with V4.** The [`PoolSyncAdapter`] contract, the [`PinnedLane`]
//!   read lane (so every subcall states the batch pin), the tick-map kernel and
//!   its ordering state machine ([`LiquidityMap::apply_canonical`]), the coverage
//!   floor encoding ([`crate::v4_events::end_of_block`]), the three scan refusals
//!   (a removed log refuses the range; a matching log without a position or with
//!   an undecodable body refuses the chunk), and the marker fence that catches a
//!   concurrent family write between the scan and the apply.
//! - **Family-specific, behind the adapter.** V3 reads its tick map through the
//!   RPC tick-map reader and persists it with the family map door. V2 reads
//!   reserves and persists NO per-pool state, because the schema stores no V2
//!   state columns: a V2 pool's committed record is its row plus its sync cursor,
//!   and its reserves are read-only evidence at the pin.
//! - **Discovery.** Both families discover through their factory's creation event
//!   (`PoolCreated` for V3, `PairCreated` for V2), applied under the D6 carve-out:
//!   the row, the `Discovered` cursor and the receipt commit in one transaction.
//!   The id the row will take is read from the database's own allocation and
//!   VERIFIED by reading the row back inside the transaction, so a cursor can
//!   never certify a row its own creation did not write.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::Log;
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::bridged_block_on;
use degenbot_db::discovery::{V2PoolRowInput, V3PoolRowInput};
use degenbot_db::sync::{BlockCoordinate, PoolSubject, PoolSyncError, PoolSyncState};
use degenbot_db::{ApplyLiquidityAtTick, BlockLog, LiquidityWriteSet, PoolUpdaterDb};
use degenbot_math::concentrated_liquidity::liquidity_map::{
    ChainPosition, Feeder, LiquidityDelta, LiquidityMap,
};
use degenbot_rpc::chain_evidence::{resolve_anchor_at, ChainEvidenceError};
use degenbot_rpc::liquidity_verifier::LiquidityMap as ReadLiquidityMap;
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};
use degenbot_rpc::tick_map_bootstrap::fetch_tick_maps;
use degenbot_rpc::v2_state::V2PairFamily;
use hashbrown::HashMap;
use rusqlite::Connection;
use rusqlite::OptionalExtension;

use crate::coordinator::{AdapterError, PoolSyncAdapter, PoolSyncEvent, ScanReceipt, SnapshotRead};
use crate::v4_events::end_of_block;
use crate::v4_read::PinnedLane;

/// How many blocks one log request may cover. The Base node caps
/// `eth_getLogs` at 20,000 results; 2,000 blocks of dense manager logs stay
/// under that cap.
const MAX_BLOCKS_PER_REQUEST: u64 = 2_000;

/// The concurrent-read bound one batch's snapshot reads are scheduled with.
const MAX_READS_IN_FLIGHT: NonZeroUsize = match NonZeroUsize::new(16) {
    Some(bound) => bound,
    None => NonZeroUsize::MIN,
};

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

// ── the shared refusals ─────────────────────────────────────────────────────

/// The range refusal a `removed` log states.
///
/// A removed log came from a branch the node has abandoned, so the positions in
/// the range are no longer canonical evidence. The typed D9 verdict resnapshots
/// exactly the pools the range served and advances no coverage; dropping the log
/// would certify cover for a movement this adapter refused to apply.
fn refuse_removed(emitter: Address, log: &Log) -> AdapterError {
    tracing::warn!(
        emitter = %emitter,
        block_number = log.block_number,
        log_index = log.log_index,
        "a pool log was reported removed by a reorg; refusing the scanned range"
    );
    AdapterError::EventRangeUnavailable
}

/// A matching signature whose body did not decode.
fn decode_failure(kind: &str, position: (u64, u64)) -> AdapterError {
    AdapterError::Other(format!(
        "the {kind} log at ({}, {}) matches its signature but does not decode as a canonical event; refusing the chunk instead of advancing coverage over a dropped movement",
        position.0, position.1
    ))
}

/// A log of a scanned kind that states no complete position.
fn missing_position(kind: &str, log: &Log) -> AdapterError {
    AdapterError::Other(format!(
        "the {kind} log from {} matches its signature but states no complete position (blockNumber present: {}, logIndex present: {}); refusing the chunk instead of advancing coverage over a log it cannot place",
        log.address(),
        log.block_number.is_some(),
        log.log_index.is_some()
    ))
}

/// Record the lower bound of a scan that completed its fetch and decode,
/// preserving the minimum across successful scans. A refused or failed scan
/// never reaches this helper, so it cannot seed a coverage claim.
fn record_scanned_from(scanned_from: &mut Option<u64>, after_block: u64) {
    *scanned_from = Some(scanned_from.map_or(after_block, |lowest| lowest.min(after_block)));
}

/// The `(block_number, log_index)` a matching log states, or the refusal.
fn require_position(kind: &str, log: &Log) -> Result<(u64, u64), AdapterError> {
    match (log.block_number, log.log_index) {
        (Some(block_number), Some(log_index)) => Ok((block_number, log_index)),
        _ => Err(missing_position(kind, log)),
    }
}

/// The `pools.id` the next creation write will allocate.
fn name_pool_row(
    db: &PoolUpdaterDb<'_>,
    exchange_id: i64,
    chain_id: i64,
    kind: &str,
    address: Address,
    token0: Address,
    token1: Address,
) -> Result<(i64, bool), AdapterError> {
    let address = address.to_checksum(None);
    let token0 = token0.to_checksum(None);
    let token1 = token1.to_checksum(None);
    let (pool_id, created) = db
        .pool_sync_transaction::<(i64, bool), PoolSyncError>(exchange_id, |tx| {
            let named = degenbot_db::sync::pool_sync_family::find_or_create_pool(
                tx.connection(),
                chain_id,
                kind,
                exchange_id,
                &address,
                &token0,
                &token1,
            )?;
            Ok(named)
        })
        .map_err(|error| AdapterError::Other(format!("naming the pool row failed: {error}")))?;
    Ok((pool_id, created))
}

/// The `pools.id` a creation row holds, read back through the transaction.
/// The family scan's provider failure, classified.
/// The answer fragments a node states when a STATE read is past its pruning
/// window, classified into the typed D9 refusal.
const PRUNED_STATE_MARKERS: [&str; 4] = [
    "missing trie node",
    "historical state",
    "state is not available",
    "state has been pruned",
];

/// Classify a snapshot read failure: pruned state is the typed D9 refusal
/// every family adapter shares.
fn classify_state_read(error: &ProviderError) -> AdapterError {
    let text = error.to_string().to_ascii_lowercase();
    if PRUNED_STATE_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
    {
        return AdapterError::PrunedState;
    }
    AdapterError::Other(format!("the family snapshot read failed: {error}"))
}

fn classify_scan(error: &ProviderError) -> AdapterError {
    if matches!(error, ProviderError::InvalidBlockRange { .. }) {
        return AdapterError::EventRangeUnavailable;
    }
    // Only a JSON-RPC answer can state a historical-range refusal. Transport,
    // timeout, rate-limit, and retry-budget failures keep their own vocabulary
    // even when their text quotes a historical phrase.
    let ProviderError::RpcError { message, .. } = error else {
        return AdapterError::Other(format!("the pool event scan failed: {error}"));
    };
    let text = message.to_ascii_lowercase();
    if UNAVAILABLE_RANGE_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
    {
        return AdapterError::EventRangeUnavailable;
    }
    AdapterError::Other(format!("the pool event scan failed: {error}"))
}

/// One fetch of a family's logs over a range: the optional emitter filter and
/// the family's topic group.
fn fetch_family_logs(
    fetcher: &LogFetcher,
    from_block: u64,
    to_block: u64,
    emitters: Option<&[Address]>,
    topics: &[B256],
) -> Result<Vec<Log>, AdapterError> {
    let addresses = emitters.map(|emitters| {
        emitters
            .iter()
            .map(|address| address.to_checksum(None))
            .collect()
    });
    let logs = bridged_block_on(fetcher.fetch_logs_chunked(
        from_block,
        to_block,
        addresses,
        Some(vec![topics.iter().map(B256::to_string).collect()]),
    ))
    .map_err(|error| classify_scan(&error))?;
    // A node must honor the topic filter; keep that invariant local too so a
    // split discovery/event fetch cannot re-process a log another query sent.
    Ok(logs
        .into_iter()
        .filter(|log| {
            log.topics()
                .first()
                .is_some_and(|topic| topics.contains(topic))
        })
        .collect())
}

/// Combine the creation-log and pool-event fetches into one deterministic
/// log order, the same order a single combined request returned.
fn merge_family_logs(mut creation: Vec<Log>, mut pool_events: Vec<Log>) -> Vec<Log> {
    creation.append(&mut pool_events);
    creation.sort_by_key(|log| (log.block_number.unwrap_or(0), log.log_index.unwrap_or(0)));
    creation
}

/// The committed cursors' fold floors and whether any pool is live
/// (`CatchingUp` / `Ready`). A pending-only exchange performs discovery only:
/// pending pools get a fresh snapshot, which already includes their history.
struct ExchangeCursorState {
    floors: BTreeMap<i64, u64>,
    has_live: bool,
}

fn exchange_cursor_state(
    db: &PoolUpdaterDb<'_>,
    exchange_id: i64,
) -> Result<ExchangeCursorState, AdapterError> {
    let cursors = db.pool_sync_cursors(exchange_id).map_err(|error| {
        AdapterError::Other(format!("reading pool sync cursors failed: {error}"))
    })?;
    let mut floors = BTreeMap::new();
    let mut has_live = false;
    for cursor in cursors {
        if matches!(
            cursor.state(),
            PoolSyncState::CatchingUp | PoolSyncState::Ready
        ) {
            has_live = true;
        }
        if let PoolSubject::Pool { id } = cursor.subject() {
            if let Some(coordinate) = cursor.synced_through() {
                floors.insert(id, coordinate.block_number());
            }
        }
    }
    Ok(ExchangeCursorState { floors, has_live })
}

/// The canonical head as one coordinate, refusing another chain's block.
fn head_coordinate(
    provider: &AlloyProvider,
    chain_id: u64,
) -> Result<BlockCoordinate, AdapterError> {
    let number = bridged_block_on(provider.get_block_number())
        .map_err(|error| AdapterError::Other(format!("the head read failed: {error}")))?;
    let anchor =
        bridged_block_on(resolve_anchor_at(provider, number)).map_err(|error| match error {
            ChainEvidenceError::Provider(provider) => {
                AdapterError::Other(format!("the head read failed: {provider}"))
            }
            other => AdapterError::Other(format!(
                "the node could not state a canonical head: {other}"
            )),
        })?;
    if anchor.chain_id() != chain_id {
        return Err(AdapterError::Other(format!(
            "the node served block {} on chain {}, but this adapter reads chain {chain_id}",
            anchor.number(),
            anchor.chain_id()
        )));
    }
    Ok(BlockCoordinate::new(anchor.number(), anchor.hash()))
}

/// Refuse a movement whose bounds cannot come from a canonical pool.
///
/// The tick-map kernel checks grid alignment with a `debug_assert!`, so a release
/// build would persist an off-grid row and a debug build would panic on one. A
/// canonical pool cannot state off-grid bounds or an inverted range, so the
/// adapter refuses them as evidence instead (B4-C3).
fn validate_bounds(spacing: i32, tick_lower: i32, tick_upper: i32) -> Result<(), AdapterError> {
    if spacing <= 0 {
        return Err(AdapterError::Other(format!(
            "the pool tick spacing {spacing} is not one a canonical pool can state",
        )));
    }
    if tick_lower >= tick_upper {
        return Err(AdapterError::Other(format!(
            "the movement names ticks [{tick_lower}, {tick_upper}): a lower tick must be below its upper tick",
        )));
    }
    if tick_lower.rem_euclid(spacing) != 0 || tick_upper.rem_euclid(spacing) != 0 {
        return Err(AdapterError::Other(format!(
            "the movement names ticks [{tick_lower}, {tick_upper}) off a {spacing}-tick grid",
        )));
    }
    Ok(())
}
/// The commit-time fence: the family marker the scan read must still be the one
/// the transaction holds, so a concurrent family write aborts the chunk instead
/// of being overwritten and certified as covered.
/// The subclass table a family liquidity marker lives in, resolved from the
/// adapter kind through the schema own kind projection.
fn marker_table(kind: &str) -> Result<&'static str, AdapterError> {
    degenbot_db::schema::table::v2_v3_subclass_table(kind)
        .ok_or_else(|| AdapterError::Other(format!("{kind} is not a V2/V3 family kind")))
}

/// The commit-time fence: the family marker the scan read must still be the one
/// the transaction holds, so a concurrent family write aborts the chunk instead
/// of being overwritten and certified as covered.
///
/// The marker lives on the pool's OWN subclass table, so the table is resolved
/// the same way the database's reader resolves it: from the pool's committed
/// `pools.kind` for THIS pool id, projected through
/// `v2_v3_subclass_table`. The fence cannot use the read door itself — its
/// handle form takes the mutex the coordinator transaction already holds, and
/// the `_on_conn` form is crate-private — so it issues the same anchored reads
/// the door does, on the caller's connection.
fn fence_marker(
    connection: &Connection,
    chain_id: i64,
    pool_id: i64,
    fenced: Option<BlockLog>,
) -> Result<(), AdapterError> {
    let kind: String = connection
        .query_row(
            "SELECT kind FROM pools WHERE chain = ?1 AND id = ?2",
            rusqlite::params![chain_id, pool_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            AdapterError::Other(format!(
                "reading pool {pool_id}'s committed kind failed: {error}"
            ))
        })?
        .ok_or_else(|| {
            AdapterError::Other(format!(
                "pool {pool_id} has no committed row, so its marker cannot be fenced"
            ))
        })?;
    let table = marker_table(&kind)?;
    let stored: Option<(Option<i64>, Option<i64>)> = connection
        .query_row(
            &format!(
                "SELECT liquidity_update_block, liquidity_update_log_index FROM {table} WHERE pool_id = ?1"
            ),
            [pool_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| {
            AdapterError::Other(format!(
                "reading pool {pool_id}'s committed marker from {table} failed: {error}"
            ))
        })?;
    let stored = match stored {
        Some((Some(block), Some(log_index))) => Some(BlockLog {
            block: u64::try_from(block).map_err(|_| {
                AdapterError::Other(format!("pool {pool_id}'s stored marker block is negative"))
            })?,
            log_index: u64::try_from(log_index).map_err(|_| {
                AdapterError::Other(format!(
                    "pool {pool_id}'s stored marker log index is negative"
                ))
            })?,
        }),
        _ => None,
    };
    if stored != fenced {
        return Err(AdapterError::Other(format!(
            "pool {pool_id}'s family rows moved under the scan: the scan read marker {fenced:?}, the transaction holds {stored:?}; refusing to overwrite a concurrent write"
        )));
    }
    Ok(())
}

// ── V3 ─────────────────────────────────────────────────────────────────────

/// One V3 pool's committed identity as the adapter needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct V3PoolRef {
    address: Address,
    tick_spacing: i32,
    marker: Option<BlockLog>,
}

/// One V3 pool's pinned snapshot: the complete tick map read at one block, plus
/// the marker the map is stamped with.
///
/// The marker is required, not optional: a replacement that stamps no marker
/// leaves the family rows changed while the pool's marker still names the older
/// position, which is invisible to the event fold's fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V3SnapshotWrite {
    pool_id: i64,
    read: ReadLiquidityMap,
    marker: BlockLog,
}

impl V3SnapshotWrite {
    /// The snapshot of `pool_id` at `marker`'s position.
    #[must_use]
    pub const fn new(pool_id: i64, read: ReadLiquidityMap, marker: BlockLog) -> Self {
        Self {
            pool_id,
            read,
            marker,
        }
    }

    /// The `pools.id` this snapshot belongs to.
    #[must_use]
    pub const fn pool_id(&self) -> i64 {
        self.pool_id
    }

    /// The complete tick map the pin read returned.
    #[must_use]
    pub const fn read(&self) -> &ReadLiquidityMap {
        &self.read
    }

    /// The family marker the map is stamped with (the snapshot pin).
    #[must_use]
    pub const fn marker(&self) -> BlockLog {
        self.marker
    }

    /// The map's tick rows, in the family row shape.
    #[must_use]
    pub fn tick_data(&self) -> HashMap<i32, ApplyLiquidityAtTick> {
        self.read.ticks.clone()
    }
}

/// One `PoolCreated` that creates its V3 pool's family row (D6).
#[derive(Debug, Clone)]
pub struct V3Creation {
    kind: String,
    fee_denominator: i64,
    row: V3PoolRowInput,
    row_exists: bool,
    tick_spacing: i32,
}

impl V3Creation {
    /// The address the creation wrote (or found).
    #[must_use]
    pub fn address(&self) -> Address {
        self.row.address
    }

    /// Whether the row already existed, so the chunk only registers the cursor.
    #[must_use]
    pub const fn row_exists(&self) -> bool {
        self.row_exists
    }

    /// The pool's tick spacing, from the creation's own event.
    #[must_use]
    pub const fn tick_spacing(&self) -> i32 {
        self.tick_spacing
    }
}

/// One decoded V3 `Mint`/`Burn` movement the fold applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V3LiquidityMovement {
    pool_id: i64,
    delta: LiquidityDelta,
}

impl V3LiquidityMovement {
    /// The `pools.id` the movement belongs to.
    #[must_use]
    pub const fn pool_id(&self) -> i64 {
        self.pool_id
    }

    /// The canonical movement.
    #[must_use]
    pub const fn delta(&self) -> LiquidityDelta {
        self.delta
    }
}

/// A V3 event sequenced as coverage evidence with no family effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V3Observed {
    pool_id: i64,
    block_number: u64,
    log_index: u64,
}

impl V3Observed {
    /// The `pools.id` the event named.
    #[must_use]
    pub const fn pool_id(&self) -> i64 {
        self.pool_id
    }
}

/// One decoded V3 event, as the coordinator sequences it.
#[derive(Debug, Clone)]
pub enum V3EventPayload {
    /// A `PoolCreated`: the creation carve-out.
    Creation(Box<V3Creation>),
    /// A `Mint`/`Burn` the fold applies.
    Liquidity(V3LiquidityMovement),
    /// A `Swap`: seen and sequenced, no tick-row effect.
    Observed(V3Observed),
}

/// The exchange-scoped facts a V3 adapter is built from.
///
/// Grouped rather than passed positionally: the exchange, the factory that owns
/// discovery, the family kind (which selects the marker table), and the fee
/// denominator travel together and are all fixed for an adapter's lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V3AdapterSpec {
    /// The `exchanges.id` this adapter serves.
    pub exchange_id: i64,
    /// The chain the factory and pools live on.
    pub chain_id: i64,
    /// The factory that emits this family's `PoolCreated`.
    pub factory: Address,
    /// The `pools.kind` discriminator (`uniswap_v3`, `sushiswap_v3`, ...).
    pub kind: String,
    /// The family's fee denominator, threaded into creation rows.
    pub fee_denominator: i64,
}

/// The V3 family adapter: pinned tick-map reads, the `Mint`/`Burn` fold, `Swap`
/// coverage evidence, and `PoolCreated` discovery, all behind the coordinator
/// seam.
pub struct V3PoolAdapter<'db> {
    db: &'db PoolUpdaterDb<'db>,
    provider: Arc<AlloyProvider>,
    fetcher: LogFetcher,
    exchange_id: i64,
    chain_id: i64,
    factory: Address,
    kind: String,
    fee_denominator: i64,
    pools: BTreeMap<i64, V3PoolRef>,
    maps: BTreeMap<i64, LiquidityMap>,
    /// The lowest block a scan has started at: the fact coverage is judged on.
    scanned_from: Option<u64>,
}

impl<'db> V3PoolAdapter<'db> {
    /// The adapter for one V3 exchange: `census` is the factory's pool census
    /// (`pools.id` and address), which the caller's enumeration supplies.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when a census pool's committed row or tick spacing
    /// cannot be read, or when a census pool belongs to another exchange.
    pub fn new(
        db: &'db PoolUpdaterDb<'db>,
        provider: Arc<AlloyProvider>,
        spec: V3AdapterSpec,
        census: &[(i64, Address)],
    ) -> Result<Self, AdapterError> {
        let V3AdapterSpec {
            exchange_id,
            chain_id,
            factory,
            kind,
            fee_denominator,
        } = spec;
        let mut pools: BTreeMap<i64, V3PoolRef> = BTreeMap::new();
        let mut seen_addresses: BTreeMap<Address, i64> = BTreeMap::new();
        for (pool_id, address) in census {
            let row = db
                .pool_by_address(*address, chain_id)
                .map_err(|error| {
                    AdapterError::Other(format!("reading pool {address}'s row failed: {error}"))
                })?
                .ok_or_else(|| {
                    AdapterError::Other(format!(
                        "the census names pool {address}, which has no committed row"
                    ))
                })?;
            if row.id != *pool_id || row.exchange_id != exchange_id || row.kind != kind {
                return Err(AdapterError::Other(format!(
                    "the census names pool id {pool_id} for {address}, whose committed row is id {} on exchange {} / kind {}",
                    row.id, row.exchange_id, row.kind
                )));
            }
            if let Some(other) = seen_addresses.insert(*address, *pool_id) {
                return Err(AdapterError::Other(format!(
                    "the census names pool {address} twice (ids {other} and {pool_id})"
                )));
            }
            let Some(state) = db
                .v3_pool_update_state(chain_id, &address.to_checksum(None))
                .map_err(|error| {
                    AdapterError::Other(format!(
                        "reading pool {address}'s updater state failed: {error}"
                    ))
                })?
            else {
                // A base-only row is a creation the family NAMED but whose
                // detail has not committed yet (a rolled-back chunk). It is
                // PENDING: skipped here, never snapshotted. Its redelivered
                // creation resolves the SAME id on `pools(address, chain)`
                // and writes the detail onto it — no second id (B5-C1).
                continue;
            };
            if state.pool_id != *pool_id {
                return Err(AdapterError::Other(format!(
                    "the census names pool id {pool_id} for {address}, whose updater state is pool {}",
                    state.pool_id
                )));
            }
            if state.tick_spacing <= 0 {
                return Err(AdapterError::Other(format!(
                    "pool {address} states a non-positive committed tick spacing {}",
                    state.tick_spacing
                )));
            }
            if pools
                .insert(
                    *pool_id,
                    V3PoolRef {
                        address: *address,
                        tick_spacing: state.tick_spacing,
                        marker: state.last_update,
                    },
                )
                .is_some()
            {
                return Err(AdapterError::Other(format!(
                    "the census names pool id {pool_id} twice"
                )));
            }
        }
        Ok(Self {
            db,
            fetcher: LogFetcher::new(Arc::clone(&provider), MAX_BLOCKS_PER_REQUEST),
            provider,
            exchange_id,
            chain_id,
            factory,
            kind,
            fee_denominator,
            pools,
            maps: BTreeMap::new(),
            scanned_from: None,
        })
    }

    /// The pools this adapter can name.
    #[must_use]
    pub fn known_pools(&self) -> usize {
        self.pools.len()
    }

    /// Re-read the committed registry before a scan, so a creation committed in
    /// an earlier chunk is caught up without a fresh delivery and a speculative
    /// entry cannot survive a rollback.
    fn learn_rows(&mut self) -> Result<(), AdapterError> {
        let subjects: Vec<i64> = self.pools.keys().copied().collect();
        let mut absent: Vec<i64> = Vec::new();
        for pool_id in subjects {
            let Some(pool) = self.pools.get(&pool_id).copied() else {
                continue;
            };
            let row = self
                .db
                .pool_by_address(pool.address, self.chain_id)
                .map_err(|error| {
                    AdapterError::Other(format!(
                        "reading pool {} row failed: {error}",
                        pool.address
                    ))
                })?;
            if row.is_none() {
                absent.push(pool_id);
                continue;
            }
            let state = self
                .db
                .v3_pool_update_state(self.chain_id, &pool.address.to_checksum(None))
                .map_err(|error| {
                    AdapterError::Other(format!(
                        "reading pool {}'s updater state failed: {error}",
                        pool.address
                    ))
                })?;
            if let Some(state) = state {
                self.pools.insert(
                    pool_id,
                    V3PoolRef {
                        marker: state.last_update,
                        tick_spacing: state.tick_spacing,
                        ..pool
                    },
                );
            }
        }
        for pool_id in absent {
            self.pools.remove(&pool_id);
        }
        Ok(())
    }

    /// One actor's pool id, from its address.
    fn subject_of(&self, address: Address) -> Option<i64> {
        self.pools
            .iter()
            .find(|(_, pool)| pool.address == address)
            .map(|(pool_id, _)| *pool_id)
    }

    /// Load the tick map a chunk folds onto: the pool's committed rows at its own
    /// coverage coordinate, stamped at the end of that block.
    fn load_map(&mut self, pool_id: i64, floor_block: u64) -> Result<(), AdapterError> {
        if self.maps.contains_key(&pool_id) {
            return Ok(());
        }
        let Some(pool) = self.pools.get(&pool_id).copied() else {
            return Err(AdapterError::Other(format!(
                "pool {pool_id} has no committed V3 identity in this adapter"
            )));
        };
        let tick_data = self
            .db
            .v3_liquidity_map(pool_id, floor_block)
            .map_err(|error| {
                AdapterError::Other(format!(
                    "reading pool {pool_id}'s committed V3 map failed: {error}"
                ))
            })?;
        self.maps.insert(
            pool_id,
            LiquidityMap::restored(
                pool.tick_spacing,
                tick_data,
                Some(end_of_block(floor_block)),
            ),
        );
        Ok(())
    }

    /// The family write one applied movement certifies.
    fn write_set(map: &LiquidityMap, pool_id: i64, delta: &LiquidityDelta) -> LiquidityWriteSet {
        let mut tick_data: HashMap<i32, ApplyLiquidityAtTick> = HashMap::new();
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
            pool_id,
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
}

impl PoolSyncAdapter for V3PoolAdapter<'_> {
    type EventPayload = V3EventPayload;
    type SnapshotPayload = V3SnapshotWrite;

    fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
        head_coordinate(&self.provider, self.chain_id.cast_unsigned())
    }

    fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
        let hash = bridged_block_on(self.provider.get_block_hash_at(block_number))
            .map_err(|error| AdapterError::Other(format!("the hash read failed: {error}")))?;
        hash.ok_or_else(|| {
            AdapterError::Other(format!(
                "the node states no canonical header at block {block_number}"
            ))
        })
    }

    fn scanned_from(&self) -> Option<u64> {
        self.scanned_from
    }

    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<Self::EventPayload>, AdapterError> {
        self.maps.clear();
        self.learn_rows()?;
        // Genesis is INSIDE the interval when the scan starts at the chain start:
        // `after_block == 0` means the window reaches block 0, and skipping it would
        // silently omit a creation at genesis:
        // `a_genesis_creation_is_discovered_for_every_family` pins it.
        let from_block = if after_block == 0 {
            0
        } else {
            after_block.saturating_add(1)
        };
        let through_block = through.block_number();
        if from_block > through_block {
            record_scanned_from(&mut self.scanned_from, after_block);
            return Ok(ScanReceipt::new(Vec::new(), Some(after_block)));
        }
        let ExchangeCursorState { floors, has_live } =
            exchange_cursor_state(self.db, self.exchange_id)?;
        let creation_topics = [degenbot_decoders::pool_created_decoder::V3_POOL_CREATED_TOPIC];
        let pool_topics = [
            degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
            degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
            degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC,
        ];
        let factory = [self.factory];
        let logs = if has_live {
            let creation = fetch_family_logs(
                &self.fetcher,
                from_block,
                through_block,
                Some(&factory),
                &creation_topics,
            )?;
            let pool_events =
                fetch_family_logs(&self.fetcher, from_block, through_block, None, &pool_topics)?;
            merge_family_logs(creation, pool_events)
        } else {
            let discovery_topics = [
                degenbot_decoders::pool_created_decoder::V3_POOL_CREATED_TOPIC,
                degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC,
                degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC,
                degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC,
            ];
            fetch_family_logs(
                &self.fetcher,
                from_block,
                through_block,
                Some(&factory),
                &discovery_topics,
            )?
        };
        let mut events = Vec::with_capacity(logs.len());
        for log in logs {
            let emitter = log.address();
            let from_our_pool = self.subject_of(emitter).is_some();
            if emitter != self.factory && !from_our_pool {
                // Not this family's emitter: the node over-delivered.
                continue;
            }
            if log.removed {
                return Err(refuse_removed(emitter, &log));
            }
            let Some(topic0) = log.topics().first().copied() else {
                continue;
            };
            let kind = if topic0 == degenbot_decoders::pool_created_decoder::V3_POOL_CREATED_TOPIC {
                "PoolCreated"
            } else if topic0 == degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC {
                "Mint"
            } else if topic0 == degenbot_decoders::v3_mint_burn_decoder::V3_BURN_TOPIC {
                "Burn"
            } else if topic0 == degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC {
                "Swap"
            } else {
                continue;
            };
            let position = require_position(kind, &log)?;
            let (block_number, log_index) = position;
            if kind == "PoolCreated" {
                if emitter != self.factory {
                    continue;
                }
                let decoded =
                    degenbot_decoders::pool_created_decoder::decode_v3_pool_created_log(&log)
                        .ok_or_else(|| decode_failure(kind, position))?;
                let address = decoded.pool_address;
                let existing = self.subject_of(address);
                let (pool_id, row_exists) = if let Some(pool_id) = existing {
                    (pool_id, true)
                } else {
                    let (pool_id, created) = name_pool_row(
                        self.db,
                        self.exchange_id,
                        self.chain_id,
                        &self.kind,
                        address,
                        decoded.token0,
                        decoded.token1,
                    )?;
                    self.pools.insert(
                        pool_id,
                        V3PoolRef {
                            address,
                            tick_spacing: decoded.tick_spacing,
                            marker: None,
                        },
                    );
                    (pool_id, !created)
                };
                let subject = PoolSubject::Pool { id: pool_id };
                events.push(
                    PoolSyncEvent::new(
                        subject,
                        block_number,
                        log_index,
                        V3EventPayload::Creation(Box::new(V3Creation {
                            kind: self.kind.clone(),
                            fee_denominator: self.fee_denominator,
                            row: V3PoolRowInput {
                                address,
                                token0_address: decoded.token0,
                                token1_address: decoded.token1,
                                fee: i64::from(decoded.fee),
                                tick_spacing: i64::from(decoded.tick_spacing),
                            },
                            row_exists,
                            tick_spacing: decoded.tick_spacing,
                        })),
                    )
                    .with_discovery(subject),
                );
                continue;
            }
            if !from_our_pool {
                continue;
            }
            let Some(pool_id) = self.subject_of(emitter) else {
                continue;
            };
            let subject = PoolSubject::Pool { id: pool_id };
            if kind == "Swap" {
                degenbot_decoders::v3_swap_decoder::decode_v3_swap_log(&log)
                    .ok_or_else(|| decode_failure(kind, position))?;
                events.push(PoolSyncEvent::new(
                    subject,
                    block_number,
                    log_index,
                    V3EventPayload::Observed(V3Observed {
                        pool_id,
                        block_number,
                        log_index,
                    }),
                ));
                continue;
            }
            let (tick_lower, tick_upper, amount) = if kind == "Mint" {
                let mint = degenbot_decoders::v3_mint_burn_decoder::decode_v3_mint_log(&log)
                    .ok_or_else(|| decode_failure(kind, position))?;
                (mint.tick_lower, mint.tick_upper, mint.amount)
            } else {
                let burn = degenbot_decoders::v3_mint_burn_decoder::decode_v3_burn_log(&log)
                    .ok_or_else(|| decode_failure(kind, position))?;
                (burn.tick_lower, burn.tick_upper, burn.amount)
            };
            let Some(spacing) = self.pools.get(&pool_id).map(|pool| pool.tick_spacing) else {
                return Err(AdapterError::Other(format!(
                    "pool {pool_id} has no committed V3 identity in this adapter"
                )));
            };
            validate_bounds(spacing, tick_lower, tick_upper)?;
            let payload = match (tick_lower < tick_upper, amount) {
                (true, 0) => V3EventPayload::Observed(V3Observed {
                    pool_id,
                    block_number,
                    log_index,
                }),
                (true, amount) => {
                    let Some(floor_block) = floors.get(&pool_id).copied() else {
                        events.push(PoolSyncEvent::new(
                            subject,
                            block_number,
                            log_index,
                            V3EventPayload::Observed(V3Observed {
                                pool_id,
                                block_number,
                                log_index,
                            }),
                        ));
                        continue;
                    };
                    self.load_map(pool_id, floor_block)?;
                    let signed = alloy::primitives::I256::try_from(amount).map_err(|_| {
                        AdapterError::Other(format!(
                            "the {kind} at ({block_number}, {log_index}) states a liquidity amount wider than the wire delta"
                        ))
                    })?;
                    let position = ChainPosition::at_log(block_number, log_index);
                    V3EventPayload::Liquidity(V3LiquidityMovement {
                        pool_id,
                        delta: if kind == "Mint" {
                            LiquidityDelta::mint(position, tick_lower, tick_upper, signed)
                        } else {
                            LiquidityDelta::burn(position, tick_lower, tick_upper, signed)
                        },
                    })
                }
                (false, _) => {
                    return Err(AdapterError::Other(format!(
                        "the {kind} at ({block_number}, {log_index}) names ticks [{tick_lower}, {tick_upper}): a position's lower tick must be below its upper tick"
                    )));
                }
            };
            events.push(PoolSyncEvent::new(
                subject,
                block_number,
                log_index,
                payload,
            ));
        }
        record_scanned_from(&mut self.scanned_from, after_block);
        Ok(ScanReceipt::new(events, Some(after_block)))
    }

    fn read_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<Vec<SnapshotRead<Self::SnapshotPayload>>, AdapterError> {
        if subjects.is_empty() {
            return Ok(Vec::new());
        }
        let mut pools = Vec::with_capacity(subjects.len());
        for subject in subjects {
            let PoolSubject::Pool { id } = subject else {
                return Err(AdapterError::Other(format!(
                    "a V3 snapshot batch serves pools; {subject:?} is not one"
                )));
            };
            let Some(pool) = self.pools.get(id).copied() else {
                return Err(AdapterError::Other(format!(
                    "pool {id} has no committed V3 identity in this adapter"
                )));
            };
            pools.push((pool.address, pool.tick_spacing));
        }
        let lane = PinnedLane::new(&self.provider, pin);
        let maps: Vec<ReadLiquidityMap> = bridged_block_on(fetch_tick_maps(
            &lane,
            &pools,
            pin.block_number(),
            MAX_READS_IN_FLIGHT,
        ))
        .map_err(|error| classify_state_read(&error))?;
        let stated = lane.stated_heights();
        if stated.is_empty()
            || stated
                .iter()
                .any(|height| *height != Some(pin.block_number()))
        {
            return Err(AdapterError::Other(format!(
                "a V3 snapshot subcall did not state the batch pin {pin}"
            )));
        }
        let mut reads = Vec::with_capacity(maps.len());
        for ((subject, map), _pool) in subjects.iter().zip(maps).zip(&pools) {
            if map.coverage != degenbot_pools::PoolTickCoverage::Tracked {
                return Err(AdapterError::Other(format!(
                    "pool {} answered a sparse tick map at {pin}; a snapshot must be complete",
                    subject.id()
                )));
            }
            reads.push(SnapshotRead::new(
                *subject,
                pin,
                V3SnapshotWrite::new(
                    subject.id(),
                    map,
                    BlockLog {
                        block: pin.block_number(),
                        log_index: 0,
                    },
                ),
            ));
        }
        Ok(reads)
    }

    fn persist_snapshot(
        &mut self,
        pin: BlockCoordinate,
        reads: &[SnapshotRead<Self::SnapshotPayload>],
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        let connection = family.ok_or_else(|| {
            AdapterError::Other(String::from(
                "a V3 snapshot write needs the coordinator transaction's connection; this store has none",
            ))
        })?;
        for read in reads {
            if read.pin_used() != pin {
                return Err(AdapterError::Other(format!(
                    "a V3 snapshot read was taken at {} but the batch commits at {pin}",
                    read.pin_used()
                )));
            }
            let write = read.payload();
            degenbot_db::sync::pool_sync_family::replace_v3_liquidity_map(
                connection,
                write.pool_id(),
                &write.tick_data(),
                write.marker(),
            )
            .map_err(|error| {
                AdapterError::Other(format!("the V3 snapshot write refused: {error}"))
            })?;
        }
        Ok(())
    }

    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<Self::EventPayload>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        let subject = event.subject();
        match event.payload() {
            V3EventPayload::Creation(creation) => {
                // Detail is written on EVERY creation delivery: the door names
                // the row once (row_exists) but a retry after a rolled-back
                // chunk still owes its detail.
                {
                    let connection = family.ok_or_else(|| {
                        AdapterError::Other(String::from(
                            "a V3 creation needs the coordinator transaction's connection; this store has none",
                        ))
                    })?;
                    // Detail ONLY: the base row and its identity were named by
                    // the creation door at scan time, so this write can
                    // never mint a second base row and the id the cursor names is
                    // the door's own answer.
                    degenbot_db::sync::pool_sync_family::write_v3_pool_detail(
                        connection,
                        subject.id(),
                        &creation.kind,
                        creation.row.fee,
                        creation.row.fee,
                        creation.fee_denominator,
                        creation.row.tick_spacing,
                    )
                    .map_err(|error| {
                        AdapterError::Other(format!(
                            "the V3 creation detail write refused: {error}"
                        ))
                    })?;
                }
                self.pools.insert(
                    subject.id(),
                    V3PoolRef {
                        address: creation.address(),
                        tick_spacing: creation.tick_spacing(),
                        marker: None,
                    },
                );
                Ok(())
            }
            V3EventPayload::Liquidity(movement) => {
                let pool_id = movement.pool_id;
                let connection = family.ok_or_else(|| {
                    AdapterError::Other(String::from(
                        "a V3 movement needs the coordinator transaction's connection; this store has none",
                    ))
                })?;
                let fenced = self.pools.get(&pool_id).and_then(|pool| pool.marker);
                fence_marker(connection, self.chain_id, pool_id, fenced)?;
                let Some(map) = self.maps.get_mut(&pool_id) else {
                    return Err(AdapterError::Other(format!(
                        "pool {pool_id} has no V3 tick map read at its cursor for the applied movement at ({}, {})",
                        event.block_number(),
                        event.log_index()
                    )));
                };
                map.apply_canonical(&movement.delta, Feeder::Historical)
                    .map_err(|refusal| {
                        AdapterError::Other(format!(
                            "the V3 tick map of pool {pool_id} refused the movement at ({}, {}): {refusal}",
                            event.block_number(),
                            event.log_index()
                        ))
                    })?;
                let write = Self::write_set(map, pool_id, &movement.delta);
                degenbot_db::sync::pool_sync_family::apply_v3_liquidity_delta(connection, &write)
                    .map_err(|error| {
                    AdapterError::Other(format!("the V3 delta write refused: {error}"))
                })?;
                if let Some(pool) = self.pools.get_mut(&pool_id) {
                    pool.marker = write.last_event;
                }
                Ok(())
            }
            V3EventPayload::Observed(_) => Ok(()),
        }
    }
}

// ── V2 ─────────────────────────────────────────────────────────────────────

/// The exchange-scoped facts a V2 adapter is built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2AdapterSpec {
    /// The `exchanges.id` this adapter serves.
    pub exchange_id: i64,
    /// The chain the factory and pairs live on.
    pub chain_id: i64,
    /// The factory that emits this family's `PairCreated`.
    pub factory: Address,
    /// The `pools.kind` discriminator (`uniswap_v2`, `sushiswap_v2`, ...).
    pub kind: String,
    /// The family's fee denominator, threaded into creation rows.
    pub fee_denominator: i64,
    /// The family's constant fee numerator, stored in both fee columns.
    pub fee_token: i64,
}

impl V2AdapterSpec {
    /// Whether this family's creation is the Aerodrome `PoolCreated` (which
    /// carries the `stable` flag) rather than the canonical `PairCreated`.
    fn is_stable_family(&self) -> bool {
        self.kind == "aerodrome_v2"
    }
}

/// One V2 pair's identity as the adapter needs it. V2 carries no mutable
/// per-pool state in the schema, so the address is the whole record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct V2PoolRef {
    address: Address,
}

/// One pair's reserves at the pin: the family's read-only snapshot evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Reserves {
    pool: Address,
    reserve0: U256,
    reserve1: U256,
    block_timestamp_last: u32,
    family: V2PairFamily,
}

impl V2Reserves {
    /// The pair the reserves were read from.
    #[must_use]
    pub const fn pool(&self) -> Address {
        self.pool
    }

    /// `getReserves()`'s first reserve word.
    #[must_use]
    pub const fn reserve0(&self) -> U256 {
        self.reserve0
    }

    /// `getReserves()`'s second reserve word.
    #[must_use]
    pub const fn reserve1(&self) -> U256 {
        self.reserve1
    }

    /// The pair's own `blockTimestampLast`.
    #[must_use]
    pub const fn block_timestamp_last(&self) -> u32 {
        self.block_timestamp_last
    }

    /// The family the pair's answers named.
    #[must_use]
    pub const fn family(&self) -> V2PairFamily {
        self.family
    }
}

/// One V2 pool's pinned snapshot.
///
/// The reserves are EVIDENCE, not committed state: the schema stores no V2
/// per-pool columns, so a V2 snapshot's family write is empty and the pool's
/// committed record is its `pools` row plus its sync cursor. There is therefore
/// no marker to stamp and no family row a concurrent writer could move, which is
/// what the V3/V4 marker fence exists to catch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2SnapshotWrite {
    pool_id: i64,
    reserves: V2Reserves,
    pin: BlockCoordinate,
}

impl V2SnapshotWrite {
    /// The pinned read of `pool_id` at `pin`.
    #[must_use]
    pub const fn new(pool_id: i64, reserves: V2Reserves, pin: BlockCoordinate) -> Self {
        Self {
            pool_id,
            reserves,
            pin,
        }
    }

    /// The `pools.id` this snapshot belongs to.
    #[must_use]
    pub const fn pool_id(&self) -> i64 {
        self.pool_id
    }

    /// The reserves read at the pin.
    #[must_use]
    pub const fn reserves(&self) -> &V2Reserves {
        &self.reserves
    }

    /// The coordinate every subcall of this read stated.
    #[must_use]
    pub const fn pin(&self) -> BlockCoordinate {
        self.pin
    }
}

/// One `PairCreated` (or Aerodrome `PoolCreated`) that creates its pool row.
#[derive(Debug, Clone)]
pub struct V2Creation {
    kind: String,
    fee_denominator: i64,
    row: V2PoolRowInput,
    row_exists: bool,
}

impl V2Creation {
    /// The address the creation wrote (or found).
    #[must_use]
    pub fn address(&self) -> Address {
        self.row.address
    }

    /// Whether the row already existed, so the chunk only registers the cursor.
    #[must_use]
    pub const fn row_exists(&self) -> bool {
        self.row_exists
    }
}

/// A V2 event sequenced as coverage evidence. V2 stores no per-pool state, so a
/// `Sync` or `Swap` leaves the pool's committed record untouched; the receipt and
/// the coverage advance are what the coordinator commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Observed {
    pool_id: i64,
    block_number: u64,
    log_index: u64,
    kind: V2ObservedKind,
}

/// Which V2 event was sequenced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V2ObservedKind {
    /// A `Sync` states the pair's absolute reserves.
    Sync,
    /// A `Swap` states the amounts in and out.
    Swap,
}

impl V2Observed {
    /// The `pools.id` the event named.
    #[must_use]
    pub const fn pool_id(&self) -> i64 {
        self.pool_id
    }

    /// Which event it was.
    #[must_use]
    pub const fn kind(&self) -> V2ObservedKind {
        self.kind
    }
}

/// One decoded V2 event, as the coordinator sequences it.
#[derive(Debug, Clone)]
pub enum V2EventPayload {
    /// A creation: the D6 carve-out writes the row and registers the cursor.
    Creation(Box<V2Creation>),
    /// A `Sync`/`Swap`: sequenced coverage evidence with no persisted effect.
    Observed(V2Observed),
}

/// The V2 family adapter: pinned reserve reads, `Sync`/`Swap` sequencing, and
/// `PairCreated` discovery, behind the same coordinator seam as V3 and V4.
///
/// Every scan refusal, the read lane and the creation row-id probe are the
/// SHARED ones in this module, so a second adapter cannot drift from them.
pub struct V2PoolAdapter<'db> {
    db: &'db PoolUpdaterDb<'db>,
    provider: Arc<AlloyProvider>,
    fetcher: LogFetcher,
    spec: V2AdapterSpec,
    pools: BTreeMap<i64, V2PoolRef>,
    /// The lowest block a scan has started at: the fact coverage is judged on.
    scanned_from: Option<u64>,
}

impl<'db> V2PoolAdapter<'db> {
    /// The adapter for one V2 exchange; `census` is the factory's pool census
    /// (`pools.id` and address).
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when a census pool has no committed row, belongs to
    /// another exchange or kind, or the census names an id or address twice.
    pub fn new(
        db: &'db PoolUpdaterDb<'db>,
        provider: Arc<AlloyProvider>,
        spec: V2AdapterSpec,
        census: &[(i64, Address)],
    ) -> Result<Self, AdapterError> {
        let mut pools: BTreeMap<i64, V2PoolRef> = BTreeMap::new();
        let mut seen_addresses: BTreeMap<Address, i64> = BTreeMap::new();
        for (pool_id, address) in census {
            let row = db
                .pool_by_address(*address, spec.chain_id)
                .map_err(|error| {
                    AdapterError::Other(format!("reading pair {address}'s row failed: {error}"))
                })?
                .ok_or_else(|| {
                    AdapterError::Other(format!(
                        "the census names pair {address}, which has no committed row"
                    ))
                })?;
            if row.id != *pool_id || row.exchange_id != spec.exchange_id || row.kind != spec.kind {
                return Err(AdapterError::Other(format!(
                    "the census names pool id {pool_id} for {address}, whose committed row is id {} on exchange {} / kind {}",
                    row.id, row.exchange_id, row.kind
                )));
            }
            if let Some(other) = seen_addresses.insert(*address, *pool_id) {
                return Err(AdapterError::Other(format!(
                    "the census names pair {address} twice (ids {other} and {pool_id})"
                )));
            }
            // A base-only row is a creation the family NAMED but whose detail
            // has not committed (a rolled-back chunk, or a creation that was
            // withdrawn). It is PENDING: skipped here, never snapshotted, and
            // never deleted, so a redelivered creation resolves the SAME id on
            // `pools(address, chain)` and writes the detail onto it.
            let complete = db
                .pool_sync_transaction::<bool, PoolSyncError>(spec.exchange_id, |tx| {
                    let present = degenbot_db::DegenbotDb::fetch_family_detail_exists_on_conn(
                        tx.connection(),
                        *pool_id,
                        &spec.kind,
                    )?;
                    Ok(present)
                })
                .map_err(|error| {
                    AdapterError::Other(format!(
                        "reading pair {address} detail presence failed: {error}"
                    ))
                })?;
            if !complete {
                continue;
            }
            if pools
                .insert(*pool_id, V2PoolRef { address: *address })
                .is_some()
            {
                return Err(AdapterError::Other(format!(
                    "the census names pool id {pool_id} twice"
                )));
            }
        }
        Ok(Self {
            db,
            fetcher: LogFetcher::new(Arc::clone(&provider), MAX_BLOCKS_PER_REQUEST),
            provider,
            spec,
            pools,
            scanned_from: None,
        })
    }

    /// The pairs this adapter can name.
    #[must_use]
    pub fn known_pools(&self) -> usize {
        self.pools.len()
    }

    /// Rebuild the registry from the committed rows: an identity whose row is
    /// absent is dropped, so a creation that rolled back cannot survive.
    fn learn_rows(&mut self) -> Result<(), AdapterError> {
        let mut absent = Vec::new();
        for (pool_id, pool) in &self.pools {
            let row = self
                .db
                .pool_by_address(pool.address, self.spec.chain_id)
                .map_err(|error| {
                    AdapterError::Other(format!(
                        "reading pair {}'s row failed: {error}",
                        pool.address
                    ))
                })?;
            if row.is_none() {
                absent.push(*pool_id);
            }
        }
        for pool_id in absent {
            self.pools.remove(&pool_id);
        }
        Ok(())
    }

    fn subject_of(&self, address: Address) -> Option<i64> {
        self.pools
            .iter()
            .find(|(_, pool)| pool.address == address)
            .map(|(pool_id, _)| *pool_id)
    }
}

impl PoolSyncAdapter for V2PoolAdapter<'_> {
    type EventPayload = V2EventPayload;
    type SnapshotPayload = V2SnapshotWrite;

    fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
        head_coordinate(&self.provider, self.spec.chain_id.cast_unsigned())
    }

    fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
        let hash = bridged_block_on(self.provider.get_block_hash_at(block_number))
            .map_err(|error| AdapterError::Other(format!("the hash read failed: {error}")))?;
        hash.ok_or_else(|| {
            AdapterError::Other(format!(
                "the node states no canonical header at block {block_number}"
            ))
        })
    }

    fn scanned_from(&self) -> Option<u64> {
        self.scanned_from
    }

    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<Self::EventPayload>, AdapterError> {
        self.learn_rows()?;
        // Genesis is INSIDE the interval when the scan starts at the chain start:
        // `after_block == 0` means the window reaches block 0, and skipping it would
        // silently omit a creation at genesis:
        // `a_genesis_creation_is_discovered_for_every_family` pins it.
        let from_block = if after_block == 0 {
            0
        } else {
            after_block.saturating_add(1)
        };
        let through_block = through.block_number();
        if from_block > through_block {
            record_scanned_from(&mut self.scanned_from, after_block);
            return Ok(ScanReceipt::new(Vec::new(), Some(after_block)));
        }
        let ExchangeCursorState { has_live, .. } =
            exchange_cursor_state(self.db, self.spec.exchange_id)?;
        let creation_topics = [
            degenbot_decoders::pool_created_decoder::V2_PAIR_CREATED_TOPIC,
            degenbot_decoders::pool_created_decoder::AERODROME_V2_POOL_CREATED_TOPIC,
        ];
        let pool_topics = [
            degenbot_decoders::v2_sync_decoder::V2_SYNC_TOPIC,
            degenbot_decoders::v2_swap_decoder::V2_SWAP_TOPIC,
        ];
        let factory = [self.spec.factory];
        let logs = if has_live {
            let creation = fetch_family_logs(
                &self.fetcher,
                from_block,
                through_block,
                Some(&factory),
                &creation_topics,
            )?;
            let pool_events =
                fetch_family_logs(&self.fetcher, from_block, through_block, None, &pool_topics)?;
            merge_family_logs(creation, pool_events)
        } else {
            let discovery_topics = [
                degenbot_decoders::pool_created_decoder::V2_PAIR_CREATED_TOPIC,
                degenbot_decoders::pool_created_decoder::AERODROME_V2_POOL_CREATED_TOPIC,
                degenbot_decoders::v2_sync_decoder::V2_SYNC_TOPIC,
                degenbot_decoders::v2_swap_decoder::V2_SWAP_TOPIC,
            ];
            fetch_family_logs(
                &self.fetcher,
                from_block,
                through_block,
                Some(&factory),
                &discovery_topics,
            )?
        };
        let mut events = Vec::with_capacity(logs.len());
        for log in logs {
            let emitter = log.address();
            let from_our_pool = self.subject_of(emitter).is_some();
            if emitter != self.spec.factory && !from_our_pool {
                continue;
            }
            if log.removed {
                return Err(refuse_removed(emitter, &log));
            }
            let Some(topic0) = log.topics().first().copied() else {
                continue;
            };
            let kind = if topic0 == degenbot_decoders::pool_created_decoder::V2_PAIR_CREATED_TOPIC {
                "PairCreated"
            } else if topic0
                == degenbot_decoders::pool_created_decoder::AERODROME_V2_POOL_CREATED_TOPIC
            {
                "AerodromePoolCreated"
            } else if topic0 == degenbot_decoders::v2_sync_decoder::V2_SYNC_TOPIC {
                "Sync"
            } else if topic0 == degenbot_decoders::v2_swap_decoder::V2_SWAP_TOPIC {
                "Swap"
            } else {
                continue;
            };
            let position = require_position(kind, &log)?;
            let (block_number, log_index) = position;
            if kind == "PairCreated" || kind == "AerodromePoolCreated" {
                if emitter != self.spec.factory {
                    continue;
                }
                if kind == "AerodromePoolCreated" && !self.spec.is_stable_family() {
                    continue;
                }
                let (address, token0, token1, stable) = if kind == "PairCreated" {
                    let decoded =
                        degenbot_decoders::pool_created_decoder::decode_v2_pair_created_log(&log)
                            .ok_or_else(|| decode_failure(kind, position))?;
                    (decoded.pool_address, decoded.token0, decoded.token1, None)
                } else {
                    let decoded = degenbot_decoders::pool_created_decoder::decode_aerodrome_v2_pool_created_log(&log)
                        .ok_or_else(|| decode_failure(kind, position))?;
                    (
                        decoded.pool_address,
                        decoded.token0,
                        decoded.token1,
                        Some(decoded.stable),
                    )
                };
                let (pool_id, row_exists) = if let Some(pool_id) = self.subject_of(address) {
                    (pool_id, true)
                } else {
                    let (pool_id, created) = name_pool_row(
                        self.db,
                        self.spec.exchange_id,
                        self.spec.chain_id,
                        &self.spec.kind,
                        address,
                        token0,
                        token1,
                    )?;
                    self.pools.insert(pool_id, V2PoolRef { address });
                    (pool_id, !created)
                };
                let subject = PoolSubject::Pool { id: pool_id };
                events.push(
                    PoolSyncEvent::new(
                        subject,
                        block_number,
                        log_index,
                        V2EventPayload::Creation(Box::new(V2Creation {
                            kind: self.spec.kind.clone(),
                            fee_denominator: self.spec.fee_denominator,
                            row: V2PoolRowInput {
                                address,
                                token0_address: token0,
                                token1_address: token1,
                                fee_token0: self.spec.fee_token,
                                fee_token1: self.spec.fee_token,
                                stable,
                            },
                            row_exists,
                        })),
                    )
                    .with_discovery(subject),
                );
                continue;
            }
            if !from_our_pool {
                continue;
            }
            let Some(pool_id) = self.subject_of(emitter) else {
                continue;
            };
            let observed = if kind == "Sync" {
                degenbot_decoders::v2_sync_decoder::decode_sync_log(&log)
                    .ok_or_else(|| decode_failure(kind, position))?;
                V2ObservedKind::Sync
            } else {
                degenbot_decoders::v2_swap_decoder::decode_v2_swap_log(&log)
                    .ok_or_else(|| decode_failure(kind, position))?;
                V2ObservedKind::Swap
            };
            events.push(PoolSyncEvent::new(
                PoolSubject::Pool { id: pool_id },
                block_number,
                log_index,
                V2EventPayload::Observed(V2Observed {
                    pool_id,
                    block_number,
                    log_index,
                    kind: observed,
                }),
            ));
        }
        record_scanned_from(&mut self.scanned_from, after_block);
        Ok(ScanReceipt::new(events, Some(after_block)))
    }

    fn read_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<Vec<SnapshotRead<Self::SnapshotPayload>>, AdapterError> {
        if subjects.is_empty() {
            return Ok(Vec::new());
        }
        let mut addresses = Vec::with_capacity(subjects.len());
        for subject in subjects {
            let PoolSubject::Pool { id } = subject else {
                return Err(AdapterError::Other(format!(
                    "a V2 snapshot batch serves pools; {subject:?} is not one"
                )));
            };
            let Some(pool) = self.pools.get(id).copied() else {
                return Err(AdapterError::Other(format!(
                    "pool {id} has no committed V2 identity in this adapter"
                )));
            };
            addresses.push(pool.address);
        }
        let lane = PinnedLane::new(&self.provider, pin);
        let states = bridged_block_on(degenbot_rpc::v2_state::read_v2_pool_states(
            &lane,
            &addresses,
            pin.block_number(),
            MAX_READS_IN_FLIGHT,
        ))
        .map_err(|error| classify_state_read(&error))?;
        let stated = lane.stated_heights();
        if stated.is_empty()
            || stated
                .iter()
                .any(|height| *height != Some(pin.block_number()))
        {
            return Err(AdapterError::Other(format!(
                "a V2 snapshot subcall did not state the batch pin {pin}"
            )));
        }
        let mut reads = Vec::with_capacity(states.len());
        for ((subject, state), address) in subjects.iter().zip(states).zip(&addresses) {
            if state.pool != *address {
                return Err(AdapterError::Other(format!(
                    "the V2 reserve read answered {} for the requested pair {address}",
                    state.pool
                )));
            }
            reads.push(SnapshotRead::new(
                *subject,
                pin,
                V2SnapshotWrite::new(
                    subject.id(),
                    V2Reserves {
                        pool: state.pool,
                        reserve0: state.reserve0,
                        reserve1: state.reserve1,
                        block_timestamp_last: state.block_timestamp_last,
                        family: state.family,
                    },
                    pin,
                ),
            ));
        }
        Ok(reads)
    }

    fn persist_snapshot(
        &mut self,
        pin: BlockCoordinate,
        reads: &[SnapshotRead<Self::SnapshotPayload>],
        _family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        // V2 persists NO per-pool state: the schema has no V2 reserve or marker
        // columns, so the batch's committed record is its `pools` row (written by
        // a creation) plus the cursor the coordinator commits. The reads are
        // still checked against the batch pin so a mis-pinned batch cannot
        // certify coverage at another block.
        for read in reads {
            if read.pin_used() != pin {
                return Err(AdapterError::Other(format!(
                    "a V2 snapshot read was taken at {} but the batch commits at {pin}",
                    read.pin_used()
                )));
            }
        }
        Ok(())
    }

    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<Self::EventPayload>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        let subject = event.subject();
        match event.payload() {
            V2EventPayload::Creation(creation) => {
                {
                    let connection = family.ok_or_else(|| {
                        AdapterError::Other(String::from(
                            "a V2 creation needs the coordinator transaction's connection; this store has none",
                        ))
                    })?;
                    // Detail ONLY: the base row and its identity were named by
                    // the creation door at scan time.
                    degenbot_db::sync::pool_sync_family::write_v2_pool_detail(
                        connection,
                        subject.id(),
                        &creation.kind,
                        creation.row.fee_token0,
                        creation.row.fee_token1,
                        creation.fee_denominator,
                        creation.row.stable,
                    )
                    .map_err(|error| {
                        AdapterError::Other(format!(
                            "the V2 creation detail write refused: {error}"
                        ))
                    })?;
                }
                self.pools.insert(
                    subject.id(),
                    V2PoolRef {
                        address: creation.address(),
                    },
                );
                Ok(())
            }
            V2EventPayload::Observed(_) => Ok(()),
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// B14-C1: transport, timeout, rate-limit, and retry-budget scan failures
    /// stay ordinary scan failures, even when their text quotes a historical
    /// range phrase. Only a JSON-RPC historical-range refusal is typed D9.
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
    fn explicit_historical_range_phrases_stay_event_range_unavailable() {
        for message in [
            "block range is not available; logs pruned",
            "requested block range not available",
            "log range is not available",
            "missing trie node deadbeef",
            "state has been pruned",
        ] {
            let error = ProviderError::RpcError {
                code: -32_000,
                message: message.to_string(),
            };
            assert!(
                matches!(classify_scan(&error), AdapterError::EventRangeUnavailable),
                "historical range must stay typed: {message}"
            );
        }
    }
}
