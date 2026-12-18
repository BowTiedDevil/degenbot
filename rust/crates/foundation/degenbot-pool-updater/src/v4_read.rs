//! The V4 chain-READ half of the coordinator's snapshot batch (ADR-119
//! D2/D9): Slot0, active liquidity, the complete bitmap domain and every
//! initialized tick, read at ONE explicit [`BlockCoordinate`] pin and
//! verified against canonical hash evidence before anything can commit.
//!
//! The coordinator sequences a batch and the family write half
//! ([`crate::v4_batch`]) persists it inside the coordinator's transaction.
//! This module is the missing middle: it turns a pinned batch of managed
//! pools into [`SnapshotRead`]s, and refuses rather than returning reads it
//! cannot certify. Three refusals are structural, not advisory:
//!
//! - **The pin is the only read position.** A batch issues its reads through
//!   [`PinnedLane`], which refuses any subcall whose stated block differs
//!   from the batch pin — including the blockless `latest` lane. No V4
//!   storage read here can name a height the batch did not select (D2/D10).
//! - **The pin's hash is re-verified before the reads are returned.** The
//!   coordinator verifies the pin again before its own commit (D5/D7); this
//!   check is the adapter's own statement that the state it just read is
//!   still on the canonical branch at that height.
//! - **The pin's age is bounded.** A [`V4SnapshotReadPlan`] carries the batch
//!   size, the cadence and the pin-age budget; a pin older than the budget is
//!   refused before a single subcall is issued, so a batch can never read
//!   state the node's pruning window is about to drop (D2/D9).
//!
//! Identity, bitmap-domain and tick validation are NOT re-derived here: the
//! repository's one V4 snapshot reader
//! ([`degenbot_rpc::v4_tick_map_bootstrap::fetch_v4_snapshots`]) owns the
//! two-slot `extsload` for Slot0 + active liquidity, the spacing-bounded
//! bitmap word ledger, the initialized-tick slot reads, and the identity check
//! that a claimed pool id is the hash of its key. This module adds the pin and
//! the evidence around it.
//!
//! The event half of the adapter — decoding and applying V4 liquidity events
//! during catch-up — is a seam ([`V4EventHalf`]) the adapter is constructed
//! with, because sequencing an apply is the coordinator's and the record
//! slice's business, not the snapshot read's.

use std::collections::BTreeSet;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Mutex;

use alloy::primitives::{Address, Bytes, B256};
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_core::errors::{ProviderError, ProviderResult};
use degenbot_core::runtime::bridged_block_on;
use degenbot_db::sync::{BlockCoordinate, PoolSubject};
use degenbot_db::{ApplyLiquidityAtTick, BlockLog};
use degenbot_pools::{PoolTickCoverage, V4PoolKey};
use degenbot_rpc::abi::{ContractRead, V4Slot0};
use degenbot_rpc::chain_evidence::{resolve_anchor_at_for_chain, ChainEvidenceError};
use degenbot_rpc::liquidity_verifier::LiquidityMap;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_rpc::v4_tick_map_bootstrap::{
    fetch_v4_snapshots_with_progress, V4PoolSnapshot, V4PoolSnapshotSpec, V4SnapshotReadProgress,
};
use hashbrown::HashMap;
use rusqlite::Connection;

use crate::coordinator::{
    AdapterError, PoolSyncAdapter, PoolSyncEvent, ScanReceipt, SnapshotRead,
    DISCOVERY_LOOKBACK_BLOCKS,
};
use crate::progress;
use crate::scan_spool::{ScanSpool, ScanSpoolCodec, SpoolSubjectKey};
use crate::v4_batch::{persist_v4_snapshot, V4SnapshotWrite};
use degenbot_db::sync::PoolSyncTransaction;

/// The default pin-age budget, in blocks behind the head the batch selected.
///
/// A pin's lifetime is one batch (ADR-119 D2), so the budget is what keeps a
/// batch's reads inside the node's pruning window. It bounds ONE batch's age,
/// never a bootstrap's duration: a caller raises it to match its endpoint's
/// retained history and lowers it to shorten the window in which a batch's
/// reads can go stale.
pub const DEFAULT_PIN_AGE_BUDGET_BLOCKS: u64 = 1_024;

