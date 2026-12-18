//! DB-backed V2 connector index for the backrun frame solver:
//! one startup load of the unified `pools` table's V2 edges, an
//! adjacency map by token id, and the two-hop candidate expansion the solver
//! needs: "other pools trading TOKEN against WETH".
//!
//! This is the Rust-native answer to the discovery prototype's adjacency
//! join (610k pools -> sub-ms connector lookups) — the DB read happens ONCE
//! at boot, never per frame.
//!
//! Truncation ranks by LIVE depth, not DB row order: the first fan for a
//! `(token, quote)` pair runs one Multicall3 batch of depth probes (V2
//! quote-side reserve, V3 in-range liquidity) and memoizes the descending
//! order, so every later frame for that pair walks the cached order with
//! zero reads.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use alloy::primitives::{address, Address, Bytes, B256, U256};
use async_trait::async_trait;
use degenbot_core::errors::ProviderResult;
use degenbot_core::fee::V2FeePair;
use degenbot_db::read_session::{ConnectorRoster, TokenCatalog};
use degenbot_pathfinding::PoolKind;
use degenbot_pools::ConcentratedLiquiditySlotLayout;
use degenbot_rpc::multicall3::{multicall3_batch, MulticallOutcome};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_uniswap::deployments::{layout_verdict, LayoutVerdict};
use degenbot_uniswap::dex_identity::DexVariant;
use parking_lot::RwLock;

/// `keccak256("getReserves()")[..4]` — the V2 pair depth probe (asserted
/// against alloy keccak in the tests).
pub const GET_RESERVES_SELECTOR: [u8; 4] = [0x09, 0x02, 0xf1, 0xac];

/// `keccak256("liquidity()")[..4]` — the V3 in-range depth probe (same test
/// assertion as the reserves selector).
pub const LIQUIDITY_SELECTOR: [u8; 4] = [0x1a, 0x68, 0x65, 0x02];

/// One V2 edge of the connector index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Edge {
    pub pool_id: u64,
    pub token0_id: u64,
    pub token1_id: u64,
    pub address: Address,
    /// Direction-specific discovered species fees projected from the pool row.
    pub fees: V2FeePair,
    /// The DEX+variant the row's kind/stable columns name.
    pub variant: DexVariant,
    /// The exchange row's factory address.
    pub factory: Address,
    /// The Solidly/Camelot stable-invariant flag the row names.
    pub stable_swap: bool,
}

/// Resolve a discovered V2 row's DEX identity from its kind/stable columns.
/// Unknown or ambiguous rows return None so the index never invents an
/// identity for a pool it cannot name.
fn v2_dex_identity(kind: &str, stable: Option<bool>) -> Option<(DexVariant, bool)> {
    match kind {
        "uniswap_v2" => Some((DexVariant::UniswapV2, false)),
        "sushiswap_v2" => Some((DexVariant::SushiswapV2, false)),
        "pancakeswap_v2" => Some((DexVariant::PancakeswapV2, false)),
        "swapbased_v2" => Some((DexVariant::SwapbasedV2, false)),
        "camelot_v2" => Some((DexVariant::CamelotV2Volatile, false)),
        "aerodrome_v2" => stable.map(|stable| {
            (
                if stable {
                    DexVariant::AerodromeV2Stable
                } else {
                    DexVariant::AerodromeV2Volatile
                },
                stable,
            )
        }),
        _ => None,
    }
}

/// One V4 managed-pool edge of the connector index — the identity the backrun
/// V4 lane needs to admit a post-state and compose a hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4Edge {
    /// The V4 `pool_hash` (`keccak(abi.encode(pool_key))`).
    pub pool_hash: B256,
    /// The `PoolManager` singleton address (`pool_managers.address`).
    pub manager: Address,
    /// The manager's `StateView`, used only for sparse tick bootstrap.
    pub state_view: Option<Address>,
    /// `currency0` (V4's sorted-lower currency) token address.
    pub token0: Address,
    /// `currency1` token address.
    pub token1: Address,
    /// The direction-0 fee (`fee_currency0`) in pips of 1e6.
    ///
    /// Settlement reads this SAME column into `V4PoolKey.fee`
    /// (`bot_core::pool_builder::builder::resolve_v4_identity`), and the
    /// pool-updater writes its single `Initialize` fee into both columns
    /// (`upsert_v4_pools_on_conn`), so every row that pipeline creates has
    /// `fee_currency0 == fee_currency1`. [`Self::fee_currency1`] is retained
    /// separately so a direction-dependent pair is never silently collapsed.
    pub fee: u32,
    /// The direction-1 fee (`fee_currency1`) in pips of 1e6; see [`Self::fee`].
    pub fee_currency1: u32,
    /// The V4 tick spacing.
    pub tick_spacing: i32,
    /// The pool's hook contract address. Always [`Address::ZERO`]: hooked
    /// pools are excluded at load (backrun replay does not model hook
    /// intervention).
    pub hooks: Address,
    /// The `managed_pools.id` (V4's polymorphic DB primary key).
    pub db_pool_id: u64,
}

/// Outcome counts of one [`V2ConnectorIndex::from_connector_roster`] V4 scan.
/// Every fetched row lands in `loaded`, `excluded_hooked`, or `skipped`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct V4RosterLoad {
    /// Rows the chain-scoped scan returned.
    pub total: usize,
    /// Rows pushed into the roster.
    pub loaded: usize,
    /// Hooked rows excluded (backrun replay does not model hook intervention).
    pub excluded_hooked: usize,
    /// Rows dropped because a column did not fit its target type.
    pub skipped: usize,
}

/// Outcome counts of one V2/V3 roster population projection.
/// Every fetched row lands in `loaded` or `skipped`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FamilyRosterLoad {
    /// Rows the chain-scoped scan returned for this family.
    pub total: usize,
    /// Rows pushed into the roster.
    pub loaded: usize,
    /// Rows dropped because a column/identity did not fit its target type.
    pub skipped: usize,
}

/// One candidate pool handed to the depth ranker: identity + the orientation
/// a V2 score needs (which side of the pair the quote token sits on).
#[derive(Debug, Clone, Copy)]
pub struct RankCandidate {
    pub pool_id: u64,
    pub address: Address,
    pub kind: PoolKind,
    /// V2 candidates: `quote_id` is this pair's token0 (score = reserve0).
    pub quote_is_token0: bool,
}

/// Live depth scoring for connector candidates (higher = deeper). The index
/// consumes these scores once per `(token, quote)` pair and memoizes the
/// descending order; the driver attaches [`OnChainLiquidityRanker`] at
/// startup so truncation keeps the deepest pools, not the oldest rows.
#[async_trait]
pub trait ConnectorLiquidityRanker: Send + Sync {
    /// Depth per candidate. A pool whose own probe reverted or answered short
    /// scores 0 (the stable sort keeps DB row order as the tiebreak); an
    /// `Err` says the whole fan could not be read, which is the caller's cue to
    /// serve row order for this frame and rank again next time rather than
    /// memoize a degenerate order.
    async fn rank(&self, candidates: &[RankCandidate]) -> ProviderResult<Vec<(u64, u128)>>;
}

/// Multicall3 depth probe: V2 pairs score their quote-side `getReserves`
/// reserve; V3 pools score their in-range `liquidity()`. Reverted or short
/// sub-calls score 0 (sort last) — one dead pool never zeroes the fan.
pub struct OnChainLiquidityRanker {
    provider: Arc<AlloyProvider>,
}

impl fmt::Debug for OnChainLiquidityRanker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnChainLiquidityRanker").finish()
    }
}

impl OnChainLiquidityRanker {
    #[must_use]
    pub fn new(provider: Arc<AlloyProvider>) -> Self {
        Self { provider }
    }

    /// A probe's payload, or `None` for a revert (which scores 0).
    fn returned(outcome: &MulticallOutcome) -> Option<&Bytes> {
        match outcome {
            MulticallOutcome::Returned(data) => Some(data),
            MulticallOutcome::Reverted(_) => None,
        }
    }

    /// V2 depth: the quote-side reserve (reserves return in PAIR token
    /// order). A reverted/short probe scores 0.
    #[must_use]
    pub fn v2_score(result: &MulticallOutcome, quote_is_token0: bool) -> u128 {
        let Some(return_data) = Self::returned(result) else {
            return 0;
        };
        if return_data.len() < 64 {
            return 0;
        }
        let r0 = U256::from_be_slice(&return_data[..32]);
        let r1 = U256::from_be_slice(&return_data[32..64]);
        let quote = if quote_is_token0 { r0 } else { r1 };
        // Wider than uint128 is non-standard/garbage return data: score it 0
        // (sorts last, like reverted/short arms), never saturate to MAX.
        u128::try_from(quote).unwrap_or(0)
    }

    /// V3 depth: the in-range `liquidity()` (uint128). A reverted probe
    /// scores 0.
    #[must_use]
    pub fn v3_score(result: &MulticallOutcome) -> u128 {
        let Some(return_data) = Self::returned(result) else {
            return 0;
        };
        if return_data.len() < 32 {
            return 0;
        }
        let liq = U256::from_be_slice(&return_data[..32]);
        // Wider than uint128 is non-standard/garbage return data: score it 0
        // (sorts last, like reverted/short arms), never saturate to MAX.
        u128::try_from(liq).unwrap_or(0)
    }
}

/// Decode a storage word's low 128 bits (the liquidity field). B256 is a
/// fixed 32-byte value, so no short-word default exists.
fn low_u128(word: &B256) -> u128 {
    let bytes = word.as_slice();
    let mut low = [0u8; 16];
    low.copy_from_slice(&bytes[16..32]);
    u128::from_be_bytes(low)
}

/// The depth probe a pool kind answers, or `None` when this index has no
/// probe for it. V4 (and any future kind the non-exhaustive enum grows) has no
/// depth probe here and scores 0 rather than being probed with `liquidity()`.
#[expect(clippy::match_same_arms)]
fn depth_selector(kind: PoolKind) -> Option<&'static [u8; 4]> {
    match kind {
        PoolKind::V2 => Some(&GET_RESERVES_SELECTOR),
        PoolKind::V3 => Some(&LIQUIDITY_SELECTOR),
        PoolKind::V4 => None,
        _ => None,
    }
}

/// The depth score for a completed probe of `kind`: V2 scores the quote-side
/// reserve, V3 its in-range liquidity, and a kind with no probe scores 0.
#[expect(clippy::match_same_arms)]
fn depth_score(kind: PoolKind, result: &MulticallOutcome, quote_is_token0: bool) -> u128 {
    match kind {
        PoolKind::V2 => OnChainLiquidityRanker::v2_score(result, quote_is_token0),
        PoolKind::V3 => OnChainLiquidityRanker::v3_score(result),
        PoolKind::V4 => 0,
        _ => 0,
    }
}

#[async_trait]
impl ConnectorLiquidityRanker for OnChainLiquidityRanker {
    async fn rank(&self, candidates: &[RankCandidate]) -> ProviderResult<Vec<(u64, u128)>> {
        let probes: Vec<(usize, Address, Bytes)> = candidates
            .iter()
            .enumerate()
            .filter_map(|(index, c)| {
                let selector = depth_selector(c.kind)?;
                Some((index, c.address, Bytes::copy_from_slice(selector)))
            })
            .collect();
        let calls: Vec<(Address, Bytes)> = probes
            .iter()
            .map(|(_, address, data)| (*address, data.clone()))
            .collect();
        let results = if calls.is_empty() {
            Vec::new()
        } else {
            multicall3_batch(&self.provider, &calls, None).await?
        };
        let mut scores = vec![0_u128; candidates.len()];
        for ((index, _, _), result) in probes.iter().zip(results) {
            let candidate = &candidates[*index];
            scores[*index] = depth_score(candidate.kind, &result, candidate.quote_is_token0);
        }
        Ok(candidates
            .iter()
            .zip(scores)
            .map(|(candidate, score)| (candidate.pool_id, score))
            .collect())
    }
}

