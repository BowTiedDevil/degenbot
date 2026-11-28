//! The coherent path graph one chain's read transaction sees.

use hashbrown::HashSet;

use degenbot_pathfinding::PoolKind;
use rusqlite::Connection;

use crate::pathfinding::{
    fetch_path_graph_edges_on_conn, fetch_tokens_with_min_degree_on_conn, PathEdge, PathGraphData,
};
use crate::read_session::{Observe, ReadError, ReadSession};

/// A chain's pathfinding graph: the flat edge list with its address and kind
/// lookups, plus the candidate-token set the degree filter admits.
///
/// The edges and the candidate set are one snapshot because a caller that
/// filtered edges against a candidate set read at another instant could walk a
/// token the other read did not admit. Both come from this session's one
/// transaction, and both are the same statements the raw
/// [`DegenbotDb::fetch_path_graph_edges`](crate::DegenbotDb::fetch_path_graph_edges)
/// and
/// [`DegenbotDb::fetch_tokens_with_min_degree`](crate::DegenbotDb::fetch_tokens_with_min_degree)
/// doors run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathGraph {
    chain_id: i64,
    data: PathGraphData,
    candidate_tokens: HashSet<u64>,
}

impl PathGraph {
    /// The chain this graph was read for.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The raw edge list and lookups, composable with
    /// [`degenbot_pathfinding::PathGraph::from_edges`].
    #[must_use]
    pub const fn data(&self) -> &PathGraphData {
        &self.data
    }

    /// The flat `(token0_id, token1_id, pool_id, kind)` edge list.
    #[must_use]
    pub fn edges(&self) -> &[PathEdge] {
        &self.data.edges
    }

    /// V2/V3 `pool_id` → on-chain address.
    #[must_use]
    pub const fn v2v3_addresses(&self) -> &hashbrown::HashMap<u64, alloy::primitives::Address> {
        &self.data.v2v3_addresses
    }

    /// V4 `pool_id` → `(manager_address, pool_hash)`.
    #[must_use]
    pub const fn v4_lookups(
        &self,
    ) -> &hashbrown::HashMap<u64, (alloy::primitives::Address, String)> {
        &self.data.v4_lookups
    }

    /// `pool_id` → `pool_kind` (for path reconstruction).
    #[must_use]
    pub const fn pool_id_to_kind(&self) -> &hashbrown::HashMap<u64, PoolKind> {
        &self.data.pool_id_to_kind
    }

    /// `pool_id` → the raw `kind` string from the DB.
    #[must_use]
    pub const fn pool_id_to_kind_string(&self) -> &hashbrown::HashMap<u64, String> {
        &self.data.pool_id_to_kind_string
    }

    /// The token ids the degree filter admits: those appearing in at least
    /// `min_degree` pools of the requested kinds.
    #[must_use]
    pub const fn candidate_tokens(&self) -> &HashSet<u64> {
        &self.candidate_tokens
    }
}

impl ReadSession<'_, Observe> {
    /// The coherent path graph of `chain_id` over `pool_kinds`, with the
    /// candidate-token set `min_degree` admits, all from one transaction.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails, a stored column does not decode,
    /// or a `pools.kind` is outside the vocabulary the graph can represent.
    pub fn path_graph(
        &self,
        chain_id: i64,
        pool_kinds: &[PoolKind],
        min_degree: u32,
    ) -> Result<PathGraph, ReadError> {
        path_graph_on(&self.transaction, chain_id, pool_kinds, min_degree)
    }
}

/// The one `PathGraph` body shared by both read classes.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails, a stored column does not decode, or a
/// `pools.kind` is outside the vocabulary the graph can represent.
pub(crate) fn path_graph_on(
    connection: &Connection,
    chain_id: i64,
    pool_kinds: &[PoolKind],
    min_degree: u32,
) -> Result<PathGraph, ReadError> {
    let data = fetch_path_graph_edges_on_conn(connection, chain_id, pool_kinds)?;
    let candidate_tokens =
        fetch_tokens_with_min_degree_on_conn(connection, chain_id, min_degree, pool_kinds)?;
    Ok(PathGraph {
        chain_id,
        data,
        candidate_tokens,
    })
}