/// The JSON-RPC answer fragments a node states when the height it was asked for
/// is past its pruning window.
///
/// The coordinator already owns the typed verdict ([`AdapterError::PrunedState`]);
/// this table is the classification from a node's message back into it.
/// Deliberately narrow — every marker names STATE availability, so an ordinary
/// revert or a missing block is never read as pruning.
const PRUNED_STATE_MARKERS: [&str; 4] = [
    "missing trie node",
    "historical state",
    "state is not available",
    "state has been pruned",
];

/// Why a snapshot read plan was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReadPlanRefusal {
    /// A batch of zero pools names no read.
    #[error("a snapshot batch of zero pools cannot be read")]
    EmptyBatch,
    /// A zero cadence is not a schedule.
    #[error("a zero snapshot cadence names no schedule")]
    ZeroCadence,
    /// A zero budget would refuse every pin.
    #[error("a zero pin-age budget refuses every pin")]
    ZeroPinAgeBudget,
    /// A zero in-flight bound cannot schedule the subcalls.
    #[error("a zero in-flight bound cannot schedule snapshot subcalls")]
    ZeroInFlight,
    /// The cadence outlives the budget it has to fit inside.
    #[error(
        "a snapshot cadence of {cadence} blocks exceeds the {budget}-block pin-age budget: a pin would age out between batches"
    )]
    CadenceExceedsPinAgeBudget {
        /// The cadence the caller asked for.
        cadence: u64,
        /// The pin-age budget it must fit inside.
        budget: u64,
    },
}

/// How a V4 snapshot batch is sized, paced, and bounded in age.
///
/// The numbers are one decision rather than independent knobs: a batch reads
/// every pool it holds at a single pin (ADR-119 D2), so its width and the
/// cadence it runs at are both bounded by the age that pin may reach before the
/// node stops serving it. `cadence <= pin_age_budget` is refused at
/// construction — a schedule whose gap between pins exceeds the pin's own
/// lifetime cannot be honoured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4SnapshotReadPlan {
    batch_size: NonZeroUsize,
    cadence_blocks: NonZeroU64,
    pin_age_budget_blocks: NonZeroU64,
    max_in_flight: NonZeroUsize,
}

impl V4SnapshotReadPlan {
    /// A plan reading `batch_size` pools per pin at `max_in_flight` concurrent
    /// subcalls, paced at `cadence_blocks` and bounded to a
    /// `pin_age_budget_blocks`-block pin lifetime.
    ///
    /// # Errors
    ///
    /// [`ReadPlanRefusal`] for a zero width, cadence, budget, or in-flight
    /// bound, and [`ReadPlanRefusal::CadenceExceedsPinAgeBudget`] when the
    /// cadence is longer than the budget it has to fit inside.
    pub fn new(
        batch_size: usize,
        cadence_blocks: u64,
        pin_age_budget_blocks: u64,
        max_in_flight: usize,
    ) -> Result<Self, ReadPlanRefusal> {
        let batch_size = NonZeroUsize::new(batch_size).ok_or(ReadPlanRefusal::EmptyBatch)?;
        let cadence_blocks = NonZeroU64::new(cadence_blocks).ok_or(ReadPlanRefusal::ZeroCadence)?;
        let pin_age_budget_blocks =
            NonZeroU64::new(pin_age_budget_blocks).ok_or(ReadPlanRefusal::ZeroPinAgeBudget)?;
        let max_in_flight =
            NonZeroUsize::new(max_in_flight).ok_or(ReadPlanRefusal::ZeroInFlight)?;
        if cadence_blocks > pin_age_budget_blocks {
            return Err(ReadPlanRefusal::CadenceExceedsPinAgeBudget {
                cadence: cadence_blocks.get(),
                budget: pin_age_budget_blocks.get(),
            });
        }
        Ok(Self {
            batch_size,
            cadence_blocks,
            pin_age_budget_blocks,
            max_in_flight,
        })
    }