/// The fields the shared emit/candidate helpers need off either edge flavor.
trait EdgeIds: Copy {
    fn pool_id(self) -> u64;
    fn token0_id(self) -> u64;
    fn token1_id(self) -> u64;
    fn address(self) -> Address;
}

impl EdgeIds for V2Edge {
    fn pool_id(self) -> u64 {
        self.pool_id
    }
    fn token0_id(self) -> u64 {
        self.token0_id
    }
    fn token1_id(self) -> u64 {
        self.token1_id
    }
    fn address(self) -> Address {
        self.address
    }
}

impl EdgeIds for V3Edge {
    fn pool_id(self) -> u64 {
        self.pool_id
    }
    fn token0_id(self) -> u64 {
        self.token0_id
    }
    fn token1_id(self) -> u64 {
        self.token1_id
    }
    fn address(self) -> Address {
        self.address
    }
}

/// Every `(token_id, quote_id)` connector among `idxs` (row order) with the
/// descriptors the depth ranker probes; non-(token, quote) edges drop out.
fn rank_candidates<E: EdgeIds>(
    edges: &[E],
    idxs: &[usize],
    token_id: u64,
    quote_id: u64,
    kind: PoolKind,
) -> Vec<(usize, RankCandidate)> {
    idxs.iter()
        .filter_map(|&i| {
            let e = edges[i];
            let quote_is_token0 = if e.token0_id() == token_id && e.token1_id() == quote_id {
                false
            } else if e.token1_id() == token_id && e.token0_id() == quote_id {
                true
            } else {
                return None;
            };
            Some((
                i,
                RankCandidate {
                    pool_id: e.pool_id(),
                    address: e.address(),
                    kind,
                    quote_is_token0,
                },
            ))
        })
        .collect()
}

/// Emit `(edge, token is token0)` pairs along a precomputed edge order,
/// dropping `exclude_pool` (per-call) and truncating at `limit`.
fn emit_connectors<'a, E: EdgeIds>(
    edges: &'a [E],
    order: &[usize],
    token_id: u64,
    quote_id: u64,
    exclude_pool: u64,
    limit: usize,
) -> Vec<(&'a E, bool)> {
    let mut out = Vec::new();
    for &i in order {
        let e = &edges[i];
        if e.pool_id() == exclude_pool {
            continue;
        }
        if e.token0_id() == token_id && e.token1_id() == quote_id {
            out.push((e, true));
        } else if e.token1_id() == token_id && e.token0_id() == quote_id {
            out.push((e, false));
        }
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Memoized descending-depth edge order per connector pair key.
type RankedEdgeOrder = HashMap<(u64, u64), Arc<Vec<usize>>>;

/// The parameters of one token-pair family fan query.
#[derive(Clone, Copy)]
struct FanQuery {
    token_id: u64,
    quote_id: u64,
    exclude_pool: u64,
    limit: usize,
    kind: PoolKind,
}

/// One token-pair edge family (V2 or V3): the edge list plus the pool-id,
/// address, and token adjacency every family fan reads. The two families
/// share this owner so adjacency, degree, pool/address lookup, ranking and
/// emit cannot drift between them; only the edge payload and `PoolKind` tag
/// differ.
struct TokenPairEdgeIndex<E> {
    edges: Vec<E>,
    by_pool: HashMap<u64, usize>,
    by_address: HashMap<Address, usize>,
    by_token: HashMap<u64, Vec<usize>>,
}

impl<E> Default for TokenPairEdgeIndex<E> {
    fn default() -> Self {
        Self {
            edges: Vec::new(),
            by_pool: HashMap::new(),
            by_address: HashMap::new(),
            by_token: HashMap::new(),
        }
    }
}

impl<E: EdgeIds> TokenPairEdgeIndex<E> {
    fn push(&mut self, edge: E) {
        let idx = self.edges.len();
        self.by_pool.insert(edge.pool_id(), idx);
        self.by_address.insert(edge.address(), idx);
        self.by_token.entry(edge.token0_id()).or_default().push(idx);
        self.by_token.entry(edge.token1_id()).or_default().push(idx);
        self.edges.push(edge);
    }

    fn len(&self) -> usize {
        self.edges.len()
    }

    fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    fn edge_degree(&self, token_id: u64, quote_id: u64, kind: PoolKind) -> usize {
        let Some(idxs) = self.by_token.get(&token_id) else {
            return 0;
        };
        rank_candidates(&self.edges, idxs, token_id, quote_id, kind).len()
    }

    fn pool_edge(&self, pool_id: u64) -> Option<&E> {
        self.by_pool.get(&pool_id).map(|&i| &self.edges[i])
    }

    fn edge_by_address(&self, address: Address) -> Option<&E> {
        self.by_address.get(&address).map(|&i| &self.edges[i])
    }

    async fn connectors(
        &self,
        ranker: Option<&Arc<dyn ConnectorLiquidityRanker>>,
        memo: &RwLock<RankedEdgeOrder>,
        query: FanQuery,
    ) -> Vec<(&E, bool)> {
        let FanQuery {
            token_id,
            quote_id,
            exclude_pool,
            limit,
            kind,
        } = query;
        let Some(idxs) = self.by_token.get(&token_id) else {
            return Vec::new();
        };
        let candidates = rank_candidates(&self.edges, idxs, token_id, quote_id, kind);
        if candidates.is_empty() {
            return Vec::new();
        }
        let order =
            V2ConnectorIndex::ranked_order(ranker, memo, (token_id, quote_id), &candidates).await;
        emit_connectors(&self.edges, &order, token_id, quote_id, exclude_pool, limit)
    }
}

/// The V4 managed-pool roster and its `pool_hash`, unordered token-pair, and
/// manager adjacency (the backrun V4 connector lane).
#[derive(Default)]
struct V4EdgeIndex {
    edges: Vec<V4Edge>,
    by_pool_hash: HashMap<B256, usize>,
    by_pair: HashMap<(Address, Address), Vec<usize>>,
    by_manager: HashMap<Address, Vec<usize>>,
}

impl V4EdgeIndex {
    fn push(&mut self, edge: V4Edge) {
        let idx = self.edges.len();
        self.by_pool_hash.insert(edge.pool_hash, idx);
        // V4 enforces currency0 < currency1, but a neighborhood walk may query
        // either orientation, so the pair key is canonicalized symmetric.
        let pair = if edge.token0 <= edge.token1 {
            (edge.token0, edge.token1)
        } else {
            (edge.token1, edge.token0)
        };
        self.by_pair.entry(pair).or_default().push(idx);
        self.by_manager.entry(edge.manager).or_default().push(idx);
        self.edges.push(edge);
    }

    fn edge_by_pool_hash(&self, pool_hash: B256) -> Option<&V4Edge> {
        self.by_pool_hash.get(&pool_hash).map(|&i| &self.edges[i])
    }

    fn edges_for_pair(&self, token_a: Address, token_b: Address) -> Vec<&V4Edge> {
        let pair = if token_a <= token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        self.by_pair
            .get(&pair)
            .map_or_default(|idxs| idxs.iter().map(|&i| &self.edges[i]).collect())
    }

    fn edges_for_manager(&self, manager: Address) -> Vec<&V4Edge> {
        self.by_manager
            .get(&manager)
            .map_or_default(|idxs| idxs.iter().map(|&i| &self.edges[i]).collect())
    }

    fn len(&self) -> usize {
        self.edges.len()
    }
}

/// Startup-loaded connector index: per-family edge indexes (V2/V3 token-pair
/// adjacency and the V4 managed-pool roster), the depth ranker and its per-pair
/// order memos, the roster load counters, and the unsupported-family address
/// keys.
#[derive(Default)]
pub struct V2ConnectorIndex {
    /// V2 edges + their token adjacency.
    v2: TokenPairEdgeIndex<V2Edge>,
    /// V3 edges + their token adjacency (the concentrated liquidity lane).
    v3: TokenPairEdgeIndex<V3Edge>,
    /// V4 managed-pool roster + its adjacency (the backrun V4 lane).
    v4: V4EdgeIndex,
    /// Outcome counts of the most recent V4 population projection.
    v4_last_load: V4RosterLoad,
    /// Outcome counts of the most recent V2 population projection.
    v2_last_load: FamilyRosterLoad,
    /// Outcome counts of the most recent V3 population projection.
    v3_last_load: FamilyRosterLoad,
    /// Chain-scoped pool families this index does NOT type, keyed by the
    /// address a frame touches: a unified `pools` row's address is the pool
    /// contract, a `managed_pools` row's is the pool MANAGER
    /// (`pool_managers.address`). The descriptor seam consults this so an
    /// unsupported family observes loudly instead of dropping into an
    /// unexplained no-candidate.
    unsupported_by_address: HashMap<Address, String>,
    ranker: Option<Arc<dyn ConnectorLiquidityRanker>>,
    /// Memoized descending-depth edge order per `(token_id, quote_id)` — the
    /// memo is what keeps the per-frame fan cost unchanged (first touch
    /// ranks once; every later frame reads the cached order). A concurrent
    /// first-touch stampede may rank twice; last write wins (benign — the
    /// steady state is identical).
    ranked_v2: RwLock<RankedEdgeOrder>,
    ranked_v3: RwLock<RankedEdgeOrder>,
}

impl fmt::Debug for V2ConnectorIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V2ConnectorIndex")
            .field("edges", &self.v2.edges.len())
            .field("v3_edges", &self.v3.edges.len())
            .field("ranker", &self.ranker.is_some())
            .field("ranked_v2_pairs", &self.ranked_v2.read().len())
            .field("ranked_v3_pairs", &self.ranked_v3.read().len())
            .field("by_pool", &self.v2.by_pool.len())
            .field("by_address", &self.v2.by_address.len())
            .field("by_token", &self.v2.by_token.len())
            .field("v3_by_pool", &self.v3.by_pool.len())
            .field("v3_by_address", &self.v3.by_address.len())
            .field("v3_by_token", &self.v3.by_token.len())
            .field("v4_edges", &self.v4.edges.len())
            .field("v4_by_pool_hash", &self.v4.by_pool_hash.len())
            .field("v4_by_pair", &self.v4.by_pair.len())
            .field("v4_by_manager", &self.v4.by_manager.len())
            .field("v4_last_load", &self.v4_last_load)
            .field("v2_last_load", &self.v2_last_load)
            .field("v3_last_load", &self.v3_last_load)
            .field("unsupported_by_address", &self.unsupported_by_address.len())
            .finish()
    }
}

/// Project the DB species manifest's layout id onto the pool engine's layout.
const fn connector_slot_layout(
    layout: degenbot_db::species::SlotLayout,
) -> ConcentratedLiquiditySlotLayout {
    match layout {
        degenbot_db::species::SlotLayout::UniswapV3 => ConcentratedLiquiditySlotLayout::UniswapV3,
        degenbot_db::species::SlotLayout::PancakeV3 => ConcentratedLiquiditySlotLayout::PancakeV3,
    }
}

