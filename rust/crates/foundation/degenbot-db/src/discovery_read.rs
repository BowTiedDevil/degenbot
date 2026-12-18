//! Read-only candidate-pool discovery for path enumeration.
//!
//! The Python driver's `build_paths.py` (`src/degenbot/runner/build_paths.py`)
//! discovers its candidate-pool universe from the `SQLAlchemy` ORM and hands
//! each `PathStep` to the Rust `PoolBuilder`. A pure-Rust `cargo add degenbot`
//! consumer needs the same READ-ONLY enumeration without the ORM layer, so
//! this module exposes [`DiscoveryPoolRow`] — a typed row per discovered pool
//! carrying EXACTLY the columns the construction path reads:
//!
//! - the base `pools` row (`id` / `address` / `chain` / `kind` / `token0_id` / `token1_id` / `exchange_id`),
//! - the `token0` / `token1` `erc20_tokens` rows (address + decimals + name / symbol),
//! - the owning configuration-only `exchanges` row (name / `active` / factory / deployer),
//! - per-family detail: V2 fees + Aerodrome `stable`; V3 fees + `tick_spacing` + the liquidity-update marker; V4 `pool_hash` / `hooks` / currencies + fees + `tick_spacing` + the resolving `pool_managers` row (address + `state_view`).
//!
//! # Read-only + held-snapshot discipline
//!
//! The single SELECT surface is [`fetch_discovery_rows_on_conn`], which takes a
//! borrowed [`rusqlite::Connection`] so it composes with the transactional
//! readers (the same discipline
//! [`crate::read::fetch_newest_update_block_on_conn`] follows).
//! [`crate::connection::DegenbotDb::fetch_discovery_rows`] is the
//! self-locking per-call wrapper, and a held read answers the same rows through
//! [`crate::held_read::HeldRead::pool_construction_input`], whose discovery set
//! is read inside the frozen cut. No writes; the schema stays Rust-DDL-owned.
//!
//! # Family coverage
//!
//! Discovery covers the pool families `build_paths.py` can build: V2, V3, and
//! Uniswap V4. Balancer / Curve pools are NOT part of the candidate graph in
//! `build_paths.py` (its `_POOL_VERSION_MAP` is V2/V3/V4 only) and are
//! therefore not enumerated here.

use alloy::primitives::{Address, B256};
use rusqlite::{Connection, Row};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::rows::decode::{decode_address, decode_opt_address};
use crate::rows::pool::decode_pool_hash;
use crate::rows::{Erc20TokenRow, ExchangeRow, LiquidityPoolRow, PoolManagerRow};
use crate::schema::table::{
    ERC20_TOKENS, EXCHANGES, MANAGED_POOLS, POOLS, POOL_MANAGERS, UNISWAP_V4_POOLS,
};

/// A discovered V2-family pool (Uniswap / Sushi / Pancake / Camelot /
/// `SwapBased` / Aerodrome).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryV2Row {
    pub pool: LiquidityPoolRow,
    pub exchange: ExchangeRow,
    pub token0: Erc20TokenRow,
    pub token1: Erc20TokenRow,
    /// Fee charged on the `token0` side.
    pub fee_token0: i64,
    /// Fee charged on the `token1` side.
    pub fee_token1: i64,
    pub fee_denominator: i64,
    /// Aerodrome-only stable-pool flag; `None` for the other V2 families
    /// (whose subclass table has no `stable` column).
    pub stable: Option<bool>,
}

/// A discovered V3-family pool (Uniswap / Sushi / Pancake / Aerodrome).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryV3Row {
    pub pool: LiquidityPoolRow,
    pub exchange: ExchangeRow,
    pub token0: Erc20TokenRow,
    pub token1: Erc20TokenRow,
    /// Fee charged on the `token0` side.
    pub fee_token0: i64,
    /// Fee charged on the `token1` side.
    pub fee_token1: i64,
    pub fee_denominator: i64,
    pub tick_spacing: i64,
    /// Liquidity-update marker block (stamped by the liquidity updater).
    pub liquidity_update_block: Option<i64>,
    pub liquidity_update_log_index: Option<i64>,
}

