//! Native discovery: the DB graph reads, the traversal plan, and the DFS sweep
//! that hands the crawl its candidates.
//!
//! The Python driver's `pathfinding/_pathfinding.py` is the composition this
//! module replaces, and it stays two things here:
//!
//! 1. **the plan** — [`DiscoverySweep::prepare`]: resolve the boundary token
//!    ids, build the candidate-token graph (the degree-2 rule plus the
//!    candidate ∩ edge filter `_prepare_graph` applies inline), and assemble
//!    the traversal plan (`prepare_traversal_plan`);
//! 2. **the sweep** — [`DiscoverySweep::next_path`]: a lazy DFS walk over that
//!    plan that yields ONE candidate at a time.
//!
//! The sweep is a unit SOURCE; the controller owns the loop, the window and the
//! fold. Discovery is a pure function of the database's pool-row structure
//! (never of prices or pool state), which is why the crawl may key its
//! sweep-completion latch on [`Edition`].
//!
//! # No pool/state work
//!
//! The graph's address and hash lookups are the edge's own identity, so a
//! discovered candidate is decidable before any RPC: the family is the edge's
//! [`PoolKind`] (pinned by the unit's fixture), and the
//! address/manager/hash are the lookups the same read produced.
//!
//! # Cancellation
//!
//! The Python sweep's cooperative cancel flag exists because one
//! `PathBatchIterator` poll grinds a whole batch of paths on a tokio worker, so
//! an abandoned sweep has to be told to stop. Here a pull is ONE DFS step, so
//! dropping the sweep (or the finder it holds) is the cancel edge: there is no
//! mid-grind to interrupt, and no zombie thread to release.

use std::path::Path;

use alloy::primitives::Address;
use degenbot_core::hex_utils::decode_hex;
use degenbot_db::read_session::{PoolChainReadSession, PoolChainScope, ReadError, TokenCatalog};
use degenbot_db::{is_protocol_native_sentinel, DbError, DegenbotDb, PathGraphData, SyncError};
use degenbot_pathfinding::{
    prepare_traversal_plan, OwnedPathFinder, PathGraph, PoolKind, SearchSpec, TraversalSpec,
};
use degenbot_substrate::session_registry::TokenIdentity;
use hashbrown::{HashMap, HashSet};

use crate::arb_engine::crawl::admission::DiscoveredHop;

/// The structural fingerprint of the discovery subgraph — a
/// [`degenbot_db::GraphEdition`].
///
/// Re-exported under the crawl's own name because it is the crawl's latch
/// payload: two probes that agree mean the candidate set cannot have changed
/// (the row count and max id of each pool family are the whole input), so a
/// completed sweep needs no re-run.
pub use degenbot_db::GraphEdition as Edition;

/// The pool-family degree a token needs before it can anchor a cycle.
///
/// The minimum-degree intake filter (`degree=2`): a
/// two-hop cycle touches a token through two pools, so a token that appears in
/// fewer than two pools can never close one.
const CANDIDATE_TOKEN_DEGREE: u32 = 2;

// ── the discovery port ──────────────────────────────────────────────────────

/// The database reads one discovery pass performs.
///
/// A port rather than five free functions over a [`DegenbotDb`]: the sweep is
/// then drivable from a scripted source (a pure-Rust consumer with its own
/// row store, or a test pinning the sweep's own behavior without a database
/// file), and the production source — [`DbDiscoverySource`] — is five thin
/// delegations, each one typed chain read session.
pub trait DiscoverySource: Send + Sync {
    /// The structural fingerprint the sweep-completion latch keys on.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::Db`] when the probe cannot read the database.
    fn edition(&self) -> Result<Edition, CrawlDiscoveryError>;

    /// Resolve boundary token addresses to token ids.
    ///
    /// Absent addresses are simply missing from the returned map; the sweep
    /// names the missing one ([`CrawlDiscoveryError::UnknownBoundaryToken`]).
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::Db`] when the read fails.
    fn resolve_token_ids(
        &self,
        addresses: &[Address],
    ) -> Result<HashMap<Address, u64>, CrawlDiscoveryError>;

    /// The token ids of the chain's PROTOCOL SENTINEL rows — the rows one
    /// protocol spells the conceptual native asset with (V4 `address(0)`,
    /// Curve all-Es). The ids are distinct database evidence and are never
    /// coalesced (ADR-097 D4); a [`TokenIdentity::Native`] boundary resolves
    /// to all of them.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::Db`] when the read fails.
    fn native_sentinel_ids(&self) -> Result<Vec<u64>, CrawlDiscoveryError>;

    /// ONE snapshot read of the candidate-token set AND the edge/lookup graph
    /// for the requested families: both halves come from the same database
    /// snapshot so a write between two reads can never filter one structure
    /// against another.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::Db`] when the read fails, or when a pool row's
    /// family is outside the graph vocabulary.
    fn candidate_graph(&self, kinds: &[PoolKind]) -> Result<DiscoveryGraph, CrawlDiscoveryError>;
}

/// The two halves one discovery snapshot answers: the degree-filtered candidate
/// tokens and the graph data (edges + identity lookups), captured together.
#[derive(Debug)]
pub struct DiscoveryGraph {
    /// Tokens appearing in at least [`CANDIDATE_TOKEN_DEGREE`] pools.
    pub candidates: HashSet<u64>,
    /// The flat edge list plus address/hash lookups.
    pub data: PathGraphData,
}

/// The production discovery source: the file-backed [`DegenbotDb`] the Python
/// driver called through the FFI, called in-process.
///
/// Every operation is ONE typed chain read session over the database's
/// chain-only [`PoolChainScope`] — the scope the strategy boot's discovery read
/// and the Python chain reader open — so the crawl names no per-call data door
/// here, holds no connection or transaction between operations, and a
/// maintenance fence refuses a pass exactly as it refuses any other reader.
pub struct DbDiscoverySource {
    db: DegenbotDb,
    scope: PoolChainScope,
}

impl DbDiscoverySource {
    /// Open the discovery handle for `path` on `chain_id`.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::Db`] when the database cannot be opened or its
    /// chain scope cannot be resolved (the caller's configure step fails loud
    /// rather than discovering into an empty graph).
    pub fn open(path: &Path, chain_id: i64) -> Result<Self, CrawlDiscoveryError> {
        let (db, _schema) = DegenbotDb::open(path)?;
        let scope = PoolChainScope::chain(path, chain_id).map_err(scope_failure)?;
        Ok(Self { db, scope })
    }

