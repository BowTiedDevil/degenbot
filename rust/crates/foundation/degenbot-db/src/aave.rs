//! Aave V3 position read-back fns (read-only). Rehydrates the very rows the
//! Writers persist: `aave_v3_users` (+ isolation-debt-ceiling join),
//! `aave_v3_collateral_positions` / `aave_v3_debt_positions` (+ asset /
//! `asset_config` / `e_mode_category` / `underlying_token` joins),
//! `aave_v3_user_collateral_configs`, `aave_v3_contracts` (`PRICE_ORACLE`),
//! `aave_v3_assets` underlying addresses.
//!
//! Each read is one arm of a coherent aggregate: the `_on_conn` bodies are what
//! `ReadSession::<Observe>::aave_market_snapshot` and `aave_account` run inside
//! their one transaction (ADR-112 D4), so the raw door and the session aggregate
//! cannot answer different rows. The cross-implementation parity fixture asserts
//! identical user/position/asset graphs, including the
//! `VARCHAR(78)` to [`alloy::primitives::U256`] boundary (debt/balance/index
//! values) and `VARCHAR(42)` to raw stored address strings.
//!
//! The domain shape mirrors Python `aave/analysis/core.py` `UserRecord`,
//! `CollateralPositionRecord`, `DebtPositionRecord` — flat records the pure
//! core consumes. Addresses are returned as raw stored [`String`]s (verbatim,
//! matching the `SQLAlchemy` path which returns the stored `String(42)` as-is —
//! no checksum normalization, so byte-exact parity regardless of stored case);
//! the pure core keys `price_map` by the same stored strings (all sourced from
//! the single `erc20_tokens.address` column), so internal consistency holds.
//!
//! A well-formed row always resolves the token relationships these reads join:
//! `aave_v3_assets.underlying_asset_id` and `aave_gho_tokens.token_id` are
//! `NOT NULL` FKs, so an unresolvable underlying-token join means the database
//! lost a row the asset depends on. Those reads return [`DbError::MissingRow`]
//! naming the user / asset / chain instead of substituting a placeholder
//! address or dropping the row from the result.

use std::collections::{BTreeSet, HashMap};

use alloy::primitives::{Address, U256};
use rusqlite::{params, Connection};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::rows::decode::{decode_address, decode_u256};

/// Flat user record (mirrors Python `UserRecord`).
/// `isolation_debt_ceiling` is materialized from the LEFT JOIN
/// `users.isolation_mode_collateral_asset_id` to `assets.id` to
/// `asset_configs.asset_id` to `debt_ceiling` (the Python
/// `user.isolation_collateral_asset.asset_config` relationship chain).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveUserRecord {
    pub id: i64,
    pub address: String,
    pub market_id: i64,
    pub e_mode: i64,
    pub is_isolation_mode: bool,
    pub isolation_mode_debt: U256,
    pub isolation_debt_ceiling: Option<U256>,
}

/// Flat collateral-position record (mirrors Python
/// `CollateralPositionRecord`). Joins `collateral_positions.asset_id` to
/// `assets.id` (+ `asset_config`, `e_mode_category`, `underlying_token`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveCollateralPositionRecord {
    pub asset_id: i64,
    pub balance: U256,
    pub underlying_address: String,
    pub underlying_symbol: Option<String>,
    pub liquidity_index: U256,
    pub e_mode_category_id: Option<i64>,
    pub asset_lt: i64,
    pub asset_ltv: i64,
    pub emode_lt: Option<i64>,
    pub emode_ltv: Option<i64>,
}

/// Flat debt-position record (mirrors Python `DebtPositionRecord`). Joins
/// `debt_positions.asset_id` to `assets.id` (+ `e_mode_category`,
/// `underlying_token`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveDebtPositionRecord {
    pub asset_id: i64,
    pub balance: U256,
    pub underlying_address: String,
    pub underlying_symbol: Option<String>,
    pub borrow_index: U256,
    pub e_mode_category_id: Option<i64>,
}

/// The GHO-token row for a market, with the underlying GHO token + vToken
/// addresses resolved via the `erc20_tokens` FK joins (`fetch_aave_gho_asset`).
///
/// `v_gho_discount_token` is the stkAAVE address (the discount-token that
/// stkAAVE-`Transfer`s are fetched against in `fetch_stk_aave_events`);
/// `v_gho_discount_rate_strategy` is the discount-rate-strategy contract (no
/// fetch target itself — only the `DISCOUNT_RATE_STRATEGY_UPDATED` event reads
/// it).
///
/// The underlying GHO token IS the row's chain-unique identity (`token_id` is a
/// `NOT NULL` FK), so [`Self::gho_token_address`] is a plain address: a GHO row
/// whose token join does not resolve is a read failure, never a row without an
/// address. The vToken relationship is genuinely optional — a GHO reserve that
/// has not emitted `ReserveInitialized` yet has none — so both vToken fields are
/// `None` together, and a set `v_token_id` that does not resolve is an error
/// rather than a `None` address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveGhoAsset {
    /// `aave_gho_tokens.id` (the row id; the chain-unique GHO token row).
    pub id: i64,
    /// The underlying GHO erc20 token id (`aave_gho_tokens.token_id`).
    pub token_id: i64,
    /// The GHO variable-debt token id (`aave_gho_tokens.v_token_id`); `None`
    /// until the GHO reserve is initialized (the `ReserveInitialized` apply
    /// links it).
    pub v_token_id: Option<i64>,
    /// The underlying GHO token address (`erc20_tokens.address` joined via
    /// `token_id`), stored verbatim with no checksum normalization.
    pub gho_token_address: String,
    /// The GHO variable-debt token address (`erc20_tokens.address` joined via
    /// `v_token_id`), stored verbatim; `None` exactly when `v_token_id` is
    /// `None`.
    pub v_token_address: Option<String>,
    /// The discount-rate-strategy contract address (or `None` if not set),
    /// stored verbatim.
    pub v_gho_discount_rate_strategy: Option<String>,
    /// The stkAAVE token address (or `None` if not set — the market has no
    /// GHO discount token), stored verbatim. `fetch_stk_aave_events` skips when
    /// this is `None`.
    pub v_gho_discount_token: Option<String>,
}

/// Render a row's chain id for a read-failure message.
///
/// `None` is the joined market row itself being absent — the message says so
/// rather than filling in a sentinel chain.
fn chain_context(chain_id: Option<i64>) -> String {
    chain_id.map_or_else(|| "unresolved".to_owned(), |id| id.to_string())
}

/// The user-row projection and its isolation-debt-ceiling join chain, shared by
/// every read that materializes an [`AaveUserRecord`].
const USER_RECORD_SELECT: &str = "\
SELECT u.id, u.address, u.market_id, u.e_mode, \
       (u.isolation_mode_collateral_asset_id IS NOT NULL) AS is_isolation_mode, \
       u.isolation_mode_debt, ac.debt_ceiling, \
       (iso.id IS NOT NULL) AS isolation_asset_present, \
       (ac.asset_id IS NOT NULL) AS isolation_config_present \
FROM aave_v3_users u \
LEFT JOIN aave_v3_assets iso ON iso.id = u.isolation_mode_collateral_asset_id \
LEFT JOIN aave_v3_asset_configs ac ON ac.asset_id = iso.id";

