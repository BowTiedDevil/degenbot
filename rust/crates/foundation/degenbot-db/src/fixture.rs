//! Fixture-only raw database access: [`FixtureDb`].
//!
//! **Fixture/test-only surface.** This module is compiled ONLY under the
//! `sql-ledger` feature (the statement-ledger lane, default OFF) and this
//! crate's own tests, so no default or release production shape exports a
//! fixture constructor or a raw-connection door. It exists because the fixture
//! lanes — the replay suites, the parity tests, the cassette seed — are the one
//! place a test states a database row directly and needs the connection to do
//! it: transactions the suite composes itself, rows no typed capability can
//! write yet, and the exact substrate a recorded capture replays against.
//!
//! [`FixtureDb`] is a newtype over [`DegenbotDb`]:
//!
//! - the fixture constructors ([`FixtureDb::open`] and its write-capable
//!   siblings), so a fixture names its own capability rather than the
//!   production handle;
//! - [`FixtureDb::handle`] / [`FixtureDb::lock`] / [`FixtureDb::try_lock`],
//!   the raw connection the fixture composes a transaction over;
//! - the associated `_on_conn` bodies fixtures drive against such a
//!   transaction. Each one delegates to the body the production capability
//!   owns, so a fixture states no SQL of its own;
//! - the exchange/pool-manager primitives (`upsert_exchange`,
//!   `set_exchange_active`, `upsert_pool_manager`) beside them: the same
//!   bodies [`ExchangeConfigWriter`](crate::ExchangeConfigWriter) and its
//!   atomic `activate` / `deactivate_named` compositions run, reachable here
//!   and nowhere else now that the raw `DegenbotDb` configuration doors are
//!   retired — a fixture seeds its rows, production opens the capability;
//! - `token_catalog`, the one coherent READ beside them: an in-memory fixture
//!   has no file a read session or a held read can be scoped to, so a probe
//!   that hands a typed consumer the rows it just seeded reads them through
//!   the catalog body the production doors run, over this handle's own
//!   connection.
//!
//! The `Deref` to [`DegenbotDb`] is what keeps a fixture's TYPED reads on the
//! production doors: `fixture.fetch_exchange(..)` is the same typed read a bot
//! issues, resolved through the handle this module owns. It is a bridge, not
//! the contract. [`DegenbotDb`]'s raw doors are expected to become
//! crate-private once every production consumer has a typed capability, and
//! every fixture call site already names a fixture type this module owns:
//! [`FixtureDb::lock`] and the `_on_conn` wrappers below are that surface, so
//! the closure narrows visibility here instead of rewriting the fixture lanes.

use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

use hashbrown::HashMap;
use parking_lot::MutexGuard;
use rusqlite::Connection;

use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;

use crate::aave::AaveGhoAsset;
#[cfg(feature = "sql-ledger")]
use crate::aave_lifecycle::{seed_market_activation_on_conn, AaveActivationSeed};
use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::liquidity_updater::{
    BlockLog, ComputedLiquidityUpdate, LiquidityUpdateEvent, PoolUpdateState,
};
use crate::migrate::SchemaState;
use crate::schema::ScaledTokenPosition;
use crate::write::{
    AaveGhoDiscountHolderRow, AaveMarketPurgeCount, AaveStkAaveHolderRow,
    AaveVerificationPositionRow,
};

/// A fixture/test lane's database handle: the production read handle plus the
/// raw connection a fixture composes its own transactions over.
///
/// See this module's documentation for why the capability exists and what it
/// deliberately keeps out of a production build.
#[derive(Clone)]
pub struct FixtureDb {
    db: Arc<DegenbotDb>,
}