    /// One chain read session: the door's body runs inside its one transaction
    /// and nothing of it outlives this call.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::Db`] when the session's participation or
    /// transaction cannot be taken, or the read it runs fails.
    fn read<R>(
        &self,
        read: impl FnOnce(&PoolChainReadSession<'_>) -> Result<R, ReadError>,
    ) -> Result<R, CrawlDiscoveryError> {
        self.db
            .read_pool_chain(&self.scope, read)
            .map_err(session_failure)
    }
}

/// The typed refusal a chain-scope resolution failure carries: the DB error
/// keeps its own payload, and a coordinator refusal stays its own typed variant
/// instead of being re-labelled as a decode error.
fn scope_failure(error: SyncError) -> CrawlDiscoveryError {
    match error {
        SyncError::Db(error) => CrawlDiscoveryError::Db(error),
        other => CrawlDiscoveryError::Scope(other),
    }
}

/// A session refusal as the crawl's read failure, preserving the typed session
/// variant so a caller can match it instead of reading a stringified decode.
fn session_failure(error: ReadError) -> CrawlDiscoveryError {
    match error {
        ReadError::Db(error) => CrawlDiscoveryError::Db(error),
        other => CrawlDiscoveryError::Session(other),
    }
}

/// The addresses this chain stores, resolved inside one catalog snapshot.
///
/// An absent address is simply missing from the map — the id join's own
/// contract, so the sweep names the boundary token it could not resolve.
fn resolve_addresses(catalog: &TokenCatalog, addresses: &[Address]) -> HashMap<Address, u64> {
    addresses
        .iter()
        .filter_map(|address| catalog.token_id(address).map(|id| (*address, id)))
        .collect()
}

#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the method path cannot satisfy the session door's late-bound lifetime, so the \
              closures state the calls instead"
)]
impl DiscoverySource for DbDiscoverySource {
    fn edition(&self) -> Result<Edition, CrawlDiscoveryError> {
        self.read(|session| session.graph_edition())
    }

    fn resolve_token_ids(
        &self,
        addresses: &[Address],
    ) -> Result<HashMap<Address, u64>, CrawlDiscoveryError> {
        let catalog = self.read(|session| session.token_catalog())?;
        Ok(resolve_addresses(&catalog, addresses))
    }

    fn native_sentinel_ids(&self) -> Result<Vec<u64>, CrawlDiscoveryError> {
        let catalog = self.read(|session| session.token_catalog())?;
        Ok(catalog.native_sentinel_ids().to_vec())
    }

    fn candidate_graph(&self, kinds: &[PoolKind]) -> Result<DiscoveryGraph, CrawlDiscoveryError> {
        let graph = self.read(|session| session.path_graph(kinds, CANDIDATE_TOKEN_DEGREE))?;
        Ok(DiscoveryGraph {
            candidates: graph.candidate_tokens().iter().copied().collect(),
            data: graph.data().clone(),
        })
    }
}

// ── the errors ──────────────────────────────────────────────────────────────

/// Why a discovery pass could not produce its next candidate.
///
/// Every arm is loud: discovery failing is not a skip, it is the crawl's input
/// being unreadable.
#[derive(Debug, thiserror::Error)]
pub enum CrawlDiscoveryError {
    /// A database read failed.
    #[error("discovery read failed: {0}")]
    Db(#[from] DbError),
    /// A chain-scope resolution was refused by the coordinator (typed).
    #[error("discovery scope failed: {0}")]
    Scope(SyncError),
    /// A chain read session refused with a typed session error.
    #[error("discovery read session failed: {0}")]
    Session(ReadError),
    /// A configured boundary token has no row in the chain's token table — the
    /// Python driver's `DegenbotValueError` ("was not found in the database"),
    /// named here so the shell can raise its own exception class.
    #[error("the {boundary} token {address} is absent from the chain {chain_id} token table")]
    UnknownBoundaryToken {
        /// Which boundary set the token came from (`Start` / `End`).
        boundary: &'static str,
        /// The unresolvable address.
        address: Address,
        /// The chain the resolution ran on.
        chain_id: i64,
    },
    /// A raw protocol native-asset sentinel (V4 zero, Curve all-Es) arrived
    /// as a generic ERC-20 boundary — refused loudly rather than resolved to
    /// the native token (ADR-097 D1): a raw sentinel is one protocol's wire
    /// spelling, never a way to spell the conceptual identity.
    #[error(
        "the {boundary} token {address} is a protocol native-asset sentinel, not a token \
contract address; name the native asset through the conceptual native token"
    )]
    RawNativeSentinel {
        /// Which boundary set the token came from (`Start` / `End`).
        boundary: &'static str,
        /// The raw sentinel address the caller supplied.
        address: Address,
        /// The chain the resolution ran on.
        chain_id: i64,
    },
    /// The conceptual native token was a boundary, but the chain has no
    /// protocol sentinel row for it to resolve to.
    #[error(
        "the {boundary} native token has no protocol sentinel row in the chain {chain_id} token table"
    )]
    MissingNativeSentinel {
        /// Which boundary set the token came from (`Start` / `End`).
        boundary: &'static str,
        /// The chain the resolution ran on.
        chain_id: i64,
    },
    /// The graph yielded an edge whose pool id the same read carries no lookup
    /// for. A graph/lookup pair built in one read cannot disagree, so this is a
    /// read that changed underneath the pass (a rewrite between the two
    /// queries) — refused rather than guessed.
    #[error("the discovery graph names pool {pool_id} ({kind:?}) but carries no identity for it")]
    UnknownHop {
        /// The graph-level pool id (`V4` ids carry the offset).
        pool_id: u64,
        /// The family the edge asserted.
        kind: PoolKind,
    },
    /// A graph family this crawl cannot build a hop for.
    #[error("the discovery graph names a pool family this crawl cannot build ({kind:?})")]
    UnsupportedHopKind {
        /// The family the edge asserted.
        kind: PoolKind,
    },
    /// A V4 pool row's hash column did not decode to a 32-byte pool id. The
    /// column is NOT NULL and constrained to 66 hex characters, so a malformed
    /// value is database corruption, never a legitimately hashless pool.
    #[error("the V4 pool {pool_id} carries an undecodable pool_hash column {hash:?}: {detail}")]
    MalformedPoolHash {
        /// The graph-level pool id.
        pool_id: u64,
        /// The raw column text.
        hash: String,
        /// Why it did not decode.
        detail: String,
    },
}

// ── the values ──────────────────────────────────────────────────────────────

/// The discovery side of the crawl's configuration — what one sweep reads.
#[derive(Clone, Debug)]
pub struct DiscoveryConfig {
    /// The chain the reads are scoped to.
    pub chain_id: i64,
    /// The pool families to include.
    pub pool_kinds: Vec<PoolKind>,
    /// Optional per-depth family permutation filter.
    pub pool_type_per_depth: Option<Vec<Option<Vec<PoolKind>>>>,
    /// Path-start boundary tokens: the conceptual `NativeToken` and any
    /// ERC-20 anchors (WETH), never a raw protocol sentinel (ADR-097 D1).
    pub start_tokens: Vec<TokenIdentity>,
    /// Path-end boundary tokens, spelled like `start_tokens`.
    pub end_tokens: Vec<TokenIdentity>,
    /// The minimum hop count, before any per-depth filter floor.
    pub min_depth: usize,
    /// The maximum hop count in the pathfinding core's hop domain
    /// (`None` = unbounded).
    pub max_depth: Option<u32>,
}