/// Decode one [`USER_RECORD_SELECT`] row.
///
/// # Errors
///
/// Returns [`DbError`] on a `SQLite` access / `U256` decode failure.
fn decode_user_record(row: &rusqlite::Row<'_>) -> Result<AaveUserRecord, DbError> {
    let id: i64 = row.get(0)?;
    let debt_str: String = row.get(5)?;
    let ceiling_str: Option<String> = row.get(6)?;
    let is_isolation_mode: bool = row.get(4)?;
    let isolation_asset_present: bool = row.get(7)?;
    let isolation_config_present: bool = row.get(8)?;
    if is_isolation_mode && !isolation_asset_present {
        return Err(DbError::MissingRow(format!(
            "aave_v3_users id={id} is in isolation mode but its \
             isolation_mode_collateral_asset_id names no aave_v3_assets row"
        )));
    }
    if is_isolation_mode && !isolation_config_present {
        return Err(DbError::MissingRow(format!(
            "aave_v3_users id={id} is in isolation mode but its isolation collateral \
             asset has no aave_v3_asset_configs row"
        )));
    }
    Ok(AaveUserRecord {
        id,
        address: row.get(1)?,
        market_id: row.get(2)?,
        e_mode: row.get(3)?,
        is_isolation_mode,
        isolation_mode_debt: decode_u256(&debt_str)?,
        isolation_debt_ceiling: ceiling_str.as_deref().map(decode_u256).transpose()?,
    })
}

impl DegenbotDb {
    /// Users with at least one debt position in `market_id` — the
    /// `users_with_debt` arm of
    /// [`ReadSession::aave_market_snapshot`](crate::read_session::ReadSession::aave_market_snapshot).
    ///
    /// `isolation_debt_ceiling` comes from the LEFT JOIN through the isolation
    /// collateral asset's `asset_config.debt_ceiling`. A user in isolation
    /// mode whose collateral asset or asset config row is absent is refused
    /// ([`DbError::MissingRow`]) rather than reported with a `None` ceiling.
    /// Row order follows SQLite's chosen query plan (the statement has no
    /// `ORDER BY`), matching the `SQLAlchemy` default order only for the
    /// current plan; `limit` slices after the debt-presence filter (matching
    /// Python's `users_with_debt[:limit]`).
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query / `U256` decode failure.
    pub fn fetch_aave_users_with_debt(
        &self,
        market_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<AaveUserRecord>, DbError> {
        Self::fetch_aave_users_with_debt_on_conn(&self.lock(), market_id, limit)
    }

    /// The `&Connection`-bound body of
    /// [`Self::fetch_aave_users_with_debt`], shared verbatim with the read
    /// session's market aggregate.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query / `U256` decode failure.
    pub(crate) fn fetch_aave_users_with_debt_on_conn(
        conn: &Connection,
        market_id: i64,
        limit: Option<i64>,
    ) -> Result<Vec<AaveUserRecord>, DbError> {
        // EXISTS semi-join = "users with len(debt_positions) > 0".
        // LEFT JOIN users.isolation_mode_collateral_asset_id → assets.id →
        // asset_configs.asset_id → debt_ceiling (None when not in isolation mode).
        let mut stmt = conn.prepare(&format!(
            "{USER_RECORD_SELECT} \
             WHERE u.market_id = ?1 \
               AND EXISTS (SELECT 1 FROM aave_v3_debt_positions dp WHERE dp.user_id = u.id)"
        ))?;
        let mut rows = stmt.query(params![market_id])?;
        let mut out: Vec<AaveUserRecord> = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(decode_user_record(row)?);
        }
        if let Some(n) = limit {
            if n >= 0 {
                out.truncate(usize::try_from(n).unwrap_or(usize::MAX));
            }
        }
        Ok(out)
    }

    /// Collateral positions for `user_id` — the `collateral_positions` arm of
    /// [`ReadSession::aave_account`](crate::read_session::ReadSession::aave_account),
    /// joinedloaded with `asset.underlying_token`, `asset.asset_config`, and
    /// `asset.e_mode_category`.
    ///
    /// The underlying-token and market joins are `LEFT JOIN`s so a position
    /// whose `underlying_asset_id` no longer resolves is reported as a
    /// [`DbError::MissingRow`] carrying the user, the asset, and the chain. An
    /// inner join would drop the position from the result and a `COALESCE`
    /// would hand back an address no token occupies; both hide the corruption.
    ///
    /// The `asset_config` columns keep their `COALESCE … 0`: `ltv` /
    /// `liquidation_threshold` are `NOT NULL` on their own row, and an asset
    /// with no config row yet carries exactly those zero defaults (the
    /// `get_or_create_asset_config` seed) — the protocol's unconfigured value,
    /// not an address.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, [`DbError::MissingRow`]
    /// when the position's underlying token (or its asset's market) has no row,
    /// or [`DbError::Decode`] on a `U256` decode failure.
    pub fn fetch_aave_collateral_positions(
        &self,
        user_id: i64,
    ) -> Result<Vec<AaveCollateralPositionRecord>, DbError> {
        Self::fetch_aave_collateral_positions_on_conn(&self.lock(), user_id)
    }

