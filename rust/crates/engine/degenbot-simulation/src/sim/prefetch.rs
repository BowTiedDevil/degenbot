//! The storage-slot prewarm into the per-anchor [`StorageMemo`]: the
//! path-derived set PLUS the capture-learned complement, in ONE batch.
//!
//! The steady-state cold cost is a *serial* chain: each storage slot a
//! settlement frame touches is a separate `eth_getStorageAt` round trip, and the
//! frame cannot proceed to the next slot until the previous answer arrives.
//!
//! But a candidate's PATH names its pools before the simulation starts
//! (`PathInfo` → pool addresses + family, token identities, the V4 pool id), and
//! the executor's fixed slots come from the batch's own context. So the subset
//! of slots the frame is *guaranteed* to read is computable upfront — and one
//! JSON-RPC batch
//! ([`AlloyProvider::get_storage_batch_at`]) reads all of it in ONE round trip
//! instead of one per slot. Seeded into the anchor's memo before the fan-out
//! runs, the frame's dependency chain finds the entries memoized.
//!
//! # Where the values come from (the node, never the engine)
//!
//! Every prefetch read pins the SAME anchor the RPC fallback pins (dispatch's
//! solve [`ReadAnchor`]), takes its transport identifier from
//! [`ReadAnchor::block_id`] — a hash-pinned EIP-1898 read for an identified
//! anchor, an explicit height only for an unresolved one — and seeds the memo
//! the fallback itself feeds. A seeded entry is therefore indistinguishable
//! from one the fallback learned: the node's full word at the anchor, no
//! engine-projection masking. That is the whole reason this lane reads the
//! node — an engine-carried word has its untracked bits zeroed, and serving it
//! reverts. The batch's members are the serial reads' own params, so the
//! prewarm and the fallback fetch one answer shape.
//!
//! # Coverage, and what it deliberately does not cover
//!
//! Derived from the path ([`FamilySlotLayout::PRODUCTION`] + [`PrefetchFacts`]):
//!
//! | Family | Slots | Why derivable |
//! |---|---|---|
//! | V2 hop | `token0`, `token1`, `reserves` | fixed layout per pool address |
//! | V3 hop | `slot0`, `liquidity` | fixed layout per pool address |
//! | V4 hop | `S_state+0` (`slot0`), `S_state+3` (`liquidity`) | `S_state = keccak256(poolId, 6)`, pool id in the path |
//! | V2/V3 hop holding WETH | that pool's WETH `balanceOf` | WETH9's mapping base is a constant |
//! | executor | WETH `balanceOf(executor)`, PoolManager ERC6909 balances | fixed slots + addresses from the batch context |
//!
//! What the path cannot derive, HISTORY can. The bundle capture records the
//! exact `(address, slot)` set every settled candidate touched, so
//! [`HotSlotStore`](super::hot_slots::HotSlotStore) keeps a per-session,
//! bounded, decaying hot set; the prewarm reads the learned slots under the
//! addresses the batch's paths NAME ([`path_prefetch_addresses`]) and unions
//! them with the derivation. That covers the arbitrary ERC20 `balanceOf` bases
//! (the mapping base is the token's own layout — the word lives at the TOKEN's
//! address, which the path names) and per-pool drift (a tick word a recent
//! candidate read). The union is ONE batch: [`prewarm_plan`] dedups the
//! complement against the derivation before anything is dispatched, so the two
//! lanes never pay two round trips.
//!
//! Still NOT covered: a slot under an address no path names (a learned slot
//! there is unscoped speculation), a pool that has never been captured at this
//! session, and a hook no quote has learned yet. Those forward, one round trip
//! each.
//!
//! # The learned hook sets
//!
//! A hooked V4 pool is the one hop whose read set the path cannot even bound:
//! the hook's storage is arbitrary bytecode's business, and only the
//! PoolManager words the same frame reads are derivable. The black-box quoter
//! learns that set ([`HookSlotStore`]), and it joins this batch as
//! [`LearnedSets::hooks`] — attributed at the HOOK's own address, which the
//! pool key names. A hook's first quote therefore pays its cold reads once and
//! every later re-quote at any anchor finds them in the one batch.
//!
//! # The degrade contract
//!
//! A prefetch failure — no ambient runtime (the same precondition the blocking
//! read adapter needs) or an RPC error — NEVER fails the fan-out: the lane
//! returns a report with the reason and leaves the memo untouched, so the frame
//! runs the un-prefetched path exactly as it did before this lane existed.
//! A memo that already holds every derived slot dispatches nothing.
//!
//! # Staleness
//!
//! Entries are anchor-scoped by construction: the caller seeds the memo
//! [`StorageMemoCache::for_anchor`](super::StorageMemoCache::for_anchor) handed
//! it and reads pin the same anchor. A fan-out at the next anchor gets a fresh
//! memo (the cache retires the old one), so a prefetch at N can never serve
//! N+1.
//!
//! A learned slot is an IDENTITY, never a value: the store's decay window bounds
//! how old a prediction may be, and every predicted slot is still READ from the
//! node at the fan-out's anchor. A prediction that has drifted therefore costs
//! one wasted batch member, never a wrong read.

use std::future::Future;

use crate::sim::evm2::hook_slots::HookSlotStore;
use alloy::primitives::{Address, B256, U256};
use degenbot_core::diag;
use degenbot_execution::{HopInfo, PathInfo};
use degenbot_executor::{mapping_slot, WETH9_BALANCE_OF_SLOT};
use degenbot_pools::{
    v4_liquidity_slot, v4_pool_state_base_slot, v4_slot0_slot, V2_RESERVES_SLOT, V2_TOKEN0_SLOT,
    V2_TOKEN1_SLOT, V3_LIQUIDITY_SLOT, V3_SLOT0_SLOT,
};
use degenbot_rpc::provider::AlloyProvider;

use super::hot_slots::HotSlotStore;
use super::state_override::SettlementWarmup;
use super::storage_memo::{ReadAnchor, StorageMemo};

/// The most slots one prefetch batch may carry. A batch is ONE round trip, so
/// this is a transport-payload bound, not a latency bound. A
/// `MAX_SIMULATE_CONCURRENT` fan-out over a few hops × three slots can consume
/// most of the bound (50 three-hop candidates derive 450), and the
/// capture-learned complement plus hook sets truncate at the cap; slots past
/// the cap are dropped from the batch and read through the per-slot fallback.
pub const MAX_PREFETCH_SLOTS: usize = 512;

/// A V2 (or V2-fork) pair's storage indices, as the pair contract declares
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V2SlotIndices {
    /// `address public token0`.
    pub token0: u64,
    /// `address public token1`.
    pub token1: u64,
    /// The packed `reserve0 | reserve1 | blockTimestampLast` word.
    pub reserves: u64,
}

/// A V3 (canonical Uniswap layout) pool's storage indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V3SlotIndices {
    /// The packed `slot0` word (`sqrtPriceX96 | tick | ...`).
    pub slot0: u64,
    /// The active `liquidity` word.
    pub liquidity: u64,
}

/// The per-family slot indices a prefetch derives from a path.
///
/// Fork pools differ (a PancakeSwap V3 pool carries `liquidity` at 5, not 4),
/// so the table is explicitly the caller's statement of which layout its pools
/// actually use. [`FamilySlotLayout::PRODUCTION`] is the canonical
/// Uniswap-family mainnet table: V2 `token0`/`token1`/`reserves` at 6/7/8
/// (verified against a live canonical pair — `factory` at 5, then the two token
/// identities, then the packed reserves word), V3 `slot0`/`liquidity` at 0/4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FamilySlotLayout {
    /// The V2-family indices.
    pub v2: V2SlotIndices,
    /// The V3-family indices.
    pub v3: V3SlotIndices,
}

impl FamilySlotLayout {
    /// The canonical Uniswap-family mainnet layout (see the type docs).
    pub const PRODUCTION: Self = Self {
        v2: V2SlotIndices {
            token0: V2_TOKEN0_SLOT,
            token1: V2_TOKEN1_SLOT,
            reserves: V2_RESERVES_SLOT,
        },
        v3: V3SlotIndices {
            slot0: V3_SLOT0_SLOT,
            liquidity: V3_LIQUIDITY_SLOT,
        },
    };
}

impl Default for FamilySlotLayout {
    fn default() -> Self {
        Self::PRODUCTION
    }
}

/// The non-path facts a prefetch needs: the settlement slots every
/// `execute()` touches, plus the WETH9 address whose `balanceOf` mapping base
/// is a known constant (so a pool's own WETH balance is derivable too).
///
/// The addresses say WHERE each warmup slot lives (the slot values alone do
/// not carry their account). A deployment that declares no settlement identity
/// (a foreign contract with no WETH / PoolManager) carries `None`: the
/// path-derived pool words still derive, and only the settlement-side words are
/// skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefetchFacts {
    /// The settlement warmup the deployment declares (WETH + PoolManager
    /// identities and the slots its contract touches).
    pub settlement: Option<SettlementWarmup>,
}

