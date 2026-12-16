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
//!   has not registered is applied: the family row, the `Pending` cursor and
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
//! - **The fold's base is read inside the commit transaction (ADR-119 W7).** A
//!   scan streams bounded RPC chunks into the ephemeral spool without loading a
//!   tick map. The commit fold reads ONE touched pool's map through the typed
//!   transaction-connection doors, re-reads the family marker as the fence
//!   immediately before writing, applies the pool's event run, stamps the
//!   marker, and drops the map before the next pool. The writer fence plus the
//!   single SQLite transaction exclude intervening writers; no store handle is
//!   re-entered during the fold (no nested lock, no pre-transaction map cache).
//! - **Discovery naming is deferred to the commit fold (ADR-119 W8).** A scan
//!   spools `Initialize` candidates keyed by pool hash and writes no main-DB
//!   rows. The fold allocates the managed-pool id through the public
//!   on-connection door, writes base/detail rows, registers the cursor and the
//!   receipt in one transaction. A rolled-back fold promotes no speculative
//!   identity, so the retry targets the same fresh id.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_core::errors::ProviderError;
use degenbot_core::runtime::bridged_block_on;
use degenbot_db::discovery::V4PoolRowInput;
use degenbot_db::pool_updater::V4PoolBootstrapState;
use degenbot_db::sync::{BlockCoordinate, PoolSubject, PoolSyncTransaction};
use degenbot_db::{BlockLog, LiquidityWriteSet, PoolUpdaterDb};
use degenbot_math::concentrated_liquidity::liquidity_map::{
    ChainPosition, Feeder, LiquidityDelta, LiquidityMap,
};
use degenbot_pools::V4PoolKey;
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};
use hashbrown::HashMap;
use rusqlite::Connection;

use crate::coordinator::{AdapterError, PoolSyncEvent, ScanReceipt};
use crate::scan_spool::{
    decode_liquidity_delta, encode_liquidity_delta, ScanSpool, ScanSpoolCodec, SpoolDecoder,
    SpoolEncoder, SpoolRecord, SpoolSubjectKey, WindowStream,
};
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
    /// Identities allocated during the current uncommitted fold transaction.
    /// They are promoted into `identities` only by `fold_committed` after the
    /// transaction commits, so a rolled-back fold leaves no speculative entry.
    pending_identities: BTreeMap<B256, V4ReadIdentity>,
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
            pending_identities: BTreeMap::new(),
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

    /// Record the cumulative lower bound of a scan that completed its fetch
    /// and decode, preserving the minimum across successful scans. The
    /// per-scan actual bound travels on the returned [`ScanReceipt`].
    fn record_scanned_from(&mut self, after_block: u64) {
        self.scanned_from = Some(
            self.scanned_from
                .map_or(after_block, |lowest| lowest.min(after_block)),
        );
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
                // Detail ONLY: the base row was named by the commit fold's
                // creation door, so this write can never mint a second base
                // row, and the id the cursor names is the door's own answer.
                // The write is idempotent (ON CONFLICT DO UPDATE), which is
                // also what a retry after a rolled-back chunk needs.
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
                let _ = movement;
                Err(AdapterError::Other(String::from(
                    "a V4 movement folds on the coordinator transaction connection through fold_subject_events",
                )))
            }
            V4EventPayload::Observed(_) => Ok(()),
        }
    }
}