/// The storage-slot layout this index decodes a V3 fork's rows under, or `None`
/// for a fork it does not index. The DB species manifest is the one owner of
/// the V3 fork list and its per-fork layout.
#[must_use]
pub fn v3_fork_layout(kind: &str) -> Option<ConcentratedLiquiditySlotLayout> {
    let species = degenbot_db::species::manifest().get(kind)?;
    if species.family != degenbot_db::species::Family::V3 {
        return None;
    }
    species.slot_layout.map(connector_slot_layout)
}

impl V2ConnectorIndex {
    /// Build the whole connector index from one coherent roster read: the V2
    /// edges with their discovered fees, every supported V3 fork's edges with
    /// its storage layout, the V4 managed-pool roster, and the
    /// unsupported-family descriptor keys.
    ///
    /// The roster is ONE value read inside one database transaction
    /// ([`degenbot_db::read_session::PoolChainReadSession::connector_roster`]),
    /// so the four populations cannot come from four cuts. The projection below
    /// converts each column to its target type: a column that does not fit is
    /// skipped and counted, never a boot failure.
    ///
    /// The V2 population is read before the V3, V4, and unsupported ones — the
    /// edge order the pre-ranking path serves. V3 rows are
    /// grouped by this index's fork table, so a fork's own rows stay contiguous
    /// in that table's order rather than the manifest's.
    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn from_connector_roster(roster: &ConnectorRoster) -> Self {
        let chain_id = roster.chain_id();
        let mut index = Self::default();
        let v2_rows = roster.v2();
        let v2_total = v2_rows.len();
        let mut v2_loaded = 0usize;
        for row in v2_rows {
            let (Ok(pool_id), Ok(token0_id), Ok(token1_id)) = (
                u64::try_from(row.pool.id),
                u64::try_from(row.pool.token0_id),
                u64::try_from(row.pool.token1_id),
            ) else {
                tracing::warn!(
                    chain_id,
                    pool_address = %row.pool.address,
                    "v2 connector roster row skipped: column out of range for target type"
                );
                continue;
            };
            let Some((variant, stable_swap)) = v2_dex_identity(&row.pool.kind, row.stable) else {
                tracing::warn!(
                    chain_id,
                    pool_address = %row.pool.address,
                    kind = %row.pool.kind,
                    "v2 connector roster row skipped: unsupported DEX identity"
                );
                continue;
            };
            index.push_edge(V2Edge {
                pool_id,
                token0_id,
                token1_id,
                address: row.pool.address,
                fees: V2FeePair::from_discovered(
                    Some(row.fee_token0),
                    Some(row.fee_token1),
                    Some(row.fee_denominator),
                ),
                variant,
                factory: row.exchange.factory,
                stable_swap,
            });
            v2_loaded += 1;
        }
        index.v2_last_load = FamilyRosterLoad {
            total: v2_total,
            loaded: v2_loaded,
            skipped: v2_total - v2_loaded,
        };
        let v3_rows = roster.v3();
        let v3_total = v3_rows.len();
        let mut v3_loaded = 0usize;
        for species in degenbot_db::species::species_of(degenbot_db::species::Family::V3) {
            let Some(layout) = species.slot_layout.map(connector_slot_layout) else {
                continue;
            };
            let fork = species.kind.as_str();
            for row in v3_rows.iter().filter(|row| row.kind == fork) {
                let (Ok(pool_id), Ok(token0_id), Ok(token1_id)) = (
                    u64::try_from(row.pool_id),
                    u64::try_from(row.token0_id),
                    u64::try_from(row.token1_id),
                ) else {
                    tracing::warn!(
                        chain_id,
                        fork,
                        pool_id = row.pool_id,
                        "v3 connector roster row skipped: column out of range for target type"
                    );
                    continue;
                };
                let (Ok(fee), Ok(tick_spacing)) = (
                    u32::try_from(row.fee_token0),
                    i32::try_from(row.tick_spacing),
                ) else {
                    tracing::warn!(
                        chain_id,
                        fork,
                        pool_id = row.pool_id,
                        "v3 connector roster row skipped: fee/tick_spacing out of range for target type"
                    );
                    continue;
                };
                let Ok(address) = row.address.parse() else {
                    tracing::warn!(
                        chain_id,
                        fork,
                        pool_id = row.pool_id,
                        address = %row.address,
                        "v3 connector roster row skipped: unparseable address"
                    );
                    continue;
                };
                index.push_v3_edge(V3Edge {
                    pool_id,
                    token0_id,
                    token1_id,
                    address,
                    fee,
                    tick_spacing,
                    layout,
                });
                v3_loaded += 1;
            }
        }
        for row in v3_rows {
            if v3_fork_layout(&row.kind).is_none() {
                tracing::warn!(
                    chain_id,
                    kind = %row.kind,
                    pool_id = row.pool_id,
                    "v3 connector roster row skipped: unknown fork"
                );
            }
        }
        index.v3_last_load = FamilyRosterLoad {
            total: v3_total,
            loaded: v3_loaded,
            skipped: v3_total - v3_loaded,
        };
        index.load_v4_roster(roster);
        index.load_unsupported_roster(roster);
        index
    }

    /// In-memory edge insertion (the loader's body; pub so external
    /// pipelines/tests can assemble a fixture index without a DB).
    pub fn push_edge(&mut self, edge: V2Edge) {
        self.v2.push(edge);
    }

    /// In-memory V3 edge insertion (the loader's body; pub for fixture
    /// assembly — see [`Self::push_edge`]).
    pub fn push_v3_edge(&mut self, edge: V3Edge) {
        self.v3.push(edge);
    }

    /// In-memory V4 edge insertion (the loader's body; pub for fixture
    /// assembly — see [`Self::push_edge`]).
    pub fn push_v4_edge(&mut self, edge: V4Edge) {
        self.v4.push(edge);
    }

    /// Attach the live depth ranker (call once at startup, before frames
    /// flow). Without one, truncation degrades to DB row order — the
    /// offline fallback, never the hot path.
    pub fn set_ranker(&mut self, ranker: Arc<dyn ConnectorLiquidityRanker>) {
        self.ranker = Some(ranker);
    }

    /// One ranked edge order per `(token, quote)` pair: memo hit answers with
    /// zero reads; a miss ranks ONCE (all candidates, unbounded — the memo
    /// then serves any per-frame cap) and stores the descending-depth order.
    ///
    /// A failed rank is never memoized: this frame serves DB row order, and the
    /// pair is ranked again on its next first-touch, so an outage cannot pin a
    /// degenerate order for the process lifetime.
    async fn ranked_order(
        ranker: Option<&Arc<dyn ConnectorLiquidityRanker>>,
        memo: &RwLock<RankedEdgeOrder>,
        key: (u64, u64),
        candidates: &[(usize, RankCandidate)],
    ) -> Arc<Vec<usize>> {
        if let Some(order) = memo.read().get(&key).cloned() {
            return order;
        }
        let row_order = || -> Vec<usize> { candidates.iter().map(|(i, _)| *i).collect() };
        let Some(ranker) = ranker else {
            let order = Arc::new(row_order());
            memo.write().insert(key, Arc::clone(&order));
            return order;
        };
        let descs: Vec<RankCandidate> = candidates.iter().map(|(_, c)| *c).collect();
        // A failed rank is not an order: serve row order for this frame and
        // leave the memo untouched, so the next first-touch ranks again.
        let Ok(scores) = ranker.rank(&descs).await else {
            return Arc::new(row_order());
        };
        let by_pool: HashMap<u64, u128> = scores.into_iter().collect();
        let mut weights: Vec<(usize, u128)> = candidates
            .iter()
            .map(|(i, c)| (*i, by_pool.get(&c.pool_id).copied().unwrap_or(0)))
            .collect();
        // Descending depth; the stable sort keeps DB row order as the
        // tiebreak.
        weights.sort_by_key(|(_, depth)| std::cmp::Reverse(*depth));
        let order = Arc::new(weights.into_iter().map(|(i, _)| i).collect());
        memo.write().insert(key, Arc::clone(&order));
        order
    }

    /// The V2 edge degree for a `(token, quote)` pair: how many indexed
    /// edges actually connect the two. The per-frame quote selector reads
    /// this to keep only quotes the touched token really trades against.
    #[must_use]
    pub fn edge_degree(&self, token_id: u64, quote_id: u64) -> usize {
        self.v2.edge_degree(token_id, quote_id, PoolKind::V2)
    }

    /// The V3 edge degree — the V3 half of the per-frame quote selector.
    #[must_use]
    pub fn v3_edge_degree(&self, token_id: u64, quote_id: u64) -> usize {
        self.v3.edge_degree(token_id, quote_id, PoolKind::V3)
    }

    /// The edge of a known pool id.
    #[must_use]
    pub fn pool_edge(&self, pool_id: u64) -> Option<&V2Edge> {
        self.v2.pool_edge(pool_id)
    }

    /// The edge of a pool by on-chain address (the feed frames name pools by
    /// address; the index id map resolves them).
    #[must_use]
    pub fn edge_by_address(&self, address: Address) -> Option<&V2Edge> {
        self.v2.edge_by_address(address)
    }

    /// Connector candidates for a two-hop WETH-denominated backrun: pools
    /// trading `token_id` against `quote_id` (usually WETH), excluding
    /// `exclude_pool` (the affected pool). Returns `(pool edge, token is
    /// token0)` so the caller can orient hops without re-deriving, bounded
    /// by `limit` in DESCENDING LIVE DEPTH (first touch runs one Multicall3
    /// batch, further frames walk the memo).
    pub async fn connectors(
        &self,
        token_id: u64,
        quote_id: u64,
        exclude_pool: u64,
        limit: usize,
    ) -> Vec<(&V2Edge, bool)> {
        self.v2
            .connectors(
                self.ranker.as_ref(),
                &self.ranked_v2,
                FanQuery {
                    token_id,
                    quote_id,
                    exclude_pool,
                    limit,
                    kind: PoolKind::V2,
                },
            )
            .await
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.v2.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.v2.is_empty()
    }

    /// The loaded V3 edge count (the B2-concentrated-liquidity lane surface).
    #[must_use]
    pub fn v3_len(&self) -> usize {
        self.v3.len()
    }
}

// ───────────────────────── V3 edges ─────────────────────────

/// One V3 edge: identity + the seed facts admission needs (fee in the 1e6
/// convention + tick spacing) without a second scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V3Edge {
    pub pool_id: u64,
    pub token0_id: u64,
    pub token1_id: u64,
    pub address: Address,
    /// The pool's fee, `bips` of 1e6 (3000 = 0.3%) -- the composer's unit.
    pub fee: u32,
    pub tick_spacing: i32,
    /// The fork's storage-slot layout — the replay scratch reads
    /// `liquidity`/tick words at layout-specific slots, so a mislabeled
    /// Pancake edge stages a garbage map and every anchored chain dies
    /// `sequence_unavailable`.
    pub layout: ConcentratedLiquiditySlotLayout,
}