impl PrefetchFacts {
    /// The executor-side `(address, slot)` pairs: the WETH `balanceOf(executor)`
    /// word, plus the PoolManager ERC6909 balance words.
    #[must_use]
    pub fn slots(&self) -> Vec<(Address, U256)> {
        let Some(settlement) = self.settlement else {
            return Vec::new();
        };
        let warmup_slots = settlement.slots();
        let mut slots = vec![(settlement.weth_address(), warmup_slots.weth_balance)];
        if let Some(pool_manager) = settlement.pool_manager_address() {
            slots.push((pool_manager, warmup_slots.erc6909_weth));
            slots.push((pool_manager, warmup_slots.erc6909_native));
        }
        slots
    }

    /// The WETH9 `balanceOf(holder)` slot — `keccak256(holder ‖ balanceOf)`.
    ///
    /// A V2/V3 pool measures its own token balances on every swap (the V2
    /// K-check, the V3 pre-swap balance), so a pool that holds WETH reads this
    /// word; WETH9's mapping base is a constant, which is what makes it
    /// derivable where an arbitrary ERC20's is not.
    #[must_use]
    pub fn weth_balance_slot(&self, holder: Address) -> U256 {
        mapping_slot(
            U256::from(WETH9_BALANCE_OF_SLOT),
            U256::from_be_bytes(holder.into_word().0),
        )
    }
}

/// Why a prefetch did not seed — the degrade paths, surfaced rather than
/// swallowed so an operator can tell a cold lane from a broken one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefetchSkip {
    /// No ambient multi-threaded tokio runtime: the same precondition the
    /// blocking read adapter needs, so the fan-out cannot read at all here.
    NoRuntime,
    /// The batch read failed; the memo keeps whatever it already held and the
    /// frame forwards slot by slot.
    RpcFailed,
    /// The memo belongs to a different read anchor than the prefetch: seeding
    /// it would put one block's values into another block's memo scope.
    AnchorMismatch,
}

/// What one prefetch did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefetchReport {
    /// The distinct `(address, slot)` pairs the path derivation produced.
    pub derived: usize,
    /// The capture-learned pairs the plan added beyond the derivation (the
    /// hot set's complement, already deduped against it).
    pub learned: usize,
    /// The learned hook-slot pairs the plan added (ADR-090's per-hook sets,
    /// already deduped against the derivation and the hot complement).
    pub hook: usize,
    /// The subset of the plan the memo did not already hold (the batch's
    /// member count).
    pub requested: usize,
    /// The entries actually seeded.
    pub seeded: usize,
    /// The degrade reason, if the lane backed off.
    pub skipped: Option<PrefetchSkip>,
}

impl PrefetchReport {
    /// Whether the lane backed off (the fan-out runs the un-prefetched path).
    #[must_use]
    pub fn deferred(&self) -> bool {
        self.skipped.is_some()
    }
}

impl PrefetchSkip {
    /// The closed label the skip-reason counter carries (the census's
    /// `degenbot.prefetch.skipped{reason}` value set).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::NoRuntime => "no_runtime",
            Self::RpcFailed => "rpc_failed",
            Self::AnchorMismatch => "anchor_mismatch",
        }
    }
}

/// The distinct `(address, slot)` pairs a prefetch can compute from the paths
/// BEFORE the simulation runs, in first-touch order (deterministic for a given
/// batch).
///
/// One entry per pool-state word the frame is guaranteed to read, plus the
/// executor's fixed slots. Duplicates (two candidates sharing a pool) appear
/// once.
#[must_use]
pub fn path_prefetch_slots<'a>(
    paths: impl IntoIterator<Item = &'a PathInfo>,
    layout: &FamilySlotLayout,
    facts: &PrefetchFacts,
) -> Vec<(Address, U256)> {
    let mut slots: Vec<(Address, U256)> = Vec::new();
    let mut seen: std::collections::HashSet<(Address, U256)> = std::collections::HashSet::new();
    for path in paths {
        for hop in &path.hops {
            match hop {
                HopInfo::V2(v2) => {
                    for index in [layout.v2.token0, layout.v2.token1, layout.v2.reserves] {
                        let entry = (v2.pool_address, U256::from(index));
                        if slots.len() < MAX_PREFETCH_SLOTS && seen.insert(entry) {
                            slots.push(entry);
                        }
                    }
                    if let Some(weth) = holds_weth(&[v2.token0_address, v2.token1_address], facts) {
                        let entry = (weth, facts.weth_balance_slot(v2.pool_address));
                        if slots.len() < MAX_PREFETCH_SLOTS && seen.insert(entry) {
                            slots.push(entry);
                        }
                    }
                }
                HopInfo::V3(v3) => {
                    for index in [layout.v3.slot0, layout.v3.liquidity] {
                        let entry = (v3.pool_address, U256::from(index));
                        if slots.len() < MAX_PREFETCH_SLOTS && seen.insert(entry) {
                            slots.push(entry);
                        }
                    }
                    if let Some(weth) = holds_weth(&[v3.token0_address, v3.token1_address], facts) {
                        let entry = (weth, facts.weth_balance_slot(v3.pool_address));
                        if slots.len() < MAX_PREFETCH_SLOTS && seen.insert(entry) {
                            slots.push(entry);
                        }
                    }
                }
                HopInfo::V4(v4) => {
                    // The V4 pool's state lives in the PoolManager singleton at
                    // `S_state = keccak256(abi.encode(poolId, _pools[6]))`; the
                    // path carries the pool id.
                    let Some(pool_id) = parse_pool_id(&v4.pool_id_hex) else {
                        continue;
                    };
                    let base = v4_pool_state_base_slot(pool_id);
                    for slot in [v4_slot0_slot(base), v4_liquidity_slot(base)] {
                        let entry = (v4.pool_manager_address, slot);
                        if slots.len() < MAX_PREFETCH_SLOTS && seen.insert(entry) {
                            slots.push(entry);
                        }
                    }
                }
            }
        }
    }
    for entry in facts.slots() {
        if slots.len() < MAX_PREFETCH_SLOTS && seen.insert(entry) {
            slots.push(entry);
        }
    }
    slots
}

/// The WETH9 address a pool's pair holds, if any — the precondition for the
/// pool's own WETH `balanceOf` word being derivable (see
/// [`PrefetchFacts::weth_balance_slot`]). `None` when the pair holds no WETH, or
/// when the deployment declares no WETH identity at all.
fn holds_weth(tokens: &[Address], facts: &PrefetchFacts) -> Option<Address> {
    let weth = facts.settlement?.weth_address();
    tokens.contains(&weth).then_some(weth)
}

/// The 32-byte V4 pool id behind a path hop's `0x`-prefixed hex, if it is
/// well-formed. A malformed id derives no slots (the frame's own read would
/// fail long before a prefetch could help).
///
/// The text is held to the workspace's one prefix rule
/// (`degenbot_core::hex_utils::strip_hex_prefix`): `alloy::hex::decode`
/// strips a prefix of its own, so stripping every repeat first read a
/// `0x0x…`-spelled id as the pool it resembles and prefetched another pool's
/// slots under this hop.
fn parse_pool_id(pool_id_hex: &str) -> Option<B256> {
    let body = degenbot_core::hex_utils::strip_hex_prefix(pool_id_hex).ok()?;
    let bytes = alloy::hex::decode(body).ok()?;
    let array: [u8; 32] = bytes.try_into().ok()?;
    Some(B256::from(array))
}

/// The addresses a batch's paths NAME — the scope the capture-learned
/// complement is read from.
///
/// Every address whose storage a candidate's frame can touch through the path:
/// each hop's pool, both sides of its pair (a pool's `balanceOf` word lives at
/// the TOKEN's address, not the pool's), the V4 PoolManager holding V4 pool
/// state, plus the executor-side addresses in `facts`. A learned slot under an
/// address no path names is deliberately out of scope: the batch carries only
/// reads its own pools and tokens can reach.
#[must_use]
pub fn path_prefetch_addresses<'a>(
    paths: impl IntoIterator<Item = &'a PathInfo>,
    facts: &PrefetchFacts,
) -> Vec<Address> {
    let mut addresses: Vec<Address> = Vec::new();
    let mut seen: std::collections::HashSet<Address> = std::collections::HashSet::new();
    for path in paths {
        for hop in &path.hops {
            match hop {
                HopInfo::V2(v2) => {
                    push_address(&mut addresses, &mut seen, v2.pool_address);
                    push_address(&mut addresses, &mut seen, v2.token0_address);
                    push_address(&mut addresses, &mut seen, v2.token1_address);
                }
                HopInfo::V3(v3) => {
                    push_address(&mut addresses, &mut seen, v3.pool_address);
                    push_address(&mut addresses, &mut seen, v3.token0_address);
                    push_address(&mut addresses, &mut seen, v3.token1_address);
                }
                HopInfo::V4(v4) => {
                    push_address(&mut addresses, &mut seen, v4.pool_manager_address);
                    push_address(&mut addresses, &mut seen, v4.currency0_address);
                    push_address(&mut addresses, &mut seen, v4.currency1_address);
                }
            }
        }
    }
    if let Some(settlement) = facts.settlement {
        push_address(&mut addresses, &mut seen, settlement.weth_address());
        if let Some(pool_manager) = settlement.pool_manager_address() {
            push_address(&mut addresses, &mut seen, pool_manager);
        }
    }
    addresses
}