/// A discovered Uniswap V4 managed pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryV4Row {
    /// The `managed_pools.id` (the V4 pool's polymorphic primary key).
    pub managed_pool_id: i64,
    /// The V4 `pool_hash` (`bytes32`) unique pool key.
    pub pool_hash: B256,
    pub hooks: Address,
    /// The resolving `pool_managers` row (address + `state_view`).
    pub manager: PoolManagerRow,
    /// The `currency0` token row (V4's `token0`).
    pub token0: Erc20TokenRow,
    /// The `currency1` token row (V4's `token1`).
    pub token1: Erc20TokenRow,
    /// The owning `exchanges` row (via `pool_managers.exchange_id`).
    pub exchange: ExchangeRow,
    /// Fee charged on the `currency0` side.
    pub fee_currency0: i64,
    /// Fee charged on the `currency1` side.
    pub fee_currency1: i64,
    pub fee_denominator: i64,
    pub tick_spacing: i64,
    /// Liquidity-update marker block (stamped by the liquidity updater).
    pub liquidity_update_block: Option<i64>,
    pub liquidity_update_log_index: Option<i64>,
}

/// A discovered candidate pool, one variant per buildable family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryPoolRow {
    V2(DiscoveryV2Row),
    V3(DiscoveryV3Row),
    V4(DiscoveryV4Row),
}

impl DiscoveryPoolRow {
    /// The raw `kind` discriminator string (`"uniswap_v3"`, `"aerodrome_v2"`,
    /// `"uniswap_v4"`, ...) — the single-table-inheritance polymorphic
    /// identity used to recover the concrete Python pool class.
    #[must_use]
    pub fn kind(&self) -> &str {
        match self {
            Self::V2(r) => &r.pool.kind,
            Self::V3(r) => &r.pool.kind,
            Self::V4(r) => &r.manager.kind,
        }
    }

    #[must_use]
    pub fn token0(&self) -> &Erc20TokenRow {
        match self {
            Self::V2(r) => &r.token0,
            Self::V3(r) => &r.token0,
            Self::V4(r) => &r.token0,
        }
    }

    #[must_use]
    pub fn token1(&self) -> &Erc20TokenRow {
        match self {
            Self::V2(r) => &r.token1,
            Self::V3(r) => &r.token1,
            Self::V4(r) => &r.token1,
        }
    }

    #[must_use]
    pub fn exchange(&self) -> &ExchangeRow {
        match self {
            Self::V2(r) => &r.exchange,
            Self::V3(r) => &r.exchange,
            Self::V4(r) => &r.exchange,
        }
    }
}

/// One discovered V3-family pool as the connector roster reads it: the species
/// whose subclass table holds the row, its identity, and the two subclass facts
/// a V3 connector edge seeds (the `fee_token0` column and the tick spacing).
///
/// The fork's storage-slot layout is deliberately absent: the layout is the
/// connector index's own fork table, which pairs a species with the slots its
/// replay decodes, so the database never names a fork's EVM storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorV3Row {
    /// The V3 species `kind` (`uniswap_v3`, `pancakeswap_v3`, ...) whose
    /// subclass table holds this row.
    pub kind: String,
    pub pool_id: i64,
    pub token0_id: i64,
    pub token1_id: i64,
    /// The stored address string: the consumer parses only the rows it routes,
    /// so a row it will not use never fails the scan.
    pub address: String,
    pub fee_token0: i64,
    pub tick_spacing: i64,
}

/// `(kind, subclass table, has_stable_column)` for every V2 species, in
/// manifest order. Projects [`crate::species`] (ADR-059 D3) so one `UNION ALL`
/// covers every V2 subclass table without a second hand-listed enumeration.
fn v2_families() -> Vec<(&'static str, &'static str, bool)> {
    crate::species::species_of(crate::species::Family::V2)
        .map(|s| (s.kind.as_str(), s.table.as_str(), s.stable))
        .collect()
}