impl FixtureDb {
    /// Open a file-backed read handle exactly as [`DegenbotDb::open`] does.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::open`].
    pub fn open(path: &Path) -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open(path)?;
        Ok((Self { db: Arc::new(db) }, state))
    }

    /// Open an in-memory read handle exactly as [`DegenbotDb::open_in_memory`]
    /// does.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::open_in_memory`].
    pub fn open_in_memory() -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open_in_memory()?;
        Ok((Self { db: Arc::new(db) }, state))
    }

    /// Open a file-backed write-capable handle exactly as
    /// [`DegenbotDb::open_for_writes`] does.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::open_for_writes`].
    pub fn open_for_writes(path: &Path) -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open_for_writes(path)?;
        Ok((Self { db: Arc::new(db) }, state))
    }

    /// Open an in-memory write-capable handle exactly as
    /// [`DegenbotDb::open_in_memory_for_writes`] does.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::open_in_memory_for_writes`].
    pub fn open_in_memory_for_writes() -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open_in_memory_for_writes()?;
        Ok((Self { db: Arc::new(db) }, state))
    }

    /// Open a handle with the caller's own heal and `query_only` choices,
    /// exactly as [`DegenbotDb::open_with`] does.
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::open_with`].
    pub fn open_with(
        path: &Path,
        auto_heal: bool,
        set_query_only: bool,
    ) -> Result<(Self, SchemaState), DbError> {
        let (db, state) = DegenbotDb::open_with(path, auto_heal, set_query_only)?;
        Ok((Self { db: Arc::new(db) }, state))
    }

    /// The production handle underneath, for a fixture handing it to a typed
    /// capability (`PoolUpdaterDb::borrow_fixture`, `AaveUpdaterDb::borrow_fixture`).
    #[must_use]
    pub fn handle(&self) -> &DegenbotDb {
        &self.db
    }

    /// Hand the fixture's production handle to a typed capability that shares
    /// it (a probe's `DbArm` takes an `Arc<DegenbotDb>`).
    ///
    /// The handle is shared rather than uniquely owned, which is safe exactly
    /// because it carries no public connection door: a second path to it is a
    /// second typed reader, never a second raw one. A suite that must probe the
    /// handle's lock state clones the fixture first, keeping
    /// [`FixtureDb::try_lock`] beside the handed-over handle.
    #[must_use]
    pub fn into_handle(self) -> Arc<DegenbotDb> {
        self.db
    }

    /// The fixture lane's coherent token catalog over its own locked
    /// connection: the same body every typed door runs, so a probe whose rows
    /// were just seeded reads one snapshot of them.
    ///
    /// # Errors
    ///
    /// [`crate::read_session::ReadError::Db`] when a query fails or a stored
    /// column does not decode.
    pub fn token_catalog(
        &self,
        chain_id: i64,
    ) -> Result<crate::read_session::TokenCatalog, crate::read_session::ReadError> {
        crate::read_session::token_catalog_on(&self.db.lock(), chain_id)
    }

    /// The database file this handle has open as its `main` schema, or `None`
    /// for an in-memory handle.
    #[must_use]
    pub fn main_database_file(&self) -> Option<std::path::PathBuf> {
        self.db.main_database_file()
    }

    /// Lock the underlying connection for the duration of a fixture's
    /// statements, transaction included.
    pub fn lock(&self) -> MutexGuard<'_, Connection> {
        self.db.lock()
    }

    /// The handle's guard when no one holds it.
    #[must_use]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, Connection>> {
        self.db.try_lock()
    }

    /// Get-or-create an `exchanges` row by `(chain_id, name)` — the fixture
    /// lane's primitive beside the production
    /// [`ExchangeConfigWriter::upsert_exchange`](crate::ExchangeConfigWriter::upsert_exchange),
    /// running the same body in one transaction.
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on a query failure, or [`DbError::Decode`] when the
    /// inserted or selected row fails to decode.
    pub fn upsert_exchange(
        &self,
        chain_id: i64,
        name: &str,
        factory: alloy::primitives::Address,
        deployer: Option<alloy::primitives::Address>,
    ) -> Result<crate::rows::ExchangeRow, DbError> {
        let mut connection = self.db.lock();
        let transaction = connection.transaction()?;
        let row =
            DegenbotDb::upsert_exchange_on_conn(&transaction, chain_id, name, factory, deployer)?;
        transaction.commit()?;
        Ok(row)
    }

    /// Flip an `exchanges` row's `active` flag by id — the fixture lane's
    /// primitive beside the production atomic compositions, running the same
    /// activation body in one transaction.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no row matches `exchange_id`,
    /// [`DbError::CursorResetRequired`] when activation finds ambiguous or
    /// inconsistent stored progress (nothing is written), or [`DbError::Sqlite`]
    /// on a query failure.
    pub fn set_exchange_active(&self, exchange_id: i64, active: bool) -> Result<(), DbError> {
        let mut connection = self.db.lock();
        let transaction = connection.transaction()?;
        DegenbotDb::set_exchange_active_on_conn(&transaction, exchange_id, active)?;
        transaction.commit()?;
        Ok(())
    }

    /// Upsert a `pool_managers` row by `(address, chain)` — the fixture lane's
    /// primitive beside the production
    /// [`ExchangeConfigWriter::upsert_pool_manager`](crate::ExchangeConfigWriter::upsert_pool_manager),
    /// running the same body in one transaction.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] or [`DbError::ExchangeChainMismatch`] when
    /// `exchange_id` does not name an exchange on `chain` (nothing is written),
    /// or [`DbError::Sqlite`] on a query failure.
    pub fn upsert_pool_manager(
        &self,
        address: alloy::primitives::Address,
        chain: i64,
        kind: &str,
        state_view: Option<alloy::primitives::Address>,
        exchange_id: i64,
    ) -> Result<crate::rows::PoolManagerRow, DbError> {
        let mut connection = self.db.lock();
        let transaction = connection.transaction()?;
        let row = DegenbotDb::upsert_pool_manager_on_conn(
            &transaction,
            address,
            chain,
            kind,
            state_view,
            exchange_id,
        )?;
        transaction.commit()?;
        Ok(row)
    }

    /// Get-or-create an `erc20_tokens` row; see
    /// [`DegenbotDb::get_or_create_erc20_token_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_erc20_token_on_conn`].
    pub fn get_or_create_erc20_token_on_conn(
        conn: &Connection,
        chain: i64,
        address: &str,
        name: Option<&str>,
        symbol: Option<&str>,
        decimals: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_erc20_token_on_conn(conn, chain, address, name, symbol, decimals)
    }

    /// Get-or-create a GHO token row; see
    /// [`DegenbotDb::get_or_create_gho_token_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::get_or_create_gho_token_on_conn`].
    pub fn get_or_create_gho_token_on_conn(
        conn: &Connection,
        chain_id: i64,
        token_address: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_gho_token_on_conn(conn, chain_id, token_address)
    }

    /// Insert a warm-boot contract row when absent; see
    /// [`DegenbotDb::apply_contract_inserted_if_absent_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_contract_inserted_if_absent_on_conn`].
    pub fn apply_contract_inserted_if_absent_on_conn(
        conn: &Connection,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<bool, DbError> {
        DegenbotDb::apply_contract_inserted_if_absent_on_conn(
            conn, market_id, name, address, revision,
        )
    }

    /// Insert a reserve's rows; see
    /// [`DegenbotDb::apply_reserve_initialized_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_reserve_initialized_on_conn`].
    #[expect(clippy::too_many_arguments)]
    pub fn apply_reserve_initialized_on_conn(
        conn: &Connection,
        market_id: i64,
        underlying_asset_id: i64,
        a_token_id: i64,
        a_token_revision: i64,
        v_token_id: i64,
        v_token_revision: i64,
        price_source: Option<&str>,
        gho_link_token_id: Option<i64>,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_reserve_initialized_on_conn(
            conn,
            market_id,
            underlying_asset_id,
            a_token_id,
            a_token_revision,
            v_token_id,
            v_token_revision,
            price_source,
            gho_link_token_id,
        )
    }

    /// Stamp a market's last update block; see
    /// [`DegenbotDb::set_market_last_update_block_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::set_market_last_update_block_on_conn`].
    pub fn set_market_last_update_block_on_conn(
        conn: &Connection,
        market_id: i64,
        block: i64,
    ) -> Result<(), DbError> {
        DegenbotDb::set_market_last_update_block_on_conn(conn, market_id, block)
    }

    /// Activate (or complete) a market row; see
    /// [`seed_market_activation_on_conn`].
    ///
    /// The activation substrate is the `sql-ledger` lane's own body (a recorded
    /// capture's harness market), so this door exists exactly where that body
    /// does.
    ///
    /// # Errors
    ///
    /// See [`seed_market_activation_on_conn`].
    #[cfg(feature = "sql-ledger")]
    pub fn seed_market_activation_on_conn(
        conn: &Connection,
        seed: &AaveActivationSeed<'_>,
    ) -> Result<i64, DbError> {
        seed_market_activation_on_conn(conn, seed)
    }

    /// A market's purge plan; see [`DegenbotDb::purge_aave_market_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::purge_aave_market_on_conn`].
    pub fn purge_aave_market_on_conn(
        conn: &Connection,
        market_id: i64,
    ) -> Result<Vec<AaveMarketPurgeCount>, DbError> {
        DegenbotDb::purge_aave_market_on_conn(conn, market_id)
    }

    /// Purge a market and state its cold-boot cursor; see
    /// [`DegenbotDb::reset_aave_market_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::reset_aave_market_on_conn`].
    pub fn reset_aave_market_on_conn(
        conn: &Connection,
        market_id: i64,
        cold_boot_block: i64,
    ) -> Result<Vec<AaveMarketPurgeCount>, DbError> {
        DegenbotDb::reset_aave_market_on_conn(conn, market_id, cold_boot_block)
    }

    /// A warm-boot contract's revision; see
    /// [`DegenbotDb::lookup_pool_revision_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::lookup_pool_revision_on_conn`].
    pub fn lookup_pool_revision_on_conn(
        conn: &Connection,
        market_id: i64,
        contract_name: &str,
    ) -> Result<Option<u32>, DbError> {
        DegenbotDb::lookup_pool_revision_on_conn(conn, market_id, contract_name)
    }

    /// Apply a scaled token balance delta against the balance the caller read;
    /// see [`DegenbotDb::apply_scaled_token_balance_delta_with_current_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_scaled_token_balance_delta_with_current_on_conn`].
    pub fn apply_scaled_token_balance_delta_with_current_on_conn(
        conn: &Connection,
        position: ScaledTokenPosition,
        position_id: i64,
        current_balance: alloy::primitives::U256,
        current_index: Option<alloy::primitives::U256>,
        balance_delta: alloy::primitives::I256,
        new_index: alloy::primitives::U256,
    ) -> Result<(alloy::primitives::U256, Option<alloy::primitives::U256>), DbError> {
        DegenbotDb::apply_scaled_token_balance_delta_with_current_on_conn(
            conn,
            position,
            position_id,
            current_balance,
            current_index,
            balance_delta,
            new_index,
        )
    }

    /// Write a GHO discount token; see
    /// [`DegenbotDb::apply_gho_discount_token_updated_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_token_updated_on_conn`].
    pub fn apply_gho_discount_token_updated_on_conn(
        conn: &Connection,
        gho_token_id: i64,
        new_discount_token: Option<&str>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_token_updated_on_conn(conn, gho_token_id, new_discount_token)
    }

    /// Read a V3 pool's apply state; see
    /// [`DegenbotDb::fetch_v3_pool_update_state_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::fetch_v3_pool_update_state_on_conn`].
    pub fn fetch_v3_pool_update_state_on_conn(
        conn: &Connection,
        chain_id: i64,
        pool_address: &str,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        DegenbotDb::fetch_v3_pool_update_state_on_conn(conn, chain_id, pool_address)
    }

    /// Compute one V3 chunk's liquidity update; see
    /// [`DegenbotDb::compute_v3_liquidity_update_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::compute_v3_liquidity_update_on_conn`].
    pub fn compute_v3_liquidity_update_on_conn(
        conn: &Connection,
        chain_id: i64,
        pool_address: &str,
        events: &[LiquidityUpdateEvent],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        DegenbotDb::compute_v3_liquidity_update_on_conn(conn, chain_id, pool_address, events)
    }

    /// Compute one V4 chunk's liquidity update; see
    /// [`DegenbotDb::compute_v4_liquidity_update_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::compute_v4_liquidity_update_on_conn`].
    pub fn compute_v4_liquidity_update_on_conn(
        conn: &Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        events: &[LiquidityUpdateEvent],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        DegenbotDb::compute_v4_liquidity_update_on_conn(conn, pool_hash, pool_manager_chain, events)
    }

    /// Persist one V3 chunk's computed update; see
    /// [`DegenbotDb::persist_v3_liquidity_update_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::persist_v3_liquidity_update_on_conn`].
    pub fn persist_v3_liquidity_update_on_conn(
        conn: &Connection,
        pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
        last_event: Option<BlockLog>,
    ) -> Result<(), DbError> {
        DegenbotDb::persist_v3_liquidity_update_on_conn(conn, pool_id, tick_data, last_event)
    }

    /// Persist one V4 chunk's computed update; see
    /// [`DegenbotDb::persist_v4_liquidity_update_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::persist_v4_liquidity_update_on_conn`].
    pub fn persist_v4_liquidity_update_on_conn(
        conn: &Connection,
        managed_pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
        last_event: Option<BlockLog>,
    ) -> Result<(), DbError> {
        DegenbotDb::persist_v4_liquidity_update_on_conn(
            conn,
            managed_pool_id,
            tick_data,
            last_event,
        )
    }

    /// Stamp a V3 pool's update marker; see
    /// [`DegenbotDb::set_v3_liquidity_update_marker_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::set_v3_liquidity_update_marker_on_conn`].
    pub fn set_v3_liquidity_update_marker_on_conn(
        conn: &Connection,
        pool_id: i64,
        block: u64,
        log_index: u64,
    ) -> Result<(), DbError> {
        DegenbotDb::set_v3_liquidity_update_marker_on_conn(conn, pool_id, block, log_index)
    }

    /// Write a GHO discount rate strategy; see
    /// [`DegenbotDb::apply_gho_discount_rate_strategy_updated_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`DegenbotDb::apply_gho_discount_rate_strategy_updated_on_conn`].
    pub fn apply_gho_discount_rate_strategy_updated_on_conn(
        conn: &Connection,
        gho_token_id: i64,
        new_strategy: Option<&str>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_gho_discount_rate_strategy_updated_on_conn(
            conn,
            gho_token_id,
            new_strategy,
        )
    }

    /// Rotate a contract row's address; see
    /// `DegenbotDb::apply_contract_address_changed_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::apply_contract_address_changed_on_conn`.
    pub fn apply_contract_address_changed_on_conn(
        conn: &Connection,
        market_id: i64,
        name: &str,
        old_address: &str,
        new_address: &str,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_address_changed_on_conn(
            conn,
            market_id,
            name,
            old_address,
            new_address,
        )
    }

    /// Insert a contract row; see
    /// `DegenbotDb::apply_contract_inserted_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::apply_contract_inserted_on_conn`.
    pub fn apply_contract_inserted_on_conn(
        conn: &Connection,
        market_id: i64,
        name: &str,
        address: &str,
        revision: Option<i64>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_inserted_on_conn(conn, market_id, name, address, revision)
    }

    /// Stamp a contract row's revision; see
    /// `DegenbotDb::apply_contract_revision_updated_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::apply_contract_revision_updated_on_conn`.
    pub fn apply_contract_revision_updated_on_conn(
        conn: &Connection,
        market_id: i64,
        contract_name: &str,
        new_revision: i64,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_contract_revision_updated_on_conn(
            conn,
            market_id,
            contract_name,
            new_revision,
        )
    }

    /// Move a market's pool data provider; see
    /// `DegenbotDb::apply_pool_data_provider_updated_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::apply_pool_data_provider_updated_on_conn`.
    pub fn apply_pool_data_provider_updated_on_conn(
        conn: &Connection,
        market_id: i64,
        old_address: Option<&str>,
        new_address: &str,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_pool_data_provider_updated_on_conn(
            conn,
            market_id,
            old_address,
            new_address,
        )
    }

    /// Apply an `Upgraded` event's token revision; see
    /// `DegenbotDb::apply_upgraded_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::apply_upgraded_on_conn`.
    pub fn apply_upgraded_on_conn(
        conn: &Connection,
        asset_id: i64,
        is_a_token: bool,
        new_revision: i64,
        deprecated_gho_token_id: Option<i64>,
    ) -> Result<(), DbError> {
        DegenbotDb::apply_upgraded_on_conn(
            conn,
            asset_id,
            is_a_token,
            new_revision,
            deprecated_gho_token_id,
        )
    }

    /// Apply a `PriceOracleUpdated` event; see
    /// `DegenbotDb::apply_price_oracle_updated_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::apply_price_oracle_updated_on_conn`.
    pub fn apply_price_oracle_updated_on_conn(
        conn: &Connection,
        market_id: i64,
        new_oracle_address: &str,
    ) -> Result<i64, DbError> {
        DegenbotDb::apply_price_oracle_updated_on_conn(conn, market_id, new_oracle_address)
    }

    /// Clear a market's zero-balance positions; see
    /// `DegenbotDb::delete_zero_balance_positions_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::delete_zero_balance_positions_on_conn`.
    pub fn delete_zero_balance_positions_on_conn(
        conn: &Connection,
        market_id: i64,
    ) -> Result<usize, DbError> {
        DegenbotDb::delete_zero_balance_positions_on_conn(conn, market_id)
    }

    /// Get-or-create an `aave_v3_users` row; see
    /// `DegenbotDb::get_or_create_user_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::get_or_create_user_on_conn`.
    pub fn get_or_create_user_on_conn(
        conn: &Connection,
        market_id: i64,
        address: &str,
        gho_discount: i64,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_user_on_conn(conn, market_id, address, gho_discount)
    }

    /// Get-or-create an `aave_v3_debt_positions` row; see
    /// `DegenbotDb::get_or_create_debt_position_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::get_or_create_debt_position_on_conn`.
    pub fn get_or_create_debt_position_on_conn(
        conn: &Connection,
        user_id: i64,
        asset_id: i64,
    ) -> Result<i64, DbError> {
        DegenbotDb::get_or_create_debt_position_on_conn(conn, user_id, asset_id)
    }

    /// A chain's GHO asset identity; see
    /// `DegenbotDb::fetch_aave_gho_asset_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::fetch_aave_gho_asset_on_conn`.
    pub fn fetch_aave_gho_asset_on_conn(
        conn: &Connection,
        chain_id: i64,
    ) -> Result<Option<AaveGhoAsset>, DbError> {
        DegenbotDb::fetch_aave_gho_asset_on_conn(conn, chain_id)
    }

    /// A market asset's vToken revision; see
    /// `DegenbotDb::lookup_asset_v_token_revision_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::lookup_asset_v_token_revision_on_conn`.
    pub fn lookup_asset_v_token_revision_on_conn(
        conn: &Connection,
        market_id: i64,
        v_token_id: i64,
    ) -> Result<Option<i64>, DbError> {
        DegenbotDb::lookup_asset_v_token_revision_on_conn(conn, market_id, v_token_id)
    }

    /// One position family's verification rows; see
    /// `DegenbotDb::verification_position_rows_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::verification_position_rows_on_conn`.
    pub fn verification_position_rows_on_conn(
        conn: &Connection,
        market_id: i64,
        position: ScaledTokenPosition,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<AaveVerificationPositionRow>, DbError> {
        DegenbotDb::verification_position_rows_on_conn(conn, market_id, position, user_addresses)
    }

    /// A market's stkAave holders; see
    /// `DegenbotDb::stk_aave_holder_rows_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::stk_aave_holder_rows_on_conn`.
    pub fn stk_aave_holder_rows_on_conn(
        conn: &Connection,
        market_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<AaveStkAaveHolderRow>, DbError> {
        DegenbotDb::stk_aave_holder_rows_on_conn(conn, market_id, user_addresses)
    }

    /// A market's GHO discount holders; see
    /// `DegenbotDb::gho_discount_holder_rows_on_conn`.
    ///
    /// # Errors
    ///
    /// See `DegenbotDb::gho_discount_holder_rows_on_conn`.
    pub fn gho_discount_holder_rows_on_conn(
        conn: &Connection,
        market_id: i64,
        v_token_id: i64,
        user_addresses: Option<&[alloy::primitives::Address]>,
    ) -> Result<Vec<AaveGhoDiscountHolderRow>, DbError> {
        DegenbotDb::gho_discount_holder_rows_on_conn(conn, market_id, v_token_id, user_addresses)
    }
}

impl Deref for FixtureDb {
    type Target = DegenbotDb;

    fn deref(&self) -> &DegenbotDb {
        &self.db
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_fixture_handle_locks_its_connection_and_reads_through_the_typed_doors() {
        let (db, state) = FixtureDb::open_in_memory_for_writes().unwrap();
        assert!(
            matches!(state, SchemaState::FreshStandalone { .. }),
            "a fresh in-memory fixture applies the embedded DDL: {state:?}"
        );
        assert_eq!(
            db.main_database_file(),
            None,
            "an in-memory handle names no file"
        );
        assert!(db.handle().fetch_exchange(1).unwrap().is_none());

        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory) \
                 VALUES (1, 1, 'uniswap_v2', 1, NULL, ?1)",
                rusqlite::params![format!("0x{:040x}", 0xfe)],
            )
            .unwrap();
        }
        assert_eq!(
            db.fetch_exchange(1).unwrap().unwrap().id,
            1,
            "the fixture's own writes are visible through the production read door"
        );
        assert!(
            db.try_lock().is_some(),
            "an unheld fixture connection offers its guard without waiting"
        );
    }

    #[test]
    fn a_fixture_file_handle_states_the_file_it_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.db");
        let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();
        assert_eq!(
            db.main_database_file(),
            Some(path.canonicalize().unwrap()),
            "a file-backed fixture names the file a write through it reaches"
        );
    }

    #[test]
    fn a_fixture_converts_between_its_own_handle_and_the_production_one() {
        let (db, _state) = FixtureDb::open_in_memory().unwrap();
        assert_eq!(db.handle().main_database_file(), None);
        assert_eq!(db.into_handle().main_database_file(), None);
    }
}
