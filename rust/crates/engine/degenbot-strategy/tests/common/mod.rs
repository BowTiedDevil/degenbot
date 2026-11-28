//! Shared fixtures for the strategy probes.
//!
//! `TickMapDb` is a consumer seam and no database handle implements it: the raw
//! per-call and held-transaction implementations were retired at M1.8a, so the
//! production implementation is `degenbot-substrate`'s `HeldTickMaps` over one
//! tracked holder of a held read. A probe that seeds an in-memory database states
//! the seam itself over that handle's own per-call read doors.

use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_db::connection::DegenbotDb;
use degenbot_db::error::DbError;
use degenbot_db::snapshot::{LiquidityMap, TickMapDb};

/// The probe's tick-map seam over a seeded write handle's per-call reads.
pub(crate) struct PerCallTickMaps {
    db: Arc<DegenbotDb>,
}

impl PerCallTickMaps {
    pub(crate) fn new(db: Arc<DegenbotDb>) -> Self {
        Self { db }
    }
}

impl TickMapDb for PerCallTickMaps {
    fn fetch_liquidity_map(&self, pool_address: Address) -> Result<Option<LiquidityMap>, DbError> {
        self.db.fetch_liquidity_map(pool_address)
    }

    fn fetch_liquidity_map_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<LiquidityMap>, DbError> {
        self.db.fetch_liquidity_map_v4(pool_manager, pool_id_hash)
    }

    fn fetch_newest_update_block(
        &self,
        chain: i64,
        family: degenbot_db::ExchangeFamily,
    ) -> Result<Option<i64>, DbError> {
        self.db.fetch_newest_update_block(chain, family)
    }

    fn fetch_liquidity_update_block(&self, pool_address: Address) -> Result<Option<i64>, DbError> {
        self.db.fetch_liquidity_update_block(pool_address)
    }

    fn fetch_liquidity_update_block_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<i64>, DbError> {
        self.db
            .fetch_liquidity_update_block_v4(pool_manager, pool_id_hash)
    }
}