impl V2ConnectorIndex {
    /// Boot-time provenance probe: for each fork layout in the loaded
    /// roster, sample one pool and assert the layout's `liquidity` storage
    /// slot actually holds the on-chain `liquidity()` value. A fork labeled
    /// with the wrong layout reads garbage — the exact bug class that
    /// silently killed every Pancake-anchored chain (`sequence_unavailable`)
    /// — so the roster refuses to serve until the fork table is honest.
    /// Verdicts: both-zero is inconclusive (a dead pool agrees with any
    /// layout); one retry absorbs block-boundary races between the two
    /// reads.
    ///
    /// # Errors
    ///
    /// A sampled layout mismatch (a String naming the pool). Transport
    /// failures WARN and pass (an offline boot cannot verify); the caller
    /// disables the lane on a mismatch (loud, never silent).
    pub async fn verify_sampled_layouts(
        &self,
        provider: &Arc<AlloyProvider>,
    ) -> Result<(), String> {
        use degenbot_rpc::abi::{ContractRead, IUniswapV3Pool};

        // One deterministic sample per distinct layout (lowest pool_id).
        let mut samples: hashbrown::HashMap<ConcentratedLiquiditySlotLayout, &V3Edge> =
            hashbrown::HashMap::new();
        for edge in &self.v3.edges {
            match samples.get(&edge.layout) {
                Some(best) if best.pool_id <= edge.pool_id => {}
                _ => {
                    samples.insert(edge.layout, edge);
                }
            }
        }
        for (layout, edge) in samples {
            let mut mismatch = None;
            for _ in 0..2 {
                // Transport failure is INCONCLUSIVE at boot (a hermetic or
                // offline boot has no node) — warn and continue; only a
                // satisfy-both-reads MISMATCH refuses the lane.
                let onchain = match provider
                    .read(edge.address, IUniswapV3Pool::liquidityCall {}, None)
                    .await
                {
                    Ok(v) => u128::try_from(U256::from(v)).unwrap_or(u128::MAX),
                    Err(e) => {
                        tracing::warn!(
                            pool = %edge.address,
                            error = %e,
                            "layout probe: node unreachable - fork layouts UNVERIFIED this boot"
                        );
                        // This sample is inconclusive; continue verifying the
                        // remaining sampled layouts instead of abandoning them.
                        break;
                    }
                };
                let word = match provider
                    .get_storage_at(&edge.address, U256::from(layout.liquidity_slot()), None)
                    .await
                {
                    Ok(w) => w,
                    Err(e) => {
                        tracing::warn!(
                            pool = %edge.address,
                            error = %e,
                            "layout probe: node unreachable - fork layouts UNVERIFIED this boot"
                        );
                        // This sample is inconclusive; continue verifying the
                        // remaining sampled layouts instead of abandoning them.
                        break;
                    }
                };
                // The liquidity field packs the LOW 128 bits of the word
                // (pinned by `v3_liquidity_slot_packs_low_128_bits`). B256 is
                // exactly 32 bytes, so the slice copy is infallible — never
                // default a malformed read to zero.
                let stored = low_u128(&word);
                #[expect(
                    clippy::match_same_arms,
                    reason = "Conforms and Inconclusive are distinct layout verdicts; each comment records why it skips the sample"
                )]
                match layout_verdict(onchain, stored) {
                    LayoutVerdict::Conforms => {
                        mismatch = None;
                        break;
                    }
                    // A dead pool agrees with any layout — skip the sample.
                    LayoutVerdict::Inconclusive => {
                        mismatch = None;
                        break;
                    }
                    // Retry once (block-boundary races); then fail loud.
                    LayoutVerdict::Mismatch => {
                        mismatch = Some(format!(
                            "on-chain liquidity()={onchain}, but storage at slot {} for layout {layout:?} reads {stored}",
                            layout.liquidity_slot(),
                        ));
                    }
                }
            }
            if let Some(detail) = mismatch {
                return Err(format!(
                    "fork layout table is dishonest: sample {} ({layout:?}) {detail}",
                    edge.address,
                ));
            }
        }
        Ok(())
    }

    /// V3 connector candidates trading `token_id` against `quote_id`, same
    /// contract as [`Self::connectors`]: `(edge, token is token0)`, ranked
    /// by in-range liquidity.
    pub async fn v3_connectors(
        &self,
        token_id: u64,
        quote_id: u64,
        exclude_pool: u64,
        limit: usize,
    ) -> Vec<(&V3Edge, bool)> {
        self.v3
            .connectors(
                self.ranker.as_ref(),
                &self.ranked_v3,
                FanQuery {
                    token_id,
                    quote_id,
                    exclude_pool,
                    limit,
                    kind: PoolKind::V3,
                },
            )
            .await
    }

    /// A V3 pool's edge by on-chain address.
    #[must_use]
    pub fn v3_edge_by_address(&self, address: Address) -> Option<&V3Edge> {
        self.v3.edge_by_address(address)
    }

    /// A V3 pool's edge by pool id (the walker-cycle → index-edge join).
    #[must_use]
    pub fn v3_pool_edge(&self, pool_id: u64) -> Option<&V3Edge> {
        self.v3.pool_edge(pool_id)
    }

    /// The flat `(token0_id, token1_id, pool_id, PoolKind)` edge list the
    /// discovery walker builds its `PathGraph` from — the SAME loaded edge
    /// set every fan reads; `PoolKind` carries the pool-table family.
    #[must_use]
    pub fn path_edges(&self) -> Vec<(u64, u64, u64, PoolKind)> {
        self.v2
            .edges
            .iter()
            .map(|e| (e.token0_id, e.token1_id, e.pool_id, PoolKind::V2))
            .chain(
                self.v3
                    .edges
                    .iter()
                    .map(|e| (e.token0_id, e.token1_id, e.pool_id, PoolKind::V3)),
            )
            .collect()
    }
}

// ───────────────────────── V4 edges (backrun roster) ─────────────────────────

impl V2ConnectorIndex {
    /// Project the roster's V4 population onto the managed-pool roster.
    ///
    /// Hooked pools are excluded: backrun replay does not model hook
    /// intervention, so their post-states cannot be replayed. One INFO line
    /// reports the totals (loaded rows, excluded hooked rows).
    fn load_v4_roster(&mut self, roster: &ConnectorRoster) {
        let chain_id = roster.chain_id();
        let rows = roster.v4();
        let total = rows.len();
        let mut loaded = 0usize;
        let mut excluded_hooked = 0usize;
        let mut skipped = 0usize;
        for row in rows {
            if row.hooks != Address::ZERO {
                excluded_hooked += 1;
                continue;
            }
            let converted = (|| -> Result<_, &'static str> {
                Ok((
                    u64::try_from(row.managed_pool_id).map_err(|_| "managed_pool_id")?,
                    u32::try_from(row.fee_currency0).map_err(|_| "fee_currency0")?,
                    u32::try_from(row.fee_currency1).map_err(|_| "fee_currency1")?,
                    i32::try_from(row.tick_spacing).map_err(|_| "tick_spacing")?,
                ))
            })();
            let (db_pool_id, fee, fee_currency1, tick_spacing) = match converted {
                Ok(values) => values,
                Err(field) => {
                    skipped += 1;
                    tracing::warn!(
                        chain_id,
                        pool_hash = %row.pool_hash,
                        field,
                        "v4 connector roster row skipped: column out of range for target type"
                    );
                    continue;
                }
            };
            self.push_v4_edge(V4Edge {
                pool_hash: row.pool_hash,
                manager: row.manager.address,
                state_view: row.manager.state_view,
                token0: row.token0.address,
                token1: row.token1.address,
                fee,
                fee_currency1,
                tick_spacing,
                hooks: row.hooks,
                db_pool_id,
            });
            loaded += 1;
        }
        self.v4_last_load = V4RosterLoad {
            total,
            loaded,
            excluded_hooked,
            skipped,
        };
        tracing::info!(
            chain_id,
            loaded,
            total,
            excluded_hooked,
            skipped,
            "v4 connector roster loaded"
        );
    }

    /// The V4 edge of a known `pool_hash`.
    #[must_use]
    pub fn v4_edge_by_pool_hash(&self, pool_hash: B256) -> Option<&V4Edge> {
        self.v4.edge_by_pool_hash(pool_hash)
    }

    /// Every V4 edge touching the unordered token pair `(token_a, token_b)` —
    /// the neighborhood walk. Orientation is recovered from the edge's
    /// `token0` / `token1`.
    #[must_use]
    pub fn v4_edges_for_pair(&self, token_a: Address, token_b: Address) -> Vec<&V4Edge> {
        self.v4.edges_for_pair(token_a, token_b)
    }

    /// Every V4 edge owned by `manager` — the per-manager descriptor set.
    #[must_use]
    pub fn v4_edges_for_manager(&self, manager: Address) -> Vec<&V4Edge> {
        self.v4.edges_for_manager(manager)
    }

    /// The loaded V4 edge count.
    #[must_use]
    pub fn v4_len(&self) -> usize {
        self.v4.len()
    }

    /// Outcome counts of the most recent V4 population projection.
    #[must_use]
    pub fn v4_last_load(&self) -> V4RosterLoad {
        self.v4_last_load
    }

    /// Outcome counts of the most recent V2 population projection.
    #[must_use]
    pub fn v2_last_load(&self) -> FamilyRosterLoad {
        self.v2_last_load
    }

    /// Outcome counts of the most recent V3 population projection.
    #[must_use]
    pub fn v3_last_load(&self) -> FamilyRosterLoad {
        self.v3_last_load
    }

    /// Project the roster's unsupported-family population onto the descriptor
    /// keys.
    ///
    /// Keys are the address a frame touches: a unified `pools` row's address
    /// is the pool contract, a `managed_pools` row's is the pool MANAGER. An
    /// INFO line reports the total with a per-kind breakdown so a future
    /// family present in the DB is legible at boot.
    fn load_unsupported_roster(&mut self, roster: &ConnectorRoster) {
        let chain_id = roster.chain_id();
        let mut by_address = HashMap::new();
        let mut by_kind: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for row in roster.unsupported() {
            *by_kind.entry(row.kind.clone()).or_default() += 1;
            by_address.insert(row.address, row.kind.clone());
        }
        let total = by_address.len();
        let kinds = by_kind.len();
        self.unsupported_by_address = by_address;
        tracing::info!(
            chain_id,
            total,
            kinds,
            ?by_kind,
            "unsupported-family roster loaded"
        );
    }

    /// The `kind` of an address whose pool family this index does not type
    /// (`None` for a supported or unrecorded address).
    #[must_use]
    pub fn unsupported_kind(&self, address: Address) -> Option<&str> {
        self.unsupported_by_address
            .get(&address)
            .map(String::as_str)
    }

    /// The loaded unsupported-family count.
    #[must_use]
    pub fn unsupported_len(&self) -> usize {
        self.unsupported_by_address.len()
    }
}

// ───────────────────────── startup evidence (LIVE) ─────────────────────────

/// The canonical mainnet WETH address for the ranking's evidence probe.
const EVIDENCE_QUOTE: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
/// The canonical mainnet USDC address for the ranking's evidence probe.
const EVIDENCE_TOKEN: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
/// The canonical (deepest) mainnet USDC/WETH Uniswap V2 pair — with a live
/// ranker attached, it must top the `(USDC, WETH)` connector ranking.
const EVIDENCE_DEEP_PAIR: Address = address!("b4e16d0168e52d35cacd2c6185b44281ec28c9dc");