/// The ADDRESSES a candidate's path and settlement facts make RELEVANT: what a
/// block-access-list snapshot must carry for that candidate to execute from the
/// snapshot instead of a dynamic read.
///
/// The derivation is [`path_prefetch_addresses`] — every address whose storage a
/// frame can reach through the path (each hop's pool, both sides of its pair, the
/// V4 PoolManager) plus the settlement identities in `facts` — so this crate
/// keeps ONE statement of which addresses a path names. The one address that
/// function leaves out on purpose is a V4 hook's: the learned-complement scope
/// only needs addresses whose derived slots exist, and a hook's storage has no
/// derivation. Relevance is a different question — the frame absolutely reaches
/// a named hook, and its storage is arbitrary bytecode's business, so the hook is
/// relevant without a single derivable slot. A hooked hop therefore appends its
/// hook address here.
///
/// Order is first-touch: the named-address scope in path/hop order, then each
/// naming hop's hook address in hop order, deduplicated throughout. A candidate
/// derived twice from the same paths and facts yields the same sequence, which
/// is what makes the trace row it feeds diff-able.
///
/// Built from the PATH and the deployment's declaration only — never from a
/// simulation's result, so a candidate's set is knowable before it runs.
#[must_use]
pub fn path_relevance_addresses<'a>(
    paths: impl IntoIterator<Item = &'a PathInfo>,
    facts: &PrefetchFacts,
) -> Vec<Address> {
    let paths: Vec<&PathInfo> = paths.into_iter().collect();
    let mut addresses = path_prefetch_addresses(paths.iter().copied(), facts);
    let mut seen: std::collections::HashSet<Address> = addresses.iter().copied().collect();
    for path in &paths {
        for hop in &path.hops {
            let HopInfo::V4(v4) = hop else {
                continue;
            };
            if v4.hook_address.is_zero() {
                // A pool key with no hook names no hook storage.
                continue;
            }
            push_address(&mut addresses, &mut seen, v4.hook_address);
        }
    }
    addresses
}

fn push_address(
    addresses: &mut Vec<Address>,
    seen: &mut std::collections::HashSet<Address>,
    address: Address,
) {
    if seen.insert(address) {
        addresses.push(address);
    }
}

/// The learned slot sets a prewarm joins into the anchor's one batch: the
/// session's capture-learned hot set and the durable per-hook slot sets the
/// black-box quoter learns.
///
/// Both are IDENTITY-ONLY: every member is still read from the node at the
/// fan-out's anchor, so a prediction that has drifted costs one wasted batch
/// member, never a wrong read.
#[derive(Clone, Copy)]
pub struct LearnedSets<'a> {
    /// The session's hot set: `(address, slot)` touches, decaying by block,
    /// scoped to the addresses the batch's paths name
    /// ([`path_prefetch_addresses`]).
    pub hot: &'a HotSlotStore,
    /// The per-hook slot sets, joined at the HOOK's own address. `None` = no
    /// hook learning in this session (nothing is joined).
    pub hooks: Option<&'a HookSlotStore>,
}

/// What one fan-out will prewarm, as ONE deduped list (one batch).
///
/// The path derivation runs first ([`path_prefetch_slots`]); the capture-learned
/// complement is whatever the [`HotSlotStore`] holds under the paths' named
/// addresses at `anchor` that the derivation did not already produce, then the
/// learned hook sets ([`path_hook_slots`]). Both complements are deduped against
/// the derivation here, BEFORE the wire, which is what keeps the lanes to one
/// round trip.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrewarmPlan {
    /// The batch's slots: derived first (first-touch order), then the hot
    /// complement, then the learned hook sets, capped at
    /// [`MAX_PREFETCH_SLOTS`].
    pub slots: Vec<(Address, U256)>,
    /// How many of [`Self::slots`] the path derivation produced.
    pub derived: usize,
    /// How many of [`Self::slots`] the hot complement added.
    pub learned: usize,
    /// How many of [`Self::slots`] the learned hook sets added.
    pub hook: usize,
}

/// The learned hook slots a batch's paths can reach: for every V4 hop whose key
/// names a hook with a learned set, that hook's slots at the HOOK's address.
///
/// Attribution is the pool key's (the hop carries it). A hook's own storage is
/// the arbitrary part one quote must learn; the PoolManager words the same
/// frame reads are derived ([`path_prefetch_slots`]) and never joined here.
#[must_use]
pub fn path_hook_slots<'a>(
    paths: impl IntoIterator<Item = &'a PathInfo>,
    hooks: &HookSlotStore,
) -> Vec<(Address, U256)> {
    let mut slots: Vec<(Address, U256)> = Vec::new();
    let mut seen: std::collections::HashSet<(Address, U256)> = std::collections::HashSet::new();
    for path in paths {
        for hop in &path.hops {
            let HopInfo::V4(v4) = hop else {
                continue;
            };
            if v4.hook_address.is_zero() {
                // A pool key with no hook names no hook storage.
                continue;
            }
            for slot in hooks.slots_for(v4.hook_address) {
                let entry = (v4.hook_address, slot);
                if slots.len() < MAX_PREFETCH_SLOTS && seen.insert(entry) {
                    slots.push(entry);
                }
            }
        }
    }
    slots
}

/// Derive the batch's slots, union the capture-learned complement, and hand
/// back the ONE plan the prewarm dispatches.
///
/// `anchor` is the block the learned set's decay is measured against — the
/// same anchor the reads pin, so a slot a capture touched at the previous
/// anchor is still hot and one that drifted out is not. The decay is a number
/// fact ([`ReadAnchor::number`]): the hot set carries IDENTITIES, never values,
/// so no identity fence applies to it.
#[must_use]
pub fn prewarm_plan<'a>(
    paths: impl IntoIterator<Item = &'a PathInfo>,
    layout: &FamilySlotLayout,
    facts: &PrefetchFacts,
    learned_sets: LearnedSets<'_>,
    anchor: ReadAnchor,
) -> PrewarmPlan {
    let paths: Vec<&PathInfo> = paths.into_iter().collect();
    let mut slots = path_prefetch_slots(paths.iter().copied(), layout, facts);
    let derived = slots.len();
    let mut seen: std::collections::HashSet<(Address, U256)> = slots.iter().copied().collect();
    let mut learned = 0usize;
    for entry in learned_sets.hot.slots_for(
        anchor.number(),
        path_prefetch_addresses(paths.iter().copied(), facts),
    ) {
        if slots.len() >= MAX_PREFETCH_SLOTS {
            break;
        }
        if seen.insert(entry) {
            slots.push(entry);
            learned += 1;
        }
    }
    let mut hook = 0usize;
    if let Some(hooks) = learned_sets.hooks {
        for entry in path_hook_slots(paths.iter().copied(), hooks) {
            if slots.len() >= MAX_PREFETCH_SLOTS {
                break;
            }
            if seen.insert(entry) {
                slots.push(entry);
                hook += 1;
            }
        }
    }
    PrewarmPlan {
        slots,
        derived,
        learned,
        hook,
    }
}

/// Derive the batch's slot set and seed the anchor's memo from ONE
/// [`AlloyProvider::get_storage_batch_at`] round trip.
///
/// `anchor` must be the block the fan-out's RPC fallback pins (the memo's
/// validity domain), and `memo` the
/// [`StorageMemoCache::for_anchor`](super::StorageMemoCache::for_anchor) handle
/// for that same anchor.
///
/// The plan is the derivation PLUS the capture-learned complement
/// ([`prewarm_plan`]) — both lanes in ONE batch. Entries the memo already holds
/// are skipped, so a second fan-out at a warm anchor dispatches nothing.
/// Failure degrades: see [`PrefetchSkip`].
pub fn prefetch_paths_into_memo<'a>(
    provider: &AlloyProvider,
    anchor: ReadAnchor,
    paths: impl IntoIterator<Item = &'a PathInfo>,
    layout: &FamilySlotLayout,
    facts: &PrefetchFacts,
    learned: LearnedSets<'_>,
    memo: &StorageMemo,
) -> PrefetchReport {
    let plan = prewarm_plan(paths, layout, facts, learned, anchor);
    let mut report = prefetch_into_memo(provider, anchor, &plan.slots, memo);
    // `prefetch_into_memo` saw the union, so its `derived` is the plan's size;
    // the lane's own attribution is the plan's.
    report.derived = plan.derived;
    report.learned = plan.learned;
    report.hook = plan.hook;
    report
}