/// One discovered candidate: the hops the discovery edge carried, in hop order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPath {
    /// The candidate's hops, ready for the unit's build stage.
    pub hops: Vec<DiscoveredHop>,
}

// ── the sweep ───────────────────────────────────────────────────────────────

/// The per-family identity lookups the edge list's pool ids resolve through.
struct HopLookups {
    /// `V2`/`V3` `pool_id` → pool address.
    v2v3: HashMap<u64, Address>,
    /// `V4` graph id (offset `managed_pools.id`) → `PoolManager` + pool hash.
    v4: HashMap<u64, V4Lookup>,
}

/// A `V4` hop's identity as the edge read carried it.
struct V4Lookup {
    /// The `PoolManager` hosting the pool.
    pool_manager: Address,
    /// The pool id hash decoded from the row's constrained `0x`-hex column.
    pool_hash: [u8; 32],
}

impl HopLookups {
    /// Split a graph read's lookups into the two identity shapes.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::MalformedPoolHash`] when a V4 row's hash column
    /// does not decode to 32 bytes.
    fn new(data: PathGraphData) -> Result<Self, CrawlDiscoveryError> {
        let v4 = data
            .v4_lookups
            .into_iter()
            .map(|(pool_id, (pool_manager, hash))| {
                let pool_hash = parse_pool_hash(&hash).map_err(|detail| {
                    CrawlDiscoveryError::MalformedPoolHash {
                        pool_id,
                        hash: hash.clone(),
                        detail,
                    }
                })?;
                Ok((
                    pool_id,
                    V4Lookup {
                        pool_manager,
                        pool_hash,
                    },
                ))
            })
            .collect::<Result<HashMap<_, _>, CrawlDiscoveryError>>()?;
        Ok(Self {
            v2v3: data.v2v3_addresses,
            v4,
        })
    }

    /// Resolve one edge to the hop the unit builds from.
    fn hop(&self, edge: (u64, PoolKind)) -> Result<DiscoveredHop, CrawlDiscoveryError> {
        let (pool_id, kind) = edge;
        match kind {
            PoolKind::V2 | PoolKind::V3 => {
                let address = *self
                    .v2v3
                    .get(&pool_id)
                    .ok_or(CrawlDiscoveryError::UnknownHop { pool_id, kind })?;
                Ok(if kind == PoolKind::V2 {
                    DiscoveredHop::V2 { address }
                } else {
                    DiscoveredHop::V3 { address }
                })
            }
            PoolKind::V4 => {
                let lookup = self
                    .v4
                    .get(&pool_id)
                    .ok_or(CrawlDiscoveryError::UnknownHop { pool_id, kind })?;
                Ok(DiscoveredHop::V4 {
                    pool_manager: lookup.pool_manager,
                    pool_hash: Some(lookup.pool_hash),
                })
            }
            _ => Err(CrawlDiscoveryError::UnsupportedHopKind { kind }),
        }
    }
}

/// Decode a `V4` pool-hash column (`0x`-prefixed hex) into the `[u8; 32]` the
/// unit's identity carries, returning why a malformed column failed.
fn parse_pool_hash(hex: &str) -> Result<[u8; 32], String> {
    let bytes = decode_hex(hex).map_err(|error| error.to_string())?;
    <[u8; 32]>::try_from(bytes.as_slice())
        .map_err(|_| format!("expected 32 bytes, got {}", bytes.len()))
}

/// One discovery pass over a prepared plan.
///
/// The graph is built once by [`Self::prepare`]; each traversal in the plan gets
/// its own lazy finder (`OwnedPathFinder`), created when the previous one
/// exhausts and dropped when the sweep is. Cloning the graph per traversal is
/// what the Python path already paid — the FFI seam built a fresh `PathGraph`
/// from the same edge list for every traversal (`find_paths_async_rust` is
/// called with `traversal.graph.edges` per plan entry), so this is not a new
/// cost.
pub struct DiscoverySweep {
    lookups: HopLookups,
    graph: PathGraph,
    plan: std::vec::IntoIter<TraversalSpec>,
    finder: Option<OwnedPathFinder>,
    max_depth: Option<u32>,
    filter: Option<Vec<Option<Vec<PoolKind>>>>,
    exhausted: bool,
}

impl DiscoverySweep {
    /// Resolve the boundary ids, build the candidate graph, and assemble the
    /// plan — `_prepare_traversals`, in-process.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError`] — a failed read, an unresolvable boundary token,
    /// or a pool row outside the graph vocabulary.
    pub fn prepare(
        source: &dyn DiscoverySource,
        config: &DiscoveryConfig,
    ) -> Result<Self, CrawlDiscoveryError> {
        // ONE snapshot read supplies both the candidate-token rule and the
        // edge list: the degree filter means the edge filter is a subset test,
        // exactly `_prepare_graph`'s `_get_tokens_with_min_degree` +
        // `candidate_tokens` intersection, with no write able to land between.
        let DiscoveryGraph { candidates, data } = source.candidate_graph(&config.pool_kinds)?;
        let mut edges = Vec::with_capacity(data.edges.len());
        for edge in &data.edges {
            if candidates.contains(&edge.0) && candidates.contains(&edge.1) {
                edges.push(*edge);
            }
        }
        let lookups = HopLookups::new(data)?;

        let starts = resolve_boundary(source, &config.start_tokens, "Start", config.chain_id)?;
        let ends = resolve_boundary(source, &config.end_tokens, "End", config.chain_id)?;
        let filter_len = config.pool_type_per_depth.as_ref().map(Vec::len);
        let plan = prepare_traversal_plan(&starts, &ends, config.min_depth, filter_len);

        Ok(Self {
            lookups,
            graph: PathGraph::from_edges(edges),
            plan: plan.into_iter(),
            finder: None,
            max_depth: config.max_depth,
            filter: config.pool_type_per_depth.clone(),
            exhausted: false,
        })
    }