    /// The `&Connection`-bound body of
    /// [`Self::fetch_aave_collateral_positions`], shared verbatim with the read
    /// session's account aggregate.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, [`DbError::MissingRow`]
    /// when the position's underlying token (or its asset's market) has no row,
    /// or [`DbError::Decode`] on a `U256` decode failure.
    pub(crate) fn fetch_aave_collateral_positions_on_conn(
        conn: &Connection,
        user_id: i64,
    ) -> Result<Vec<AaveCollateralPositionRecord>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT cp.asset_id, cp.balance, \
                    et.address AS underlying_address, \
                    et.symbol AS underlying_symbol, \
                    a.liquidity_index, a.e_mode_category_id, \
                    COALESCE(ac.liquidation_threshold, 0) AS asset_lt, \
                    COALESCE(ac.ltv, 0) AS asset_ltv, \
                    emc.liquidation_threshold AS emode_lt, \
                    emc.ltv AS emode_ltv, \
                    a.underlying_asset_id, m.chain_id \
             FROM aave_v3_collateral_positions cp \
             JOIN aave_v3_assets a ON a.id = cp.asset_id \
             LEFT JOIN erc20_tokens et ON et.id = a.underlying_asset_id \
             LEFT JOIN aave_v3_asset_configs ac ON ac.asset_id = a.id \
             LEFT JOIN aave_v3_emode_categories emc ON emc.id = a.e_mode_category_id \
             LEFT JOIN aave_v3_markets m ON m.id = a.market_id \
             WHERE cp.user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, Option<i64>>(11)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                asset_id,
                balance_str,
                underlying_address,
                underlying_symbol,
                liq_idx_str,
                emode_cat_id,
                asset_lt,
                asset_ltv,
                emode_lt,
                emode_ltv,
                underlying_asset_id,
                chain_id,
            ) = row?;
            let Some(underlying_address) = underlying_address else {
                return Err(DbError::MissingRow(format!(
                    "aave_v3_collateral_positions user_id={user_id} asset_id={asset_id} \
                     underlying_asset_id={underlying_asset_id} \
                     (chain_id={}: underlying erc20_tokens row missing)",
                    chain_context(chain_id),
                )));
            };
            out.push(AaveCollateralPositionRecord {
                asset_id,
                balance: decode_u256(&balance_str)?,
                underlying_address,
                underlying_symbol,
                liquidity_index: decode_u256(&liq_idx_str)?,
                e_mode_category_id: emode_cat_id,
                asset_lt,
                asset_ltv,
                emode_lt,
                emode_ltv,
            });
        }
        Ok(out)
    }

    /// Debt positions for `user_id` — the `debt_positions` arm of
    /// [`ReadSession::aave_account`](crate::read_session::ReadSession::aave_account),
    /// joinedloaded with `asset.underlying_token` and `asset.e_mode_category`.
    ///
    /// The same required-relationship contract as
    /// [`Self::fetch_aave_collateral_positions`]: the underlying-token and
    /// market joins are `LEFT JOIN`s and an unresolvable underlying-token row is
    /// a [`DbError::MissingRow`], never a dropped position or an empty address.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, [`DbError::MissingRow`]
    /// when the position's underlying token (or its asset's market) has no row,
    /// or [`DbError::Decode`] on a `U256` decode failure.
    pub fn fetch_aave_debt_positions(
        &self,
        user_id: i64,
    ) -> Result<Vec<AaveDebtPositionRecord>, DbError> {
        Self::fetch_aave_debt_positions_on_conn(&self.lock(), user_id)
    }

    /// The `&Connection`-bound body of [`Self::fetch_aave_debt_positions`],
    /// shared verbatim with the read session's account aggregate.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, [`DbError::MissingRow`]
    /// when the position's underlying token (or its asset's market) has no row,
    /// or [`DbError::Decode`] on a `U256` decode failure.
    pub(crate) fn fetch_aave_debt_positions_on_conn(
        conn: &Connection,
        user_id: i64,
    ) -> Result<Vec<AaveDebtPositionRecord>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT dp.asset_id, dp.balance, \
                    et.address AS underlying_address, \
                    et.symbol AS underlying_symbol, \
                    a.borrow_index, a.e_mode_category_id, \
                    a.underlying_asset_id, m.chain_id \
             FROM aave_v3_debt_positions dp \
             JOIN aave_v3_assets a ON a.id = dp.asset_id \
             LEFT JOIN erc20_tokens et ON et.id = a.underlying_asset_id \
             LEFT JOIN aave_v3_markets m ON m.id = a.market_id \
             WHERE dp.user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<i64>>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                asset_id,
                balance_str,
                underlying_address,
                underlying_symbol,
                borrow_idx_str,
                emode_cat_id,
                underlying_asset_id,
                chain_id,
            ) = row?;
            let Some(underlying_address) = underlying_address else {
                return Err(DbError::MissingRow(format!(
                    "aave_v3_debt_positions user_id={user_id} asset_id={asset_id} \
                     underlying_asset_id={underlying_asset_id} \
                     (chain_id={}: underlying erc20_tokens row missing)",
                    chain_context(chain_id),
                )));
            };
            out.push(AaveDebtPositionRecord {
                asset_id,
                balance: decode_u256(&balance_str)?,
                underlying_address,
                underlying_symbol,
                borrow_index: decode_u256(&borrow_idx_str)?,
                e_mode_category_id: emode_cat_id,
            });
        }
        Ok(out)
    }

    /// Map of `asset_id` to `enabled` for `user_id` — the
    /// `collateral_config` arm of
    /// [`ReadSession::aave_account`](crate::read_session::ReadSession::aave_account).
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_aave_collateral_config_map(
        &self,
        user_id: i64,
    ) -> Result<HashMap<i64, bool>, DbError> {
        Self::fetch_aave_collateral_config_map_on_conn(&self.lock(), user_id)
    }

    /// The `&Connection`-bound body of
    /// [`Self::fetch_aave_collateral_config_map`], shared verbatim with the read
    /// session's account aggregate.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_aave_collateral_config_map_on_conn(
        conn: &Connection,
        user_id: i64,
    ) -> Result<HashMap<i64, bool>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT asset_id, enabled FROM aave_v3_user_collateral_configs WHERE user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (asset_id, enabled) = row?;
            out.insert(asset_id, enabled);
        }
        Ok(out)
    }

    /// The active market row (`aave_v3_markets`) whose `POOL` contract is
    /// `pool` on `chain_id` — the market a position identity's market component
    /// names, resolved in one query.
    ///
    /// A position names its market by the pool CONTRACT rather than by a
    /// family-specific market id, so a caller holding a market address needs
    /// this direction of the join (`contracts` → `markets`) and the chunk
    /// cursor the same row carries.
    ///
    /// Inactive markets resolve to `None` rather than to a row: a deactivated
    /// market is not served, and a caller must be able to tell "this market is
    /// not there" from "this market has not been read".
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_aave_market_by_pool_address(
        &self,
        chain_id: i64,
        pool: &str,
    ) -> Result<Option<crate::rows::AaveV3MarketRow>, DbError> {
        Self::fetch_aave_market_by_pool_address_on_conn(&self.lock(), chain_id, pool)
    }

    /// The `&Connection`-bound body of
    /// [`Self::fetch_aave_market_by_pool_address`], shared verbatim with the
    /// address-keyed position read session.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_aave_market_by_pool_address_on_conn(
        conn: &Connection,
        chain_id: i64,
        pool: &str,
    ) -> Result<Option<crate::rows::AaveV3MarketRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT m.id, m.chain_id, m.name, m.active, m.last_update_block \
             FROM aave_v3_markets m \
             JOIN aave_v3_contracts c ON c.market_id = m.id \
             WHERE c.name = 'POOL' AND c.address = ?2 COLLATE NOCASE \
               AND m.chain_id = ?1 AND m.active = 1",
        )?;
        let mut rows = stmt.query(params![chain_id, pool])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::AaveV3MarketRow {
                id: row.get(0)?,
                chain_id: row.get(1)?,
                name: row.get(2)?,
                active: row.get(3)?,
                last_update_block: row.get(4)?,
            })),
            None => Ok(None),
        }
    }

    /// One user's [`AaveUserRecord`] (with the isolation-debt-ceiling join) by
    /// `(market_id, address)`, or `None` when the market holds no row for that
    /// account.
    ///
    /// The single-user twin of [`Self::fetch_aave_users_with_debt`]: a caller
    /// that already knows which account it wants should not pay for the
    /// market's whole debt-bearing population to find it. The ceiling join is
    /// the same LEFT JOIN chain, because the isolation cap changes the health
    /// factor and dropping it would report a different position than the batch
    /// analysis does.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query / `U256` decode failure.
    pub fn fetch_aave_user_record_by_address(
        &self,
        market_id: i64,
        address: &str,
    ) -> Result<Option<AaveUserRecord>, DbError> {
        Self::fetch_aave_user_record_by_address_on_conn(&self.lock(), market_id, address)
    }

    /// The `&Connection`-bound body of
    /// [`Self::fetch_aave_user_record_by_address`], shared verbatim with the
    /// address-keyed position read session.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query / `U256` decode failure.
    pub(crate) fn fetch_aave_user_record_by_address_on_conn(
        conn: &Connection,
        market_id: i64,
        address: &str,
    ) -> Result<Option<AaveUserRecord>, DbError> {
        let mut stmt = conn.prepare(&format!(
            "{USER_RECORD_SELECT} WHERE u.market_id = ?1 AND u.address = ?2 COLLATE NOCASE"
        ))?;
        let mut rows = stmt.query(params![market_id, address])?;
        match rows.next()? {
            Some(row) => Ok(Some(decode_user_record(row)?)),
            None => Ok(None),
        }
    }

    /// One user's [`AaveUserRecord`] (with the same isolation-debt-ceiling join)
    /// by the `(market_id, user_id)` identity
    /// [`ReadSession::aave_account`](crate::read_session::ReadSession::aave_account)
    /// resolves.
    ///
    /// The market is part of the lookup, so a user id belonging to another
    /// market on the same database resolves to `None` instead of reading that
    /// market's positions under this market's scope.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query / `U256` decode failure.
    pub(crate) fn fetch_aave_user_record_by_id_on_conn(
        conn: &Connection,
        market_id: i64,
        user_id: i64,
    ) -> Result<Option<AaveUserRecord>, DbError> {
        let mut stmt = conn.prepare(&format!(
            "{USER_RECORD_SELECT} WHERE u.market_id = ?1 AND u.id = ?2"
        ))?;
        let mut rows = stmt.query(params![market_id, user_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(decode_user_record(row)?)),
            None => Ok(None),
        }
    }

    /// The `PRICE_ORACLE` contract address for `market_id` — the
    /// `oracle_address` arm of
    /// [`ReadSession::aave_market_snapshot`](crate::read_session::ReadSession::aave_market_snapshot).
    /// Returns `None` when no such contract row exists.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_aave_oracle_address(&self, market_id: i64) -> Result<Option<String>, DbError> {
        let conn = self.lock();
        Self::fetch_aave_oracle_address_on_conn(&conn, market_id)
    }

    /// The `PRICE_ORACLE` contract address for `market_id`, read on a borrowed
    /// [`Connection`] (the chunk loop's `Transaction`) — so it sees the
    /// in-progress chunk's uncommitted writes (read-your-own-writes within the
    /// chunk) + prior chunks' committed writes. Used by the Aave updater's
    /// `ReserveInitialized` dispatch to resolve the oracle FRESH (the spec's
    /// `oracle_address` is cached once before the loop + can be `None` when the
    /// `PRICE_ORACLE` row is registered mid-loop via a `PriceOracleUpdated`
    /// event, so the per-tx re-resolution must read it here).
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_aave_oracle_address_on_conn(
        conn: &Connection,
        market_id: i64,
    ) -> Result<Option<String>, DbError> {
        let res = conn.query_row(
            "SELECT address FROM aave_v3_contracts WHERE market_id = ?1 AND name = 'PRICE_ORACLE' LIMIT 1",
            params![market_id],
            |r| r.get::<_, String>(0),
        );
        match res {
            Ok(addr) => Ok(Some(addr)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The distinct underlying-token addresses of `market_id` — the
    /// `asset_addresses` arm of
    /// [`ReadSession::aave_market_snapshot`](crate::read_session::ReadSession::aave_market_snapshot)
    /// — deduplicated by address and sorted so the read is deterministic.
    ///
    /// `aave_v3_assets.underlying_asset_id` is a `NOT NULL` FK, so an asset whose
    /// underlying-token row does not resolve is a [`DbError::MissingRow`] naming
    /// the market and the asset: omitting it silently would report the market as
    /// having no such collateral.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or [`DbError::MissingRow`]
    /// when an asset in `market_id` has no underlying-token row.
    pub fn fetch_aave_asset_addresses(&self, market_id: i64) -> Result<Vec<String>, DbError> {
        Self::fetch_aave_asset_addresses_on_conn(&self.lock(), market_id)
    }

    /// The `&Connection`-bound body of [`Self::fetch_aave_asset_addresses`],
    /// shared verbatim with the read session's market aggregate.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or [`DbError::MissingRow`]
    /// when an asset in `market_id` has no underlying-token row.
    pub(crate) fn fetch_aave_asset_addresses_on_conn(
        conn: &Connection,
        market_id: i64,
    ) -> Result<Vec<String>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT a.id, a.underlying_asset_id, et.address \
             FROM aave_v3_assets a \
             LEFT JOIN erc20_tokens et ON et.id = a.underlying_asset_id \
             WHERE a.market_id = ?1",
        )?;
        let rows = stmt.query_map(params![market_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut out = BTreeSet::new();
        for row in rows {
            let (asset_id, underlying_asset_id, address) = row?;
            let Some(address) = address else {
                return Err(DbError::MissingRow(format!(
                    "aave_v3_assets id={asset_id} underlying_asset_id={underlying_asset_id} \
                     (asset address set for market_id={market_id}: underlying erc20_tokens row missing)"
                )));
            };
            out.insert(address);
        }
        Ok(out.into_iter().collect())
    }

    /// The market row (`aave_v3_markets`) for `market_id` (the `id, chain_id,
    /// name, active, last_update_block` columns). The orchestrator reads
    /// `last_update_block` as the chunk cursor + `chain_id` for the
    /// scaled-token-address fetch.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_aave_market_row(
        &self,
        market_id: i64,
    ) -> Result<Option<crate::rows::AaveV3MarketRow>, DbError> {
        Self::fetch_aave_market_row_on_conn(&self.lock(), market_id)
    }

    /// The `&Connection`-bound variant of [`Self::fetch_aave_market_row`],
    /// shared with the market-lifecycle capability's typed target lookup.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_aave_market_row_on_conn(
        conn: &Connection,
        market_id: i64,
    ) -> Result<Option<crate::rows::AaveV3MarketRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, chain_id, name, active, last_update_block \
             FROM aave_v3_markets WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![market_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::AaveV3MarketRow {
                id: row.get(0)?,
                chain_id: row.get(1)?,
                name: row.get(2)?,
                active: row.get(3)?,
                last_update_block: row.get(4)?,
            })),
            None => Ok(None),
        }
    }

    /// The market row (`aave_v3_markets`) matching `(chain_id, name)`, if
    /// present. The `cli/aave.py` `deactivate` + `position show` lookups
    /// (`select(AaveV3Market).where(chain_id, name)`) resolve their row here
    /// before flipping `active` / reading the market's user rows.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_aave_market_by_name(
        &self,
        chain_id: i64,
        name: &str,
    ) -> Result<Option<crate::rows::AaveV3MarketRow>, DbError> {
        Self::fetch_aave_market_by_name_on_conn(&self.lock(), chain_id, name)
    }

    /// The `&Connection`-bound variant of [`Self::fetch_aave_market_by_name`].
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_aave_market_by_name_on_conn(
        conn: &Connection,
        chain_id: i64,
        name: &str,
    ) -> Result<Option<crate::rows::AaveV3MarketRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, chain_id, name, active, last_update_block \
             FROM aave_v3_markets WHERE chain_id = ?1 AND name = ?2",
        )?;
        let mut rows = stmt.query(params![chain_id, name])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::AaveV3MarketRow {
                id: row.get(0)?,
                chain_id: row.get(1)?,
                name: row.get(2)?,
                active: row.get(3)?,
                last_update_block: row.get(4)?,
            })),
            None => Ok(None),
        }
    }

    /// Every ACTIVE market whose name contains `aave`, ordered by
    /// `(chain_id, id)`. The `aave update` walk selects its worklist here
    /// (the Python `select(AaveV3Market).where(active, name.contains("aave"))`
    /// pair, collapsed into one read — the `chain_id` grouping happens in the
    /// caller).
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_active_aave_markets(&self) -> Result<Vec<crate::rows::AaveV3MarketRow>, DbError> {
        Self::fetch_active_aave_markets_on_conn(&self.lock())
    }

    /// The `&Connection`-bound variant of [`Self::fetch_active_aave_markets`],
    /// shared with the operational read boundary's active-market catalog.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_active_aave_markets_on_conn(
        conn: &Connection,
    ) -> Result<Vec<crate::rows::AaveV3MarketRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, chain_id, name, active, last_update_block \
             FROM aave_v3_markets WHERE active = 1 AND name LIKE '%aave%' \
             ORDER BY chain_id, id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(crate::rows::AaveV3MarketRow {
                id: row.get(0)?,
                chain_id: row.get(1)?,
                name: row.get(2)?,
                active: row.get(3)?,
                last_update_block: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The `aave_v3_users` row matching `(market_id, address)`, if present. The
    /// `aave position show` scalar read (`select(AaveV3User).where(address,
    /// market_id)`); the address is compared against the stored (checksummed)
    /// string.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_aave_user_by_address(
        &self,
        market_id: i64,
        address: &str,
    ) -> Result<Option<crate::rows::AaveV3UserRow>, DbError> {
        Self::fetch_aave_user_by_address_on_conn(&self.lock(), market_id, address)
    }

    /// The `&Connection`-bound variant of [`Self::fetch_aave_user_by_address`],
    /// shared with the operational read boundary's coherent account snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_aave_user_by_address_on_conn(
        conn: &Connection,
        market_id: i64,
        address: &str,
    ) -> Result<Option<crate::rows::AaveV3UserRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, market_id, address, e_mode, gho_discount, stk_aave_balance, \
                    isolation_mode_collateral_asset_id, isolation_mode_debt \
             FROM aave_v3_users WHERE market_id = ?1 AND address = ?2",
        )?;
        let mut rows = stmt.query(params![market_id, address])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::AaveV3UserRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// All `aave_v3_contracts` rows for `market_id` (the
    /// `id, market_id, name, address, revision` columns), unfiltered. The
    /// orchestrator indexes these by `name` (the Python `get_contract(market,
    /// name)` shape) to resolve `POOL`, `POOL_CONFIGURATOR`, `PRICE_ORACLE`,
    /// `POOL_ADDRESS_PROVIDER` (the bootstrap contracts). Returns all rows so
    /// one query serves every name lookup — a single round-trip per market.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub fn fetch_aave_contracts(
        &self,
        market_id: i64,
    ) -> Result<Vec<crate::rows::AaveV3ContractRow>, DbError> {
        Self::fetch_aave_contracts_on_conn(&self.lock(), market_id)
    }

    /// The `&Connection`-bound body of [`Self::fetch_aave_contracts`],
    /// shared verbatim with the updater handle's one-snapshot fetch-spec read.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure.
    pub(crate) fn fetch_aave_contracts_on_conn(
        conn: &Connection,
        market_id: i64,
    ) -> Result<Vec<crate::rows::AaveV3ContractRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, market_id, name, address, revision \
             FROM aave_v3_contracts WHERE market_id = ?1",
        )?;
        let rows = stmt.query_map(params![market_id], |r| {
            let id: i64 = r.get(0)?;
            let market_id: i64 = r.get(1)?;
            let name: String = r.get(2)?;
            let address: String = r.get(3)?;
            let revision: Option<i64> = r.get(4)?;
            Ok((id, market_id, name, address, revision))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, market_id, name, address, revision) = row?;
            out.push(crate::rows::AaveV3ContractRow {
                id,
                market_id,
                name,
                address: crate::rows::decode::decode_address(&address)?,
                revision,
            });
        }
        Ok(out)
    }

    /// The GHO-token row for `chain_id` (the `aave_gho_tokens` table) with the
    /// underlying GHO token + vToken addresses resolved via the `erc20_tokens`
    /// FK joins, filtered by the underlying token's chain (the table is tiny,
    /// ~1 row per chain). Returns `None` when the chain has no GHO token
    /// (a non-GHO market, e.g. the zkSync or Polygon instances without GHO).
    ///
    /// NB: `aave_gho_tokens` has NO `market_id` column — the linkage to a market
    /// is via `chain` (the `erc20_tokens.chain` FK on the underlying GHO token).
    /// The caller resolves `chain_id` from `fetch_aave_market_row(market_id)`.
    ///
    /// The resolved `gho_token_address` + `v_token_address` are what the
    /// orchestrator passes to `OperationReducer` as the GHO identity's token /
    /// `gho_vtoken_address` + what `run_aave_update` uses as the discount-token
    /// filter (`v_gho_discount_token` is the stkAAVE address).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or [`DbError::MissingRow`]
    /// when a GHO row's underlying token (or a vToken it points at) has no
    /// `erc20_tokens` row.
    pub fn fetch_aave_gho_asset(&self, chain_id: i64) -> Result<Option<AaveGhoAsset>, DbError> {
        Self::fetch_aave_gho_asset_on_conn(&self.lock(), chain_id)
    }

    /// The `&Connection`-bound variant (for the chunk-loop's single
    /// `Transaction` — the chunk-atomicity invariant).
    ///
    /// The chain filter runs here rather than in the query, because a GHO row's
    /// chain is a property of its underlying `erc20_tokens` row: `WHERE
    /// et_gho.chain = ?1` would silently drop a row whose `token_id` no longer
    /// resolves, which is exactly the corruption this read has to report. Every
    /// row is scanned instead (the table holds one GHO token per chain) and each
    /// one must resolve, so `None` keeps its one meaning: this chain has no GHO
    /// token at all.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, or [`DbError::MissingRow`]
    /// when a GHO row's underlying token — or a vToken the row points at — has
    /// no `erc20_tokens` row.
    pub(crate) fn fetch_aave_gho_asset_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
    ) -> Result<Option<AaveGhoAsset>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT g.id, g.token_id, g.v_token_id, \
                    g.v_gho_discount_rate_strategy, g.v_gho_discount_token, \
                    et_gho.chain, et_gho.address, et_v.address \
             FROM aave_gho_tokens g \
             LEFT JOIN erc20_tokens et_gho ON et_gho.id = g.token_id \
             LEFT JOIN erc20_tokens et_v ON et_v.id = g.v_token_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut chain_gho: Option<AaveGhoAsset> = None;
        for row in rows {
            let (
                id,
                token_id,
                v_token_id,
                v_gho_discount_rate_strategy,
                v_gho_discount_token,
                row_chain_id,
                gho_address,
                v_address,
            ) = row?;
            // A row without its underlying token has lost the only record of
            // which chain it belongs to, so no chain-scoped answer — "this
            // chain has no GHO" included — is truthful any more.
            let Some(gho_token_address) = gho_address else {
                return Err(DbError::MissingRow(format!(
                    "aave_gho_tokens id={id} token_id={token_id} \
                     (GHO token read for chain_id={chain_id}: underlying erc20_tokens row missing)"
                )));
            };
            // `v_token_id` absent is the pre-`ReserveInitialized` cold-boot
            // state; `v_token_id` present without its token is corruption.
            let v_token_address = match (v_token_id, v_address) {
                (None, _) => None,
                (Some(_), Some(address)) => Some(address),
                (Some(v_token_id), None) => {
                    return Err(DbError::MissingRow(format!(
                        "aave_gho_tokens id={id} v_token_id={v_token_id} \
                         (GHO token read for chain_id={chain_id}: vToken erc20_tokens row missing)"
                    )));
                }
            };
            if row_chain_id == Some(chain_id) && chain_gho.is_none() {
                chain_gho = Some(AaveGhoAsset {
                    id,
                    token_id,
                    v_token_id,
                    gho_token_address,
                    v_token_address,
                    v_gho_discount_rate_strategy,
                    v_gho_discount_token,
                });
            }
        }
        Ok(chain_gho)
    }

    /// All aToken + vToken addresses for `chain_id` (mirrors Python
    /// `_get_all_scaled_token_addresses`). Joins `aave_v3_assets` (per-market)
    /// to `aave_v3_markets` (for the chain filter) to `erc20_tokens` (for the
    /// addresses). Deduplicates via `SELECT DISTINCT`.
    ///
    /// Addresses are decoded to typed [`Address`] values at the read boundary so
    /// every caller hands the same normalized identity downstream.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure or a malformed stored
    /// address.
    pub fn fetch_aave_scaled_token_addresses(
        &self,
        chain_id: i64,
    ) -> Result<Vec<Address>, DbError> {
        Self::fetch_aave_scaled_token_addresses_on_conn(&self.lock(), chain_id)
    }

    /// The `&Connection`-bound body of
    /// [`Self::fetch_aave_scaled_token_addresses`], shared verbatim with the
    /// updater handle's one-snapshot fetch-plan reads.
    ///
    /// # Errors
    ///
    /// Returns [`DbError`] on a `SQLite` query failure or a malformed stored
    /// address.
    pub(crate) fn fetch_aave_scaled_token_addresses_on_conn(
        conn: &Connection,
        chain_id: i64,
    ) -> Result<Vec<Address>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT et.address \
             FROM aave_v3_assets a \
             JOIN aave_v3_markets m ON m.id = a.market_id \
             JOIN erc20_tokens et ON et.id = a.a_token_id \
             WHERE m.chain_id = ?1 \
             UNION \
             SELECT DISTINCT et.address \
             FROM aave_v3_assets a \
             JOIN aave_v3_markets m ON m.id = a.market_id \
             JOIN erc20_tokens et ON et.id = a.v_token_id \
             WHERE m.chain_id = ?1",
        )?;
        let rows = stmt.query_map(params![chain_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_address(&row?)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use crate::connection::DegenbotDb;
    use crate::error::DbError;
    use alloy::primitives::U256;
    use rusqlite::params;
    use std::path::Path;

    /// An in-memory writeable DB with the head schema, + a seeded market
    /// (`id=1, chain_id=1`) + 3 erc20 tokens (underlying `0xu1`/aToken `0xa1`/
    /// vToken `0xv1`, ids 1/2/3) + one `aave_v3_assets` row (id 1, market 1,
    /// token ids 1/2/3). Mirrors `write.rs`'s `write_db_with_market`/`seed_asset`.
    fn db_with_market_and_assets() -> DegenbotDb {
        let (db, _state) = DegenbotDb::open_for_writes(Path::new(":memory:")).unwrap();
        let conn = db.lock();
        // market id=1, chain_id=1, last_update_block=NULL.
        conn.execute(
            "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
             VALUES (1, 1, 'aave-v3-ethereum', 1, NULL)",
            [],
        )
        .unwrap();
        // 3 erc20 tokens (ids 1/2/3, chain 1).
        for (id, addr) in [
            (1_i64, "0xu1"),
            (2, "0x0000000000000000000000000000000000000002"),
            (3, "0x0000000000000000000000000000000000000003"),
        ] {
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (?1, 1, ?2)",
                params![id, addr],
            )
            .unwrap();
        }
        // aave_v3_assets row: underlying=1, aToken=2, vToken=3.
        conn.execute(
            "INSERT INTO aave_v3_assets \
                (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                 v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                 borrow_index, borrow_rate) \
             VALUES (1, 1, 1, 2, 1, 3, 1, '0', '0', '1', '0')",
            [],
        )
        .unwrap();
        // contracts: POOL + POOL_CONFIGURATOR + PRICE_ORACLE + POOL_ADDRESS_PROVIDER.
        for (cid, name, addr, rev) in [
            (
                1_i64,
                "POOL",
                "0x1111111111111111111111111111111111111111",
                Some(1_i64),
            ),
            (
                2,
                "POOL_CONFIGURATOR",
                "0x2222222222222222222222222222222222222222",
                Some(1),
            ),
            (
                3,
                "PRICE_ORACLE",
                "0x3333333333333333333333333333333333333333",
                None,
            ),
            (
                4,
                "POOL_ADDRESS_PROVIDER",
                "0x4444444444444444444444444444444444444444",
                Some(1),
            ),
        ] {
            conn.execute(
                "INSERT INTO aave_v3_contracts (id, market_id, name, address, revision) \
                 VALUES (?1, 1, ?2, ?3, ?4)",
                params![cid, name, addr, rev],
            )
            .unwrap();
        }
        // aave_gho_tokens row: token_id=1, v_token_id=3, discount_token=“0xstk”.
        conn.execute(
            "INSERT INTO aave_gho_tokens \
                (id, token_id, v_token_id, v_gho_discount_rate_strategy, v_gho_discount_token) \
             VALUES (1, 1, 3, '0xstrate', '0xstk')",
            [],
        )
        .unwrap();
        drop(conn);
        db
    }

    /// Lift foreign-key enforcement on the write connection so a test can model
    /// a row whose referenced token is gone — a state no writer produces, but a
    /// restored or hand-edited database can hold.
    fn allow_dangling_foreign_keys(db: &DegenbotDb) {
        db.lock().execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    }

    /// Seed one `aave_v3_users` row (`id=1`, market 1) outside isolation mode.
    fn seed_user(db: &DegenbotDb) {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_users \
                (id, market_id, address, e_mode, gho_discount, isolation_mode_debt) \
             VALUES (1, 1, '0xuser', 0, 0, '0')",
            [],
        )
        .unwrap();
    }

    /// Seed one `aave_v3_assets` row (`id`, market 1) whose `underlying_asset_id`
    /// is `underlying_asset_id` — which may name an absent `erc20_tokens` row.
    fn seed_asset_row(db: &DegenbotDb, id: i64, underlying_asset_id: i64) {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO aave_v3_assets \
                (id, market_id, underlying_asset_id, a_token_id, a_token_revision, \
                 v_token_id, v_token_revision, liquidity_index, liquidity_rate, \
                 borrow_index, borrow_rate) \
             VALUES (?1, 1, ?2, 2, 1, 3, 1, '0', '0', '1', '0')",
            params![id, underlying_asset_id],
        )
        .unwrap();
    }

    /// Seed one position row (`id`, `user_id=1`, `asset_id`, balance `42`) in
    /// `position_table` — `aave_v3_collateral_positions` /
    /// `aave_v3_debt_positions`, which share this column shape.
    fn seed_position(db: &DegenbotDb, position_table: &str, id: i64, asset_id: i64) {
        let conn = db.lock();
        conn.execute(
            &format!(
                "INSERT INTO {position_table} (id, user_id, asset_id, balance) \
                 VALUES (?1, 1, ?2, '42')"
            ),
            params![id, asset_id],
        )
        .unwrap();
    }

    #[test]
    fn fetch_aave_market_row_reads_seeded_market() {
        let db = db_with_market_and_assets();
        let row = db.fetch_aave_market_row(1).unwrap().unwrap();
        assert_eq!(row.id, 1);
        assert_eq!(row.chain_id, 1);
        assert_eq!(row.name, "aave-v3-ethereum");
        assert!(row.active);
        assert!(
            row.last_update_block.is_none(),
            "seeded with NULL last_update_block"
        );
    }

    #[test]
    fn fetch_aave_market_row_missing_returns_none() {
        let db = db_with_market_and_assets();
        assert!(db.fetch_aave_market_row(9999).unwrap().is_none());
    }

    #[test]
    fn fetch_aave_contracts_returns_all_seeded_rows() {
        let db = db_with_market_and_assets();
        let contracts = db.fetch_aave_contracts(1).unwrap();
        assert_eq!(
            contracts.len(),
            4,
            "POOL + POOL_CONFIGURATOR + PRICE_ORACLE + POOL_ADDRESS_PROVIDER"
        );
        // Find by name — the orchestrator's pattern.
        let pool = contracts
            .iter()
            .find(|c| c.name == "POOL")
            .expect("POOL contract present");
        assert_eq!(
            pool.address.to_string().to_lowercase(),
            "0x1111111111111111111111111111111111111111"
        );
        assert_eq!(pool.revision, Some(1));
        let cfg = contracts
            .iter()
            .find(|c| c.name == "POOL_CONFIGURATOR")
            .expect("POOL_CONFIGURATOR present");
        assert_eq!(cfg.revision, Some(1));
    }

    #[test]
    fn fetch_aave_contracts_empty_market_returns_empty_vec() {
        let db = db_with_market_and_assets();
        // market 2 doesn't exist → zero contracts (the orchestrator handles the
        // empty case).
        assert_eq!(db.fetch_aave_contracts(2).unwrap(), []);
    }

    #[test]
    fn fetch_aave_gho_asset_resolves_token_addresses() {
        let db = db_with_market_and_assets();
        let gho = db.fetch_aave_gho_asset(1).unwrap().unwrap();
        assert_eq!(gho.id, 1);
        assert_eq!(gho.token_id, 1, "underlying GHO token id");
        assert_eq!(gho.v_token_id, Some(3), "vToken id");
        assert_eq!(gho.gho_token_address, "0xu1");
        assert_eq!(
            gho.v_token_address.as_deref(),
            Some("0x0000000000000000000000000000000000000003")
        );
        assert_eq!(
            gho.v_gho_discount_rate_strategy.as_deref(),
            Some("0xstrate")
        );
        assert_eq!(gho.v_gho_discount_token.as_deref(), Some("0xstk"));
    }

    #[test]
    fn fetch_aave_gho_asset_missing_returns_none() {
        let db = db_with_market_and_assets();
        // chain 2 has no GHO token → None (a non-GHO market).
        assert!(db.fetch_aave_gho_asset(2).unwrap().is_none());
    }

    /// Pins the substrate seam the orchestrator's re-resolution relies on: a
    /// same-`Connection` `apply_reserve_initialized_on_conn` write is visible to
    /// the next `fetch_aave_gho_asset_on_conn` read.
    ///
    /// At coldboot the GHO reserve isn't initialized yet →
    /// `aave_gho_tokens.v_token_id IS NULL` → `fetch_aave_gho_asset_on_conn`
    /// returns `v_token_address = None`. Mid-drive a `ReserveInitialized` event
    /// for GHO links `v_token_id` to the new vToken's erc20 row. The
    /// orchestrator's per-tx re-resolution (`process_chunk_on_conn` step 0)
    /// re-calls `fetch_aave_gho_asset_on_conn` on the SAME chunk `Transaction`'s
    /// `&Connection` and MUST see the in-transaction write
    /// (read-your-own-writes) — otherwise the subsequent GHO borrow's vToken
    /// `Mint` classifies as plain `DebtMint` (not `GhoDebtMint`), the borrow
    /// matcher finds no `DebtMint`, and the parse ends in
    /// `ParseError::NoMatch`.
    #[test]
    fn fetch_aave_gho_asset_on_conn_sees_intra_tx_v_token_link_write() {
        let (db, _state) = DegenbotDb::open_in_memory_for_writes().unwrap();
        let gho_row_id = {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO aave_v3_markets (id, chain_id, name, active, last_update_block) \
                 VALUES (1, 1, 'mainnet', 1, NULL)",
                [],
            )
            .unwrap();
            // The underlying GHO erc20 (id 1). NO vToken erc20 seeded yet
            // (the GHO reserve is not initialized at coldboot).
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, '0xgho')",
                [],
            )
            .unwrap();
            // The GHO token row with v_token_id = NULL (coldboot state).
            DegenbotDb::get_or_create_gho_token_on_conn(&conn, 1, "0xgho").unwrap()
        };

        // (1) Pre-init: the per-tx re-resolution sees v_token_address = None.
        {
            let conn = db.lock();
            let gho = DegenbotDb::fetch_aave_gho_asset_on_conn(&conn, 1)
                .unwrap()
                .expect("GHO token row exists");
            assert!(
                gho.v_token_id.is_none(),
                "coldboot: v_token_id must be NULL before ReserveInitialized"
            );
            assert!(
                gho.v_token_address.is_none(),
                "coldboot: v_token_address must resolve to None"
            );
        }

        // (2) Mid-drive: ReserveInitialized links v_token_id to the new
        //     vToken erc20 (id 2 = '0xvtoken') on the SAME connection.
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (2, 1, '0xvtoken')",
                [],
            )
            .unwrap();
            DegenbotDb::apply_reserve_initialized_on_conn(
                &conn,
                1,
                /*underlying*/ 1,
                /*a_token*/ 1,
                1,
                /*v_token*/ 2,
                1,
                /*price_source*/ None,
                /*gho_link*/ Some(gho_row_id),
            )
            .unwrap();
        }

        // (3) Post-init same-conn re-resolution: v_token_address = Some.
        {
            let conn = db.lock();
            let gho = DegenbotDb::fetch_aave_gho_asset_on_conn(&conn, 1)
                .unwrap()
                .expect("GHO token row exists");
            assert_eq!(
                gho.v_token_id,
                Some(2),
                "the in-transaction ReserveInitialized write must be visible"
            );
            assert_eq!(
                gho.v_token_address.as_deref(),
                Some("0xvtoken"),
                "the per-tx re-resolution must see the linked vToken address"
            );
        }
    }

    #[test]
    fn fetch_aave_scaled_token_addresses_returns_atoken_and_vtoken() {
        let db = db_with_market_and_assets();
        let addrs = db.fetch_aave_scaled_token_addresses(1).unwrap();
        assert_eq!(addrs.len(), 2, "aToken (0xa1) + vToken (0xb1)");
        assert!(addrs.contains(&alloy::primitives::address!(
            "0000000000000000000000000000000000000002"
        )));
        assert!(addrs.contains(&alloy::primitives::address!(
            "0000000000000000000000000000000000000003"
        )));
    }

    #[test]
    fn fetch_aave_scaled_token_addresses_no_assets_for_chain_returns_empty() {
        let db = db_with_market_and_assets();
        // chain 2 has no assets → empty.
        assert_eq!(db.fetch_aave_scaled_token_addresses(2).unwrap().len(), 0);
    }

    /// A position whose asset's underlying token row is absent is corruption,
    /// not a position without an address: the collateral read refuses it with
    /// the user / asset / chain that led there.
    #[test]
    fn fetch_aave_collateral_positions_missing_underlying_token_errors() {
        let db = db_with_market_and_assets();
        allow_dangling_foreign_keys(&db);
        seed_asset_row(&db, 2, 999); // underlying 999 has no erc20_tokens row
        seed_user(&db);
        seed_position(&db, "aave_v3_collateral_positions", 1, 2);

        let err = db.fetch_aave_collateral_positions(1).unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(ref m)
                if m.contains("aave_v3_collateral_positions user_id=1 asset_id=2")
                    && m.contains("underlying_asset_id=999")
                    && m.contains("chain_id=1")),
            "got {err:?}"
        );
    }

    /// The debt read applies the same contract as the collateral read.
    #[test]
    fn fetch_aave_debt_positions_missing_underlying_token_errors() {
        let db = db_with_market_and_assets();
        allow_dangling_foreign_keys(&db);
        seed_asset_row(&db, 2, 999); // underlying 999 has no erc20_tokens row
        seed_user(&db);
        seed_position(&db, "aave_v3_debt_positions", 1, 2);

        let err = db.fetch_aave_debt_positions(1).unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(ref m)
                if m.contains("aave_v3_debt_positions user_id=1 asset_id=2")
                    && m.contains("underlying_asset_id=999")
                    && m.contains("chain_id=1")),
            "got {err:?}"
        );
    }

    /// A GHO row whose underlying `token_id` names no `erc20_tokens` row has lost
    /// the only record of its chain, so the chain-scoped read must not report
    /// `None` ("this chain has no GHO").
    #[test]
    fn fetch_aave_gho_asset_missing_underlying_token_errors() {
        let (db, _state) = DegenbotDb::open_in_memory_for_writes().unwrap();
        allow_dangling_foreign_keys(&db);
        db.lock()
            .execute(
                "INSERT INTO aave_gho_tokens \
                    (id, token_id, v_token_id, v_gho_discount_rate_strategy, \
                     v_gho_discount_token) \
                 VALUES (1, 999, NULL, NULL, NULL)",
                [],
            )
            .unwrap();

        let err = db.fetch_aave_gho_asset(1).unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(ref m)
                if m.contains("aave_gho_tokens id=1")
                    && m.contains("token_id=999")
                    && m.contains("chain_id=1")),
            "got {err:?}"
        );
    }

    /// `v_token_id` absent is the pre-`ReserveInitialized` cold-boot state; a
    /// `v_token_id` whose token row is missing is corruption, and must not read
    /// back as the same `None` address the cold-boot state produces.
    #[test]
    fn fetch_aave_gho_asset_broken_v_token_relation_errors() {
        let (db, _state) = DegenbotDb::open_in_memory_for_writes().unwrap();
        allow_dangling_foreign_keys(&db);
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES (1, 1, '0xgho')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO aave_gho_tokens \
                    (id, token_id, v_token_id, v_gho_discount_rate_strategy, \
                     v_gho_discount_token) \
                 VALUES (1, 1, 999, NULL, NULL)",
                [],
            )
            .unwrap();
        }

        let err = db.fetch_aave_gho_asset(1).unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(ref m)
                if m.contains("aave_gho_tokens id=1") && m.contains("v_token_id=999")),
            "got {err:?}"
        );
    }

    /// The retained reads still return the joined values for a well-formed row:
    /// one collateral + one debt position, the asset's `erc20_tokens.address`
    /// verbatim, and the zero `asset_config` defaults an unconfigured asset
    /// carries.
    #[test]
    fn fetch_aave_positions_read_seeded_rows() {
        let db = db_with_market_and_assets();
        seed_user(&db);
        seed_position(&db, "aave_v3_collateral_positions", 1, 1);
        seed_position(&db, "aave_v3_debt_positions", 1, 1);

        let collateral = db.fetch_aave_collateral_positions(1).unwrap();
        assert_eq!(collateral.len(), 1, "one collateral position");
        let c = &collateral[0];
        assert_eq!(c.asset_id, 1);
        assert_eq!(c.balance, U256::from(42));
        assert_eq!(
            c.underlying_address, "0xu1",
            "the joined erc20_tokens.address, verbatim"
        );
        assert_eq!(c.underlying_symbol, None);
        assert_eq!(c.asset_lt, 0, "no asset_config row → the unconfigured zero");
        assert_eq!(c.asset_ltv, 0);
        assert_eq!(c.emode_lt, None);
        assert_eq!(c.emode_ltv, None);

        let debt = db.fetch_aave_debt_positions(1).unwrap();
        assert_eq!(debt.len(), 1, "one debt position");
        let d = &debt[0];
        assert_eq!(d.asset_id, 1);
        assert_eq!(d.balance, U256::from(42));
        assert_eq!(d.underlying_address, "0xu1");
        assert_eq!(d.underlying_symbol, None);
        assert_eq!(d.borrow_index, U256::from(1));
    }

    /// The market's address set still reads the joined underlying addresses for
    /// a well-formed asset, and an empty market is still an empty set.
    #[test]
    fn fetch_aave_asset_addresses_reads_seeded_market() {
        let db = db_with_market_and_assets();
        assert_eq!(
            db.fetch_aave_asset_addresses(1).unwrap(),
            vec!["0xu1".to_owned()]
        );
        assert_eq!(db.fetch_aave_asset_addresses(2).unwrap().len(), 0);
    }

    /// An asset whose underlying token row is gone must not vanish from the
    /// market's address set: the read names the market and the asset instead.
    #[test]
    fn fetch_aave_asset_addresses_missing_underlying_token_errors() {
        let db = db_with_market_and_assets();
        allow_dangling_foreign_keys(&db);
        seed_asset_row(&db, 2, 999); // underlying 999 has no erc20_tokens row

        let err = db.fetch_aave_asset_addresses(1).unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(ref m)
                if m.contains("aave_v3_assets id=2")
                    && m.contains("underlying_asset_id=999")
                    && m.contains("market_id=1")),
            "got {err:?}"
        );
    }

    #[test]
    fn an_isolation_user_with_a_missing_collateral_asset_is_refused() {
        let db = db_with_market_and_assets();
        allow_dangling_foreign_keys(&db);
        seed_user(&db);
        seed_position(&db, "aave_v3_debt_positions", 1, 1);
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE aave_v3_users SET isolation_mode_collateral_asset_id = 999 WHERE id = 1",
                [],
            )
            .unwrap();
        }
        let err = db.fetch_aave_users_with_debt(1, None).unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(_)),
            "a dangling isolation asset must refuse, got {err:?}"
        );
    }

    #[test]
    fn an_isolation_user_with_a_missing_asset_config_is_refused() {
        let db = db_with_market_and_assets();
        seed_user(&db);
        seed_position(&db, "aave_v3_debt_positions", 1, 1);
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE aave_v3_users SET isolation_mode_collateral_asset_id = 1 WHERE id = 1",
                [],
            )
            .unwrap();
        }
        let err = db.fetch_aave_users_with_debt(1, None).unwrap_err();
        assert!(
            matches!(err, DbError::MissingRow(_)),
            "a missing isolation asset config must refuse, got {err:?}"
        );
    }
}
