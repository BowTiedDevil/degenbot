//! The coherent Aave market and account aggregates (ADR-112 D4).
//!
//! A market's read population — the users holding debt, the price oracle it is
//! valued against, and the asset set those prices cover — is one fact about one
//! market state. Read as independent handles it is three facts from three
//! instants, and an analysis can value a user population against an oracle or
//! an asset set that it never held. [`AaveMarketSnapshot`] binds them.
//!
//! [`AaveAccountSnapshot`] binds one account's whole read: its user row, its
//! collateral positions, its debt positions, and its collateral configuration.
//! Those four are the complete input of one health-factor evaluation, and a
//! position set read beside a configuration map from another instant reports a
//! health factor no chain state ever had.
//!
//! Both run the same `DegenbotDb::fetch_aave_*_on_conn` bodies the raw doors
//! run, inside this session's one transaction, so the aggregate and the raw
//! output cannot drift.
//!
//! The account door is constrained to the session's own market: the user row is
//! looked up by `(market_id, user_id)`, so a user id from another market on the
//! same database misses instead of reading that market's positions under this
//! market's scope.

use std::collections::HashMap;

use rusqlite::Connection;

use crate::aave::{AaveCollateralPositionRecord, AaveDebtPositionRecord, AaveUserRecord};
use crate::connection::DegenbotDb;
use crate::read_session::error::ScopeError;
use crate::read_session::{Observe, ReadError, ReadSession};
use crate::sync::identity::{ProjectionFamily, ProjectionId};

/// One Aave market's read population: the users holding debt, the market's
/// price oracle, and the asset addresses that oracle prices, all read in one
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveMarketSnapshot {
    market_id: i64,
    users_with_debt: Vec<AaveUserRecord>,
    oracle_address: Option<String>,
    asset_addresses: Vec<String>,
}

impl AaveMarketSnapshot {
    /// The market this snapshot was read under.
    #[must_use]
    pub const fn market_id(&self) -> i64 {
        self.market_id
    }

    /// The users holding at least one debt position, in row order.
    #[must_use]
    pub fn users_with_debt(&self) -> &[AaveUserRecord] {
        &self.users_with_debt
    }

    /// The market's `PRICE_ORACLE` contract address, when it registers one.
    #[must_use]
    pub fn oracle_address(&self) -> Option<&str> {
        self.oracle_address.as_deref()
    }

    /// The distinct underlying-token addresses of the market's assets, sorted.
    #[must_use]
    pub fn asset_addresses(&self) -> &[String] {
        &self.asset_addresses
    }
}

/// One Aave account's whole read: its user row, its collateral positions, its
/// debt positions, and its collateral configuration, all read in one
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveAccountSnapshot {
    user: AaveUserRecord,
    collateral_positions: Vec<AaveCollateralPositionRecord>,
    debt_positions: Vec<AaveDebtPositionRecord>,
    collateral_config: HashMap<i64, bool>,
}

impl AaveAccountSnapshot {
    /// The account's user row, carrying the market it belongs to.
    #[must_use]
    pub const fn user(&self) -> &AaveUserRecord {
        &self.user
    }

    /// The account's collateral positions.
    #[must_use]
    pub fn collateral_positions(&self) -> &[AaveCollateralPositionRecord] {
        &self.collateral_positions
    }

    /// The account's debt positions.
    #[must_use]
    pub fn debt_positions(&self) -> &[AaveDebtPositionRecord] {
        &self.debt_positions
    }

    /// The account's `asset_id` → `enabled` collateral configuration.
    #[must_use]
    pub const fn collateral_config(&self) -> &HashMap<i64, bool> {
        &self.collateral_config
    }
}

impl ReadSession<'_, Observe> {
    /// The coherent read population of this session's market: the users holding
    /// debt (`limit` sliced after the debt filter), the price oracle, and the
    /// sorted asset addresses, all from one transaction.
    ///
    /// A market with no rows reads as an empty population, no oracle, and no
    /// assets — that is what the raw reads answer for an unseeded market, not a
    /// refusal.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when this session's scope is not an Aave market, and
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn aave_market_snapshot(
        &self,
        limit: Option<i64>,
    ) -> Result<AaveMarketSnapshot, ReadError> {
        market_snapshot_on(&self.transaction, market_id(self.scope())?, limit)
    }

    /// The coherent read of `user_id` within this session's market, or `None`
    /// when that market holds no such account.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when this session's scope is not an Aave market, and
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn aave_account(&self, user_id: i64) -> Result<Option<AaveAccountSnapshot>, ReadError> {
        account_on(&self.transaction, market_id(self.scope())?, user_id)
    }
}

/// The market id a session scope reads, or the family refusal.
///
/// # Errors
///
/// [`ReadError::Scope`] when the scope's family is not an Aave market.
fn market_id(scope: &ProjectionId) -> Result<i64, ReadError> {
    match scope.family() {
        ProjectionFamily::AaveMarket(market_id) => Ok(market_id),
        family @ ProjectionFamily::PoolExchange { .. } => {
            Err(ScopeError::NotAnAaveMarket { family }.into())
        }
    }
}

/// The one market-snapshot body: the three raw reads the aggregate binds, run
/// on the caller's connection.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
fn market_snapshot_on(
    connection: &Connection,
    market_id: i64,
    limit: Option<i64>,
) -> Result<AaveMarketSnapshot, ReadError> {
    Ok(AaveMarketSnapshot {
        market_id,
        users_with_debt: DegenbotDb::fetch_aave_users_with_debt_on_conn(
            connection, market_id, limit,
        )?,
        oracle_address: DegenbotDb::fetch_aave_oracle_address_on_conn(connection, market_id)?,
        asset_addresses: DegenbotDb::fetch_aave_asset_addresses_on_conn(connection, market_id)?,
    })
}

/// The one account-snapshot body: the user row resolves first, and everything
/// else is read for that resolved account.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
fn account_on(
    connection: &Connection,
    market_id: i64,
    user_id: i64,
) -> Result<Option<AaveAccountSnapshot>, ReadError> {
    let Some(user) =
        DegenbotDb::fetch_aave_user_record_by_id_on_conn(connection, market_id, user_id)?
    else {
        return Ok(None);
    };
    Ok(Some(AaveAccountSnapshot {
        collateral_positions: DegenbotDb::fetch_aave_collateral_positions_on_conn(
            connection, user_id,
        )?,
        debt_positions: DegenbotDb::fetch_aave_debt_positions_on_conn(connection, user_id)?,
        collateral_config: DegenbotDb::fetch_aave_collateral_config_map_on_conn(
            connection, user_id,
        )?,
        user,
    }))
}