    /// Whether the sweep has no candidate left.
    ///
    /// A sweep that was abandoned early reports `false` — "exhausted" is the
    /// natural-completion fact, and only natural completion may latch.
    #[cfg(test)]
    #[must_use]
    pub const fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    /// The next candidate, or `None` once every traversal is exhausted.
    ///
    /// # Errors
    ///
    /// [`CrawlDiscoveryError::UnknownHop`] / [`CrawlDiscoveryError::UnsupportedHopKind`]
    /// when a yielded edge cannot be resolved to a hop identity.
    pub fn next_path(&mut self) -> Result<Option<DiscoveredPath>, CrawlDiscoveryError> {
        if self.exhausted {
            return Ok(None);
        }
        loop {
            let next = self.finder.as_mut().and_then(OwnedPathFinder::next_path);
            if let Some(path) = next {
                return Ok(Some(DiscoveredPath {
                    hops: path
                        .iter()
                        .map(|edge| self.lookups.hop(*edge))
                        .collect::<Result<Vec<_>, _>>()?,
                }));
            }
            if self.finder.take().is_some() {
                continue;
            }
            let Some(spec) = self.plan.next() else {
                self.exhausted = true;
                return Ok(None);
            };
            self.finder = Some(OwnedPathFinder::new(
                self.graph.clone(),
                SearchSpec::new(
                    spec.start_token_id,
                    spec.end_token_id,
                    spec.min_depth,
                    self.max_depth,
                    spec.include_reverse,
                    self.filter.clone(),
                ),
            ));
        }
    }
}

