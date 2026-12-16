//! The typed relational pool-apply surface (ADR-111 D3, ADR-112 D5/D6).
//!
//! [`PoolChunkApply`] carries the pool-row, liquidity-map, and stamp writes a
//! driver's chunk apply performs inside the transaction its coordinator owns.
//! It has no public constructor, no connection accessor, and no SQL door, so a
//! driver can create pool rows, read the pool state those rows key, and compute
//! and persist a V3/V4 liquidity delta without moving a cursor, mirror, or fence.
//! Exchange-level cursors and their forward-chunk writer are retired: liquidity
//! progress lives in the per-pool `pool_sync_cursors` rows the coordinator owns.

use std::cell::RefCell;
use std::collections::HashMap;

use alloy::primitives::{Address, B256};
use rusqlite::Connection;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::rows::LiquidityPoolRow;
use crate::{LiquidityDelta, LiquidityWriteSet, PoolUpdateState};
#[cfg(any(test, feature = "writer"))]
use crate::{V2PoolRowInput, V3PoolRowInput, V4PoolRowInput};

/// One uncommitted pool chunk's relational surface: the typed half of the chunk
/// its apply closure may write through.
///
/// The coordinator's chunk transaction mints this value after the per-subject
/// cursor validation and registry preflight have passed, over the same
/// transaction the commit writes. It has no constructor, no connection or transaction
/// accessor, and no SQL door, so a driver's apply can create pool rows, read the
/// pool state those rows key, and compute and persist a V3/V4 liquidity delta —
/// and can move no cursor, no mirror, and no fence.
#[derive(Debug)]
pub struct PoolChunkApply<'tx> {
    transaction: &'tx Connection,
    created_v4_states: RefCell<HashMap<(Address, B256), PoolUpdateState>>,
}

// The creation upserts are the write substrate's: their `DegenbotDb` bodies carry
// `cfg(any(test, feature = "writer"))`, so a read-only build keeps this type and the
// commit signatures beside it and compiles only the doors its own build has.
#[cfg(any(test, feature = "writer"))]
impl PoolChunkApply<'_> {
    /// Upsert a batch of V2 pool rows for `exchange_id` on `chain`.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V2 family discriminator, or
    /// [`DbError::Sqlite`] when a row's token or pool upsert fails.
    pub fn upsert_v2_pools(
        &self,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V2PoolRowInput],
    ) -> Result<(), DbError> {
        DegenbotDb::upsert_v2_pools_on_conn(
            self.transaction,
            chain,
            kind,
            exchange_id,
            fee_denominator,
            rows,
        )
    }

    /// Upsert a batch of V3 pool rows for `exchange_id` on `chain`.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V3 family discriminator, or
    /// [`DbError::Sqlite`] when a row's token or pool upsert fails.
    pub fn upsert_v3_pools(
        &self,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V3PoolRowInput],
    ) -> Result<(), DbError> {
        DegenbotDb::upsert_v3_pools_on_conn(
            self.transaction,
            chain,
            kind,
            exchange_id,
            fee_denominator,
            rows,
        )
    }

    /// Refresh ONE existing V2 pool's fee columns (and an Aerodrome row's `stable`)
    /// in place, inside this chunk's transaction - the bootstrap rerun's dynamic-pool
    /// refresh at its final anchored commit. Never inserts.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V2 family discriminator, or
    /// [`DbError::Sqlite`] when the update fails.
    pub fn refresh_v2_pool_fees(
        &self,
        kind: &str,
        pool_id: i64,
        fee_token0: i64,
        fee_token1: i64,
        stable: Option<bool>,
    ) -> Result<(), DbError> {
        DegenbotDb::refresh_v2_pool_fees_on_conn(
            self.transaction,
            kind,
            pool_id,
            fee_token0,
            fee_token1,
            stable,
        )
    }

    /// Refresh ONE existing V3 pool's fee columns in place, inside this chunk's
    /// transaction - the bootstrap rerun's dynamic-pool refresh at its final anchored
    /// commit. Never inserts, and never touches the tick rows (the rebuilt map's
    /// persist rides `persist_v3_liquidity_delta`).
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V3 family discriminator, or
    /// [`DbError::Sqlite`] when the update fails.
    pub fn refresh_v3_pool_fees(&self, kind: &str, pool_id: i64, fee: i64) -> Result<(), DbError> {
        DegenbotDb::refresh_v3_pool_fees_on_conn(self.transaction, kind, pool_id, fee)
    }

    /// Upsert a batch of V4 pools for the manager at `manager_address` on
    /// `chain`.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when no `pool_managers` row holds that address on the
    /// chain, or [`DbError::Sqlite`] when a row's token or pool upsert fails.
    pub fn upsert_v4_pools(
        &self,
        chain: i64,
        manager_address: &str,
        fee_denominator: i64,
        rows: &[V4PoolRowInput],
    ) -> Result<(), DbError> {
        let ids = DegenbotDb::upsert_v4_pools_on_conn(
            self.transaction,
            chain,
            manager_address,
            fee_denominator,
            rows,
        )?;
        let manager: Address = manager_address.parse().map_err(|error| {
            DbError::Decode(format!(
                "invalid V4 PoolManager address {manager_address:?}: {error}"
            ))
        })?;
        // Keyed by the identity, never its text: `v4_pool_update_state_for_manager`
        // resolves a discovery row this same chunk created, and a mixed-case spelling
        // of one PoolId must reach the same entry.
        let created = rows
            .iter()
            .zip(ids)
            .map(|(row, pool_id)| {
                let pool_id_hash: B256 = row.pool_hash.parse().map_err(|error| {
                    DbError::Decode(format!("invalid V4 pool hash {:?}: {error}", row.pool_hash))
                })?;
                Ok((
                    (manager, pool_id_hash),
                    PoolUpdateState {
                        pool_id,
                        tick_spacing: i32::try_from(row.tick_spacing).map_err(|_| {
                            DbError::Decode("V4 tick spacing exceeds i32".to_owned())
                        })?,
                        last_update: None,
                    },
                ))
            })
            .collect::<Result<HashMap<_, _>, DbError>>()?;
        self.created_v4_states.borrow_mut().extend(created);
        Ok(())
    }
}