/// `(kind, subclass table)` for every V3 species, in manifest order.
fn v3_families() -> Vec<(&'static str, &'static str)> {
    crate::species::species_of(crate::species::Family::V3)
        .map(|s| (s.kind.as_str(), s.table.as_str()))
        .collect()
}

/// Column-list prefix shared by every V2/V3 union branch: the base `pools`
/// row, then the two token joins, then the exchange row. Every column carries
/// a unique alias and the decoders address it by name, so inserting a column
/// or reordering the projection cannot silently shift a decoded field.
const V2V3_SELECT_PREFIX: &str = "p.id AS pool_id, p.address AS pool_address, \
     p.chain AS pool_chain, p.kind AS pool_kind, p.token0_id AS pool_token0_id, \
     p.token1_id AS pool_token1_id, p.exchange_id AS pool_exchange_id, \
     t0.id AS t0_id, t0.chain AS t0_chain, t0.address AS t0_address, \
     t0.name AS t0_name, t0.symbol AS t0_symbol, t0.decimals AS t0_decimals, \
     t1.id AS t1_id, t1.chain AS t1_chain, t1.address AS t1_address, \
     t1.name AS t1_name, t1.symbol AS t1_symbol, t1.decimals AS t1_decimals, \
     e.id AS e_id, e.chain_id AS e_chain_id, e.name AS e_name, e.active AS e_active, \
     e.factory AS e_factory, e.deployer AS e_deployer";

/// Join clause shared by every V2/V3 union branch.
const V2V3_JOINS: &str = "FROM pools p \
     JOIN erc20_tokens t0 ON t0.id = p.token0_id \
     JOIN erc20_tokens t1 ON t1.id = p.token1_id \
     JOIN exchanges e ON e.id = p.exchange_id";

/// Build the one-statement V2/V3 discovery SELECT (`UNION ALL` over every
/// subclass table so a single query covers all V2 + V3 families).
fn v2v3_select() -> String {
    discovery_v2v3_select(true)
}

/// Build the V2-only projection used by the connector identity index. It is
/// the same manifest-driven SELECT and decoder as full discovery, without
/// decoding unrelated V3 rows.
fn v2_select() -> String {
    discovery_v2v3_select(false)
}

fn discovery_v2v3_select(include_v3: bool) -> String {
    let v2 = v2_families();
    let v3 = if include_v3 {
        v3_families()
    } else {
        Vec::new()
    };
    let mut branches: Vec<String> = Vec::with_capacity(v2.len() + v3.len());
    for (kind, table, aerodrome) in v2 {
        let stable = if aerodrome { "s.stable" } else { "NULL" };
        branches.push(format!(
            "SELECT {V2V3_SELECT_PREFIX}, \
             s.fee_token0 AS fee_token0, s.fee_token1 AS fee_token1, \
             s.fee_denominator AS fee_denominator, \
             {stable} AS stable, NULL AS tick_spacing, \
             NULL AS liquidity_update_block, NULL AS liquidity_update_log_index \
             {V2V3_JOINS} \
             JOIN {table} s ON s.pool_id = p.id \
             WHERE p.chain = ?1 AND p.kind = '{kind}'"
        ));
    }
    for (kind, table) in v3 {
        branches.push(format!(
            "SELECT {V2V3_SELECT_PREFIX}, \
             s.fee_token0 AS fee_token0, s.fee_token1 AS fee_token1, \
             s.fee_denominator AS fee_denominator, \
             NULL AS stable, s.tick_spacing AS tick_spacing, \
             s.liquidity_update_block AS liquidity_update_block, \
             s.liquidity_update_log_index AS liquidity_update_log_index \
             {V2V3_JOINS} \
             JOIN {table} s ON s.pool_id = p.id \
             WHERE p.chain = ?1 AND p.kind = '{kind}'"
        ));
    }
    format!("{union} ORDER BY 1", union = branches.join(" UNION ALL "))
}