/// Startup evidence (a LIVE probe — not a fixture, not a test): with a
/// ranker attached, the top of the USDC/WETH connector ranking must be the
/// canonical deep pair. The driver logs the `Err` loudly in evidence
/// mode, so a mis-ranked or row-ordered index announces itself instead of
/// silently truncating by age.
///
/// The id join reads the chain's typed token catalog the boot already holds —
/// one coherent snapshot of the token rows, and no database handle or per-call
/// data door here. The ranking itself is RPC, so it runs after the catalog read
/// and never inside a read session.
///
/// # Errors
///
/// `Err(String)` names the miss: a catalog without both token rows, an index
/// lacking the deep pair, or the observed ranking top.
pub async fn deep_pair_ranking_evidence(
    index: &V2ConnectorIndex,
    catalog: &TokenCatalog,
) -> Result<(), String> {
    let (Some(quote_id), Some(token_id)) = (
        catalog.token_id(&EVIDENCE_QUOTE),
        catalog.token_id(&EVIDENCE_TOKEN),
    ) else {
        return Err("rank evidence: USDC/WETH token ids missing from the DB".into());
    };
    let deep = index.edge_by_address(EVIDENCE_DEEP_PAIR).ok_or_else(|| {
        "rank evidence: canonical USDC/WETH pool absent from the index".to_string()
    })?;
    let ranked = index.connectors(token_id, quote_id, 0, index.len()).await;
    match ranked.first() {
        Some((top, _)) if top.pool_id == deep.pool_id => Ok(()),
        Some((top, _)) => Err(format!(
            "rank evidence: deep pair {} did NOT top the ranking (observed top: {})",
            deep.pool_id, top.pool_id
        )),
        None => Err("rank evidence: no USDC/WETH connectors ranked".into()),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use degenbot_db::fixture::FixtureDb;
    use degenbot_db::read_session::{
        CursorPeek, FinalityFacts, Observation, ObservationError, ObservationFacts,
        ObservationProvider, PoolChainScope,
    };

    /// The head facts a fixture provider reports. The roster read is
    /// evidence-class observation only, so these facts name a chain head and
    /// carry no finalized watermark.
    struct FixtureHead;

    impl ObservationProvider for FixtureHead {
        type Observe<'a> = std::future::Ready<Result<ObservationFacts, ObservationError>>;
        type Finalize<'a> = std::future::Ready<Result<FinalityFacts, ObservationError>>;

        fn observe(&self) -> Self::Observe<'_> {
            std::future::ready(Ok(ObservationFacts {
                observed_at_ms: 0,
                chain_head: 21_000_000,
                finalized: None,
            }))
        }

        fn finalize(&self, _peek: CursorPeek) -> Self::Finalize<'_> {
            std::future::ready(Err(ObservationError::Provider {
                fault: "this harness reads no finalized cursor".into(),
            }))
        }
    }

    /// The evidence a fixture provider mints, through the same validation a
    /// production provider's facts go through: a test cannot fabricate one.
    #[expect(
        clippy::panic,
        reason = "a fixture provider that cannot mint evidence is a harness defect"
    )]
    fn observation() -> Observation {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let mut future = std::pin::pin!(Observation::acquire(&FixtureHead));
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(Ok(observation)) => observation,
            Poll::Ready(Err(error)) => panic!("the fixture head mints no evidence: {error}"),
            Poll::Pending => panic!("a ready-provider observation resolves on its first poll"),
        }
    }

    /// A throwaway directory a seeded database lives in: the roster read is
    /// path-scoped, so the seed and the read never share one in-memory handle.
    pub(super) struct TempDatabase {
        dir: PathBuf,
    }

    impl TempDatabase {
        fn new() -> (Self, PathBuf) {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "degenbot-connector-index-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("connector-index.db");
            (Self { dir }, path)
        }
    }

    impl Drop for TempDatabase {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A fresh database file plus a write handle over it.
    pub(super) fn write_database() -> (TempDatabase, PathBuf, FixtureDb) {
        let (dir, path) = TempDatabase::new();
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        (dir, path, db)
    }

    /// Insert the one exchange row a roster fixture seeds (id 1).
    pub(super) fn insert_exchange(
        conn: &rusqlite::Connection,
        chain_id: i64,
        name: &str,
        active: i64,
        factory: &str,
    ) {
        conn.execute(
            "INSERT INTO exchanges (id, chain_id, name, active, factory) \
             VALUES (1, ?1, ?2, ?3, ?4)",
            rusqlite::params![chain_id, name, active, factory],
        )
        .unwrap();
    }

    /// The roster one chain-only session reads through the production door.
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path cannot satisfy the door's late-bound session lifetime, so the \
                  closure states the call instead"
    )]
    fn roster_at(path: &Path, chain_id: i64) -> ConnectorRoster {
        let (db, _state) = FixtureDb::open(path).unwrap();
        let scope = PoolChainScope::chain(path, chain_id).unwrap();
        db.observe_pool_chain(&scope, observation(), |session| session.connector_roster())
            .unwrap()
    }

    /// The index one roster read builds.
    pub(super) fn index_at(path: &Path, chain_id: i64) -> V2ConnectorIndex {
        V2ConnectorIndex::from_connector_roster(&roster_at(path, chain_id))
    }

    fn edge(pool_id: u64, t0: u64, t1: u64) -> V2Edge {
        V2Edge {
            pool_id,
            token0_id: t0,
            token1_id: t1,
            address: Address::new([u8::try_from(pool_id).unwrap_or(0); 20]),
            fees: V2FeePair::from_discovered(Some(3), Some(3), Some(1_000)),
            variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
            factory: alloy::primitives::Address::ZERO,
            stable_swap: false,
        }
    }

    #[tokio::test]
    async fn adjacency_and_orientation() {
        let mut ix = V2ConnectorIndex::default();
        ix.push_edge(edge(1, 20, 10));
        ix.push_edge(edge(2, 10, 20));
        ix.push_edge(edge(3, 20, 30));

        // Connectors for TOK=20 against quote=10: pools 1 (tok is t0) and
        // 2 (tok is t1); pool 3 doesn't touch 10.
        let c = ix.connectors(20, 10, 0, 10).await;
        assert_eq!(c.len(), 2, "both V2 edges trading (20,10) surface");
        assert_eq!(c[0].0.pool_id, 1);
        assert!(c[0].1, "pool 1 has TOK as token0");
        assert_eq!(c[1].0.pool_id, 2);
        assert!(!c[1].1, "pool 2 has TOK as token1");

        // Exclusion drops the affected pool.
        let c = ix.connectors(20, 10, 2, 10).await;
        assert_eq!(c.len(), 1, "only pool 1 after excluding 2");

        // Limit bounds the fan-out.
        let c = ix.connectors(20, 10, 0, 1).await;
        assert_eq!(c.len(), 1);

        assert!(ix.pool_edge(3).is_some());
        assert!(ix.pool_edge(99).is_none());
    }

    #[tokio::test]
    async fn edge_degree_counts_only_pair_edges() {
        let mut ix = V2ConnectorIndex::default();
        // (20, 10) edges: 1, 2; (20, 30): 3; V3 (20, 10): 12.
        ix.push_edge(edge(1, 20, 10));
        ix.push_edge(edge(2, 10, 20));
        ix.push_edge(edge(3, 20, 30));
        ix.push_v3_edge(V3Edge {
            pool_id: 12,
            token0_id: 20,
            token1_id: 10,
            address: Address::new([12; 20]),
            fee: 500,
            tick_spacing: 10,
            layout: ConcentratedLiquiditySlotLayout::UniswapV3,
        });

        assert_eq!(ix.edge_degree(20, 10), 2);
        assert_eq!(ix.edge_degree(20, 30), 1);
        assert_eq!(ix.edge_degree(30, 10), 0);
        assert_eq!(ix.v3_edge_degree(20, 10), 1);
        assert_eq!(ix.v3_edge_degree(20, 30), 0);
    }

    /// A `pools` row under a family the index cannot type must not disable the
    /// V2 population: the recognized row still indexes, and the unknown one
    /// reaches the unsupported-family keys rather than refusing the roster.
    #[test]
    fn roster_tolerates_unsupported_pool_kind() {
        const TOK: Address = Address::new([0x31; 20]);
        const OTHER: Address = Address::new([0x32; 20]);
        const PAIR: Address = Address::new([0xB1; 20]);
        const LFJ: Address = Address::new([0xB2; 20]);
        let (_dir, path, db) = write_database();
        let tok_id = u64::try_from(
            db.get_or_create_erc20_token(1, &TOK.to_checksum(None), None, None, None)
                .unwrap(),
        )
        .unwrap();
        let other_id = u64::try_from(
            db.get_or_create_erc20_token(1, &OTHER.to_checksum(None), None, None, None)
                .unwrap(),
        )
        .unwrap();
        {
            let conn = db.lock();
            insert_exchange(
                &conn,
                1,
                "test",
                0,
                "0x0000000000000000000000000000000000000001",
            );
            for (id, addr, kind) in [(1_i64, PAIR, "uniswap_v2"), (2_i64, LFJ, "lfj_binned")] {
                conn.execute(
                    "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                     VALUES (?1, ?2, 1, ?3, ?4, ?5, 1)",
                    rusqlite::params![
                        id,
                        addr.to_checksum(None),
                        kind,
                        tok_id.cast_signed(),
                        other_id.cast_signed()
                    ],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO uniswap_v2_pools \
                 (pool_id, fee_token0, fee_token1, fee_denominator) VALUES (1, 3, 3, 1000)",
                [],
            )
            .unwrap();
        }

        drop(db);
        let ix = index_at(&path, 1);
        assert!(
            ix.edge_by_address(PAIR).is_some(),
            "the recognized V2 pair still indexes"
        );
        assert_eq!(ix.unsupported_kind(LFJ), Some("lfj_binned"));
        assert!(
            degenbot_db::schema::table::is_lfj_kind("lfj_binned"),
            "the D8 roster kind is a DECLARED graph kind, not unclassifiable"
        );
    }

    /// A discovered V2 species fee is projected onto its connector edge.
    /// Aerodrome volatile pools are per-pool, so a 0.05% row must remain 0.05%
    /// instead of inheriting the historical 0.3% V2 lane default.
    #[test]
    fn roster_projects_the_discovered_non_default_v2_fee_onto_the_edge() {
        use degenbot_db::V2PoolRowInput;

        const TOKEN0: Address = Address::new([0x41; 20]);
        const TOKEN1: Address = Address::new([0x42; 20]);
        const PAIR: Address = Address::new([0x43; 20]);
        let (_dir, path, db) = write_database();
        {
            let conn = db.lock();
            insert_exchange(
                &conn,
                8453,
                "aerodrome_v2",
                1,
                "0x420DD381b31aEf6683db6B902084cB0FFECe40Da",
            );
        }
        db.upsert_v2_pools(
            8453,
            "aerodrome_v2",
            1,
            10_000,
            &[V2PoolRowInput {
                address: PAIR,
                token0_address: TOKEN0,
                token1_address: TOKEN1,
                fee_token0: 5,
                fee_token1: 7,
                stable: Some(false),
            }],
        )
        .unwrap();

        drop(db);
        let index = index_at(&path, 8453);
        let edge = index.edge_by_address(PAIR).expect("discovered edge");
        let fees = edge.fees.resolve().expect("representable discovered fee");
        assert_eq!(fees.token0.executor_bips(), 5);
        assert_eq!(fees.token1.executor_bips(), 7);
    }

    /// Every supported V3 variant table feeds the roster, chain-filtered.
    /// Regression (tx 0x3dcfe class): only `uniswap_v3_pools` was loaded, so
    /// Pancake/Sushi V3 pools were invisible descriptors — a frame swapping
    /// through one extracted as `Unsupported` and dropped before admission,
    /// producing zero path registrations with no signal anywhere.
    #[test]
    fn roster_v3_admits_every_v3_variant_table_for_the_chain() {
        const TOK: Address = Address::new([0x11; 20]);
        const OTHER: Address = Address::new([0x22; 20]);
        let (_dir, path, db) = write_database();

        let tok_id = db
            .get_or_create_erc20_token(1, &TOK.to_checksum(None), None, None, None)
            .unwrap();
        let tok_id = u64::try_from(tok_id).unwrap();
        let _other_id = db
            .get_or_create_erc20_token(1, &OTHER.to_checksum(None), None, None, None)
            .unwrap();

        let conn = db.lock();
        insert_exchange(
            &conn,
            1,
            "test",
            0,
            "0x0000000000000000000000000000000000000001",
        );

        // One pool per V3 variant; Aerodrome is base-only in the registry.
        let variants: [(&str, &str, i64); 4] = [
            ("uniswap_v3", "uniswap_v3_pools", 1),
            ("pancakeswap_v3", "pancakeswap_v3_pools", 1),
            ("sushiswap_v3", "sushiswap_v3_pools", 1),
            // Aerodrome seeded on 8453: a chain-1 index must NOT carry it.
            ("aerodrome_v3", "aerodrome_v3_pools", 8453),
        ];
        for (i, (kind, variant_table, chain)) in variants.iter().enumerate() {
            let id = 50 + i64::try_from(i).unwrap();
            let addr = format!("{:?}", Address::new([u8::try_from(i).unwrap() + 0xB0; 20]));
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
                rusqlite::params![
                    id,
                    addr,
                    chain,
                    kind,
                    tok_id.cast_signed(),
                    (tok_id + 1).cast_signed()
                ],
            )
            .unwrap();
            conn.execute(
                &format!(
                    "INSERT INTO {variant_table} (pool_id, tick_spacing, liquidity_update_block, \
                     liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) \
                     VALUES (?1, ?2, NULL, NULL, 500, 500, 1000000)"
                ),
                rusqlite::params![id, 10],
            )
            .unwrap();
        }
        drop(conn);
        drop(db);

        let ix = index_at(&path, 1);
        for (i, (kind, _, _)) in variants.iter().take(3).enumerate() {
            let addr = Address::new([u8::try_from(i).unwrap() + 0xB0; 20]);
            let edge = ix.v3_edge_by_address(addr);
            assert!(
                edge.is_some(),
                "{kind}: a pool in the DB must surface as an indexed V3 edge"
            );
            assert_eq!(edge.unwrap().fee, 500, "{kind}: fee from fee_token0");
        }
        let aerodrome = Address::new([0xB3; 20]);
        assert!(
            ix.v3_edge_by_address(aerodrome).is_none(),
            "a chain-1 index must not carry the 8453 Aerodrome pool"
        );

        let ix_base = index_at(&path, 8453);
        assert!(
            ix_base.v3_edge_by_address(aerodrome).is_some(),
            "the 8453 index carries the Aerodrome pool"
        );
    }

    /// The edge carries the fork's slot layout (replay twin): a
    /// Pancake V3 pool indexed as Uniswap-layout stages a garbage tick map
    /// in the frame scratch and every anchored chain dies
    /// `sequence_unavailable`.
    #[test]
    fn roster_v3_labels_the_pancake_layout() {
        const TOK: Address = Address::new([0x11; 20]);
        const OTHER: Address = Address::new([0x22; 20]);
        let (_dir, path, db) = write_database();

        let tok_id = db
            .get_or_create_erc20_token(1, &TOK.to_checksum(None), None, None, None)
            .unwrap();
        let other_id = db
            .get_or_create_erc20_token(1, &OTHER.to_checksum(None), None, None, None)
            .unwrap();
        let conn = db.lock();
        insert_exchange(
            &conn,
            1,
            "test",
            0,
            "0x0000000000000000000000000000000000000001",
        );
        for (i, (kind, table)) in [
            ("uniswap_v3", "uniswap_v3_pools"),
            ("pancakeswap_v3", "pancakeswap_v3_pools"),
        ]
        .iter()
        .enumerate()
        {
            let id = 60 + i64::try_from(i).unwrap();
            let addr = format!("{:?}", Address::new([u8::try_from(i).unwrap() + 0xC0; 20]));
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, 1, ?3, ?4, ?5, 1)",
                rusqlite::params![id, addr, kind, tok_id, other_id],
            )
            .unwrap();
            conn.execute(
                &format!(
                    "INSERT INTO {table} (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator) \
                     VALUES (?1, 10, 500, 500, 1000000)"
                ),
                rusqlite::params![id],
            )
            .unwrap();
        }
        drop(conn);
        drop(db);

        let ix = index_at(&path, 1);
        let uni = ix
            .v3_edge_by_address(Address::new([0xC0; 20]))
            .expect("uni edge");
        let pancake = ix
            .v3_edge_by_address(Address::new([0xC1; 20]))
            .expect("pancake edge");
        assert_eq!(
            uni.layout,
            ConcentratedLiquiditySlotLayout::UniswapV3,
            "uni variant layout"
        );
        assert_eq!(
            pancake.layout,
            ConcentratedLiquiditySlotLayout::PancakeV3,
            "pancake fork carries its divergent layout"
        );
    }

    /// The edge's layout descriptor routes the extractor's field reads to the
    /// fork's real storage: Pancake V3's two-word `slot0` (word1 at slot 1)
    /// shifts `liquidity` to 5 and `ticks` to 6, while Uniswap V3 and the
    /// Sushi / Aerodrome forks stay at 4/5. A `pools` row whose `kind` names
    /// no fork this index loads fails closed before candidate discovery: it
    /// never becomes an edge (no layout exists to decode it under), and the
    /// unsupported-family roster names it at the descriptor seam instead.
    #[test]
    fn v3_edge_layouts_select_the_fork_slots_and_refuse_unknown_forks() {
        use degenbot_pools::{
            PANCAKE_V3_LIQUIDITY_SLOT, PANCAKE_V3_SLOT0_WORD0_SLOT, PANCAKE_V3_SLOT0_WORD1_SLOT,
            PANCAKE_V3_TICKS_MAPPING_SLOT,
        };

        const TOK: Address = Address::new([0x11; 20]);
        const OTHER: Address = Address::new([0x22; 20]);
        const UNKNOWN: Address = Address::new([0xD0; 20]);
        let (_dir, path, db) = write_database();
        let tok_id = db
            .get_or_create_erc20_token(1, &TOK.to_checksum(None), None, None, None)
            .unwrap();
        let other_id = db
            .get_or_create_erc20_token(1, &OTHER.to_checksum(None), None, None, None)
            .unwrap();
        {
            let conn = db.lock();
            insert_exchange(
                &conn,
                1,
                "test",
                0,
                "0x0000000000000000000000000000000000000001",
            );
            // One row per indexed fork table.
            for (i, (kind, table)) in [
                ("uniswap_v3", "uniswap_v3_pools"),
                ("sushiswap_v3", "sushiswap_v3_pools"),
                ("pancakeswap_v3", "pancakeswap_v3_pools"),
                ("aerodrome_v3", "aerodrome_v3_pools"),
            ]
            .iter()
            .enumerate()
            {
                let id = 70 + i64::try_from(i).unwrap();
                let addr = format!("{:?}", Address::new([u8::try_from(i).unwrap() + 0xA0; 20]));
                conn.execute(
                    "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                     VALUES (?1, ?2, 1, ?3, ?4, ?5, 1)",
                    rusqlite::params![id, addr, kind, tok_id, other_id],
                )
                .unwrap();
                conn.execute(
                    &format!(
                        "INSERT INTO {table} (pool_id, tick_spacing, liquidity_update_block, \
                         liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) \
                         VALUES (?1, 10, NULL, NULL, 500, 500, 1000000)"
                    ),
                    rusqlite::params![id],
                )
                .unwrap();
            }
            // A fork kind outside the fork table: no subclass row exists to
            // name a layout.
            conn.execute(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (80, ?1, 1, 'zyberswap_v3', ?2, ?3, 1)",
                rusqlite::params![UNKNOWN.to_checksum(None), tok_id, other_id],
            )
            .unwrap();
        }

        drop(db);
        let ix = index_at(&path, 1);

        // Canonical-shape forks (Uniswap, Sushi, Aerodrome): one-word `slot0`,
        // `liquidity`@4, `ticks`@5.
        for byte in [0xA0_u8, 0xA1, 0xA3] {
            let edge = ix
                .v3_edge_by_address(Address::new([byte; 20]))
                .expect("every fork table feeds the roster");
            assert_eq!(edge.layout, ConcentratedLiquiditySlotLayout::UniswapV3);
            assert_eq!(edge.layout.slot0_slot(), 0);
            assert_eq!(edge.layout.liquidity_slot(), 4);
            assert_eq!(edge.layout.ticks_mapping_slot(), 5);
        }
        // Pancake V3: `slot0` spans TWO words, so `liquidity` lands at 5 and
        // `ticks` at 6.
        let cake = ix
            .v3_edge_by_address(Address::new([0xA2; 20]))
            .expect("pancake row loads");
        assert_eq!(cake.layout, ConcentratedLiquiditySlotLayout::PancakeV3);
        assert_eq!(PANCAKE_V3_SLOT0_WORD0_SLOT, 0);
        assert_eq!(PANCAKE_V3_SLOT0_WORD1_SLOT, 1, "slot0 spans two words");
        assert_eq!(cake.layout.slot0_slot(), PANCAKE_V3_SLOT0_WORD0_SLOT);
        assert_eq!(cake.layout.liquidity_slot(), 5);
        assert_eq!(cake.layout.liquidity_slot(), PANCAKE_V3_LIQUIDITY_SLOT);
        assert_eq!(cake.layout.ticks_mapping_slot(), 6);
        assert_eq!(
            cake.layout.ticks_mapping_slot(),
            PANCAKE_V3_TICKS_MAPPING_SLOT
        );

        // The unknown fork fails closed: no edge carries it into candidate
        // discovery, and the unsupported roster names it instead.
        assert_eq!(ix.v3_len(), 4);
        assert!(ix.v3_edge_by_address(UNKNOWN).is_none());
        assert_eq!(ix.unsupported_kind(UNKNOWN), Some("zyberswap_v3"));
        assert_eq!(ix.unsupported_kind(Address::new([0xA2; 20])), None);
    }

    /// Seed a chain-scoped V4 roster: two tokens, managers on chains 1 and
    /// 8453, and four managed pools (clean, hooked, other-chain, overflowing
    /// fee).
    fn seed_v4_roster(db: &degenbot_db::fixture::FixtureDb) {
        let t0 = Address::new([0x11; 20]).to_checksum(None);
        let t1 = Address::new([0x22; 20]).to_checksum(None);
        let manager = Address::new([0xaa; 20]).to_checksum(None);
        let manager2 = Address::new([0xbb; 20]).to_checksum(None);
        let clean_hash = format!("{:#x}", B256::from([0x11; 32]));
        let hooked_hash = format!("{:#x}", B256::from([0x22; 32]));
        let other_chain_hash = format!("{:#x}", B256::from([0x33; 32]));
        let overflow_fee_hash = format!("{:#x}", B256::from([0x44; 32]));
        let zero_hooks = Address::ZERO.to_checksum(None);
        let hooked_hooks = Address::new([0x01; 20]).to_checksum(None);
        {
            let conn = db.lock();
            insert_exchange(
                &conn,
                1,
                "uniswap_v4",
                1,
                "0x0000000000000000000000000000000000000001",
            );
            conn.execute_batch(&format!(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
                   (1, 1, '{t0}', 'T0', 'T0', 18),
                   (2, 1, '{t1}', 'T1', 'T1', 6);
                 INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
                   (1, '{manager}', 1, 'uniswap_v4', NULL, 1),
                   (2, '{manager2}', 8453, 'uniswap_v4', NULL, 1);
                 INSERT INTO managed_pools (id, kind, manager_id) VALUES
                   (10, 'uniswap_v4', 1),
                   (11, 'uniswap_v4', 1),
                   (12, 'uniswap_v4', 2),
                   (13, 'uniswap_v4', 1);
                 INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id,
                   currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) VALUES
                   (10, '{clean_hash}', '{zero_hooks}', 1, 2, 500, 500, 1000000, 10),
                   (11, '{hooked_hash}', '{hooked_hooks}', 1, 2, 3000, 3000, 1000000, 60),
                   (12, '{other_chain_hash}', '{zero_hooks}', 1, 2, 100, 100, 1000000, 1),
                   (13, '{overflow_fee_hash}', '{zero_hooks}', 1, 2, 5000000000, 500, 1000000, 10);"
            ))
            .unwrap();
        }
    }

    /// The V4 roster loader decodes a chain-scoped graph, drops hooked pools,
    /// and indexes by `pool_hash`, token pair, and manager.
    #[test]
    fn roster_v4_decodes_indexes_and_excludes_hooked() {
        let (_dir, path, db) = write_database();
        seed_v4_roster(&db);
        drop(db);

        let ix = index_at(&path, 1);

        // Pool 10 loads; pool 11 (hooked) and pool 12 (chain 8453) do not.
        assert_eq!(ix.v4_len(), 1);
        let edge = ix
            .v4_edge_by_pool_hash(B256::from([0x11; 32]))
            .expect("clean chain-1 pool is indexed");
        assert_eq!(edge.db_pool_id, 10);
        assert_eq!(edge.manager, Address::new([0xaa; 20]));
        assert_eq!(edge.token0, Address::new([0x11; 20]));
        assert_eq!(edge.token1, Address::new([0x22; 20]));
        assert_eq!((edge.fee, edge.fee_currency1), (500, 500));
        assert_eq!(edge.tick_spacing, 10);
        assert_eq!(edge.hooks, Address::ZERO);

        assert!(
            ix.v4_edge_by_pool_hash(B256::from([0x22; 32])).is_none(),
            "hooked pool excluded at load"
        );
        assert!(
            ix.v4_edge_by_pool_hash(B256::from([0x33; 32])).is_none(),
            "other-chain pool excluded"
        );

        // Pair adjacency is orientation-independent.
        assert_eq!(
            ix.v4_edges_for_pair(Address::new([0x11; 20]), Address::new([0x22; 20]))
                .len(),
            1
        );
        assert_eq!(
            ix.v4_edges_for_pair(Address::new([0x22; 20]), Address::new([0x11; 20]))
                .len(),
            1
        );
        assert_eq!(
            ix.v4_edges_for_pair(Address::new([0x99; 20]), Address::new([0x22; 20]))
                .len(),
            0
        );

        // Manager grouping feeds the per-manager descriptor set.
        assert_eq!(ix.v4_edges_for_manager(Address::new([0xaa; 20])).len(), 1);
        assert_eq!(ix.v4_edges_for_manager(Address::new([0xbb; 20])).len(), 0);

        // The 8453 roster loads its own pool.
        let ix_base = index_at(&path, 8453);
        assert_eq!(ix_base.v4_len(), 1);
        assert_eq!(
            ix_base
                .v4_edge_by_pool_hash(B256::from([0x33; 32]))
                .expect("8453 pool is indexed on its chain")
                .db_pool_id,
            12
        );

        // A fee column exceeding u32 is skipped, not silently dropped: the
        // row is absent from the roster while the counters account for it.
        assert!(
            ix.v4_edge_by_pool_hash(B256::from([0x44; 32])).is_none(),
            "overflowing-fee row is not indexed"
        );
        let load = ix.v4_last_load();
        assert_eq!(
            load.total, 3,
            "chain-1 scan saw clean, hooked, and bad rows"
        );
        assert_eq!(load.loaded, 1);
        assert_eq!(load.excluded_hooked, 1);
        assert_eq!(load.skipped, 1, "the bad row is counted, not lost");
        assert_eq!(
            ix_base.v4_last_load(),
            V4RosterLoad {
                total: 1,
                loaded: 1,
                excluded_hooked: 0,
                skipped: 0,
            }
        );
    }

    /// Every V3 species in the DB manifest carries its connector layout, and a
    /// non-V3 kind never resolves one.
    #[test]
    fn every_manifest_v3_species_carries_a_layout() {
        for species in degenbot_db::species::species_of(degenbot_db::species::Family::V3) {
            assert!(
                species.slot_layout.is_some(),
                "{}: a manifest V3 species must declare its storage layout",
                species.kind
            );
            assert!(
                v3_fork_layout(&species.kind).is_some(),
                "{}: a manifest V3 species must carry a connector-index layout",
                species.kind
            );
        }
        assert!(v3_fork_layout("uniswap_v4").is_none());
    }

    /// The index walks V3 forks in the species manifest's order, so a fork
    /// added to the manifest lands in a deterministic, manifest-owned fan order.
    #[test]
    fn roster_v3_index_order_follows_the_manifest() {
        const TOK: Address = Address::new([0x11; 20]);
        const OTHER: Address = Address::new([0x22; 20]);
        let (_dir, path, db) = write_database();
        let tok_id = db
            .get_or_create_erc20_token(1, &TOK.to_checksum(None), None, None, None)
            .unwrap();
        let other_id = db
            .get_or_create_erc20_token(1, &OTHER.to_checksum(None), None, None, None)
            .unwrap();
        {
            let conn = db.lock();
            insert_exchange(
                &conn,
                1,
                "test",
                0,
                "0x0000000000000000000000000000000000000001",
            );
            for (id, kind, table) in [
                (1_i64, "sushiswap_v3", "sushiswap_v3_pools"),
                (2, "uniswap_v3", "uniswap_v3_pools"),
                (3, "aerodrome_v3", "aerodrome_v3_pools"),
                (4, "pancakeswap_v3", "pancakeswap_v3_pools"),
            ] {
                conn.execute(
                    "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                     VALUES (?1, ?2, 1, ?3, ?4, ?5, 1)",
                    rusqlite::params![
                        id,
                        Address::new([u8::try_from(id).unwrap() + 0x10; 20]).to_checksum(None),
                        kind,
                        tok_id,
                        other_id
                    ],
                )
                .unwrap();
                conn.execute(
                    &format!(
                        "INSERT INTO {table} (pool_id, tick_spacing, fee_token0, fee_token1, \
                         fee_denominator) VALUES (?1, 10, 500, 500, 1000000)"
                    ),
                    rusqlite::params![id],
                )
                .unwrap();
            }
        }
        drop(db);

        let ix = index_at(&path, 1);
        let v3_order = ix
            .path_edges()
            .into_iter()
            .filter(|(_, _, _, kind)| *kind == PoolKind::V3)
            .map(|(_, _, pool_id, _)| pool_id)
            .collect::<Vec<_>>();
        assert_eq!(
            v3_order,
            vec![2, 1, 4, 3],
            "uniswap, sushi, pancake, aerodrome: the species manifest's order"
        );
    }
}