/// Seed `memo` with the node's values for `slots` at `anchor`, in ONE JSON-RPC
/// batch round trip pinned to the anchor's own identifier.
///
/// The prefetch's core: dedup + drop what the memo already holds, read the rest
/// as one batch, seed every answer. Never fails — a skipped or failed read
/// returns a [`PrefetchReport`] carrying the reason, with the memo untouched
/// beyond whatever it already held.
pub fn prefetch_into_memo(
    provider: &AlloyProvider,
    anchor: ReadAnchor,
    slots: &[(Address, U256)],
    memo: &StorageMemo,
) -> PrefetchReport {
    if memo.anchor() != anchor {
        return PrefetchReport {
            skipped: Some(PrefetchSkip::AnchorMismatch),
            ..PrefetchReport::default()
        };
    }
    let mut wanted: Vec<(Address, U256)> = Vec::with_capacity(slots.len());
    let mut seen: std::collections::HashSet<(Address, U256)> = std::collections::HashSet::new();
    for &entry in slots {
        if !seen.insert(entry) {
            continue;
        }
        if memo.holds(entry.0, entry.1) {
            continue;
        }
        wanted.push(entry);
    }
    let derived = seen.len();
    if wanted.is_empty() {
        // A warm memo (every derived entry already known) dispatches nothing.
        return PrefetchReport {
            derived,
            learned: 0,
            hook: 0,
            requested: 0,
            seeded: 0,
            skipped: None,
        };
    }
    let Some(read) = block_on_ambient(provider.get_storage_batch_at(&wanted, anchor.block_id()))
    else {
        return PrefetchReport {
            derived,
            learned: 0,
            hook: 0,
            requested: wanted.len(),
            seeded: 0,
            skipped: Some(PrefetchSkip::NoRuntime),
        };
    };
    match read {
        Ok(values) => {
            let mut seeded = 0usize;
            for ((address, slot), value) in wanted.iter().zip(values) {
                memo.seed(*address, *slot, value);
                seeded += 1;
            }
            PrefetchReport {
                derived,
                learned: 0,
                hook: 0,
                requested: wanted.len(),
                seeded,
                skipped: None,
            }
        }
        Err(error) => {
            diag!(
                domain = sim,
                anchor = anchor.number(),
                slots = wanted.len(),
                "storage prefetch degraded: {error}"
            );
            PrefetchReport {
                derived,
                learned: 0,
                hook: 0,
                requested: wanted.len(),
                seeded: 0,
                skipped: Some(PrefetchSkip::RpcFailed),
            }
        }
    }
}