/// The one-statement V4 discovery SELECT. Every column carries a unique alias
/// for the same named-decode reason as the V2/V3 union.
fn v4_select() -> String {
    format!(
        "SELECT mp.id AS mp_id, u.pool_hash AS pool_hash, u.hooks AS hooks, \
         u.currency0_id AS currency0_id, u.currency1_id AS currency1_id, \
         u.fee_currency0 AS fee_currency0, u.fee_currency1 AS fee_currency1, \
         u.fee_denominator AS fee_denominator, u.tick_spacing AS tick_spacing, \
         u.liquidity_update_block AS liquidity_update_block, \
         u.liquidity_update_log_index AS liquidity_update_log_index, \
         pm.id AS pm_id, pm.address AS pm_address, pm.chain AS pm_chain, \
         pm.kind AS pm_kind, pm.state_view AS pm_state_view, \
         pm.exchange_id AS pm_exchange_id, \
         t0.id AS t0_id, t0.chain AS t0_chain, t0.address AS t0_address, \
         t0.name AS t0_name, t0.symbol AS t0_symbol, t0.decimals AS t0_decimals, \
         t1.id AS t1_id, t1.chain AS t1_chain, t1.address AS t1_address, \
         t1.name AS t1_name, t1.symbol AS t1_symbol, t1.decimals AS t1_decimals, \
         e.id AS e_id, e.chain_id AS e_chain_id, e.name AS e_name, \
         e.active AS e_active, e.factory AS e_factory, e.deployer AS e_deployer \
         FROM {UNISWAP_V4_POOLS} u \
         JOIN {MANAGED_POOLS} mp ON mp.id = u.managed_pool_id \
         JOIN {POOL_MANAGERS} pm ON pm.id = mp.manager_id \
         JOIN {ERC20_TOKENS} t0 ON t0.id = u.currency0_id \
         JOIN {ERC20_TOKENS} t1 ON t1.id = u.currency1_id \
         JOIN {EXCHANGES} e ON e.id = pm.exchange_id \
         WHERE pm.chain = ?1 \
         ORDER BY mp.id",
    )
}

/// Read one aliased column by name; a missing or renamed alias is a decode
/// error rather than a silently shifted positional read.
fn named_column<T: rusqlite::types::FromSql>(row: &Row<'_>, name: &str) -> Result<T, DbError> {
    Ok(row.get(name)?)
}

/// Decode the base `pools` row from a V2/V3 branch.
fn decode_pool_base(row: &Row<'_>) -> Result<LiquidityPoolRow, DbError> {
    Ok(LiquidityPoolRow {
        id: named_column(row, "pool_id")?,
        address: decode_address(&named_column::<String>(row, "pool_address")?)?,
        chain: named_column(row, "pool_chain")?,
        kind: named_column(row, "pool_kind")?,
        token0_id: named_column(row, "pool_token0_id")?,
        token1_id: named_column(row, "pool_token1_id")?,
        exchange_id: named_column(row, "pool_exchange_id")?,
    })
}

/// Decode an `erc20_tokens` row from a `t0`/`t1` alias prefix.
fn decode_token(row: &Row<'_>, prefix: &str) -> Result<Erc20TokenRow, DbError> {
    let field = |suffix: &str| format!("{prefix}_{suffix}");
    Ok(Erc20TokenRow {
        id: named_column(row, &field("id"))?,
        chain: named_column(row, &field("chain"))?,
        address: decode_address(&named_column::<String>(row, &field("address"))?)?,
        name: named_column(row, &field("name"))?,
        symbol: named_column(row, &field("symbol"))?,
        decimals: named_column(row, &field("decimals"))?,
    })
}

/// Decode an `exchanges` row from its `e_*` aliases.
fn decode_exchange(row: &Row<'_>) -> Result<ExchangeRow, DbError> {
    Ok(ExchangeRow {
        id: named_column(row, "e_id")?,
        chain_id: named_column(row, "e_chain_id")?,
        name: named_column(row, "e_name")?,
        active: named_column(row, "e_active")?,
        factory: decode_address(&named_column::<String>(row, "e_factory")?)?,
        deployer: decode_opt_address(
            named_column::<Option<String>>(row, "e_deployer")?.as_deref(),
        )?,
    })
}