#[cfg(test)]
mod ranking_tests {
    use super::*;
    use alloy::primitives::keccak256;
    use degenbot_core::errors::ProviderError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Synthetic depth ranker: scores come from a fixed table (an independent
    /// source of truth, deliberately unrelated to row order); `reads` counts
    /// rank requests so the memoization test can assert zero second reads.
    struct TableRanker {
        scores: HashMap<u64, u128>,
        reads: AtomicUsize,
        dead: bool,
    }

    #[async_trait]
    impl ConnectorLiquidityRanker for TableRanker {
        async fn rank(&self, candidates: &[RankCandidate]) -> ProviderResult<Vec<(u64, u128)>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.dead {
                return Err(ProviderError::Timeout {
                    message: "the ranker's transport is down".into(),
                });
            }
            Ok(candidates
                .iter()
                .map(|c| (c.pool_id, self.scores.get(&c.pool_id).copied().unwrap_or(0)))
                .collect())
        }
    }

    fn table_ranker(scores: &[(u64, u128)]) -> Arc<TableRanker> {
        Arc::new(TableRanker {
            scores: scores.iter().copied().collect(),
            reads: AtomicUsize::new(0),
            dead: false,
        })
    }

    /// The same table behind a transport that fails every rank request.
    fn dead_ranker() -> Arc<TableRanker> {
        Arc::new(TableRanker {
            scores: HashMap::new(),
            reads: AtomicUsize::new(0),
            dead: true,
        })
    }