    /// A plan at the default pin-age budget, paced at one batch per block.
    ///
    /// # Errors
    ///
    /// [`ReadPlanRefusal`] for a zero width or in-flight bound.
    pub fn bounded(batch_size: usize, max_in_flight: usize) -> Result<Self, ReadPlanRefusal> {
        Self::new(batch_size, 1, DEFAULT_PIN_AGE_BUDGET_BLOCKS, max_in_flight)
    }

    /// The pools one pin may cover.
    #[must_use]
    pub const fn batch_size(&self) -> usize {
        self.batch_size.get()
    }

    /// The block gap the caller paces its batches at.
    #[must_use]
    pub const fn cadence_blocks(&self) -> u64 {
        self.cadence_blocks.get()
    }

    /// The oldest a pin may be, in blocks behind the selected head.
    #[must_use]
    pub const fn pin_age_budget_blocks(&self) -> u64 {
        self.pin_age_budget_blocks.get()
    }

    /// The concurrent-subcall bound one batch's reads are scheduled with.
    #[must_use]
    pub const fn max_in_flight(&self) -> NonZeroUsize {
        self.max_in_flight
    }

    /// Whether `pin` is still inside the budget at `head`.
    ///
    /// A pin ABOVE the head is not an age question — the coordinator
    /// classifies that coordinate as an orphaned branch (D7) — so the age
    /// saturates to zero here rather than wrapping.
    #[must_use]
    pub fn pin_within_budget(&self, pin: BlockCoordinate, head: BlockCoordinate) -> bool {
        head.block_number().saturating_sub(pin.block_number()) <= self.pin_age_budget_blocks.get()
    }
}

/// Why an adapter could not be built from the identity set it was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum V4ReadIdentityRefusal {
    /// One managed pool was given two read identities.
    #[error("managed pool {managed_pool_id} is named twice in one read identity set")]
    DuplicateIdentity {
        /// The `managed_pools.id` named twice.
        managed_pool_id: i64,
    },
}

/// One managed V4 pool's chain-read identity: which `PoolManager` owns its
/// storage, the immutable key its id was derived from, and that id.
///
/// The id travels with the identity instead of being re-derived silently: the
/// snapshot reader re-hashes the key and refuses a pool id that is not its
/// hash, so a row whose recorded hash disagrees with its key fails the batch
/// rather than being read as the wrong pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4ReadIdentity {
    managed_pool_id: i64,
    manager: Address,
    key: V4PoolKey,
    pool_id: B256,
}

impl V4ReadIdentity {
    /// The read identity of `managed_pool_id`: the `PoolManager` holding it,
    /// its immutable key, and the id that key must hash to.
    #[must_use]
    pub const fn new(
        managed_pool_id: i64,
        manager: Address,
        key: V4PoolKey,
        pool_id: B256,
    ) -> Self {
        Self {
            managed_pool_id,
            manager,
            key,
            pool_id,
        }
    }

    /// The `managed_pools.id` this identity reads.
    #[must_use]
    pub const fn managed_pool_id(&self) -> i64 {
        self.managed_pool_id
    }

    /// The `PoolManager` owning the pool's storage.
    #[must_use]
    pub const fn manager(&self) -> Address {
        self.manager
    }

    /// The pool's immutable key.
    #[must_use]
    pub const fn key(&self) -> &V4PoolKey {
        &self.key
    }

    /// The pool id the key must hash to.
    #[must_use]
    pub const fn pool_id(&self) -> B256 {
        self.pool_id
    }

    fn spec(&self) -> V4PoolSnapshotSpec {
        V4PoolSnapshotSpec {
            pool_manager: self.manager,
            pool_id: self.pool_id,
            pool_key: self.key.clone(),
        }
    }
}

/// One managed pool's complete snapshot read at one pin: Slot0, active
/// liquidity, the bitmap words the spacing-bounded domain answered, and every
/// initialized tick those words named.
///
/// Nothing here is committed state yet — the coordinator hands it to the family
/// write half only after its own pin and hash verification, and the family rows
/// and the cursor commit together (ADR-119 D2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4PinnedSnapshot {
    managed_pool_id: i64,
    pin: BlockCoordinate,
    snapshot: V4PoolSnapshot,
}