/// Decode a [`DiscoveryV4Row`] from the [`v4_select`] named columns.
fn decode_v4_row(row: &Row<'_>) -> Result<DiscoveryV4Row, DbError> {
    Ok(DiscoveryV4Row {
        managed_pool_id: named_column(row, "mp_id")?,
        pool_hash: decode_pool_hash(&named_column::<String>(row, "pool_hash")?)?,
        hooks: decode_address(&named_column::<String>(row, "hooks")?)?,
        manager: PoolManagerRow {
            id: named_column(row, "pm_id")?,
            address: decode_address(&named_column::<String>(row, "pm_address")?)?,
            chain: named_column(row, "pm_chain")?,
            kind: named_column(row, "pm_kind")?,
            state_view: decode_opt_address(
                named_column::<Option<String>>(row, "pm_state_view")?.as_deref(),
            )?,
            exchange_id: named_column(row, "pm_exchange_id")?,
        },
        token0: decode_token(row, "t0")?,
        token1: decode_token(row, "t1")?,
        exchange: decode_exchange(row)?,
        fee_currency0: named_column(row, "fee_currency0")?,
        fee_currency1: named_column(row, "fee_currency1")?,
        fee_denominator: named_column(row, "fee_denominator")?,
        tick_spacing: named_column(row, "tick_spacing")?,
        liquidity_update_block: named_column(row, "liquidity_update_block")?,
        liquidity_update_log_index: named_column(row, "liquidity_update_log_index")?,
    })
}

/// Decode one V2/V3 union row from the shared named-column layout.
fn decode_v2_v3_row(row: &Row<'_>) -> Result<DiscoveryPoolRow, DbError> {
    let kind: String = named_column(row, "pool_kind")?;
    let pool = decode_pool_base(row)?;
    let token0 = decode_token(row, "t0")?;
    let token1 = decode_token(row, "t1")?;
    let exchange = decode_exchange(row)?;
    let fee_token0: i64 = named_column(row, "fee_token0")?;
    let fee_token1: i64 = named_column(row, "fee_token1")?;
    let fee_denominator: i64 = named_column(row, "fee_denominator")?;
    if crate::schema::table::is_v2_kind(&kind) {
        return Ok(DiscoveryPoolRow::V2(DiscoveryV2Row {
            pool,
            exchange,
            token0,
            token1,
            fee_token0,
            fee_token1,
            fee_denominator,
            stable: named_column(row, "stable")?,
        }));
    }
    if crate::schema::table::is_v3_kind(&kind) {
        return Ok(DiscoveryPoolRow::V3(DiscoveryV3Row {
            pool,
            exchange,
            token0,
            token1,
            fee_token0,
            fee_token1,
            fee_denominator,
            tick_spacing: named_column(row, "tick_spacing")?,
            liquidity_update_block: named_column(row, "liquidity_update_block")?,
            liquidity_update_log_index: named_column(row, "liquidity_update_log_index")?,
        }));
    }
    Err(DbError::Decode(format!(
        "discovery select returned unrecognized pool kind {kind:?}"
    )))
}

/// Read the canonical discovered V2-family rows for `chain_id` on a borrowed
/// connection. This is the V2-only half of the manifest-driven discovery
/// query, not a second fee source.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on query failure or [`DbError::Decode`] on a
/// malformed V2 discovery column.
pub(crate) fn fetch_v2_discovery_rows_on_conn(
    conn: &Connection,
    chain_id: i64,
) -> Result<Vec<DiscoveryV2Row>, DbError> {
    let sql = v2_select();
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params![chain_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        match decode_v2_v3_row(row)? {
            DiscoveryPoolRow::V2(row) => out.push(row),
            DiscoveryPoolRow::V3(_) | DiscoveryPoolRow::V4(_) => {
                return Err(DbError::Decode(
                    "V2 discovery select returned a non-V2 row".into(),
                ));
            }
        }
    }
    Ok(out)
}

