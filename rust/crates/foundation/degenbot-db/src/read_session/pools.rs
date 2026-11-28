//! The coherent per-pool liquidity snapshot (ADR-112 D4): a pool's tick map
//! and the block that map is exact at, read in one transaction.
//!
//! A liquidity map and its `liquidity_update_block` are one fact: the map is
//! only meaningful at the block it was captured, and a caller that reads them
//! as two independent handles can anchor a seed verify on a block its ticks do
//! not reflect. [`PoolSnapshot`] binds them, and the two raw SQL bodies behind
//! it (`fetch_liquidity_map*_on_conn` and
//! `fetch_liquidity_update_block*_on_conn`) are the same ones the raw
//! `DegenbotDb` doors run, so the admitted value and the raw output cannot
//! drift.

use alloy::primitives::{Address, B256};
use rusqlite::Connection;

use crate::read_session::{Observe, ReadError, ReadSession};
use crate::snapshot::{
    fetch_liquidity_map_on_conn, fetch_liquidity_map_v4_on_conn,
    fetch_liquidity_update_block_on_conn, fetch_liquidity_update_block_v4_on_conn, LiquidityMap,
    PoolKey,
};

/// The typed identity of one pool whose liquidity state is read: a V3-family
/// pool contract, or a V4 managed pool named by its manager and pool hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PoolRef {
    /// A V3-family pool: its pool contract address.
    V3(Address),
    /// A Uniswap V4 managed pool: the singleton manager address and the
    /// `bytes32` pool hash that names it on that manager.
    V4 {
        /// The pool manager the pool lives on.
        pool_manager: Address,
        /// The pool's unique key on that manager.
        pool_hash: B256,
    },
}

impl PoolRef {
    /// A V3-family pool reference.
    #[must_use]
    pub const fn v3(pool: Address) -> Self {
        Self::V3(pool)
    }

    /// A Uniswap V4 managed pool reference.
    #[must_use]
    pub const fn v4(pool_manager: Address, pool_hash: B256) -> Self {
        Self::V4 {
            pool_manager,
            pool_hash,
        }
    }

    /// The batch-read key this reference names, in the raw
    /// `fetch_all_liquidity_maps` spelling (a V4 hash is its `0x`-prefixed
    /// lowercase hex string).
    #[must_use]
    pub fn key(&self) -> PoolKey {
        match self {
            Self::V3(pool) => PoolKey::V3(*pool),
            Self::V4 {
                pool_manager,
                pool_hash,
            } => PoolKey::V4 {
                pool_manager: *pool_manager,
                pool_hash: format!("{pool_hash}"),
            },
        }
    }
}

/// One pool's coherent liquidity state: the identity it was read under, the
/// map, and the block the map is exact at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSnapshot {
    pool: PoolRef,
    update_block: Option<i64>,
    liquidity: LiquidityMap,
}

impl PoolSnapshot {
    /// The pool this snapshot describes.
    #[must_use]
    pub fn pool(&self) -> &PoolRef {
        &self.pool
    }

    /// The block the liquidity map is exact at, when the pool's family row
    /// carries one.
    #[must_use]
    pub const fn update_block(&self) -> Option<i64> {
        self.update_block
    }

    /// The pool's initialized-tick rows.
    #[must_use]
    pub fn liquidity(&self) -> &LiquidityMap {
        &self.liquidity
    }
}

impl ReadSession<'_, Observe> {
    /// The coherent liquidity snapshot of `pool`: its tick map and its update
    /// stamp from one transaction.
    ///
    /// `Ok(None)` when the pool is not in this database or is not of the kind
    /// the reference names (a V3 reference to a non-V3 row, a V4 reference that
    /// no manager/hash pair resolves), matching the miss semantics of the raw
    /// per-pool reads. A pool that exists with no initialized ticks is
    /// `Some` with an empty map.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn pool_snapshot(&self, pool: &PoolRef) -> Result<Option<PoolSnapshot>, ReadError> {
        pool_snapshot_on(&self.transaction, pool)
    }
}

/// The one `PoolSnapshot` body: both read classes (the closure-scoped session
/// and the [`crate::held_read::HeldRead`] holder) run this, so the admitted
/// value cannot drift between them.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
pub(crate) fn pool_snapshot_on(
    connection: &Connection,
    pool: &PoolRef,
) -> Result<Option<PoolSnapshot>, ReadError> {
    let liquidity = match pool {
        PoolRef::V3(address) => fetch_liquidity_map_on_conn(connection, *address)?,
        PoolRef::V4 {
            pool_manager,
            pool_hash,
        } => fetch_liquidity_map_v4_on_conn(connection, *pool_manager, *pool_hash)?,
    };
    let Some(liquidity) = liquidity else {
        return Ok(None);
    };
    let update_block = match pool {
        PoolRef::V3(address) => fetch_liquidity_update_block_on_conn(connection, *address)?,
        PoolRef::V4 {
            pool_manager,
            pool_hash,
        } => fetch_liquidity_update_block_v4_on_conn(connection, *pool_manager, *pool_hash)?,
    };
    Ok(Some(PoolSnapshot {
        pool: pool.clone(),
        update_block,
        liquidity,
    }))
}