impl V4PinnedSnapshot {
    /// The pinned read of `managed_pool_id` at `pin`.
    #[must_use]
    pub const fn new(managed_pool_id: i64, pin: BlockCoordinate, snapshot: V4PoolSnapshot) -> Self {
        Self {
            managed_pool_id,
            pin,
            snapshot,
        }
    }

    /// The `managed_pools.id` this read belongs to.
    #[must_use]
    pub const fn managed_pool_id(&self) -> i64 {
        self.managed_pool_id
    }

    /// The coordinate every subcall of this read stated.
    #[must_use]
    pub const fn pin(&self) -> BlockCoordinate {
        self.pin
    }

    /// The decoded Slot0 word.
    #[must_use]
    pub const fn slot0(&self) -> &V4Slot0 {
        &self.snapshot.slot0
    }

    /// The pool's active liquidity at the pin.
    #[must_use]
    pub const fn active_liquidity(&self) -> u128 {
        self.snapshot.liquidity
    }

    /// The spacing-bounded bitmap domain the read answered.
    #[must_use]
    pub const fn liquidity_map(&self) -> &LiquidityMap {
        &self.snapshot.liquidity_map
    }

    /// How many nonzero bitmap words the domain answered.
    #[must_use]
    pub fn bitmap_words(&self) -> usize {
        self.snapshot.liquidity_map.bitmaps.len()
    }

    /// The initialized ticks, stamped with the pin they were read at.
    #[must_use]
    pub fn tick_data(&self) -> HashMap<i32, ApplyLiquidityAtTick> {
        let block = self.pin.block_number();
        self.snapshot
            .liquidity_map
            .ticks
            .iter()
            .map(|(tick, info)| {
                (
                    *tick,
                    ApplyLiquidityAtTick {
                        liquidity_net: info.liquidity_net,
                        liquidity_gross: info.liquidity_gross,
                        block,
                    },
                )
            })
            .collect()
    }

    /// The family write this read certifies: the complete map plus the
    /// end-of-pin marker, for [`crate::persist_v4_snapshot`] to persist inside
    /// the coordinator's transaction.
    #[must_use]
    pub fn write_set(&self) -> V4SnapshotWrite {
        V4SnapshotWrite::new(
            self.managed_pool_id,
            self.tick_data(),
            BlockLog {
                block: self.pin.block_number(),
                log_index: 0,
            },
        )
    }
}

/// The one block a snapshot batch reads at: a [`ContractRead`] that states the
/// batch pin on every subcall and refuses any other lane.
///
/// The refusal is the enforcement of ADR-119 D2/D10. A subcall that states
/// another height would read a different block's state into a snapshot
/// certified at this pin, and a subcall that states no height resolves at
/// whatever head the node serves — so both are refused before the transport is
/// asked, never corrected after the fact.
pub struct PinnedLane<'a> {
    provider: &'a AlloyProvider,
    pin: BlockCoordinate,
    stated: Mutex<Vec<Option<u64>>>,
}

impl<'a> PinnedLane<'a> {
    /// A read lane over `provider` pinned at `pin`.
    #[must_use]
    pub fn new(provider: &'a AlloyProvider, pin: BlockCoordinate) -> Self {
        Self {
            provider,
            pin,
            stated: Mutex::new(Vec::new()),
        }
    }

    /// The coordinate every subcall must state.
    #[must_use]
    pub const fn pin(&self) -> BlockCoordinate {
        self.pin
    }

    /// The height every subcall actually stated, in issue order.
    #[must_use]
    pub fn stated_heights(&self) -> Vec<Option<u64>> {
        self.stated
            .lock()
            .map_or_else(|_poisoned| Vec::new(), |stated| stated.clone())
    }
}

impl ContractRead for PinnedLane<'_> {
    async fn call(&self, to: Address, data: Bytes, block: Option<u64>) -> ProviderResult<Bytes> {
        if let Ok(mut stated) = self.stated.lock() {
            stated.push(block);
        }
        if block != Some(self.pin.block_number()) {
            let stated = block.map_or_else(
                || String::from("the blockless latest lane"),
                |number| format!("block {number}"),
            );
            return Err(ProviderError::InvalidParams {
                message: format!(
                    "a V4 snapshot subcall stated {stated}, not the batch pin {}",
                    self.pin
                ),
            });
        }
        ContractRead::call(self.provider, to, data, block).await
    }
}