/// Read every candidate pool for `chain_id` on a borrowed connection.
///
/// The single read surface: [`DegenbotDb::fetch_discovery_rows`] wraps it with
/// the handle's connection lock, and a held read runs it inside one frozen DB
/// cut through [`crate::held_read::HeldRead::pool_construction_input`] (the
/// `build_paths.py` snapshot discipline). Read-only by construction.
///
/// Result order: all V2/V3 rows ascending by `pools.id`, then all V4 rows
/// ascending by `managed_pools.id` (each branch is `ORDER BY`-pinned).
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// malformed address / pool-hash / integer column.
pub(crate) fn fetch_discovery_rows_on_conn(
    conn: &Connection,
    chain_id: i64,
) -> Result<Vec<DiscoveryPoolRow>, DbError> {
    let mut out: Vec<DiscoveryPoolRow> = Vec::new();

    {
        let sql = v2v3_select();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params![chain_id])?;
        while let Some(row) = rows.next()? {
            out.push(decode_v2_v3_row(row)?);
        }
    }

    {
        let sql = v4_select();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params![chain_id])?;
        while let Some(row) = rows.next()? {
            out.push(DiscoveryPoolRow::V4(decode_v4_row(row)?));
        }
    }

    Ok(out)
}

/// Read every V3-family pool for `chain_id` as the connector roster sees it,
/// on a borrowed connection: one statement per manifest V3 species, in manifest
/// order, ascending `pools.id` within each species.
///
/// The statement joins the species' subclass table on `pool_id` and filters by
/// the base row's chain — exactly the shape the connector index's V3 read has
/// always used — so a row the `pools.kind` of which names another family still
/// loads under the subclass table that holds it.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure.
pub(crate) fn fetch_connector_v3_rows_on_conn(
    conn: &Connection,
    chain_id: i64,
) -> Result<Vec<ConnectorV3Row>, DbError> {
    let mut out = Vec::new();
    for species in crate::species::species_of(crate::species::Family::V3) {
        let sql = format!(
            "SELECT p.id, p.token0_id, p.token1_id, p.address, v.fee_token0, v.tick_spacing \
             FROM {POOLS} p JOIN {table} v ON v.pool_id = p.id \
             WHERE p.chain = ?1 ORDER BY p.id",
            table = species.table,
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params![chain_id])?;
        while let Some(row) = rows.next()? {
            out.push(ConnectorV3Row {
                kind: species.kind.clone(),
                pool_id: row.get(0)?,
                token0_id: row.get(1)?,
                token1_id: row.get(2)?,
                address: row.get(3)?,
                fee_token0: row.get(4)?,
                tick_spacing: row.get(5)?,
            });
        }
    }
    Ok(out)
}

/// Read every V4 managed pool for `chain_id` on a borrowed connection.
///
/// The V4 half of [`fetch_discovery_rows_on_conn`], sharing the SAME
/// [`v4_select`] statement so the roster and the full discovery read can never
/// drift. Result order follows the statement: ascending `managed_pools.id`.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// malformed address / pool-hash / integer column.
pub(crate) fn fetch_v4_discovery_rows_on_conn(
    conn: &Connection,
    chain_id: i64,
) -> Result<Vec<DiscoveryV4Row>, DbError> {
    let sql = v4_select();
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params![chain_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(decode_v4_row(row)?);
    }
    Ok(out)
}