/// Resolve one boundary token set, preserving the configured order and naming
/// the first token the database does not know.
///
/// The conceptual `TokenIdentity::Native` boundary expands to EVERY protocol
/// sentinel row (V4 `address(0)`, Curve all-Es) — distinct ids, never
/// coalesced (ADR-097 D4) — so a path may traverse from one protocol's
/// sentinel row to another's under the one boundary identity. A raw sentinel
/// address in the ERC-20 arm is refused loudly
/// ([`CrawlDiscoveryError::RawNativeSentinel`]) instead of being resolved to
/// the native token.
fn resolve_boundary(
    source: &dyn DiscoverySource,
    tokens: &[TokenIdentity],
    boundary: &'static str,
    chain_id: i64,
) -> Result<Vec<u64>, CrawlDiscoveryError> {
    let mut addresses: Vec<Address> = Vec::with_capacity(tokens.len());
    for token in tokens {
        if let TokenIdentity::Erc20(address) = token {
            if is_protocol_native_sentinel(address) {
                return Err(CrawlDiscoveryError::RawNativeSentinel {
                    boundary,
                    address: *address,
                    chain_id,
                });
            }
            if !addresses.contains(address) {
                addresses.push(*address);
            }
        }
    }
    let resolved = source.resolve_token_ids(&addresses)?;
    // First-seen order, deduplicated by resolved id: the plan's own dedup
    // preserves order, so the configured order is the sweep order.
    let mut ids: Vec<u64> = Vec::with_capacity(tokens.len());
    let mut seen: HashSet<u64> = HashSet::new();
    for token in tokens {
        let expanded: Vec<u64> = match token {
            TokenIdentity::Native => {
                let sentinel_ids = source.native_sentinel_ids()?;
                if sentinel_ids.is_empty() {
                    return Err(CrawlDiscoveryError::MissingNativeSentinel { boundary, chain_id });
                }
                sentinel_ids
            }
            TokenIdentity::Erc20(address) => match resolved.get(address) {
                Some(id) => vec![*id],
                None => {
                    return Err(CrawlDiscoveryError::UnknownBoundaryToken {
                        boundary,
                        address: *address,
                        chain_id,
                    })
                }
            },
        };
        for id in expanded {
            if seen.insert(id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    // ── the fixture source ──────────────────────────────────────────────────

    /// A scripted [`DiscoverySource`]: one graph, one edition, one candidate set.
    struct Fixture {
        data: PathGraphData,
        candidates: HashSet<u64>,
        tokens: HashMap<Address, u64>,
        sentinels: Vec<u64>,
    }

    impl DiscoverySource for Fixture {
        fn edition(&self) -> Result<Edition, CrawlDiscoveryError> {
            Ok(Edition::default())
        }

        fn resolve_token_ids(
            &self,
            addresses: &[Address],
        ) -> Result<HashMap<Address, u64>, CrawlDiscoveryError> {
            Ok(addresses
                .iter()
                .filter_map(|address| self.tokens.get(address).map(|id| (*address, *id)))
                .collect())
        }

        fn native_sentinel_ids(&self) -> Result<Vec<u64>, CrawlDiscoveryError> {
            Ok(self.sentinels.clone())
        }

        fn candidate_graph(
            &self,
            _kinds: &[PoolKind],
        ) -> Result<DiscoveryGraph, CrawlDiscoveryError> {
            Ok(DiscoveryGraph {
                candidates: self.candidates.clone(),
                data: self.data.clone(),
            })
        }
    }

    /// The graph-id offset a `V4` pool id carries (the database read's own).
    const V4_OFFSET: u64 = 1 << 32;

    const TOKEN_A: u64 = 1;
    const TOKEN_B: u64 = 2;
    const TOKEN_C: u64 = 3;

    fn addr(byte: u8) -> Address {
        Address::from([byte; 20])
    }

    fn ident(address: Address) -> TokenIdentity {
        TokenIdentity::erc20(address)
    }

    fn config(start: Vec<Address>, end: Vec<Address>) -> DiscoveryConfig {
        typed_config(
            start.into_iter().map(ident).collect(),
            end.into_iter().map(ident).collect(),
            vec![PoolKind::V4],
        )
    }

    fn typed_config(
        start: Vec<TokenIdentity>,
        end: Vec<TokenIdentity>,
        pool_kinds: Vec<PoolKind>,
    ) -> DiscoveryConfig {
        DiscoveryConfig {
            chain_id: 1,
            pool_kinds,
            pool_type_per_depth: None,
            start_tokens: start,
            end_tokens: end,
            min_depth: 2,
            max_depth: Some(2),
        }
    }

    fn tokens() -> HashMap<Address, u64> {
        HashMap::from_iter([
            (addr(0xA1), TOKEN_A),
            (addr(0xA2), TOKEN_B),
            (addr(0xA3), TOKEN_C),
        ])
    }

    /// Two parallel V4 pools between A and B: `m·(m-1) = 2` two-hop cycles.
    #[expect(clippy::cast_possible_truncation)]
    fn two_pool_graph() -> PathGraphData {
        let mut data = PathGraphData::default();
        for slot in 1..=2u64 {
            let graph_id = V4_OFFSET + slot;
            data.edges.push((TOKEN_A, TOKEN_B, graph_id, PoolKind::V4));
            data.v4_lookups.insert(
                graph_id,
                (
                    addr(0xBB),
                    format!("0x{}", alloy::hex::encode([slot as u8; 32])),
                ),
            );
        }
        data
    }

    fn sweep_of(
        data: PathGraphData,
        candidates: [u64; 2],
        config: &DiscoveryConfig,
    ) -> DiscoverySweep {
        let source = Fixture {
            data,
            candidates: HashSet::from_iter(candidates),
            tokens: tokens(),
            sentinels: Vec::new(),
        };
        DiscoverySweep::prepare(&source, config).unwrap()
    }

    // ── the plan ────────────────────────────────────────────────────────────

    #[test]
    fn the_candidate_rule_drops_pools_the_degree_rule_rejects() {
        // A 4-pool graph, but only {A, B} are candidates: the C edges must be
        // filtered before the graph is built (`_prepare_graph`'s intersection).
        let mut data = two_pool_graph();
        let valid = format!("0x{}", alloy::hex::encode([0xbb; 32]));
        data.edges
            .push((TOKEN_B, TOKEN_C, V4_OFFSET + 3, PoolKind::V4));
        data.v4_lookups
            .insert(V4_OFFSET + 3, (addr(0xBB), valid.clone()));
        data.edges
            .push((TOKEN_C, TOKEN_A, V4_OFFSET + 4, PoolKind::V4));
        data.v4_lookups.insert(V4_OFFSET + 4, (addr(0xBB), valid));

        let mut sweep = sweep_of(
            data,
            [TOKEN_A, TOKEN_B],
            &config(vec![addr(0xA1)], vec![addr(0xA1)]),
        );
        let mut paths = 0;
        while let Some(path) = sweep.next_path().unwrap() {
            paths += 1;
            assert_eq!(path.hops.len(), 2, "a two-hop cycle");
            for hop in &path.hops {
                let DiscoveredHop::V4 { pool_hash, .. } = hop else {
                    panic!("a V4-only graph yielded another family");
                };
                assert!(
                    pool_hash.is_some(),
                    "every fixture hash column decodes to a pool id"
                );
            }
        }
        assert_eq!(paths, 2, "the two A-B pools, and no path through C");
        assert!(sweep.is_exhausted());
    }

    #[test]
    fn a_missing_boundary_token_is_named() {
        let source = Fixture {
            data: two_pool_graph(),
            candidates: HashSet::from_iter([TOKEN_A, TOKEN_B]),
            tokens: tokens(),
            sentinels: Vec::new(),
        };
        let unknown = addr(0xEF);
        let refused = DiscoverySweep::prepare(&source, &config(vec![unknown], vec![unknown]));
        let Err(error) = refused else {
            panic!("an unknown start token must refuse the pass");
        };
        match error {
            CrawlDiscoveryError::UnknownBoundaryToken {
                boundary,
                address,
                chain_id,
            } => {
                assert_eq!(boundary, "Start");
                assert_eq!(address, unknown);
                assert_eq!(chain_id, 1);
            }
            other => panic!("expected the named boundary refusal, got {other:?}"),
        }
    }

    #[test]
    fn the_plan_consolidates_the_reverse_direction() {
        // Both tokens are starts AND ends, so `prepare_traversal_plan` merges one
        // direction into the other's reverse traversal: the same cycle is
        // reached from both ends without a duplicated plan entry.
        let mut sweep = sweep_of(
            two_pool_graph(),
            [TOKEN_A, TOKEN_B],
            &config(vec![addr(0xA1), addr(0xA2)], vec![addr(0xA1), addr(0xA2)]),
        );
        let mut paths = Vec::new();
        while let Some(path) = sweep.next_path().unwrap() {
            paths.push(path.hops);
        }
        assert_eq!(
            paths.len(),
            4,
            "(A,A) and (B,B) each yield two pool assignments, and (A,B) yields the \
             forward walk plus its reverse"
        );
    }

    // ── the hops ────────────────────────────────────────────────────────────

    #[test]
    fn v4_hops_carry_the_manager_and_parse_the_pool_hash() {
        let mut data = PathGraphData::default();
        let valid = format!("0x{}", alloy::hex::encode([0xcdu8; 32]));
        data.edges
            .push((TOKEN_A, TOKEN_B, V4_OFFSET + 1, PoolKind::V4));
        data.edges
            .push((TOKEN_A, TOKEN_B, V4_OFFSET + 2, PoolKind::V4));
        let alternate = format!("0x{}", alloy::hex::encode([0xce; 32]));
        data.v4_lookups.insert(V4_OFFSET + 1, (addr(0xBB), valid));
        data.v4_lookups
            .insert(V4_OFFSET + 2, (addr(0xCC), alternate));

        let mut sweep = sweep_of(
            data,
            [TOKEN_A, TOKEN_B],
            &config(vec![addr(0xA1)], vec![addr(0xA1)]),
        );
        let path = sweep.next_path().unwrap().expect("a cycle");
        assert_eq!(path.hops.len(), 2);
        let hashes: Vec<Option<[u8; 32]>> = path
            .hops
            .iter()
            .map(|hop| match hop {
                DiscoveredHop::V4 {
                    pool_manager,
                    pool_hash,
                } => {
                    assert!(
                        *pool_manager == addr(0xBB) || *pool_manager == addr(0xCC),
                        "the hop's manager is the edge's lookup"
                    );
                    *pool_hash
                }
                _ => panic!("a V4-only graph yielded another family"),
            })
            .collect();
        assert!(hashes.contains(&Some([0xcd; 32])));
        assert!(hashes.contains(&Some([0xce; 32])));
    }

    /// A malformed pool-hash column refuses the discovery pass by name; it is
    /// never treated as a legitimately hashless hop.
    #[test]
    #[expect(clippy::manual_let_else)]
    fn a_malformed_pool_hash_column_refuses_the_pass_not_hashless() {
        let mut data = PathGraphData::default();
        data.edges
            .push((TOKEN_A, TOKEN_B, V4_OFFSET + 2, PoolKind::V4));
        data.v4_lookups
            .insert(V4_OFFSET + 2, (addr(0xCC), "0xnothex".to_owned()));
        let source = Fixture {
            data,
            candidates: HashSet::from_iter([TOKEN_A, TOKEN_B]),
            tokens: tokens(),
            sentinels: Vec::new(),
        };
        let error =
            match DiscoverySweep::prepare(&source, &config(vec![addr(0xA1)], vec![addr(0xA1)])) {
                Err(error) => error,
                Ok(_) => panic!("a malformed pool hash must refuse the pass"),
            };
        assert!(
            matches!(
                error,
                CrawlDiscoveryError::MalformedPoolHash { pool_id, .. }
                    if pool_id == V4_OFFSET + 2
            ),
            "expected the named malformed-hash refusal, got {error:?}"
        );
    }

    /// A session-only refusal keeps its typed variant instead of becoming a
    /// stringified decode error.
    #[test]
    fn session_and_scope_refusals_keep_their_typed_variants() {
        let session = session_failure(ReadError::HeldReadClosed);
        match session {
            CrawlDiscoveryError::Session(ReadError::HeldReadClosed) => {}
            other => panic!("expected the typed session refusal, got {other:?}"),
        }
        assert!(
            !session_failure(ReadError::HeldReadClosed)
                .to_string()
                .contains("decode error"),
            "a session refusal is never re-labelled as a decode"
        );
        let scope = scope_failure(SyncError::MarketHeld {
            projection: "p".to_owned(),
            lock_path: "l".to_owned(),
        });
        assert!(
            matches!(scope, CrawlDiscoveryError::Scope(_)),
            "expected the typed scope refusal, got {scope:?}"
        );
    }

    #[test]
    fn a_v2_hop_is_the_address_the_edge_carried() {
        let mut data = PathGraphData::default();
        for (pool_id, byte) in [(11u64, 0xE1u8), (12, 0xE2)] {
            data.edges.push((TOKEN_A, TOKEN_B, pool_id, PoolKind::V2));
            data.v2v3_addresses.insert(pool_id, addr(byte));
        }
        let mut config = config(vec![addr(0xA1)], vec![addr(0xA1)]);
        config.pool_kinds = vec![PoolKind::V2];
        let mut sweep = sweep_of(data, [TOKEN_A, TOKEN_B], &config);
        let path = sweep.next_path().unwrap().expect("a cycle");
        for hop in &path.hops {
            let DiscoveredHop::V2 { address } = hop else {
                panic!("a V2-only graph yielded another family");
            };
            assert!(
                *address == addr(0xE1) || *address == addr(0xE2),
                "the hop's address is the edge's own lookup"
            );
        }
    }

    #[test]
    fn an_edge_without_a_lookup_is_refused() {
        let mut data = two_pool_graph();
        data.v2v3_addresses.clear();
        data.v4_lookups.clear();
        let mut sweep = sweep_of(
            data,
            [TOKEN_A, TOKEN_B],
            &config(vec![addr(0xA1)], vec![addr(0xA1)]),
        );
        match sweep.next_path() {
            Err(CrawlDiscoveryError::UnknownHop { kind, .. }) => {
                assert_eq!(kind, PoolKind::V4);
            }
            other => panic!("expected the unknown-hop refusal, got {other:?}"),
        }
    }

    // ── the sweep ───────────────────────────────────────────────────────────

    #[test]
    fn an_exhausted_sweep_stays_exhausted() {
        let mut sweep = sweep_of(
            two_pool_graph(),
            [TOKEN_A, TOKEN_B],
            &config(vec![addr(0xA1)], vec![addr(0xA1)]),
        );
        assert!(sweep.next_path().unwrap().is_some());
        assert!(sweep.next_path().unwrap().is_some());
        assert!(sweep.next_path().unwrap().is_none());
        assert!(
            sweep.is_exhausted(),
            "a drained sweep reports natural completion"
        );
        assert!(sweep.next_path().unwrap().is_none(), "and stays drained");
    }

    #[test]
    fn an_unbounded_depth_searches_the_whole_graph() {
        let mut config = config(vec![addr(0xA1)], vec![addr(0xA1)]);
        config.max_depth = None;
        let mut sweep = sweep_of(two_pool_graph(), [TOKEN_A, TOKEN_B], &config);
        let mut count = 0;
        while sweep.next_path().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 2);
    }

    // ── the public native boundary (ADR-097) ───────────────────────────────

    /// The V4 protocol sentinel row's token id (the `address(0)` currency row).
    const S_V4_ROW: u64 = 40;
    /// The Curve protocol sentinel row's token id (the all-Es coin row) —
    /// DISTINCT database evidence, never coalesced with the V4 row.
    const S_CURVE_ROW: u64 = 41;
    const TOKEN_WETH: u64 = 4;

    fn weth_addr() -> Address {
        addr(0xC0)
    }

    fn v4_native_edge(data: &mut PathGraphData) {
        let hash = format!("0x{}", alloy::hex::encode([0x1du8; 32]));
        data.edges
            .push((S_V4_ROW, TOKEN_A, V4_OFFSET + 1, PoolKind::V4));
        data.v4_lookups.insert(V4_OFFSET + 1, (addr(0xBB), hash));
    }

    /// The V4/reserve-pair topology: a V4 `native/USDC` pool beside a
    /// reserve-pair `USDC/WETH`.
    fn reserve_pair_fixture() -> Fixture {
        let mut data = PathGraphData::default();
        v4_native_edge(&mut data);
        data.edges.push((TOKEN_A, TOKEN_WETH, 11, PoolKind::V2));
        data.v2v3_addresses.insert(11, addr(0xE1));
        Fixture {
            data,
            candidates: HashSet::from_iter([S_V4_ROW, TOKEN_A, TOKEN_WETH]),
            tokens: HashMap::from_iter([(addr(0xA1), TOKEN_A), (weth_addr(), TOKEN_WETH)]),
            sentinels: vec![S_V4_ROW],
        }
    }

    /// The V4/Curve topology: a V4 `native/USDC` pool beside a pair whose
    /// native leg is the Curve-context sentinel ROW — so the path connects
    /// the two DISTINCT sentinel rows under the one conceptual native token.
    fn curve_pair_fixture() -> Fixture {
        let mut data = PathGraphData::default();
        v4_native_edge(&mut data);
        data.edges.push((TOKEN_A, S_CURVE_ROW, 12, PoolKind::V2));
        data.v2v3_addresses.insert(12, addr(0xE2));
        Fixture {
            data,
            candidates: HashSet::from_iter([S_V4_ROW, TOKEN_A, S_CURVE_ROW]),
            tokens: HashMap::from_iter([(addr(0xA1), TOKEN_A)]),
            sentinels: vec![S_V4_ROW, S_CURVE_ROW],
        }
    }

    #[test]
    fn a_native_boundary_walks_v4_led_and_reserve_pair_paths_in_both_orientations() {
        let source = reserve_pair_fixture();
        let kinds = vec![PoolKind::V2, PoolKind::V4];

        // V4 -> non-V4, native start: `native -> USDC -> WETH`.
        let config = typed_config(
            vec![TokenIdentity::native()],
            vec![ident(weth_addr())],
            kinds.clone(),
        );
        let mut sweep = DiscoverySweep::prepare(&source, &config).unwrap();
        let path = sweep
            .next_path()
            .unwrap()
            .expect("the V4-led mixed path must be found");
        assert_eq!(path.hops.len(), 2);
        assert!(
            matches!(&path.hops[0], DiscoveredHop::V4 { .. }),
            "hop ordering: the V4 native pool leads"
        );
        assert!(
            matches!(&path.hops[1], DiscoveredHop::V2 { address } if *address == addr(0xE1)),
            "hop ordering: the reserve pair tails"
        );
        // V4 pool identity is the edge's own manager + parsed pool hash.
        let DiscoveredHop::V4 {
            pool_manager,
            pool_hash,
        } = &path.hops[0]
        else {
            panic!("the lead hop is the V4 pool");
        };
        assert_eq!(*pool_manager, addr(0xBB));
        assert_eq!(*pool_hash, Some([0x1d; 32]));
        assert!(
            sweep.next_path().unwrap().is_none(),
            "one walk per boundary pair"
        );

        // non-V4 -> V4, native end: `WETH -> USDC -> native`.
        let config = typed_config(
            vec![ident(weth_addr())],
            vec![TokenIdentity::native()],
            kinds,
        );
        let mut sweep = DiscoverySweep::prepare(&source, &config).unwrap();
        let path = sweep
            .next_path()
            .unwrap()
            .expect("the V4-tailed mixed path must be found");
        assert_eq!(path.hops.len(), 2);
        assert!(
            matches!(&path.hops[0], DiscoveredHop::V2 { address } if *address == addr(0xE1)),
            "hop ordering: the reserve pair leads"
        );
        assert!(
            matches!(&path.hops[1], DiscoveredHop::V4 { .. }),
            "hop ordering: the V4 native pool tails"
        );
        assert!(sweep.next_path().unwrap().is_none());
    }

    #[test]
    fn a_native_boundary_walks_across_the_distinct_v4_and_curve_sentinel_rows() {
        let source = curve_pair_fixture();
        let config = typed_config(
            vec![TokenIdentity::native()],
            vec![TokenIdentity::native()],
            vec![PoolKind::V2, PoolKind::V4],
        );
        let mut sweep = DiscoverySweep::prepare(&source, &config).unwrap();

        // Both orientations of the walk `S_V4 -> USDC -> S_CURVE`: the path
        // closes on the conceptual native token even though the sentinel
        // rows are distinct ids.
        let mut walks = Vec::new();
        while let Some(path) = sweep.next_path().unwrap() {
            walks.push(
                path.hops
                    .iter()
                    .map(|hop| matches!(hop, DiscoveredHop::V4 { .. }))
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(
            walks,
            vec![vec![true, false], vec![false, true]],
            "V4 -> non-V4 and non-V4 -> V4 across the distinct sentinel rows"
        );
    }

    #[test]
    fn native_boundary_resolution_keeps_the_sentinel_rows_distinct() {
        let source = curve_pair_fixture();
        let ids = resolve_boundary(&source, &[TokenIdentity::native()], "Start", 1).unwrap();
        assert_eq!(
            ids,
            vec![S_V4_ROW, S_CURVE_ROW],
            "every protocol sentinel row, distinct ids in protocol order"
        );
    }

    #[test]
    fn a_raw_protocol_sentinel_boundary_is_refused_loudly() {
        let source = reserve_pair_fixture();
        for sentinel in [Address::ZERO, Address::repeat_byte(0xEE)] {
            let config = typed_config(
                vec![ident(sentinel)],
                vec![TokenIdentity::native()],
                vec![PoolKind::V2, PoolKind::V4],
            );
            match DiscoverySweep::prepare(&source, &config) {
                Err(CrawlDiscoveryError::RawNativeSentinel {
                    boundary,
                    address,
                    chain_id,
                }) => {
                    assert_eq!(boundary, "Start");
                    assert_eq!(address, sentinel);
                    assert_eq!(chain_id, 1);
                }
                Err(other) => panic!("expected the raw-sentinel refusal, got {other:?}"),
                Ok(_) => panic!("a raw sentinel must refuse, never resolve to the native token"),
            }
        }
    }

    #[test]
    fn direction_bridges_classify_exactly_like_the_executor_currency_bridge() {
        use degenbot_executor::composers::CurrencyBridge as ExecutorBridge;
        use degenbot_pathfinding::directions::CurrencyBridge as DirectionBridge;
        use degenbot_pathfinding::directions::DirectionToken;

        let weth = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
        let weth_addr: Address = weth.parse().unwrap();
        let native_addr = Address::ZERO;

        // The mixed-path matrix's boundaries — the seed-side and capture-side
        // representation gaps of V4 -> non-V4 and non-V4 -> V4 walks, plus the
        // homogeneous pairs — classify IDENTICALLY under the direction
        // resolver's conceptual vocabulary and the executor's raw-currency
        // vocabulary: `CurrencyBridge::Wrap`/`Unwrap` exactly where a mixed
        // path requires a native/WETH conversion (ADR-097 D5).
        for (upstream, downstream) in [
            (DirectionToken::Erc20(weth), DirectionToken::Native),
            (DirectionToken::Native, DirectionToken::Erc20(weth)),
            (DirectionToken::Native, DirectionToken::Native),
            (DirectionToken::Erc20(weth), DirectionToken::Erc20(weth)),
        ] {
            let direction = DirectionBridge::between(&upstream, &downstream, weth);
            let up_addr = if matches!(upstream, DirectionToken::Native) {
                native_addr
            } else {
                weth_addr
            };
            let down_addr = if matches!(downstream, DirectionToken::Native) {
                native_addr
            } else {
                weth_addr
            };
            let executor = ExecutorBridge::at_boundary(up_addr, down_addr);
            match (direction, executor) {
                (DirectionBridge::None, ExecutorBridge::None)
                | (DirectionBridge::Wrap, ExecutorBridge::Wrap)
                | (DirectionBridge::Unwrap, ExecutorBridge::Unwrap) => {}
                other => panic!(
                    "bridge vocabularies disagree at {upstream:?} -> {downstream:?}: {other:?}"
                ),
            }
        }

        // The required conversions, named: WETH -> native unwraps, native ->
        // WETH wraps. WETH stays distinct from the native asset; the
        // conversion is explicit, never a registry equivalence.
        assert_eq!(
            DirectionBridge::between(&DirectionToken::Erc20(weth), &DirectionToken::Native, weth),
            DirectionBridge::Unwrap
        );
        assert_eq!(
            DirectionBridge::between(&DirectionToken::Native, &DirectionToken::Erc20(weth), weth),
            DirectionBridge::Wrap
        );
    }

    #[test]
    fn a_native_boundary_without_sentinel_rows_is_refused() {
        let mut source = reserve_pair_fixture();
        source.sentinels.clear();
        let config = typed_config(
            vec![TokenIdentity::native()],
            vec![TokenIdentity::native()],
            vec![PoolKind::V2, PoolKind::V4],
        );
        match DiscoverySweep::prepare(&source, &config) {
            Err(CrawlDiscoveryError::MissingNativeSentinel { boundary, chain_id }) => {
                assert_eq!(boundary, "Start");
                assert_eq!(chain_id, 1);
            }
            Err(other) => panic!("expected the missing-sentinel refusal, got {other:?}"),
            Ok(_) => panic!("a native boundary with no sentinel row must refuse"),
        }
    }

    // ── the production source ───────────────────────────────────────────────

    /// The chain every production-source test reads.
    const CHAIN: i64 = 8_453;

    /// One chain's discovery substrate: two V3 pools and one V2 pool over one
    /// token pair, plus the two protocol native-asset sentinel rows.
    const DISCOVERY_SEED: &str = "
        INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
            (1, 8453, '0x1111111111111111111111111111111111111111', 'TokA', 'TKA', 18),
            (2, 8453, '0x2222222222222222222222222222222222222222', 'TokB', 'TKB', 18),
            (3, 8453, '0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE', 'CurveNative', 'NATIVE', 18),
            (4, 8453, '0x0000000000000000000000000000000000000000', 'V4Native', 'NATIVE', 18);
        INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
            (1, 8453, 'uniswap_v3', 1, '0x3333333333333333333333333333333333333333'),
            (2, 8453, 'uniswap_v2', 1, '0x4444444444444444444444444444444444444444');
        INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
            (10, '0x5555555555555555555555555555555555555555', 8453, 'uniswap_v3', 1, 2, 1),
            (11, '0x6666666666666666666666666666666666666666', 8453, 'uniswap_v3', 1, 2, 1),
            (12, '0x7777777777777777777777777777777777777777', 8453, 'uniswap_v2', 1, 2, 2);
        INSERT INTO uniswap_v3_pools
            (pool_id, tick_spacing, liquidity_update_block, liquidity_update_log_index,
             fee_token0, fee_token1, fee_denominator) VALUES
            (10, 60, 500, 0, 500, 500, 1000000),
            (11, 10, 500, 0, 3000, 3000, 1000000);
        INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)
            VALUES (12, 3, 3, 1000);
    ";

    const TOKEN_A_ADDRESS: Address = Address::new([0x11; 20]);
    const TOKEN_B_ADDRESS: Address = Address::new([0x22; 20]);

    /// A throwaway seeded database, removed with its fence and WAL sidecars.
    struct DiscoveryDb {
        path: std::path::PathBuf,
    }

    impl DiscoveryDb {
        /// Seed one chain's discovery rows through the fixture lane's own
        /// connection, then drop that handle so the source opens the file.
        fn seed() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "degenbot-crawl-discovery-{}-{}.db",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let (fixture, _state) = degenbot_db::fixture::FixtureDb::open_for_writes(&path)
                .expect("a fresh discovery database");
            fixture
                .lock()
                .execute_batch("PRAGMA foreign_keys=OFF;")
                .expect("the fixture states its own foreign-key policy");
            fixture
                .lock()
                .execute_batch(DISCOVERY_SEED)
                .expect("one seeded chain is the discovery substrate");
            drop(fixture);
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        /// A plain read handle: the raw per-call doors a typed answer is
        /// compared against — a fixture's oracle, never a production read.
        fn raw(&self) -> DegenbotDb {
            DegenbotDb::open(&self.path)
                .expect("the seeded discovery database opens")
                .0
        }
    }

    impl Drop for DiscoveryDb {
        fn drop(&mut self) {
            for suffix in ["", "-shm", "-wal", ".maintenance.lock"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    #[test]
    fn the_production_source_answers_through_the_typed_chain_session() {
        let database = DiscoveryDb::seed();
        let raw = database.raw();
        let source = DbDiscoverySource::open(database.path(), CHAIN).expect("the discovery source");

        assert_eq!(
            source.edition().expect("the edition fingerprint"),
            raw.fetch_graph_edition(CHAIN).expect("the raw fingerprint"),
            "the graph edition is the chain session's own answer"
        );

        let requested = [TOKEN_A_ADDRESS, TOKEN_B_ADDRESS, addr(0x99)];
        assert_eq!(
            source
                .resolve_token_ids(&requested)
                .expect("the token id join"),
            raw.fetch_token_ids_by_address(CHAIN, &requested)
                .expect("the raw id join"),
            "one catalog snapshot answers the join and drops the absent address"
        );

        assert_eq!(
            source.native_sentinel_ids().expect("the sentinel ids"),
            raw.fetch_native_sentinel_token_ids(CHAIN)
                .expect("the raw sentinel ids"),
            "both protocol sentinel rows, in protocol order"
        );

        for kinds in [
            [PoolKind::V2, PoolKind::V3, PoolKind::V4].as_slice(),
            [PoolKind::V3].as_slice(),
            [PoolKind::V2].as_slice(),
        ] {
            let graph = source
                .candidate_graph(kinds)
                .expect("one candidate graph read");
            let want_candidates = raw
                .fetch_tokens_with_min_degree(CHAIN, CANDIDATE_TOKEN_DEGREE, kinds)
                .expect("the raw degree read")
                .into_iter()
                .collect::<HashSet<u64>>();
            assert_eq!(
                graph.candidates, want_candidates,
                "the degree filter is the caller's kinds at the graph door's own degree"
            );
            assert_eq!(
                graph.data,
                raw.fetch_path_graph_edges(CHAIN, kinds)
                    .expect("the raw edge read"),
                "the edge list is that same read"
            );
        }
        let v2 = source
            .candidate_graph(&[PoolKind::V2])
            .expect("the V2-only edge list");
        assert_eq!(
            v2.data.edges.len(),
            1,
            "the kinds filter selects that family's pools alone"
        );
        let v3 = source
            .candidate_graph(&[PoolKind::V3])
            .expect("the V3-only edge list");
        assert!(
            v3.data.edges.iter().all(|edge| edge.3 == PoolKind::V3),
            "the kinds filter is the caller's, never the chain's whole graph"
        );
    }

    #[test]
    fn every_production_read_takes_the_session_s_fence() {
        let database = DiscoveryDb::seed();
        let source = DbDiscoverySource::open(database.path(), CHAIN).expect("the discovery source");
        let hold = degenbot_db::MaintenanceGuard::acquire(database.path())
            .expect("the exclusive maintenance hold");

        for (operation, refusal) in [
            ("edition", source.edition().unwrap_err()),
            (
                "resolve_token_ids",
                source.resolve_token_ids(&[TOKEN_A_ADDRESS]).unwrap_err(),
            ),
            (
                "native_sentinel_ids",
                source.native_sentinel_ids().unwrap_err(),
            ),
            (
                "candidate_graph",
                source.candidate_graph(&[PoolKind::V3]).unwrap_err(),
            ),
        ] {
            assert!(
                matches!(refusal, CrawlDiscoveryError::Db(_)),
                "{operation} reports the typed read refusal, got {refusal:?}"
            );
            assert!(
                refusal
                    .to_string()
                    .contains("another maintenance operation holds"),
                "{operation} reads through the session whose participation the hold refuses: {refusal}"
            );
        }

        drop(hold);
        assert_eq!(
            source
                .candidate_graph(&[PoolKind::V3])
                .expect("the released fence admits the pass")
                .candidates,
            HashSet::from_iter([1_u64, 2]),
            "the source holds no participation of its own between operations"
        );
    }
}