/// The event half of a V4 sync adapter: the shared catch-up scan and one
/// event's family apply.
///
/// Decoding V4 liquidity events and turning them into write sets is the record
/// slice's work, not the snapshot read's, so the adapter takes it as a seam
/// instead of re-deriving it here. The coordinator sequences every apply
/// (ADR-119 D1/D4): this half reports what the scan saw and writes what it is
/// handed.
pub trait V4EventHalf {
    /// The decoded event payload a catch-up chunk applies.
    type Event;

    /// One shared scan of V4 events after `after_block` through `through`.
    ///
    /// # Errors
    ///
    /// [`AdapterError::EventRangeUnavailable`] when the node no longer serves
    /// the range (D9), or the read's own failure.
    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<Self::Event>, AdapterError>;

    /// The lowest block this half's scans have started at, or `None` before the
    /// first scan: the fact coverage is judged on. A half must state it — a
    /// family cannot silently default to "never scanned".
    fn scanned_from(&self) -> Option<u64>;

    /// Apply one sequenced event's family effect through the coordinator's
    /// transaction connection.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the family write refuses; the coordinator's
    /// transaction rolls the chunk back.
    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<Self::Event>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError>;

    /// The read identity of one managed pool this half can name, when it knows
    /// one.
    ///
    /// A pool an applied creation registered is named by the event half before
    /// the adapter's own identity set has heard of it, so the snapshot read asks
    /// here rather than refusing the batch that is meant to snapshot it. The
    /// default knows no pool: a family that supplies no discoveries needs
    /// nothing more.
    fn identity_for(&self, managed_pool_id: i64) -> Option<V4ReadIdentity> {
        let _ = managed_pool_id;
        None
    }

    /// Stream this window into the ephemeral spool (production V4 event half);
    /// the default returns `None` for legacy contract fakes.
    ///
    /// # Errors
    ///
    /// The scan's own refusals, including subchunk continuity.
    fn scan_window(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
        previous_boundary: Option<BlockCoordinate>,
        spool: &mut ScanSpool<Self::Event>,
    ) -> Result<Option<u64>, AdapterError> {
        let _ = (after_block, through, previous_boundary, spool);
        Ok(None)
    }