impl DegenbotDb {
    /// Read every candidate pool for `chain_id` — the `build_paths.py`
    /// enumeration surface, self-locking on this handle's connection.
    ///
    /// For the frozen-startup-cut discipline use
    /// [`crate::held_read::HeldRead::pool_construction_input`] instead.
    ///
    /// # Errors
    ///
    /// Same error conditions as [`fetch_discovery_rows_on_conn`].
    pub fn fetch_discovery_rows(&self, chain_id: i64) -> Result<Vec<DiscoveryPoolRow>, DbError> {
        let conn = self.lock();
        fetch_discovery_rows_on_conn(&conn, chain_id)
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::migrate::SchemaState;

    /// Seed an in-memory write-capable DB with one exchange + two V2 pools
    /// (an Aerodrome stable pool + a plain Uniswap V2 pool) sharing a token
    /// pair. Exercises the V2 `stable` decode + the non-Aerodrome `NULL`
    /// branch the frozen `parity.db` (V3 + V4 only) does not cover.
    fn seed_v2_db() -> DegenbotDb {
        let (db, state) = DegenbotDb::open_in_memory_for_writes().unwrap();
        assert!(matches!(state, SchemaState::FreshStandalone { .. }));
        {
            let conn = db.lock();
            conn.execute_batch(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
                   (1, 1, '0x236aa50979D5f3De3Bd1Eeb40E81137F22ab794b', 'A', 'A', 18),
                   (2, 1, '0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA', 'B', 'B', 18);
                 INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
                   (1, 1, 'aerodrome_v2', 1, '0x1AE92F98d07afFD821725Cd463C223c1E8C5A6d2');
                 INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
                   (1, '0x7b8c1d2E3f4a5b6c7d8E9f0A1b2C3D4E5f6a7b8c', 1, 'aerodrome_v2', 1, 2, 1),
                   (2, '0x498581fF718922c3f8e6A244956aF099B2652b2b', 1, 'uniswap_v2', 1, 2, 1);
                 INSERT INTO aerodrome_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator, stable)
                   VALUES (1, 0, 0, 10000, 1);
                 INSERT INTO uniswap_v2_pools (pool_id, fee_token0, fee_token1, fee_denominator)
                   VALUES (2, 3, 3, 1000);",
            )
            .unwrap();
        }
        db
    }

    #[test]
    fn discovers_aerodrome_stable_and_plain_v2() {
        let db = seed_v2_db();
        let rows = db.fetch_discovery_rows(1).unwrap();
        assert_eq!(rows.len(), 2, "two V2 pools");

        let DiscoveryPoolRow::V2(stable) = &rows[0] else {
            panic!("expected V2 row, got {:?}", rows[0]);
        };
        assert_eq!(stable.pool.kind, "aerodrome_v2");
        assert_eq!(stable.stable, Some(true), "aerodrome stable flag decoded");
        assert_eq!(stable.fee_denominator, 10_000);
        assert_eq!(stable.token0.decimals, Some(18));

        let DiscoveryPoolRow::V2(plain) = &rows[1] else {
            panic!("expected V2 row, got {:?}", rows[1]);
        };
        assert_eq!(plain.pool.kind, "uniswap_v2");
        assert_eq!(plain.stable, None, "non-aerodrome V2 has no stable column");
        assert_eq!((plain.fee_token0, plain.fee_denominator), (3, 1000));
        // ordered by pools.id
        assert_eq!(rows[0].kind(), "aerodrome_v2");
        assert_eq!(rows[1].kind(), "uniswap_v2");
    }