/// Drive `future` on the ambient runtime the blocking read adapter uses, or
/// answer `None` when this thread has none (a current-thread runtime or no
/// runtime context at all).
///
/// The same precondition as
/// [`BlockingAsyncDb::new`](super::evm2::blocking_async_db::BlockingAsyncDb::new):
/// where the fan-out can read at all, the prefetch can too.
pub fn block_on_ambient<T>(future: impl Future<Output = T>) -> Option<T> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
        return None;
    }
    Some(tokio::task::block_in_place(|| handle.block_on(future)))
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::{Response, ResponsePacket, ResponsePayload, SerializedRequest};
    use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
    use degenbot_execution::{V2HopInfo, V3HopInfo, V4HopInfo};
    use degenbot_executor::mapping_slot;
    use degenbot_substrate::NO_SIM_ANCHOR;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use crate::sim::evm2::bot_state_db::BotStateDb;
    use crate::sim::evm2::handle::EVM2_PRODUCTION_SPEC;
    use crate::sim::evm2::hook_slots::HookSlotStore;
    use crate::sim::hot_slots::HOT_SLOT_DECAY_BLOCKS;
    use crate::sim::{ReadAnchor, StorageMemoCache};

    use ::evm2::bytecode::Bytecode;
    use ::evm2::evm::{AccountInfo, Database};
    use ::evm2::interpreter::Word;

    const EXECUTOR: Address = Address::new([0xaa; 20]);
    const WETH: Address = Address::new([0xbb; 20]);
    const POOL_MANAGER: Address = Address::new([0xcc; 20]);
    const TOKEN: Address = Address::new([0xdd; 20]);
    const POOL_1: Address = Address::new([0x01; 20]);
    const POOL_2: Address = Address::new([0x02; 20]);
    const POOL_3: Address = Address::new([0x03; 20]);

    /// The corpus "chain": a deterministic value per slot. The stub transport
    /// and the forwarding fallback both serve it, so "the prefetched value" and
    /// "the value the fallback would have served" are the same rule — the
    /// identity this lane must preserve.
    fn chain_value(slot: U256) -> U256 {
        slot * U256::from(7u64) + U256::from(3u64)
    }

    fn executor_facts() -> PrefetchFacts {
        PrefetchFacts {
            settlement: Some(SettlementWarmup::new(WETH, Some(POOL_MANAGER), EXECUTOR)),
        }
    }

    fn v2_hop(pool: Address) -> HopInfo {
        HopInfo::V2(V2HopInfo {
            pool_address: pool,
            token0_address: WETH,
            token1_address: TOKEN,
            fee: 30,
            zfo: true,
        })
    }

    fn v3_hop(pool: Address) -> HopInfo {
        HopInfo::V3(V3HopInfo {
            pool_address: pool,
            token0_address: WETH,
            token1_address: TOKEN,
            fee: 500,
            zfo: false,
        })
    }

    fn v4_hop(pool_id: B256) -> HopInfo {
        HopInfo::V4(V4HopInfo {
            pool_manager_address: POOL_MANAGER,
            pool_id_hex: format!("{pool_id}"),
            currency0_address: WETH,
            currency1_address: TOKEN,
            fee: 500,
            tick_spacing: 10,
            hook_address: Address::ZERO,
            zfo: true,
        })
    }

    fn path(hops: Vec<HopInfo>) -> PathInfo {
        PathInfo::new(hops)
    }

    /// The number-only read observation these stub chains serve: their wire
    /// shape is a height tag, which is exactly what an unresolved anchor names.
    fn at(number: u64) -> ReadAnchor {
        ReadAnchor::unresolved(number)
    }

    // ── the derivation ───────────────────────────────────────────────────

    /// A two-hop V2 path derives its two pairs' identity + reserves words (in
    /// first-touch hop order), each WETH-holding pair's own WETH balance word,
    /// then the executor's fixed slots.
    #[test]
    fn a_v2_path_derives_identity_and_reserves_words() {
        let facts = executor_facts();
        let paths = [path(vec![v2_hop(POOL_1), v2_hop(POOL_2)])];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);

        let expected_pool: Vec<(Address, U256)> = [POOL_1, POOL_2]
            .into_iter()
            .flat_map(|pool| {
                [
                    (pool, U256::from(6u64)),
                    (pool, U256::from(7u64)),
                    (pool, U256::from(8u64)),
                    (WETH, facts.weth_balance_slot(pool)),
                ]
            })
            .collect();
        let mut expected = expected_pool;
        expected.extend(facts.slots());
        assert_eq!(slots, expected, "V2 hops derive token0/token1/reserves");
    }

    /// A pool whose pair does NOT include WETH reads its tokens' balances
    /// through mapping bases the path does not know — so it derives no balance
    /// word, only its own state words.
    #[test]
    fn a_non_weth_pool_derives_no_balance_word() {
        let facts = executor_facts();
        let hop = HopInfo::V2(V2HopInfo {
            pool_address: POOL_2,
            token0_address: TOKEN,
            token1_address: Address::new([0xee; 20]),
            fee: 30,
            zfo: true,
        });
        let paths = [path(vec![hop])];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);
        assert_eq!(
            &slots[..3],
            &[
                (POOL_2, U256::from(6u64)),
                (POOL_2, U256::from(7u64)),
                (POOL_2, U256::from(8u64)),
            ]
        );
        assert!(
            !slots.contains(&(WETH, facts.weth_balance_slot(POOL_2))),
            "the pool's own balance word is not derivable for a non-WETH pair"
        );
    }

    /// A WETH-holding pool's balance word is `keccak256(pool ‖ 3)` — the WETH9
    /// `balanceOf` layout, pinned against the executor's independent
    /// `mapping_slot` helper.
    #[test]
    fn a_weth_pool_balance_word_is_the_weth9_balance_of_slot() {
        let facts = executor_facts();
        let paths = [path(vec![v2_hop(POOL_1)])];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);
        let expected = mapping_slot(U256::from(3u64), U256::from_be_bytes(POOL_1.into_word().0));
        assert!(
            slots.contains(&(WETH, expected)),
            "the pool's WETH balanceOf slot is derived"
        );
    }

    /// A V3 hop derives exactly `slot0` and `liquidity` — the two words a
    /// swap's price/liquidity read touches.
    #[test]
    fn a_v3_path_derives_slot0_and_liquidity() {
        let paths = [path(vec![v3_hop(POOL_3)])];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &executor_facts());
        assert_eq!(
            &slots[..2],
            &[(POOL_3, U256::from(0u64)), (POOL_3, U256::from(4u64))]
        );
    }

    /// A V4 hop's state lives in the PoolManager at
    /// `S_state = keccak256(abi.encode(poolId, 6))`; the derived slots are that
    /// base's `slot0` (+0) and `liquidity` (+3). The base is recomputed here
    /// through the executor's independent `mapping_slot` helper.
    #[test]
    fn a_v4_path_derives_the_pool_state_words() {
        let pool_id = B256::new([0x5a; 32]);
        let paths = [path(vec![v4_hop(pool_id)])];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &executor_facts());

        let base = mapping_slot(U256::from(6u64), U256::from_be_bytes(pool_id.0));
        assert_eq!(
            &slots[..2],
            &[
                (POOL_MANAGER, base),
                (POOL_MANAGER, base + U256::from(3u64))
            ]
        );
    }

    /// Two candidates sharing a pool derive that pool's words once — the batch
    /// carries one member per distinct `(address, slot)`.
    #[test]
    fn a_shared_pool_is_derived_once() {
        let paths = [
            path(vec![v2_hop(POOL_1), v2_hop(POOL_2)]),
            path(vec![v2_hop(POOL_2), v2_hop(POOL_1)]),
        ];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &executor_facts());
        let distinct: std::collections::HashSet<_> = slots.iter().copied().collect();
        assert_eq!(slots.len(), distinct.len(), "no duplicate batch members");
        assert_eq!(
            slots.len(),
            6 + 2 + 3,
            "two pools x three words + their two WETH balances + the executor set"
        );
    }

    /// A caller's layout override is honored (fork pools do not share the
    /// canonical indices).
    #[test]
    fn a_layout_override_is_honored() {
        let harness = FamilySlotLayout {
            v2: V2SlotIndices {
                token0: 0,
                token1: 1,
                reserves: 2,
            },
            ..FamilySlotLayout::PRODUCTION
        };
        let paths = [path(vec![v2_hop(POOL_1)])];
        let slots = path_prefetch_slots(&paths, &harness, &executor_facts());
        assert_eq!(
            &slots[..3],
            &[
                (POOL_1, U256::from(0u64)),
                (POOL_1, U256::from(1u64)),
                (POOL_1, U256::from(2u64)),
            ]
        );
    }

    /// The V4 pool id door holds the workspace's one prefix rule:
    /// `alloy::hex::decode` strips a prefix of its own, so a `0x0x…`-spelled
    /// id derived the PoolManager slots of the pool it resembles — a prefetch
    /// for a hop the path never named.
    #[test]
    fn a_second_prefix_is_not_a_pool_id() {
        let id = B256::from([0x5au8; 32]);
        let canonical = format!("{id}");
        assert_eq!(parse_pool_id(&canonical), Some(id));
        assert_eq!(parse_pool_id(&format!("0X{}", &canonical[2..])), Some(id));
        for spelling in ["0x0x", "0x0X", "0X0x", "0X0X"] {
            let doubled = format!("{spelling}{}", &canonical[2..]);
            assert_eq!(
                parse_pool_id(&doubled),
                None,
                "{doubled} must derive no slots"
            );
        }
        assert_eq!(parse_pool_id("0x5a"), None, "a short id is not a pool id");
    }

    /// A malformed V4 pool id derives nothing rather than a bogus slot.
    #[test]
    fn a_malformed_pool_id_derives_nothing() {
        let hop = HopInfo::V4(V4HopInfo {
            pool_manager_address: POOL_MANAGER,
            pool_id_hex: "0xnothex".to_string(),
            currency0_address: WETH,
            currency1_address: TOKEN,
            fee: 500,
            tick_spacing: 10,
            hook_address: Address::ZERO,
            zfo: true,
        });
        let paths = [path(vec![hop])];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &executor_facts());
        assert_eq!(slots, executor_facts().slots());
    }

    // ── the lane ─────────────────────────────────────────────────────────

    /// A storage-serving transport: answers `chain_value(slot)` for every
    /// `eth_getStorageAt`, and records each dispatched packet's member count.
    #[derive(Debug, Clone)]
    struct ChainStub {
        packets: Arc<Mutex<Vec<usize>>>,
        /// Every member's pinned block tag, in dispatch order.
        anchors: Arc<Mutex<Vec<String>>>,
        fail: bool,
    }

    impl ChainStub {
        fn new() -> Self {
            Self {
                packets: Arc::new(Mutex::new(Vec::new())),
                anchors: Arc::new(Mutex::new(Vec::new())),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                fail: true,
                ..Self::new()
            }
        }

        fn packets(&self) -> Vec<usize> {
            self.packets.lock().unwrap().clone()
        }

        fn anchors(&self) -> Vec<String> {
            self.anchors.lock().unwrap().clone()
        }

        fn provider(&self) -> AlloyProvider {
            let client = ClientBuilder::default().transport(self.clone(), true);
            let root: RootProvider = RootProvider::new(client);
            AlloyProvider::from_provider(Arc::new(root))
        }
    }

    /// The block identifier a member pinned (`eth_getStorageAt`'s third param),
    /// in wire form: a height quantity for an unresolved anchor, the EIP-1898
    /// object for an identified one.
    fn block_tag(req: &SerializedRequest) -> String {
        let params: serde_json::Value =
            serde_json::from_str(req.params().expect("params").get()).expect("params JSON");
        match &params[2] {
            serde_json::Value::String(tag) => tag.clone(),
            identifier => identifier.to_string(),
        }
    }

    fn answer(req: &SerializedRequest) -> Response {
        assert_eq!(req.method(), "eth_getStorageAt");
        let params: serde_json::Value =
            serde_json::from_str(req.params().expect("params").get()).expect("params JSON");
        let slot_digits = degenbot_core::hex_utils::strip_hex_prefix(
            params[1]
                .as_str()
                .expect("the member's second param is the slot"),
        )
        .expect("the requested slot spells one 0x prefix");
        let slot = U256::from_str_radix(slot_digits, 16).expect("a hex quantity");
        let result = serde_json::Value::String(format!("0x{:064x}", chain_value(slot)));
        Response {
            id: req.id().clone(),
            payload: ResponsePayload::Success(
                serde_json::value::to_raw_value(&result).expect("a JSON string"),
            ),
        }
    }

    impl tower::Service<alloy::rpc::json_rpc::RequestPacket> for ChainStub {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: alloy::rpc::json_rpc::RequestPacket) -> Self::Future {
            let stub = self.clone();
            Box::pin(async move {
                let (size, respond, tags) = match req {
                    alloy::rpc::json_rpc::RequestPacket::Single(one) => (
                        1,
                        ResponsePacket::Single(answer(&one)),
                        vec![block_tag(&one)],
                    ),
                    alloy::rpc::json_rpc::RequestPacket::Batch(many) => (
                        many.len(),
                        ResponsePacket::Batch(many.iter().map(answer).collect()),
                        many.iter().map(block_tag).collect(),
                    ),
                };
                stub.packets.lock().unwrap().push(size);
                stub.anchors.lock().unwrap().extend(tags);
                if stub.fail {
                    return Err(TransportErrorKind::custom_str("stub transport down"));
                }
                Ok(respond)
            })
        }
    }

    /// The forwarding cold path the memo sits in front of: the same chain rule
    /// as the stub, counted.
    struct ChainDb {
        forwards: Arc<AtomicU64>,
    }

    impl Database for ChainDb {
        type Error = Infallible;

        fn get_account(&mut self, _address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            Ok(Some(AccountInfo::default()))
        }

        fn get_code_by_hash(&mut self, _code_hash: &B256) -> Result<Bytecode, Self::Error> {
            Ok(Bytecode::default())
        }

        fn get_storage(&mut self, _address: &Address, key: &Word) -> Result<Word, Self::Error> {
            self.forwards.fetch_add(1, Ordering::Relaxed);
            Ok(chain_value(*key))
        }

        fn get_block_hash(&mut self, _number: &Word) -> Result<B256, Self::Error> {
            Ok(B256::ZERO)
        }
    }

    /// Read every derived slot through the production memo seam
    /// (`BotStateDb::get_storage`), counting the fallback forwards.
    fn read_through_memo(
        slots: &[(Address, U256)],
        memo: &std::sync::Arc<StorageMemo>,
    ) -> (Vec<Word>, u64) {
        let forwards = Arc::new(AtomicU64::new(0));
        let mut db = BotStateDb::new(
            &NO_SIM_ANCHOR,
            ChainDb {
                forwards: Arc::clone(&forwards),
            },
        )
        .with_storage_memo(std::sync::Arc::clone(memo));
        let values = slots
            .iter()
            .map(|(address, slot)| db.get_storage(address, slot).expect("read"))
            .collect();
        (values, forwards.load(Ordering::Relaxed))
    }

    /// The lane's contract in one test: one batch round trip seeds the anchor's
    /// memo, every derived read finds its entry, and the served values are
    /// identical to the un-prefetched path's (verdict identity at the value
    /// seam: prefetch ≡ no-prefetch).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_prefetch_seeds_the_anchor_memo_from_one_batch_round_trip() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let cache = StorageMemoCache::new();
        let anchor = 100u64;
        let memo = cache.for_anchor(ReadAnchor::unresolved(anchor));
        let paths = [path(vec![v2_hop(POOL_1), v3_hop(POOL_3)])];
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &executor_facts());

        let report = prefetch_paths_into_memo(
            &provider,
            at(anchor),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &executor_facts(),
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: None,
            },
            &memo,
        );
        assert_eq!(
            report,
            PrefetchReport {
                derived: slots.len(),
                learned: 0,
                hook: 0,
                requested: slots.len(),
                seeded: slots.len(),
                skipped: None,
            }
        );
        assert!(!report.deferred());
        assert_eq!(
            stub.packets(),
            vec![slots.len()],
            "one dispatched batch packet carrying every derived slot"
        );
        for (address, slot) in &slots {
            assert!(
                memo.holds(*address, *slot),
                "the seed installs every derived entry"
            );
        }

        // The un-prefetched run: same reads, one forward each.
        let cold = StorageMemoCache::new();
        let (forwarded_values, forwards) =
            read_through_memo(&slots, &cold.for_anchor(ReadAnchor::unresolved(anchor)));
        assert_eq!(
            usize::try_from(forwards).unwrap(),
            slots.len(),
            "the cold run forwards"
        );
        let (prefetched_values, prefetched_forwards) = read_through_memo(&slots, &memo);
        assert_eq!(
            prefetched_forwards, 0,
            "every prefetched read is served by the memo"
        );
        assert_eq!(
            prefetched_values, forwarded_values,
            "prefetch ≡ no-prefetch: the served values are the chain's own"
        );
        assert_eq!(cache.anchor(), Some(ReadAnchor::unresolved(anchor)));
    }

    /// A warm memo dispatches no second batch: the same anchor's later fan-out
    /// pays nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_warm_memo_dispatches_nothing() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let cache = StorageMemoCache::new();
        let paths = [path(vec![v2_hop(POOL_1)])];
        let facts = executor_facts();
        let hot = HotSlotStore::new();
        let first = prefetch_paths_into_memo(
            &provider,
            at(7),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            &cache.for_anchor(ReadAnchor::unresolved(7)),
        );
        assert_eq!(first.seeded, first.derived);
        let second = prefetch_paths_into_memo(
            &provider,
            at(7),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            &cache.for_anchor(ReadAnchor::unresolved(7)),
        );
        assert_eq!(
            second,
            PrefetchReport {
                derived: first.derived,
                learned: 0,
                hook: 0,
                requested: 0,
                seeded: 0,
                skipped: None,
            },
            "the warm memo's derived entries are all known"
        );
        assert_eq!(stub.packets().len(), 1, "exactly one batch over two calls");
    }

    /// A failed batch degrades the lane: nothing is seeded, the report carries
    /// the reason, and the frame then forwards every slot exactly as the
    /// un-prefetched path does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_prefetch_degrades_to_the_forwarding_path() {
        let stub = ChainStub::failing();
        let provider = stub.provider();
        let memo = std::sync::Arc::new(StorageMemo::new(at(7)));
        let paths = [path(vec![v2_hop(POOL_1)])];
        let facts = executor_facts();

        let report = prefetch_paths_into_memo(
            &provider,
            at(7),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: None,
            },
            &memo,
        );
        assert_eq!(report.skipped, Some(PrefetchSkip::RpcFailed));
        assert!(report.deferred());
        assert_eq!(report.seeded, 0);
        assert_eq!(memo.stats(), (0, 0), "a failed prefetch seeds nothing");

        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);
        let (values, forwards) = read_through_memo(&slots, &memo);
        assert_eq!(
            usize::try_from(forwards).unwrap(),
            slots.len(),
            "the un-prefetched path forwards every slot"
        );
        let expected: Vec<Word> = slots.iter().map(|(_, slot)| chain_value(*slot)).collect();
        assert_eq!(values, expected, "the frame settles on the chain's values");
    }

    /// Without the ambient runtime the blocking adapter needs, the lane backs
    /// off instead of panicking — the fan-out is unchanged.
    #[test]
    fn no_ambient_runtime_skips_the_lane() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let memo = StorageMemo::new(at(7));
        let report = prefetch_into_memo(&provider, at(7), &[(POOL_1, U256::from(8u64))], &memo);
        assert_eq!(report.skipped, Some(PrefetchSkip::NoRuntime));
        assert_eq!(report.seeded, 0);
        assert_eq!(memo.stats(), (0, 0));
        assert!(stub.packets().is_empty(), "no runtime, no dispatch");
    }

    /// A prefetch at one anchor cannot seed a memo minted for another anchor:
    /// the lane refuses with the typed skip before any dispatch.
    #[test]
    fn a_prefetch_at_another_anchor_refuses_to_seed_the_memo() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let memo = StorageMemo::new(at(7));
        let report = prefetch_into_memo(&provider, at(8), &[(POOL_1, U256::from(8u64))], &memo);
        assert_eq!(report.skipped, Some(PrefetchSkip::AnchorMismatch));
        assert_eq!(report.seeded, 0);
        assert_eq!(memo.stats(), (0, 0), "the refused prefetch seeds nothing");
        assert!(
            stub.packets().is_empty(),
            "no dispatch on an anchor mismatch"
        );
    }

    /// The identified anchor's ONE batch pins every member by hash:
    /// `{ blockHash, requireCanonical: true }` with the anchor's own hash, the
    /// identifier the cold fallback issues, so a prewarmed word and the read the
    /// fallback would have made are one answer at one identity. A replacement
    /// block at the same height is a different pin and mints a memo no prefetch
    /// of the abandoned block ever seeded.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_identified_anchor_pins_every_member_and_a_replacement_mints_a_memo() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let cache = StorageMemoCache::new();
        let paths = [path(vec![v2_hop(POOL_1)])];
        let facts = executor_facts();
        let abandoned_hash = B256::new([0xa1; 32]);
        let head = ReadAnchor::identified(100, abandoned_hash);
        let memo = cache.for_anchor(head);
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);

        let report = prefetch_paths_into_memo(
            &provider,
            head,
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: None,
            },
            &memo,
        );
        assert_eq!(report.seeded, report.requested);
        assert_eq!(stub.packets(), vec![report.requested], "ONE batch");
        for tag in stub.anchors() {
            let identifier: serde_json::Value =
                serde_json::from_str(&tag).expect("a hash-pinned identifier is a JSON object");
            assert_eq!(
                identifier
                    .get("blockHash")
                    .and_then(serde_json::Value::as_str),
                Some(format!("{abandoned_hash}").as_str()),
                "every member pins the anchor's own hash, got {tag}"
            );
            assert_eq!(
                identifier
                    .get("requireCanonical")
                    .and_then(serde_json::Value::as_bool),
                Some(true),
                "the pin requires the block to still be canonical, got {tag}"
            );
        }

        let replacement = cache.for_anchor(ReadAnchor::identified(100, B256::new([0xb1; 32])));
        assert!(
            !std::sync::Arc::ptr_eq(&memo, &replacement),
            "a replacement block is a different anchor, so a different memo"
        );
        assert!(
            slots
                .iter()
                .all(|(address, slot)| !replacement.holds(*address, *slot)),
            "no prefetched word of the abandoned block is reachable from the replacement"
        );
    }

    /// A prefetch at anchor N never serves a fan-out at N+1: the cache retires
    /// the memo with its values, so the moved anchor forwards cold and reads the
    /// new anchor's own answers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_prefetch_at_one_anchor_never_serves_the_next() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let cache = StorageMemoCache::new();
        let paths = [path(vec![v2_hop(POOL_1), v2_hop(POOL_2)])];
        let facts = executor_facts();
        let slots = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);

        let seeded = cache.for_anchor(ReadAnchor::unresolved(100));
        let report = prefetch_paths_into_memo(
            &provider,
            at(100),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: None,
            },
            &seeded,
        );
        assert_eq!(report.seeded, slots.len());

        // The anchor moves: the successor memo starts empty — no carried value.
        let moved = cache.for_anchor(ReadAnchor::unresolved(101));
        assert!(
            !std::sync::Arc::ptr_eq(&seeded, &moved),
            "the moved anchor mints a fresh memo"
        );
        assert_eq!(moved.stats(), (0, 0));
        for (address, slot) in &slots {
            assert!(
                !moved.holds(*address, *slot),
                "a prefetch at 100 must not appear at 101"
            );
        }

        // The N+1 fan-out pays its own cold chain and settles on the chain's
        // own answers (a stale serve would have shadowed them).
        let (values, forwards) = read_through_memo(&slots, &moved);
        assert_eq!(
            usize::try_from(forwards).unwrap(),
            slots.len(),
            "the moved anchor forwards, never the retired memo's entries"
        );
        let expected: Vec<Word> = slots.iter().map(|(_, slot)| chain_value(*slot)).collect();
        assert_eq!(values, expected);
        // The retired memo keeps its own anchor's values, unreachable from the
        // new scope (the fan-outs already pinned at 100 still share them).
        for (address, slot) in &slots {
            assert!(seeded.holds(*address, *slot));
        }
    }

    // ── the capture-learned complement ───────────────────────────────────

    /// The named-address scope: every address a path's frame can reach through
    /// the path (pools, both token sides) plus the executor-side facts
    /// addresses, each once.
    #[test]
    fn the_named_addresses_are_every_address_a_path_reads_through() {
        let facts = executor_facts();
        let paths = [path(vec![v2_hop(POOL_1), v3_hop(POOL_3)])];
        let addresses = path_prefetch_addresses(&paths, &facts);
        for expected in [POOL_1, POOL_3, TOKEN, WETH, POOL_MANAGER] {
            assert!(
                addresses.contains(&expected),
                "the named scope must include {expected:?}"
            );
        }
        assert_eq!(
            addresses.len(),
            5,
            "two pools + their shared pair's WETH and token + the PoolManager"
        );
    }

    // ── the relevance derivation ─────────────────────────────────────────

    /// A mixed V2/V3 path's relevance set is the named-address scope, in
    /// first-touch order with every duplicate collapsed.
    ///
    /// Determinism is pinned by the exact sequence: a replay that derives the
    /// same candidate's set twice must get the same row bytes, or the trace
    /// stops being diff-able.
    #[test]
    fn a_mixed_path_s_relevance_set_is_the_named_scope_in_first_touch_order() {
        let facts = executor_facts();
        let paths = [path(vec![v2_hop(POOL_1), v3_hop(POOL_3)])];
        let relevance = path_relevance_addresses(&paths, &facts);
        assert_eq!(
            relevance,
            vec![POOL_1, WETH, TOKEN, POOL_3, POOL_MANAGER],
            "the pair's WETH/token identities collapse across hops, and the settlement facts' identities append once"
        );
        assert_eq!(
            path_relevance_addresses(&paths, &facts),
            relevance,
            "the derivation is a deterministic function of the paths and facts"
        );
    }

    /// A V4 hop names its PoolManager and both currencies; the same addresses
    /// named by several hops appear once.
    #[test]
    fn a_v4_path_names_its_pool_manager_and_currencies_once() {
        let facts = executor_facts();
        let pool_id = B256::repeat_byte(0x42);
        let paths = [path(vec![v4_hop(pool_id)]), path(vec![v4_hop(pool_id)])];
        let relevance = path_relevance_addresses(&paths, &facts);
        assert_eq!(
            relevance,
            vec![POOL_MANAGER, WETH, TOKEN],
            "two candidates over one V4 pool share their whole relevance set"
        );
    }

    /// A V4 hop that names a hook makes the HOOK relevant: the hook's storage is
    /// arbitrary bytecode's business, so no slot set derives from it, but the
    /// frame absolutely reaches it and a snapshot that omits it cannot serve the
    /// candidate.
    #[test]
    fn a_hooked_v4_hop_makes_the_hook_relevant_and_an_unhooked_one_does_not() {
        let facts = executor_facts();
        let hook = Address::new([0x4c; 20]);
        let mut hooked = v4_hop(B256::repeat_byte(0x42));
        let HopInfo::V4(ref mut v4) = hooked else {
            unreachable!("v4_hop builds a V4 hop")
        };
        v4.hook_address = hook;
        let relevance = path_relevance_addresses(&[path(vec![hooked])], &facts);
        assert_eq!(
            relevance,
            vec![POOL_MANAGER, WETH, TOKEN, hook],
            "the hook appends after the pool/token/settlement scope, once"
        );

        let unhooked = v4_hop(B256::repeat_byte(0x42));
        let relevance = path_relevance_addresses(&[path(vec![unhooked])], &facts);
        assert!(
            !relevance.contains(&Address::ZERO),
            "an unhooked pool key names no hook storage: {relevance:?}"
        );
    }

    /// The settlement facts' identities are relevant even when the paths name
    /// nothing on their own, and a deployment that declares none contributes
    /// only the path's own addresses.
    #[test]
    fn the_settlement_facts_identities_are_relevant_and_a_foreign_deployment_adds_none() {
        let facts = executor_facts();
        let relevance = path_relevance_addresses(&[] as &[PathInfo], &facts);
        assert_eq!(
            relevance,
            vec![WETH, POOL_MANAGER],
            "the executor reads WETH and the PoolManager whatever the paths say"
        );
        let foreign = path_relevance_addresses(&[] as &[PathInfo], &PrefetchFacts::default());
        assert!(
            foreign.is_empty(),
            "a deployment with no settlement identity derives nothing: {foreign:?}"
        );
    }

    /// A learned slot the derivation already covers is not double-counted: the
    /// plan's learned count is the COMPLEMENT, not the store's whole answer.
    #[test]
    fn a_learned_slot_the_derivation_covers_is_not_double_counted() {
        let hot = HotSlotStore::new();
        hot.record(100, POOL_1, U256::from(V2_RESERVES_SLOT));
        let paths = [path(vec![v2_hop(POOL_1)])];
        let plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &executor_facts(),
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            at(100),
        );
        assert_eq!(plan.learned, 0);
        assert_eq!(plan.slots.len(), plan.derived);
    }

    /// A learned slot under an address no path names stays out of the plan —
    /// the batch carries only reads its own pools and tokens can reach.
    #[test]
    fn a_learned_slot_under_an_unnamed_address_stays_out() {
        let hot = HotSlotStore::new();
        hot.record(100, Address::new([0x5e; 20]), U256::from(3u64));
        let paths = [path(vec![v2_hop(POOL_1)])];
        let facts = executor_facts();
        let plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            at(100),
        );
        assert_eq!(plan.learned, 0);
        assert_eq!(
            plan.slots,
            path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts)
        );
    }

    /// Decay at the plan seam: the same store yields the learned slot while it
    /// is hot and drops it once the decay window has passed.
    #[test]
    fn a_decayed_slot_leaves_the_plan() {
        let hot = HotSlotStore::new();
        let touched_at = 100u64;
        hot.record(touched_at, TOKEN, U256::from(0x77u64));
        let paths = [path(vec![v2_hop(POOL_1)])];
        let facts = executor_facts();
        let hot_plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            at(touched_at + HOT_SLOT_DECAY_BLOCKS - 1),
        );
        assert_eq!(hot_plan.learned, 1);
        let decayed_plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            at(touched_at + HOT_SLOT_DECAY_BLOCKS),
        );
        assert_eq!(
            decayed_plan.learned, 0,
            "a slot untouched for the whole window is not prewarmed"
        );
        assert_eq!(decayed_plan.slots.len(), decayed_plan.derived);
    }

    /// The learned lane end to end: a store primed by the PREVIOUS anchor's
    /// capture widens the plan with the words the derivation cannot reach, and
    /// the prewarm still dispatches ONE batch — derivation and complement
    /// together, every member pinned to the fan-out's anchor, every value the
    /// node's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_primed_store_widens_the_one_prewarm_batch() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let cache = StorageMemoCache::new();
        let anchor = 101u64;
        let memo = cache.for_anchor(ReadAnchor::unresolved(anchor));
        let paths = [path(vec![v2_hop(POOL_1)])];
        let facts = executor_facts();
        let derived = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);

        // A capture at the PREVIOUS anchor touched the two words the path
        // cannot derive: the token's `balanceOf(pool)` mapping base (the word
        // lives at the TOKEN's address) and a per-pool drift word.
        let token_balance =
            mapping_slot(U256::from(9u64), U256::from_be_bytes(POOL_1.into_word().0));
        let drift_slot = U256::from(0x1234u64);
        let hot = HotSlotStore::new();
        hot.record(anchor - 1, TOKEN, token_balance);
        hot.record(anchor - 1, POOL_1, drift_slot);

        let plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            at(anchor),
        );
        assert_eq!(plan.derived, derived.len());
        assert_eq!(plan.learned, 2, "the learned complement is the two words");
        assert_eq!(plan.slots.len(), derived.len() + 2);
        assert_eq!(
            &plan.slots[..derived.len()],
            &derived[..],
            "the derivation comes first, the complement after it"
        );

        let report = prefetch_paths_into_memo(
            &provider,
            at(anchor),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            &memo,
        );
        assert_eq!(report.derived, derived.len());
        assert_eq!(report.learned, 2);
        assert_eq!(report.requested, plan.slots.len());
        assert_eq!(report.seeded, plan.slots.len());
        assert_eq!(
            stub.packets(),
            vec![plan.slots.len()],
            "ONE batch carries the derivation and the learned complement"
        );
        let tag = format!("{anchor:#x}");
        assert!(
            stub.anchors().iter().all(|pinned| *pinned == tag),
            "every member (derived or learned) pins the fan-out's anchor"
        );
        assert!(
            memo.holds(TOKEN, token_balance) && memo.holds(POOL_1, drift_slot),
            "the learned words are seeded into the anchor's memo"
        );

        // Verdict identity at the value seam: the learned entries serve the
        // chain's own answers, exactly as a cold run reads them.
        let cold = StorageMemoCache::new();
        let (cold_values, cold_forwards) = read_through_memo(
            &plan.slots,
            &cold.for_anchor(ReadAnchor::unresolved(anchor)),
        );
        assert_eq!(
            usize::try_from(cold_forwards).unwrap(),
            plan.slots.len(),
            "the un-prewarmed run forwards every planned slot"
        );
        let (prewarmed_values, prewarmed_forwards) = read_through_memo(&plan.slots, &memo);
        assert_eq!(
            prewarmed_forwards, 0,
            "every planned read (derived or learned) is served by the memo"
        );
        assert_eq!(
            prewarmed_values, cold_values,
            "prewarm ≡ no-prewarm: the served values are the chain's own"
        );
    }

    /// The stale-anchor contract for the learned lane: a store primed at N is
    /// consulted at N+1 (the decay window spans it), but the values it predicts
    /// are read at N+1 — the memo at N keeps nothing and the N+1 memo holds only
    /// what the N+1 batch dispatched.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_learned_prediction_is_read_at_the_current_anchor() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let cache = StorageMemoCache::new();
        let paths = [path(vec![v2_hop(POOL_1)])];
        let facts = executor_facts();
        let hot = HotSlotStore::new();
        hot.record(100, TOKEN, U256::from(0x99u64));

        // The retired anchor's memo: nothing seeded for it.
        let stale = cache.for_anchor(ReadAnchor::unresolved(100));
        assert_eq!(stale.stats(), (0, 0));

        let anchor = 101u64;
        let memo = cache.for_anchor(ReadAnchor::unresolved(anchor));
        let plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            at(anchor),
        );
        assert_eq!(
            plan.learned, 1,
            "the N-primed prediction is still hot at N+1"
        );
        let report = prefetch_paths_into_memo(
            &provider,
            at(anchor),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &hot,
                hooks: None,
            },
            &memo,
        );
        assert_eq!(report.requested, plan.slots.len());
        let tag = format!("{anchor:#x}");
        assert!(
            stub.anchors().iter().all(|pinned| *pinned == tag),
            "the learned prediction's value is read at the fan-out's anchor, never the learned one"
        );

        assert!(
            !stale.holds(TOKEN, U256::from(0x99u64)),
            "the learning anchor's memo is not the one seeded"
        );
    }

    // ── the learned hook sets ────────────────────────────────────────────

    const HOOK: Address = Address::new([0x40; 20]);

    fn v4_hooked_hop(pool_id: B256, hook: Address) -> HopInfo {
        HopInfo::V4(V4HopInfo {
            hook_address: hook,
            ..match v4_hop(pool_id) {
                HopInfo::V4(hop) => hop,
                other => unreachable!("v4_hop makes a V4 hop: {other:?}"),
            }
        })
    }

    /// A hook's learned set joins the plan at the HOOK's own address (the pool
    /// key names it) — the arbitrary storage the path cannot derive, beside the
    /// PoolManager words the same frame reads that it can.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_learned_hook_set_joins_the_one_prewarm_batch() {
        let stub = ChainStub::new();
        let provider = stub.provider();
        let cache = StorageMemoCache::new();
        let anchor = 100u64;
        let memo = cache.for_anchor(ReadAnchor::unresolved(anchor));

        let hooks = HookSlotStore::in_memory(EVM2_PRODUCTION_SPEC);
        let _ = hooks.record(HOOK, [U256::from(3u64), U256::from(9u64)]);

        let paths = [path(vec![v4_hooked_hop(B256::with_last_byte(7), HOOK)])];
        let facts = executor_facts();
        let derived = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);

        let plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: Some(&hooks),
            },
            at(anchor),
        );
        assert_eq!(plan.derived, derived.len());
        assert_eq!(plan.learned, 0, "the hot set holds nothing");
        assert_eq!(plan.hook, 2, "the hook's two learned slots");
        assert_eq!(
            &plan.slots[..derived.len()],
            &derived[..],
            "the derivation comes first, the hook set after it"
        );
        assert_eq!(
            &plan.slots[derived.len()..],
            &[(HOOK, U256::from(3u64)), (HOOK, U256::from(9u64))],
            "the hook's slots are joined at the HOOK's address"
        );

        let report = prefetch_paths_into_memo(
            &provider,
            at(anchor),
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: Some(&hooks),
            },
            &memo,
        );
        assert_eq!(report.hook, 2);
        assert_eq!(report.requested, plan.slots.len());
        assert_eq!(
            stub.packets(),
            vec![plan.slots.len()],
            "ONE batch carries the derivation and the learned hook set"
        );
        let tag = format!("{anchor:#x}");
        assert!(
            stub.anchors().iter().all(|pinned| *pinned == tag),
            "the hook's members pin the fan-out's anchor, never a learning anchor"
        );
        assert!(
            memo.holds(HOOK, U256::from(3u64)) && memo.holds(HOOK, U256::from(9u64)),
            "the learned hook slots are seeded into the anchor's memo"
        );
    }

    /// The same hook on two hops is one set of batch members: the join dedups.
    #[test]
    fn the_same_hook_on_two_hops_joins_once() {
        let hooks = HookSlotStore::in_memory(EVM2_PRODUCTION_SPEC);
        let _ = hooks.record(HOOK, [U256::from(5u64)]);
        let paths = [
            path(vec![v4_hooked_hop(B256::with_last_byte(1), HOOK)]),
            path(vec![v4_hooked_hop(B256::with_last_byte(2), HOOK)]),
        ];
        let plan = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &executor_facts(),
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: Some(&hooks),
            },
            at(100),
        );
        assert_eq!(plan.hook, 1);
        assert_eq!(
            plan.slots
                .iter()
                .filter(|(address, _)| *address == HOOK)
                .count(),
            1
        );
    }

    /// A hook nothing has learned joins nothing, and a session without a store
    /// (or a hookless pool) joins nothing: the lane degrades to the derivation
    /// it always had.
    #[test]
    fn an_unlearned_hook_joins_nothing() {
        let hooks = HookSlotStore::in_memory(EVM2_PRODUCTION_SPEC);
        let paths = [path(vec![v4_hooked_hop(B256::with_last_byte(3), HOOK)])];
        let facts = executor_facts();
        let derived = path_prefetch_slots(&paths, &FamilySlotLayout::PRODUCTION, &facts);

        let unlearned = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: Some(&hooks),
            },
            at(100),
        );
        assert_eq!(unlearned.hook, 0);
        assert_eq!(unlearned.slots, derived);

        let _ = hooks.record(HOOK, [U256::from(1u64)]);
        let no_store = prewarm_plan(
            &paths,
            &FamilySlotLayout::PRODUCTION,
            &facts,
            LearnedSets {
                hot: &HotSlotStore::new(),
                hooks: None,
            },
            at(100),
        );
        assert_eq!(no_store.hook, 0);
        assert_eq!(no_store.slots, derived);
    }
}