impl V4PoolEvents<'_> {
    fn has_live_cursors(&self) -> Result<bool, AdapterError> {
        let cursors = self
            .db
            .pool_sync_cursors(self.exchange_id)
            .map_err(|error| {
                AdapterError::Other(format!("reading pool sync cursors failed: {error}"))
            })?;
        Ok(cursors.into_iter().any(|cursor| {
            matches!(
                cursor.state(),
                degenbot_db::sync::PoolSyncState::CatchingUp
                    | degenbot_db::sync::PoolSyncState::Ready
            )
        }))
    }

    fn scan_window_impl(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
        previous_boundary: Option<BlockCoordinate>,
        spool: &mut ScanSpool<V4EventPayload>,
    ) -> Result<Option<u64>, AdapterError> {
        self.pending_identities.clear();
        self.reconcile_candidates()?;
        let from_block = if after_block == 0 {
            0
        } else {
            after_block.saturating_add(1)
        };
        let through_block = through.block_number();
        if from_block > through_block {
            self.record_scanned_from(after_block);
            return Ok(Some(after_block));
        }
        let has_live = self.has_live_cursors()?;
        let floors = self.coverage_floors()?;
        let topics: Vec<B256> = if has_live {
            vec![
                degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC,
                degenbot_decoders::v4_modify_liquidity_decoder::V4_MODIFY_LIQUIDITY_TOPIC,
                degenbot_decoders::v4_swap_decoder::V4_SWAP_TOPIC,
            ]
        } else {
            vec![degenbot_decoders::pool_created_decoder::V4_INITIALIZE_TOPIC]
        };
        let topic_strings: Vec<String> = topics.iter().map(B256::to_string).collect();
        let addresses = vec![self.manager.to_checksum(None)];
        let manager = self.manager;
        let fee_denominator = self.fee_denominator;
        let identities = &self.identities;
        let fetcher = &self.fetcher;
        let mut window = WindowStream::new(from_block, through, previous_boundary);
        let mut callback_error: Option<AdapterError> = None;
        let mut spool_error: Option<String> = None;
        let stream_result = bridged_block_on(fetcher.stream_logs(
            from_block,
            through_block,
            Some(addresses),
            Some(vec![topic_strings]),
            |chunk| {
                let envelope = match window.accept_chunk(&chunk) {
                    Ok(envelope) => envelope,
                    Err(error) => {
                        callback_error = Some(error);
                        return ControlFlow::Break(());
                    }
                };
                spool.push_continuity(envelope, chunk.logs().len());
                for log in chunk.logs() {
                    if log.address() != manager {
                        continue;
                    }
                    if log.removed {
                        tracing::warn!(
                            manager = %manager,
                            block_number = log.block_number,
                            log_index = log.log_index,
                            "a V4 log was reported removed by a reorg; refusing the scanned window"
                        );
                        callback_error = Some(AdapterError::EventRangeUnavailable);
                        return ControlFlow::Break(());
                    }
                    let Some(topic0) = log.topics().first().copied() else {
                        continue;
                    };
                    let Some(kind) = V4ScannedKind::of(topic0) else {
                        continue;
                    };
                    if !has_live && !matches!(kind, V4ScannedKind::Initialize) {
                        continue;
                    }
                    let Some(position) = log_position(log) else {
                        callback_error = Some(missing_position(kind, log));
                        return ControlFlow::Break(());
                    };
                    let (block_number, log_index) = position;
                    match kind {
                        V4ScannedKind::Initialize => {
                            let Some(decoded) =
                                degenbot_decoders::pool_created_decoder::decode_v4_initialize_log(log)
                            else {
                                callback_error = Some(decode_failure("Initialize", position));
                                return ControlFlow::Break(());
                            };
                            let key = V4PoolKey {
                                currency0: decoded.currency0,
                                currency1: decoded.currency1,
                                fee: decoded.fee,
                                tick_spacing: decoded.tick_spacing,
                                hooks: decoded.hooks,
                            };
                            let pool_id = B256::from(decoded.pool_id);
                            let derived = degenbot_pools::v4_pool_id(&key);
                            if derived != pool_id {
                                callback_error = Some(AdapterError::Other(format!(
                                    "V4 Initialize at ({block_number}, {log_index}) states pool id {pool_id} but its key hashes to {derived}"
                                )));
                                return ControlFlow::Break(());
                            }
                            let row = V4PoolRowInput {
                                pool_hash: pool_hash_text(pool_id),
                                hooks: key.hooks,
                                currency0_address: key.currency0,
                                currency1_address: key.currency1,
                                fee: i64::from(key.fee),
                                tick_spacing: i64::from(key.tick_spacing),
                            };
                            let (subject, identity, row_exists) =
                                if let Some(identity) = identities.get(&pool_id) {
                                    (
                                        SpoolSubjectKey::ManagedPool {
                                            id: identity.managed_pool_id(),
                                        },
                                        identity.clone(),
                                        true,
                                    )
                                } else {
                                    (
                                        SpoolSubjectKey::V4Candidate {
                                            pool_hash: pool_hash_text(pool_id),
                                        },
                                        V4ReadIdentity::new(0, manager, key.clone(), pool_id),
                                        false,
                                    )
                                };
                            let record = SpoolRecord {
                                subject,
                                block_number,
                                log_index,
                                is_discovery: true,
                                payload: V4EventPayload::Creation(Box::new(V4Creation {
                                    manager,
                                    row,
                                    fee_denominator,
                                    row_exists,
                                    identity,
                                })),
                            };
                            if let Err(error) = spool.push(record) {
                                spool_error = Some(error);
                                return ControlFlow::Break(());
                            }
                        }
                        V4ScannedKind::ModifyLiquidity => {
                            let Some(decoded) = degenbot_decoders::v4_modify_liquidity_decoder::decode_v4_modify_liquidity_log(log) else {
                                callback_error = Some(decode_failure("ModifyLiquidity", position));
                                return ControlFlow::Break(());
                            };
                            let Some(identity) = identities.get(&B256::from(decoded.pool_id)) else {
                                continue;
                            };
                            let managed_pool_id = identity.managed_pool_id();
                            let payload = if floors.contains_key(&managed_pool_id) {
                                if let Err(error) = V4PoolEvents::validate_bounds(
                                    identity.key().tick_spacing,
                                    decoded.tick_lower,
                                    decoded.tick_upper,
                                ) {
                                    callback_error = Some(error);
                                    return ControlFlow::Break(());
                                }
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
                            let record = SpoolRecord {
                                subject: SpoolSubjectKey::ManagedPool { id: managed_pool_id },
                                block_number,
                                log_index,
                                is_discovery: false,
                                payload,
                            };
                            if let Err(error) = spool.push(record) {
                                spool_error = Some(error);
                                return ControlFlow::Break(());
                            }
                        }
                        V4ScannedKind::Swap => {
                            let Some(decoded) = degenbot_decoders::v4_swap_decoder::decode_v4_swap_log(log) else {
                                callback_error = Some(decode_failure("Swap", position));
                                return ControlFlow::Break(());
                            };
                            let Some(identity) = identities.get(&B256::from(decoded.pool_id)) else {
                                continue;
                            };
                            let record = SpoolRecord {
                                subject: SpoolSubjectKey::ManagedPool {
                                    id: identity.managed_pool_id(),
                                },
                                block_number,
                                log_index,
                                is_discovery: false,
                                payload: V4EventPayload::Observed(V4Observed {
                                    managed_pool_id: identity.managed_pool_id(),
                                    kind: V4ObservedKind::Swap,
                                    block_number,
                                    log_index,
                                }),
                            };
                            if let Err(error) = spool.push(record) {
                                spool_error = Some(error);
                                return ControlFlow::Break(());
                            }
                        }
                    }
                }
                ControlFlow::Continue(())
            },
        ));
        if let Some(error) = spool_error {
            return Err(AdapterError::Other(error));
        }
        if let Some(error) = callback_error {
            return Err(error);
        }
        stream_result.map_err(|error| {
            if let ProviderError::InvalidResponse { message } = &error {
                if message.contains("carries no block number")
                    || message.contains("carries no log index")
                {
                    return AdapterError::Other(format!(
                        "a matching V4 log (Initialize/ModifyLiquidity/Swap) states no complete position (blockNumber/logIndex missing): {message}"
                    ));
                }
            }
            classify_scan(&error)
        })?;
        window.finish()?;
        self.record_scanned_from(after_block);
        Ok(Some(after_block))
    }

    fn fold_discovery_impl(
        &mut self,
        candidate: &SpoolSubjectKey,
        payload: &V4EventPayload,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<PoolSubject, AdapterError> {
        let SpoolSubjectKey::V4Candidate { pool_hash } = candidate else {
            return Err(AdapterError::Other(format!(
                "V4 discovery fold received a non-V4 candidate {candidate:?}"
            )));
        };
        let V4EventPayload::Creation(creation) = payload else {
            return Err(AdapterError::Other(String::from(
                "V4 discovery fold received a non-creation payload",
            )));
        };
        let manager = self.manager.to_checksum(None);
        let (managed_pool_id, _created) =
            degenbot_db::sync::pool_sync_family::find_or_create_v4_managed_pool(
                tx.connection(),
                self.chain_id,
                &manager,
                pool_hash,
            )
            .map_err(|error| {
                AdapterError::Other(format!("naming the V4 managed pool failed: {error}"))
            })?;
        if let (Some(key), Ok(pool_id)) = (key_from_row(&creation.row), pool_hash.parse::<B256>()) {
            self.pending_identities.insert(
                pool_id,
                V4ReadIdentity::new(managed_pool_id, self.manager, key, pool_id),
            );
        }
        Ok(PoolSubject::ManagedPool {
            id: managed_pool_id,
        })
    }

    fn fold_subject_events_impl(
        &mut self,
        subject: PoolSubject,
        events: &[PoolSyncEvent<V4EventPayload>],
        floor_block: Option<u64>,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<(), AdapterError> {
        let PoolSubject::ManagedPool {
            id: managed_pool_id,
        } = subject
        else {
            return Err(AdapterError::Other(format!(
                "a V4 fold serves managed pools; {subject:?} is not one"
            )));
        };
        let mut map_state: Option<(LiquidityMap, Option<BlockLog>)> = None;
        for event in events {
            match event.payload() {
                V4EventPayload::Creation(creation) => {
                    degenbot_db::sync::pool_sync_family::upsert_v4_pool_detail(
                        tx.connection(),
                        managed_pool_id,
                        self.chain_id,
                        creation.fee_denominator,
                        &creation.row,
                    )
                    .map_err(|error| {
                        AdapterError::Other(format!(
                            "the V4 creation detail write refused: {error}"
                        ))
                    })?;
                }
                V4EventPayload::Liquidity(movement) => {
                    if movement.managed_pool_id != managed_pool_id {
                        return Err(AdapterError::Other(format!(
                            "managed pool {managed_pool_id}'s fold received a movement for {}",
                            movement.managed_pool_id
                        )));
                    }
                    if map_state.is_none() {
                        let Some(identity) = self
                            .identities
                            .values()
                            .find(|identity| identity.managed_pool_id() == managed_pool_id)
                            .cloned()
                        else {
                            return Err(AdapterError::Other(format!(
                                "managed pool {managed_pool_id} has no V4 identity to fold against"
                            )));
                        };
                        let floor = floor_block.unwrap_or(0);
                        let marker = tx.v4_liquidity_marker(managed_pool_id).map_err(|error| {
                            AdapterError::Other(format!(
                                "reading managed pool {managed_pool_id}'s committed marker failed: {error}"
                            ))
                        })?;
                        let tick_data =
                            tx.v4_liquidity_map(managed_pool_id, floor).map_err(|error| {
                                AdapterError::Other(format!(
                                    "reading managed pool {managed_pool_id}'s committed V4 map failed: {error}"
                                ))
                            })?;
                        map_state = Some((
                            LiquidityMap::restored(
                                identity.key().tick_spacing,
                                tick_data,
                                Some(end_of_block(floor)),
                            ),
                            marker,
                        ));
                    }
                    let Some((map, expected_marker)) = map_state.as_mut() else {
                        unreachable!("map state was just loaded");
                    };
                    let stored = tx.v4_liquidity_marker(managed_pool_id).map_err(|error| {
                        AdapterError::Other(format!(
                            "re-reading managed pool {managed_pool_id}'s marker failed: {error}"
                        ))
                    })?;
                    if stored != *expected_marker {
                        return Err(AdapterError::Other(format!(
                            "managed pool {managed_pool_id}'s family rows moved under the scan: expected marker {expected_marker:?}, transaction holds {stored:?}"
                        )));
                    }
                    map.apply_canonical(&movement.delta, Feeder::Historical)
                        .map_err(|refusal| {
                            AdapterError::Other(format!(
                                "the V4 tick map of managed pool {managed_pool_id} refused the movement at ({}, {}): {refusal}",
                                event.block_number(),
                                event.log_index()
                            ))
                        })?;
                    let write = V4PoolEvents::write_set(map, managed_pool_id, &movement.delta);
                    degenbot_db::sync::pool_sync_family::apply_v4_liquidity_delta(
                        tx.connection(),
                        &write,
                    )
                    .map_err(|error| {
                        AdapterError::Other(format!("the V4 delta write refused: {error}"))
                    })?;
                    *expected_marker = write.last_event;
                }
                V4EventPayload::Observed(_) => {}
            }
        }
        Ok(())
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
        let mut spool = ScanSpool::acquire(self.exchange_id);
        let Some(scanned_from) = self.scan_window_impl(after_block, through, None, &mut spool)?
        else {
            unreachable!("the production V4 scan always writes its window spool");
        };
        let mut events = Vec::new();
        for key in spool.subjects_ordered() {
            let Some(subject) = key.known_subject() else {
                return Err(AdapterError::Other(format!(
                    "the V4 scan deferred discovery candidate {key:?}; the coordinator fold names it inside the commit transaction"
                )));
            };
            for record in spool
                .take_subject_records(&key)
                .map_err(AdapterError::Other)?
            {
                let mut event = PoolSyncEvent::new(
                    subject,
                    record.block_number,
                    record.log_index,
                    record.payload,
                );
                if record.is_discovery {
                    event = event.with_discovery(subject);
                }
                events.push(event);
            }
        }
        events.sort_by_key(|event| (event.block_number(), event.log_index()));
        Ok(ScanReceipt::new(events, Some(scanned_from)))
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

    fn scan_window(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
        previous_boundary: Option<BlockCoordinate>,
        spool: &mut ScanSpool<Self::Event>,
    ) -> Result<Option<u64>, AdapterError> {
        self.scan_window_impl(after_block, through, previous_boundary, spool)
    }

    fn fold_discovery(
        &mut self,
        candidate: &SpoolSubjectKey,
        payload: &Self::Event,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<PoolSubject, AdapterError> {
        self.fold_discovery_impl(candidate, payload, tx)
    }

    fn fold_subject_events(
        &mut self,
        subject: PoolSubject,
        events: &[PoolSyncEvent<Self::Event>],
        floor_block: Option<u64>,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<(), AdapterError> {
        self.fold_subject_events_impl(subject, events, floor_block, tx)
    }

    fn fold_committed(&mut self) {
        let pending = std::mem::take(&mut self.pending_identities);
        self.identities.extend(pending);
    }

    fn fold_aborted(&mut self) {
        self.pending_identities.clear();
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

fn encode_identity(out: &mut SpoolEncoder, identity: &V4ReadIdentity) {
    out.i64(identity.managed_pool_id());
    out.address(identity.manager());
    let key = identity.key();
    out.address(key.currency0);
    out.address(key.currency1);
    out.u64(u64::from(key.fee));
    out.i32(key.tick_spacing);
    out.address(key.hooks);
    out.b256(identity.pool_id());
}

fn decode_identity(input: &mut SpoolDecoder<'_>) -> Result<V4ReadIdentity, String> {
    let managed_pool_id = input.i64()?;
    let manager = input.address()?;
    let currency0 = input.address()?;
    let currency1 = input.address()?;
    let fee =
        u32::try_from(input.u64()?).map_err(|_| String::from("V4 spool fee does not fit u32"))?;
    let tick_spacing = input.i32()?;
    let hooks = input.address()?;
    let pool_id = input.b256()?;
    Ok(V4ReadIdentity::new(
        managed_pool_id,
        manager,
        V4PoolKey {
            currency0,
            currency1,
            fee,
            tick_spacing,
            hooks,
        },
        pool_id,
    ))
}

impl ScanSpoolCodec for V4EventPayload {
    fn encode(&self) -> Vec<u8> {
        let mut out = SpoolEncoder::new();
        match self {
            Self::Creation(creation) => {
                out.u8(0);
                out.address(creation.manager);
                out.str(&creation.row.pool_hash);
                out.address(creation.row.hooks);
                out.address(creation.row.currency0_address);
                out.address(creation.row.currency1_address);
                out.i64(creation.row.fee);
                out.i64(creation.row.tick_spacing);
                out.i64(creation.fee_denominator);
                out.bool(creation.row_exists);
                encode_identity(&mut out, &creation.identity);
            }
            Self::Liquidity(movement) => {
                out.u8(1);
                out.i64(movement.managed_pool_id);
                encode_liquidity_delta(&mut out, &movement.delta);
            }
            Self::Observed(observed) => {
                out.u8(2);
                out.i64(observed.managed_pool_id);
                out.u8(match observed.kind {
                    V4ObservedKind::Swap => 0,
                    V4ObservedKind::PendingPoolMovement => 1,
                    V4ObservedKind::EmptyMovement => 2,
                });
                out.u64(observed.block_number);
                out.u64(observed.log_index);
            }
        }
        out.finish()
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut input = SpoolDecoder::new(bytes);
        let payload = match input.u8()? {
            0 => {
                let manager = input.address()?;
                let pool_hash = input.str()?;
                let hooks = input.address()?;
                let currency0_address = input.address()?;
                let currency1_address = input.address()?;
                let fee = input.i64()?;
                let tick_spacing = input.i64()?;
                let fee_denominator = input.i64()?;
                let row_exists = input.bool()?;
                let identity = decode_identity(&mut input)?;
                Self::Creation(Box::new(V4Creation {
                    manager,
                    row: V4PoolRowInput {
                        pool_hash,
                        hooks,
                        currency0_address,
                        currency1_address,
                        fee,
                        tick_spacing,
                    },
                    fee_denominator,
                    row_exists,
                    identity,
                }))
            }
            1 => {
                let managed_pool_id = input.i64()?;
                let delta = decode_liquidity_delta(&mut input)?;
                Self::Liquidity(V4LiquidityMovement {
                    managed_pool_id,
                    delta,
                })
            }
            2 => {
                let managed_pool_id = input.i64()?;
                let kind = match input.u8()? {
                    0 => V4ObservedKind::Swap,
                    1 => V4ObservedKind::PendingPoolMovement,
                    2 => V4ObservedKind::EmptyMovement,
                    other => return Err(format!("unknown V4 observed kind {other}")),
                };
                let block_number = input.u64()?;
                let log_index = input.u64()?;
                Self::Observed(V4Observed {
                    managed_pool_id,
                    kind,
                    block_number,
                    log_index,
                })
            }
            other => return Err(format!("unknown V4 event payload tag {other}")),
        };
        input.finish()?;
        Ok(payload)
    }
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