    /// Seed an in-memory DB with one chain-1 V4 managed pool (non-hooked) so
    /// the V4 roster read has a graph to decode.
    fn seed_v4_db() -> DegenbotDb {
        let (db, state) = DegenbotDb::open_in_memory_for_writes().unwrap();
        assert!(matches!(state, SchemaState::FreshStandalone { .. }));
        let t0 = Address::new([0x11; 20]);
        let t1 = Address::new([0x22; 20]);
        let manager = Address::new([0xaa; 20]);
        let factory = Address::new([0x99; 20]);
        let state_view = Address::new([0x77; 20]);
        let hash = B256::from([0x11; 32]);
        {
            let conn = db.lock();
            conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
            conn.execute(
                "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) \
                 VALUES (1, 1, ?1, 'T0', 'T0', 18), (2, 1, ?2, 'T1', 'T1', 6)",
                rusqlite::params![t0.to_checksum(None), t1.to_checksum(None)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exchanges (id, chain_id, name, active, factory) \
                 VALUES (1, 1, 'uniswap_v4', 1, ?1)",
                [factory.to_checksum(None)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v4', ?2, 1)",
                rusqlite::params![manager.to_checksum(None), state_view.to_checksum(None)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO managed_pools (id, kind, manager_id) VALUES (7, 'uniswap_v4', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
                 currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
                 VALUES (7, ?1, ?2, 1, 2, 500, 500, 1000000, 10)",
                rusqlite::params![format!("{hash:#x}"), Address::ZERO.to_checksum(None)],
            )
            .unwrap();
        }
        db
    }

    /// The V4 roster read decodes the same row the full discovery read's V4
    /// half yields, chain-scoped.
    #[test]
    fn v4_roster_read_matches_the_v4_half_of_discovery() {
        let db = seed_v4_db();
        let roster = fetch_v4_discovery_rows_on_conn(&db.lock(), 1).unwrap();
        assert_eq!(roster.len(), 1, "one chain-1 V4 pool");
        let row = &roster[0];
        assert_eq!(row.managed_pool_id, 7);
        assert_eq!(row.pool_hash, B256::from([0x11; 32]));
        assert_eq!(row.hooks, Address::ZERO);
        assert_eq!(row.manager.address, Address::new([0xaa; 20]));
        assert_eq!(row.token0.address, Address::new([0x11; 20]));
        assert_eq!(row.token1.address, Address::new([0x22; 20]));
        assert_eq!(
            (row.fee_currency0, row.fee_currency1, row.fee_denominator),
            (500, 500, 1_000_000)
        );
        assert_eq!(row.tick_spacing, 10);

        // The roster is exactly the V4 subset of the full discovery read.
        let all = db.fetch_discovery_rows(1).unwrap();
        let v4: Vec<_> = all
            .into_iter()
            .filter_map(|r| match r {
                DiscoveryPoolRow::V4(v) => Some(v),
                _ => None,
            })
            .collect();
        assert_eq!(roster, v4);

        assert_eq!(
            fetch_v4_discovery_rows_on_conn(&db.lock(), 8453).unwrap(),
            []
        );
    }

    /// The connector roster's V3 read covers every manifest V3 species, in
    /// manifest order, chain-filtered, ascending `pools.id` within a species.
    /// A fork the manifest declares cannot be silently absent from the roster
    /// (the regression this read replaced: a hand-listed fork table went stale
    /// and Pancake/Sushi V3 pools were invisible descriptors).
    #[test]
    fn connector_v3_rows_cover_every_manifest_species_in_order() {
        let db = seed_v2_db();
        {
            let conn = db.lock();
            conn.execute_batch(
                "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
                   (3, '0x00000000000000000000000000000000000000a3', 1, 'sushiswap_v3', 1, 2, 1),
                   (4, '0x00000000000000000000000000000000000000a4', 1, 'uniswap_v3', 1, 2, 1),
                   (5, '0x00000000000000000000000000000000000000a5', 1, 'pancakeswap_v3', 1, 2, 1),
                   (6, '0x00000000000000000000000000000000000000a6', 8453, 'uniswap_v3', 1, 2, 1);
                 INSERT INTO uniswap_v3_pools
                   (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator)
                   VALUES (4, 60, 3000, 3000, 1000000), (6, 60, 3000, 3000, 1000000);
                 INSERT INTO sushiswap_v3_pools
                   (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator)
                   VALUES (3, 10, 500, 500, 1000000);
                 INSERT INTO pancakeswap_v3_pools
                   (pool_id, tick_spacing, fee_token0, fee_token1, fee_denominator)
                   VALUES (5, 1, 100, 100, 1000000);",
            )
            .unwrap();
        }

        let rows = fetch_connector_v3_rows_on_conn(&db.lock(), 1).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (row.kind.as_str(), row.pool_id))
                .collect::<Vec<_>>(),
            vec![
                ("uniswap_v3", 4),
                ("sushiswap_v3", 3),
                ("pancakeswap_v3", 5),
            ],
            "manifest order, chain-filtered, ascending id within a species"
        );
        assert_eq!(rows[0].fee_token0, 3000);
        assert_eq!(rows[0].tick_spacing, 60);
        assert_eq!(
            rows[0].address, "0x00000000000000000000000000000000000000a4",
            "the stored address string reaches the consumer unparsed"
        );
        assert!(
            fetch_connector_v3_rows_on_conn(&db.lock(), 999_999)
                .unwrap()
                .is_empty(),
            "the scan is chain-scoped"
        );
    }
}