    fn edge(pool_id: u64, t0: u64, t1: u64) -> V2Edge {
        V2Edge {
            pool_id,
            token0_id: t0,
            token1_id: t1,
            address: Address::new([u8::try_from(pool_id).unwrap_or(0); 20]),
            fees: V2FeePair::from_discovered(Some(3), Some(3), Some(1_000)),
            variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
            factory: alloy::primitives::Address::ZERO,
            stable_swap: false,
        }
    }

    fn v3_edge(pool_id: u64, t0: u64, t1: u64) -> V3Edge {
        V3Edge {
            pool_id,
            token0_id: t0,
            token1_id: t1,
            address: Address::new([u8::try_from(pool_id).unwrap_or(0); 20]),
            fee: 500,
            tick_spacing: 10,
            layout: ConcentratedLiquiditySlotLayout::UniswapV3,
        }
    }

    #[tokio::test]
    async fn ranked_top_k_beats_row_order() {
        // Insertion age (rows 1, 2, 3) is the INVERSE of the depth table:
        // with the backrun connectors=2 the truncation must keep the two deepest
        // pools, not the two oldest.
        let mut ix = V2ConnectorIndex::default();
        ix.push_edge(edge(1, 20, 10));
        ix.push_edge(edge(2, 10, 20));
        ix.push_edge(edge(3, 20, 10));
        ix.set_ranker(table_ranker(&[(1, 10), (2, 300), (3, 100)]));

        let top = ix.connectors(20, 10, 0, 2).await;
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0.pool_id, 2, "deepest pool first");
        assert_eq!(top[1].0.pool_id, 3, "second-deepest next");