    /// Resolve a spooled V4 creation candidate inside the commit transaction.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the candidate is not a V4 discovery or the door
    /// refuses.
    fn fold_discovery(
        &mut self,
        candidate: &SpoolSubjectKey,
        payload: &Self::Event,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<PoolSubject, AdapterError> {
        let _ = (candidate, payload, tx);
        Err(AdapterError::Other(String::from(
            "this V4 event half has no deferred discovery naming",
        )))
    }

    /// Fold one managed pool's applied event run on the transaction connection.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the family write or fence refuses.
    fn fold_subject_events(
        &mut self,
        subject: PoolSubject,
        events: &[PoolSyncEvent<Self::Event>],
        floor_block: Option<u64>,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<(), AdapterError> {
        let _ = floor_block;
        for event in events {
            if event.subject() != subject {
                return Err(AdapterError::Other(format!(
                    "a V4 fold run for {subject:?} carried an event for {:?}",
                    event.subject()
                )));
            }
            self.apply_event(event, Some(tx.connection()))?;
        }
        Ok(())
    }

    /// Promote identities allocated by a committed fold; default no-op.
    fn fold_committed(&mut self) {}

    /// Discard identities allocated by an aborted fold; default no-op.
    fn fold_aborted(&mut self) {}
}

/// The V4 [`PoolSyncAdapter`]: pinned snapshot reads over
/// [`degenbot_rpc::v4_tick_map_bootstrap`], plus the injected event half.
///
/// Identity comes from the caller's [`V4ReadIdentity`] set (the `managed_pools`
/// rows and their `PoolManager`), never from a block tag: every read this
/// adapter issues is handed the coordinator's pin, and no method here accepts a
/// height of its own (ADR-119 D2).
pub struct V4ChainAdapter<E: V4EventHalf> {
    provider: AlloyProvider,
    chain_id: u64,
    plan: V4SnapshotReadPlan,
    identities: hashbrown::HashMap<i64, V4ReadIdentity>,
    events: E,
}

impl<E: V4EventHalf> V4ChainAdapter<E> {
    /// An adapter over `provider` for `chain_id`, reading batches under `plan`
    /// with `identities` and the event half `events`.
    ///
    /// # Errors
    ///
    /// [`V4ReadIdentityRefusal::DuplicateIdentity`] when one managed pool is
    /// named twice.
    pub fn new(
        provider: AlloyProvider,
        chain_id: u64,
        plan: V4SnapshotReadPlan,
        identities: Vec<V4ReadIdentity>,
        events: E,
    ) -> Result<Self, V4ReadIdentityRefusal> {
        let mut by_id = hashbrown::HashMap::with_capacity(identities.len());
        for identity in identities {
            let id = identity.managed_pool_id();
            if by_id.insert(id, identity).is_some() {
                return Err(V4ReadIdentityRefusal::DuplicateIdentity {
                    managed_pool_id: id,
                });
            }
        }
        Ok(Self {
            provider,
            chain_id,
            plan,
            identities: by_id,
            events,
        })
    }

    /// The plan this adapter reads under.
    #[must_use]
    pub const fn plan(&self) -> &V4SnapshotReadPlan {
        &self.plan
    }

    /// The event half.
    #[must_use]
    pub const fn events(&self) -> &E {
        &self.events
    }

    /// The event half, mutably (test scripting and family state).
    pub fn events_mut(&mut self) -> &mut E {
        &mut self.events
    }

    /// The current canonical head as one coordinate.
    fn head_coordinate(&self) -> Result<BlockCoordinate, AdapterError> {
        let number =
            bridged_block_on(self.provider.get_block_number()).map_err(|error| classify(&error))?;
        let anchor = bridged_block_on(resolve_anchor_at_for_chain(
            &self.provider,
            self.chain_id,
            number,
        ))
        .map_err(classify_evidence)?;
        self.accept_anchor(anchor)
    }

    /// Refuse an anchor that belongs to another chain than this adapter's.
    fn accept_anchor(&self, anchor: ChainAnchor) -> Result<BlockCoordinate, AdapterError> {
        if anchor.chain_id() != self.chain_id {
            return Err(AdapterError::Other(format!(
                "the node served block {} on chain {}, but this adapter reads chain {}",
                anchor.number(),
                anchor.chain_id(),
                self.chain_id
            )));
        }
        Ok(BlockCoordinate::new(anchor.number(), anchor.hash()))
    }

    /// The read identities a batch of subjects names, in subject order.
    /// Newly discovered identities are resolved once through the event half and
    /// cached here, so repeated snapshot batches never re-query the database for
    /// the same pool.
    fn batch_identities(
        &mut self,
        subjects: &[PoolSubject],
    ) -> Result<Vec<V4ReadIdentity>, AdapterError> {
        let mut seen: BTreeSet<i64> = BTreeSet::new();
        let mut identities = Vec::with_capacity(subjects.len());
        for subject in subjects {
            let PoolSubject::ManagedPool { id } = subject else {
                return Err(AdapterError::Other(format!(
                    "a V4 snapshot batch serves managed pools; {subject:?} is not one"
                )));
            };
            if !seen.insert(*id) {
                return Err(AdapterError::Other(format!(
                    "managed pool {id} is named twice in one snapshot batch"
                )));
            }
            let identity = match self.identities.get(id) {
                Some(identity) => identity.clone(),
                None => {
                    let resolved = self.events.identity_for(*id).ok_or_else(|| {
                        AdapterError::Other(format!(
                            "managed pool {id} has no V4 read identity in this adapter"
                        ))
                    })?;
                    self.identities.insert(*id, resolved.clone());
                    resolved
                }
            };
            identities.push(identity);
        }
        Ok(identities)
    }
}

impl<E: V4EventHalf> PoolSyncAdapter for V4ChainAdapter<E>
where
    E::Event: ScanSpoolCodec,
{
    type EventPayload = E::Event;
    type SnapshotPayload = V4PinnedSnapshot;

    fn scanned_from(&self) -> Option<u64> {
        self.events.scanned_from()
    }

    fn discovery_lookback_blocks(&self) -> u64 {
        DISCOVERY_LOOKBACK_BLOCKS
    }

    fn canonical_head(&mut self) -> Result<BlockCoordinate, AdapterError> {
        self.head_coordinate()
    }

    fn endpoint_chain_id(&mut self) -> Result<Option<u64>, AdapterError> {
        bridged_block_on(self.provider.get_chain_id())
            .map(Some)
            .map_err(|_| AdapterError::CanonicalUnavailable)
    }

    fn canonical_hash_at(&mut self, block_number: u64) -> Result<B256, AdapterError> {
        let hash = bridged_block_on(self.provider.get_block_hash_at(block_number))
            .map_err(|error| classify(&error))?;
        hash.ok_or_else(|| {
            AdapterError::Other(format!(
                "the node states no canonical header at block {block_number}"
            ))
        })
    }

    fn scan_events(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
    ) -> Result<ScanReceipt<Self::EventPayload>, AdapterError> {
        self.events.scan_events(after_block, through)
    }

    fn scan_window(
        &mut self,
        after_block: u64,
        through: BlockCoordinate,
        previous_boundary: Option<BlockCoordinate>,
        spool: &mut ScanSpool<Self::EventPayload>,
    ) -> Result<Option<u64>, AdapterError> {
        self.events
            .scan_window(after_block, through, previous_boundary, spool)
    }

    fn fold_discovery(
        &mut self,
        candidate: &SpoolSubjectKey,
        payload: &Self::EventPayload,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<PoolSubject, AdapterError> {
        self.events.fold_discovery(candidate, payload, tx)
    }

    fn fold_subject_events(
        &mut self,
        subject: PoolSubject,
        events: &[PoolSyncEvent<Self::EventPayload>],
        floor_block: Option<u64>,
        tx: &PoolSyncTransaction<'_>,
    ) -> Result<(), AdapterError> {
        self.events
            .fold_subject_events(subject, events, floor_block, tx)
    }

    fn fold_committed(&mut self) {
        self.events.fold_committed();
    }

    fn fold_aborted(&mut self) {
        self.events.fold_aborted();
    }

    fn read_snapshot(
        &mut self,
        pin: BlockCoordinate,
        subjects: &[PoolSubject],
    ) -> Result<Vec<SnapshotRead<V4PinnedSnapshot>>, AdapterError> {
        if subjects.is_empty() {
            return Ok(Vec::new());
        }
        if subjects.len() > self.plan.batch_size() {
            return Err(AdapterError::Other(format!(
                "a batch of {} pools exceeds this adapter's plan of {} pools per pin",
                subjects.len(),
                self.plan.batch_size()
            )));
        }
        // The pin's age is checked BEFORE any state read: a pin outside the
        // budget may be past the node's pruning window, and reading it would
        // spend a batch on state the commit could not keep (D2/D9).
        let head = self.head_coordinate()?;
        if !self.plan.pin_within_budget(pin, head) {
            return Err(AdapterError::Other(format!(
                "snapshot pin {pin} is more than the {}-block pin-age budget behind head {head}",
                self.plan.pin_age_budget_blocks()
            )));
        }
        let identities = self.batch_identities(subjects)?;
        let specs: Vec<V4PoolSnapshotSpec> = identities.iter().map(V4ReadIdentity::spec).collect();
        let snapshots = {
            let lane = PinnedLane::new(&self.provider, pin);
            let chain_id = i64::try_from(self.chain_id).unwrap_or(0);
            let pin_number = pin.block_number();
            let on_progress = |update: V4SnapshotReadProgress| {
                progress::snapshot_read(
                    chain_id,
                    pin_number,
                    update.stage.as_str(),
                    update.done,
                    update.total.unwrap_or(0),
                );
            };
            let read = bridged_block_on(fetch_v4_snapshots_with_progress(
                &lane,
                &specs,
                pin_number,
                self.plan.max_in_flight(),
                &on_progress,
            ))
            .map_err(|error| classify(&error))?;
            // Every subcall stated the pin, and there was at least one: a
            // snapshot read with no storage subcall would certify a map it
            // never read.
            let stated = lane.stated_heights();
            if stated.is_empty() {
                return Err(AdapterError::Other(format!(
                    "the V4 snapshot read at {pin} issued no storage subcall"
                )));
            }
            if let Some(other) = stated
                .iter()
                .find(|height| **height != Some(pin.block_number()))
            {
                return Err(AdapterError::Other(format!(
                    "a V4 snapshot subcall stated {other:?} instead of the batch pin {pin}"
                )));
            }
            read
        };
        if snapshots.len() != identities.len() {
            return Err(AdapterError::Other(format!(
                "the V4 snapshot read answered {} of {} pools at {pin}",
                snapshots.len(),
                identities.len()
            )));
        }
        // The pin's hash is evidence, not an assertion (D7): the reads are
        // only worth returning while the block they were taken at is still the
        // canonical block at that height.
        let canonical = self.canonical_hash_at(pin.block_number())?;
        if canonical != pin.block_hash() {
            return Err(AdapterError::Other(format!(
                "snapshot pin {pin} is no longer canonical: block {} hashes to {canonical}",
                pin.block_number()
            )));
        }
        let mut reads = Vec::with_capacity(snapshots.len());
        for ((subject, identity), snapshot) in subjects.iter().zip(&identities).zip(snapshots) {
            if snapshot.pool_manager != identity.manager()
                || snapshot.pool_id != identity.pool_id()
                || snapshot.pool_key != *identity.key()
            {
                return Err(AdapterError::Other(format!(
                    "the V4 snapshot reader answered another identity than managed pool {} requested",
                    identity.managed_pool_id()
                )));
            }
            if snapshot.liquidity_map.coverage != PoolTickCoverage::Tracked {
                return Err(AdapterError::Other(format!(
                    "managed pool {} answered a {:?} tick map at {pin}; a snapshot must be complete",
                    identity.managed_pool_id(),
                    snapshot.liquidity_map.coverage
                )));
            }
            reads.push(SnapshotRead::new(
                *subject,
                pin,
                V4PinnedSnapshot::new(identity.managed_pool_id(), pin, snapshot),
            ));
        }
        Ok(reads)
    }

    fn persist_snapshot(
        &mut self,
        pin: BlockCoordinate,
        reads: &[SnapshotRead<V4PinnedSnapshot>],
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        let mut seen: BTreeSet<i64> = BTreeSet::new();
        for read in reads {
            if read.pin_used() != pin {
                return Err(AdapterError::Other(format!(
                    "a V4 snapshot read was taken at {} but the batch commits at {pin}",
                    read.pin_used()
                )));
            }
            if !seen.insert(read.payload().managed_pool_id()) {
                return Err(AdapterError::Other(format!(
                    "managed pool {} is delivered twice into one V4 commit",
                    read.payload().managed_pool_id()
                )));
            }
            persist_v4_snapshot(&read.payload().write_set(), family)?;
        }
        Ok(())
    }

    fn apply_event(
        &mut self,
        event: &PoolSyncEvent<Self::EventPayload>,
        family: Option<&Connection>,
    ) -> Result<(), AdapterError> {
        self.events.apply_event(event, family)
    }
}

/// Classify a provider failure: a state read past the node's pruning window is
/// [`AdapterError::PrunedState`], everything else keeps its own text.
fn classify(error: &ProviderError) -> AdapterError {
    let text = error.to_string().to_ascii_lowercase();
    if PRUNED_STATE_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
    {
        return AdapterError::PrunedState;
    }
    AdapterError::Other(format!("V4 snapshot read failed: {error}"))
}

fn classify_evidence(error: ChainEvidenceError) -> AdapterError {
    match error {
        ChainEvidenceError::Provider(error) => classify(&error),
        other => AdapterError::Other(format!(
            "the node could not state a canonical head: {other}"
        )),
    }
}