impl PoolChunkApply<'_> {
    /// The `pools` row at `address` on `chain`, when the chunk's own upserts or
    /// the committed state hold one.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read or decoded.
    pub fn pool_row(
        &self,
        address: Address,
        chain: i64,
    ) -> Result<Option<LiquidityPoolRow>, DbError> {
        DegenbotDb::fetch_pool_by_address_on_conn(self.transaction, address, chain)
    }

    /// A V4 pool's tick spacing and last-applied stamp, read from the chunk's
    /// own view of `managed_pools` + `uniswap_v4_pools`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read or decoded.
    pub fn v4_pool_update_state(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        DegenbotDb::fetch_v4_pool_update_state_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
        )
    }

    /// A V4 pool's state at one explicit `PoolManager`, including a row upserted
    /// earlier in this chunk.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the row cannot be read or decoded.
    pub fn v4_pool_update_state_for_manager(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        if let Ok(identity) = pool_hash.parse::<B256>() {
            if let Some(state) = self.created_v4_states.borrow().get(&(manager, identity)) {
                return Ok(Some(*state));
            }
        }
        DegenbotDb::fetch_v4_pool_update_state_for_manager_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
            manager,
        )
    }

    /// The V3 delta this chunk's events compute against the pool's committed
    /// state, or `None` when the chain holds no such pool.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the pool's state or tick rows cannot be read.
    pub fn compute_v3_liquidity_delta(
        &self,
        chain_id: i64,
        pool_address: &str,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        DegenbotDb::compute_v3_liquidity_delta_on_conn(
            self.transaction,
            chain_id,
            pool_address,
            events,
        )
    }

    /// The V4 twin of [`Self::compute_v3_liquidity_delta`].
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the pool's state or tick rows cannot be read.
    pub fn compute_v4_liquidity_delta(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        DegenbotDb::compute_v4_liquidity_delta_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
            events,
        )
    }

    /// The V4 dirty delta at one explicit `PoolManager`.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when the pool's state or tick rows cannot be read.
    pub fn compute_v4_liquidity_delta_for_manager(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        DegenbotDb::compute_v4_liquidity_delta_for_manager_on_conn(
            self.transaction,
            pool_hash,
            pool_manager_chain,
            manager,
            events,
        )
    }

    /// Persist a V3 delta's event-touched rows and its last-applied stamp.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when a position row or the pool's stamp cannot be
    /// written.
    pub fn persist_v3_liquidity_delta(&self, delta: &LiquidityWriteSet) -> Result<(), DbError> {
        DegenbotDb::persist_v3_liquidity_delta_on_conn(self.transaction, delta)
    }

    /// The V4 twin of [`Self::persist_v3_liquidity_delta`].
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] when a position row or the pool's stamp cannot be
    /// written.
    pub fn persist_v4_liquidity_delta(&self, delta: &LiquidityWriteSet) -> Result<(), DbError> {
        DegenbotDb::persist_v4_liquidity_delta_on_conn(self.transaction, delta)
    }
}