        // Exclusion stays per-call: drop the deep pool and the surviving
        // ranking is depth-ordered, not reshuffled.
        let top = ix.connectors(20, 10, 2, 2).await;
        assert_eq!(top[0].0.pool_id, 3);
        assert_eq!(top[1].0.pool_id, 1);
    }

    /// Both token-pair families now share one index owner: the same adjacency,
    /// degree, ranking, orientation, exclusion, and limit semantics govern V2
    /// and V3 edges.
    #[tokio::test]
    async fn v2_and_v3_family_indexes_share_adjacency_degree_and_rank_semantics() {
        let mut ix = V2ConnectorIndex::default();
        ix.push_edge(edge(1, 20, 10));
        ix.push_edge(edge(2, 10, 20));
        ix.push_edge(edge(3, 20, 30));
        ix.push_v3_edge(v3_edge(11, 20, 10));
        ix.push_v3_edge(v3_edge(12, 10, 20));
        ix.push_v3_edge(v3_edge(13, 20, 30));
        ix.set_ranker(table_ranker(&[
            (1, 10),
            (2, 300),
            (3, 100),
            (11, 10),
            (12, 300),
            (13, 100),
        ]));

        assert_eq!(ix.edge_degree(20, 10), 2);
        assert_eq!(ix.edge_degree(20, 30), 1);
        assert_eq!(ix.edge_degree(30, 10), 0);
        assert_eq!(ix.v3_edge_degree(20, 10), 2);
        assert_eq!(ix.v3_edge_degree(20, 30), 1);
        assert_eq!(ix.v3_edge_degree(30, 10), 0);

        let v2 = ix.connectors(20, 10, 0, 2).await;
        let v3 = ix.v3_connectors(20, 10, 0, 2).await;
        assert_eq!(
            v2.iter()
                .map(|(e, t0)| (e.pool_id, *t0))
                .collect::<Vec<_>>(),
            vec![(2, false), (1, true)]
        );
        assert_eq!(
            v3.iter()
                .map(|(e, t0)| (e.pool_id, *t0))
                .collect::<Vec<_>>(),
            vec![(12, false), (11, true)]
        );

        assert_eq!(ix.connectors(20, 10, 2, 8).await.len(), 1);
        assert_eq!(ix.v3_connectors(20, 10, 12, 8).await.len(), 1);
        assert_eq!(ix.connectors(20, 10, 0, 1).await.len(), 1);
        assert_eq!(ix.v3_connectors(20, 10, 0, 1).await.len(), 1);
    }

    #[tokio::test]
    async fn ranked_top_k_beats_row_order_v3() {
        // The B2-concentrated-liquidity lane truncates by the same depth order (in-range
        // liquidity scores), row order inverted again.
        let mut ix = V2ConnectorIndex::default();
        ix.push_v3_edge(v3_edge(11, 20, 10));
        ix.push_v3_edge(v3_edge(12, 10, 20));
        ix.push_v3_edge(v3_edge(13, 20, 10));
        ix.set_ranker(table_ranker(&[(11, 1_000), (12, 5), (13, 50)]));

        let top = ix.v3_connectors(20, 10, 0, 2).await;
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0.pool_id, 11, "deepest V3 pool first");
        assert_eq!(top[1].0.pool_id, 13);
    }

    #[tokio::test]
    async fn ranking_memoizes_per_pair() {
        // The second frame for the same (token, quote) pair must perform ZERO
        // rank reads: the memoized order is what keeps per-frame cost
        // unchanged.
        let mut ix = V2ConnectorIndex::default();
        ix.push_edge(edge(1, 20, 10));
        let ranker = table_ranker(&[(1, 7)]);
        ix.set_ranker(Arc::clone(&ranker) as Arc<dyn ConnectorLiquidityRanker>);

        let first = ix.connectors(20, 10, 0, 8).await;
        let second = ix.connectors(20, 10, 0, 8).await;
        assert_eq!(
            ranker.reads.load(Ordering::SeqCst),
            1,
            "only the first touch ranks; the memo answers the second"
        );
        assert_eq!(first[0].0.pool_id, second[0].0.pool_id);
    }

    /// A failed rank is served as DB row order for that frame and never
    /// memoized: the pair ranks again on its next first-touch, so an outage
    /// cannot pin a degenerate order for the process lifetime.
    #[tokio::test]
    async fn a_failed_rank_is_never_memoized() {
        let mut ix = V2ConnectorIndex::default();
        ix.push_edge(edge(1, 20, 10));
        ix.push_edge(edge(2, 20, 10));
        let ranker = dead_ranker();
        ix.set_ranker(Arc::clone(&ranker) as Arc<dyn ConnectorLiquidityRanker>);

        let first = ix.connectors(20, 10, 0, 8).await;
        let second = ix.connectors(20, 10, 0, 8).await;
        assert_eq!(
            ranker.reads.load(Ordering::SeqCst),
            2,
            "a failed rank must re-rank on the next first-touch instead of memoizing row order"
        );
        assert_eq!(first[0].0.pool_id, 1, "the degraded order is DB row order");
        assert_eq!(second[0].0.pool_id, 1);
    }

    #[tokio::test]
    async fn no_ranker_falls_back_to_row_order() {
        // Offline construction (no live chain) keeps the pre-ranking
        // row-order truncation instead of failing.
        let mut ix = V2ConnectorIndex::default();
        ix.push_edge(edge(1, 20, 10));
        ix.push_edge(edge(2, 20, 10));
        let c = ix.connectors(20, 10, 0, 8).await;
        assert_eq!(c[0].0.pool_id, 1);
        assert_eq!(c[1].0.pool_id, 2);
    }

    #[test]
    fn depth_probe_selectors_and_decoding() {
        // Independent truth: alloy keccak of the canonical signatures. A
        // wrong selector would silently rank every pool at 0 (all probes
        // "fail").
        assert_eq!(&keccak256("getReserves()")[..4], &GET_RESERVES_SELECTOR);
        assert_eq!(&keccak256("liquidity()")[..4], &LIQUIDITY_SELECTOR);

        // A successful V2 probe scores the QUOTE-side reserve (reserves
        // return in PAIR token order).
        let mut ret = Vec::new();
        ret.extend_from_slice(&U256::from(111_u128).to_be_bytes::<32>());
        ret.extend_from_slice(&U256::from(999_u128).to_be_bytes::<32>());
        let ok = MulticallOutcome::Returned(Bytes::from(ret));
        assert_eq!(OnChainLiquidityRanker::v2_score(&ok, true), 111);
        assert_eq!(OnChainLiquidityRanker::v2_score(&ok, false), 999);

        // V3 probes score in-range liquidity alone.
        let mut liq_ret = Vec::new();
        liq_ret.extend_from_slice(&U256::from(42_u128).to_be_bytes::<32>());
        let ok_liq = MulticallOutcome::Returned(Bytes::from(liq_ret));
        assert_eq!(OnChainLiquidityRanker::v3_score(&ok_liq), 42);

        // A reverted probe scores 0 (sorts last) instead of aborting the
        // batch.
        let failed = MulticallOutcome::Reverted(Bytes::new());
        assert_eq!(OnChainLiquidityRanker::v2_score(&failed, false), 0);
        assert_eq!(OnChainLiquidityRanker::v3_score(&failed), 0);

        // V4 (and any future kind) has no depth probe: never synthesize a
        // `liquidity()` probe for it, and score it 0.
        assert_eq!(depth_selector(PoolKind::V2), Some(&GET_RESERVES_SELECTOR));
        assert_eq!(depth_selector(PoolKind::V3), Some(&LIQUIDITY_SELECTOR));
        assert_eq!(depth_selector(PoolKind::V4), None);
        assert_eq!(depth_score(PoolKind::V4, &ok_liq, false), 0);
    }

    #[test]
    fn depth_scores_refuse_wider_than_u128_as_zero_not_max() {
        let wide_a: U256 = U256::from(1u64) << 200;
        let wide_b: U256 = U256::from(1u64) << 201;
        let mut ret = Vec::new();
        ret.extend_from_slice(&wide_a.to_be_bytes::<32>());
        ret.extend_from_slice(&wide_b.to_be_bytes::<32>());
        let ok = MulticallOutcome::Returned(Bytes::from(ret));
        assert_eq!(OnChainLiquidityRanker::v2_score(&ok, true), 0);
        assert_eq!(OnChainLiquidityRanker::v2_score(&ok, false), 0);
        let wide_liq: U256 = U256::from(1u64) << 130;
        let too_wide_liq =
            MulticallOutcome::Returned(Bytes::from(wide_liq.to_be_bytes::<32>().to_vec()));
        assert_eq!(OnChainLiquidityRanker::v3_score(&too_wide_liq), 0);
    }

    #[test]
    fn storage_word_decode_reads_low_128_bits_of_full_word() {
        let word = B256::from(
            (U256::from(1u64) << 200) | U256::from(0x1234_5678_9abc_def0_1234_5678_9abc_def0u128),
        );
        assert_eq!(
            low_u128(&word),
            0x1234_5678_9abc_def0_1234_5678_9abc_def0u128
        );
    }

    #[test]
    #[expect(clippy::unwrap_used)]
    fn roster_counts_skipped_v2_and_v3_rows() {
        use super::tests::{index_at, insert_exchange, write_database};
        let (_dir, path, db) = write_database();
        {
            let conn = db.lock();
            conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
            insert_exchange(
                &conn,
                1,
                "test",
                0,
                "0x0000000000000000000000000000000000000001",
            );
            for (id, addr) in [
                (1_i64, Address::new([0x71; 20])),
                (2_i64, Address::new([0x72; 20])),
                (-1_i64, Address::new([0x73; 20])),
            ] {
                conn.execute(
                    "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES (?1, 1, ?2, 'T', 'T', 18)",
                    rusqlite::params![id, addr.to_checksum(None)],
                )
                .unwrap();
            }
            for (id, addr, t0) in [
                (1_i64, Address::new([0x51; 20]), 1_i64),
                (2_i64, Address::new([0x52; 20]), -1_i64),
            ] {
                conn.execute(
                    "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES (?1, ?2, 1, 'uniswap_v2', ?3, 2, 1)",
                    rusqlite::params![id, addr.to_checksum(None), t0],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator) VALUES (?1, 3, 3, 1000)",
                    rusqlite::params![id],
                )
                .unwrap();
            }
            for (id, addr, fee0) in [
                (11_i64, Address::new([0x61; 20]), 500_i64),
                (12_i64, Address::new([0x62; 20]), 5_000_000_000_i64),
            ] {
                conn.execute(
                    "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES (?1, ?2, 1, 'uniswap_v3', 1, 2, 1)",
                    rusqlite::params![id, addr.to_checksum(None)],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO uniswap_v3_pools (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index, fee_token0, fee_token1, fee_denominator) VALUES (?1, 10, NULL, NULL, ?2, 500, 1000000)",
                    rusqlite::params![id, fee0],
                )
                .unwrap();
            }
        }
        drop(db);
        let ix = index_at(&path, 1);
        assert_eq!(
            ix.v2_last_load(),
            FamilyRosterLoad {
                total: 2,
                loaded: 1,
                skipped: 1
            }
        );
        assert_eq!(
            ix.v3_last_load(),
            FamilyRosterLoad {
                total: 2,
                loaded: 1,
                skipped: 1
            }
        );
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "a declared pool kind without an explicit depth-probe decision is a vocabulary defect"
    )]
    fn every_declared_pool_kind_has_an_explicit_depth_probe_decision() {
        for kind in PoolKind::ALL {
            match kind {
                PoolKind::V2 => assert_eq!(depth_selector(kind), Some(&GET_RESERVES_SELECTOR)),
                PoolKind::V3 => assert_eq!(depth_selector(kind), Some(&LIQUIDITY_SELECTOR)),
                PoolKind::V4 => assert_eq!(depth_selector(kind), None),
                other => panic!(
                    "new PoolKind {other:?} needs an explicit depth-probe decision in depth_selector/depth_score"
                ),
            }
        }
    }
}
