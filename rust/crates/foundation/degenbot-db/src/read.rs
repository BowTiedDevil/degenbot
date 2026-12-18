//! Low-level read fns — typed row lookups mirroring the `SQLAlchemy`
//! `DatabaseSnapshot` reader (the parity oracle). Each takes the
//! [`DegenbotDb`] handle, locks the [`Connection`], prepares a statement, and
//! decodes rows through each row type's inherent `from_row`.
//!
//! See `src/degenbot/uniswap/{v3,v4}_snapshot.py` `DatabaseSnapshot` for the
//! canonical query shapes.

use alloy::primitives::Address;

/// SQLite's compile-time ceiling on bound variables per statement (the modern default).
const SQLITE_MAX_VARIABLES: usize = 32_766;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::rows::decode::decode_address;
use crate::rows::{
    LfjPoolRow, LiquidityPoolRow, LiquidityPositionRow, ManagedPoolLiquidityPositionRow,
    PoolKindRow, V2PoolRow, V3PoolRow, V4PoolRow,
};
use crate::schema::table::{
    is_lfj_kind, is_v2_kind, is_v3_kind, is_v4_kind, v2_v3_subclass_table, EXCHANGES, LFJ_POOLS,
    MANAGED_POOLS, POOLS, POOL_MANAGERS,
};

/// Whether to filter per-pool cursor aggregates by V3 or V4 family name
/// (mirrors Python's `name.like('%!_v3'/'%!_v4')` — names ending in `_v3` or
/// `_v4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ExchangeFamily {
    /// Exchange names ending in `_v3` (`uniswap_v3`, `aerodrome_v3`, ...).
    V3,
    /// Exchange names ending in `_v4` (`uniswap_v4`, ...).
    V4,
}

impl ExchangeFamily {
    /// The SQL SUFFIX pattern, used with `ESCAPE '\'` so the `_` is treated as
    /// a literal underscore (the pattern is `%\_v3` / `%\_v4`).
    fn suffix(self) -> &'static str {
        match self {
            ExchangeFamily::V3 => "%\\_v3",
            ExchangeFamily::V4 => "%\\_v4",
        }
    }
}

/// One exchange family's per-pool cursor-derived snapshot anchor.
///
/// The three states are deliberately distinct: an absent family cannot anchor
/// or veto a seed, while a non-empty family with any pending/incomplete subject
/// makes the whole snapshot unproven (it must never be discarded as though the
/// family were absent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FamilyAnchor {
    /// No relevant managed subjects exist for this family on the chain.
    #[default]
    Empty,
    /// Every relevant subject is `ready` with complete snapshot/synced
    /// coordinates; carries the minimum `synced_through_block`.
    Proven(i64),
    /// The family has relevant subjects, but at least one is pending or lacks
    /// complete snapshot/synced evidence.
    Unproven,
}

impl FamilyAnchor {
    /// The proven coverage block, or `None` for `Empty`/`Unproven`.
    #[must_use]
    pub const fn proven_block(self) -> Option<i64> {
        match self {
            Self::Proven(block) => Some(block),
            Self::Empty | Self::Unproven => None,
        }
    }

    /// Whether this is the non-empty but unproven state.
    #[must_use]
    pub const fn is_unproven(self) -> bool {
        matches!(self, Self::Unproven)
    }
}

/// Both exchange families' per-pool cursor anchors, read in one transaction:
/// the coherent pair a snapshot-seed decision and the per-family clock door
/// spend. Each family is represented as [`FamilyAnchor`] so an absent family
/// is never conflated with a present-but-unproven family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExchangeClocks {
    /// The V3-family anchor.
    pub v3: FamilyAnchor,
    /// The V4-family anchor.
    pub v4: FamilyAnchor,
}

impl ExchangeClocks {
    /// The anchor of one family.
    #[must_use]
    pub const fn anchor(&self, family: ExchangeFamily) -> FamilyAnchor {
        match family {
            ExchangeFamily::V3 => self.v3,
            ExchangeFamily::V4 => self.v4,
        }
    }

    /// The newest proven stamp of one family, or `None` when that family is
    /// empty or unproven.
    #[must_use]
    pub const fn newest(&self, family: ExchangeFamily) -> Option<i64> {
        self.anchor(family).proven_block()
    }

    /// Whether every non-empty family is proven. When false, the snapshot seed
    /// is unusable and the held cut must not serve DB tick maps.
    #[must_use]
    pub const fn snapshot_proven(&self) -> bool {
        !self.v3.is_unproven() && !self.v4.is_unproven()
    }

    /// The snapshot seed block `S = min(proven V3, proven V4)` these clocks
    /// admit. An unproven non-empty family vetoes the seed: the result is
    /// `None` (a genuine chain-based cold start once the held cut's maps are
    /// bypassed), never the other family's seed.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when a proven stamp is negative (invalid DB state).
    pub fn seed_block(&self) -> Result<Option<u64>, DbError> {
        if !self.snapshot_proven() {
            return Ok(None);
        }
        let newest = match (self.v3.proven_block(), self.v4.proven_block()) {
            (Some(v3), Some(v4)) => Some(v3.min(v4)),
            (Some(v3), None) => Some(v3),
            (None, Some(v4)) => Some(v4),
            (None, None) => None,
        };
        newest
            .map(|block| {
                u64::try_from(block).map_err(|_| DbError::Decode("negative block number".into()))
            })
            .transpose()
    }
}

/// One active exchange's derived resume state from the shared subject union
/// (registered `pools` plus managed V4 pools via their managers), so
/// diagnostics report truthful counts and the sticky coverage floor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeResumeState {
    /// The `exchanges.name` slug.
    pub name: String,
    /// Registered pool subjects for this exchange.
    pub total: u64,
    /// Subjects whose cursor is `ready`.
    pub ready: u64,
    /// Subjects not yet `ready` (`total - ready`), including cursor-less
    /// subjects.
    pub incomplete: u64,
    /// Registered subjects with no `pool_sync_cursors` row.
    pub missing_cursor: u64,
    /// Minimum `synced_through_block` matching
    /// `exchange_sync_status.liquidity_coverage_floor`: `None` when any
    /// registered subject is not live or lacks coverage (sticky unknown floor).
    pub min_synced_through: Option<i64>,
    /// Maximum `synced_through_block` over ready subjects, when any exists.
    pub max_synced_through: Option<i64>,
}

/// One chain-scoped pool family the backrun arm cannot type: the on-chain
/// address a frame would touch and the DB `kind` discriminator.
///
/// A unified `pools` row's address is the pool contract; a `managed_pools`
/// row's address is the pool MANAGER (`pool_managers.address`, joined via
/// `manager_id`) — that is the account a frame touches for a managed family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedPoolAddress {
    pub address: Address,
    pub kind: String,
}

/// Structural fingerprint of the discovery graph for one chain.
///
/// The first pair describes the unified V2/V3 `pools` table and the second
/// pair describes `managed_pools` scoped through its pool manager's chain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphEdition {
    pub v2v3_count: i64,
    pub v2v3_max_id: i64,
    pub v4_count: i64,
    pub v4_max_id: i64,
}

/// Which independent pool-id counter a [`DegenbotDb::fetch_pool_kind`]
/// lookup addresses: the unified `pools.id` table for V2/V3/LFJ rows, or the
/// polymorphic `managed_pools.id` counter for V4. The two counters can hold
/// the same integer for different pools, so callers spell the space and a
/// kind/space mismatch is a typed decode refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolRowId {
    /// A `pools.id` row (V2/V3/LFJ subclass tables join `pool_id` to it).
    Pools(i64),
    /// A `managed_pools.id` row (the V4 `managed_pool_id` key).
    Managed(i64),
}

impl PoolRowId {
    fn pools_id(self, kind: &str) -> Result<i64, DbError> {
        match self {
            Self::Pools(id) => Ok(id),
            Self::Managed(id) => Err(DbError::Decode(format!(
                "pool kind {kind:?} addresses pools.id, not managed_pools.id {id}"
            ))),
        }
    }

    fn managed_pool_id(self, kind: &str) -> Result<i64, DbError> {
        match self {
            Self::Managed(id) => Ok(id),
            Self::Pools(id) => Err(DbError::Decode(format!(
                "pool kind {kind:?} addresses managed_pools.id, not pools.id {id}"
            ))),
        }
    }
}

impl DegenbotDb {
    /// `SELECT * FROM erc20_tokens WHERE address=? AND chain=?`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_token_by_address(
        &self,
        address: Address,
        chain: i64,
    ) -> Result<Option<crate::rows::Erc20TokenRow>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, chain, address, name, symbol, decimals \
             FROM erc20_tokens WHERE address = ?1 AND chain = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![address.to_checksum(None), chain])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::Erc20TokenRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// `SELECT id, chain, address, name, symbol, decimals FROM erc20_tokens WHERE id = ?`.
    ///
    /// The FK-id companion to [`Self::fetch_token_by_address`] The pool
    /// builders hydrate `pool.token0` / `pool.token1` ORM relationships by their
    /// FK id columns (`token0_id` / `token1_id`); this is the single-table read
    /// that replaces the `SQLAlchemy` lazy-load.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_token_by_id(
        &self,
        token_id: i64,
    ) -> Result<Option<crate::rows::Erc20TokenRow>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, chain, address, name, symbol, decimals \
             FROM erc20_tokens WHERE id = ?1",
        )?;
        let mut rows = stmt.query(rusqlite::params![token_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::Erc20TokenRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// `SELECT id, chain_id, name, active, factory, deployer FROM exchanges WHERE id = ?`.
    ///
    /// The pool builders hydrate the `pool.exchange` ORM relationship by
    /// its FK id column (`exchange_id`); this read replaces the `SQLAlchemy`
    /// lazy-load. `factory` / `deployer` are the fields the builders read
    /// (`exchange.factory`, `exchange.deployer`).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_exchange(
        &self,
        exchange_id: i64,
    ) -> Result<Option<crate::rows::ExchangeRow>, DbError> {
        let conn = self.lock();
        Self::fetch_exchange_on_conn(&conn, exchange_id)
    }

    /// The single-transaction-bound variant of [`Self::fetch_exchange`], for a
    /// read session's one transaction.
    ///
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_exchange_on_conn(
        conn: &rusqlite::Connection,
        exchange_id: i64,
    ) -> Result<Option<crate::rows::ExchangeRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, chain_id, name, active, factory, deployer \
             FROM exchanges WHERE id = ?1",
        )?;
        let mut rows = stmt.query(rusqlite::params![exchange_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::ExchangeRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// `SELECT id, chain_id, name, active, factory, deployer FROM exchanges WHERE chain_id = ? AND name = ?`.
    ///
    /// The by-name companion to [`Self::fetch_exchange`] (the `(chain_id,
    /// name)` lookup the `cli/exchange.py` `activate`/`deactivate` commands
    /// use). The exchange CLI shells now resolve by name + then flip `active`
    /// via [`crate::ExchangeConfigWriter::deactivate_named`]; this read is the
    /// resolution step a name-keyed command starts from.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_exchange_by_name(
        &self,
        chain_id: i64,
        name: &str,
    ) -> Result<Option<crate::rows::ExchangeRow>, DbError> {
        let conn = self.lock();
        Self::fetch_exchange_by_name_on_conn(&conn, chain_id, name)
    }

    /// The single-transaction-bound variant of
    /// [`Self::fetch_exchange_by_name`], for a read session's one transaction.
    ///
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_exchange_by_name_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
        name: &str,
    ) -> Result<Option<crate::rows::ExchangeRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, chain_id, name, active, factory, deployer \
             FROM exchanges WHERE chain_id = ?1 AND name = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![chain_id, name])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::ExchangeRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// `SELECT id, address, chain, kind, state_view, exchange_id FROM pool_managers WHERE address = ? AND chain = ?`.
    ///
    /// The V4 builder resolves its `pool_manager` row by `(address,
    /// chain)` to obtain the `id` (for the V4 pool join) + the `state_view`
    /// contract address. Replaces the `SQLAlchemy`
    /// `session.scalar(select(PoolManagerTable).where(...))` read.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_pool_manager(
        &self,
        address: Address,
        chain: i64,
    ) -> Result<Option<crate::rows::PoolManagerRow>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, address, chain, kind, state_view, exchange_id \
             FROM pool_managers WHERE address = ?1 AND chain = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![address.to_checksum(None), chain])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::PoolManagerRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// `SELECT <V4 subclass cols> FROM uniswap_v4_pools WHERE pool_hash = ?`.
    ///
    /// The V4 builder resolves its pool row by the `pool_hash`
    /// (`bytes32,` 0x-prefixed lowercase-hex unique key). Returns the V4 subclass
    /// row (`managed_pool_id` / `hooks` / currencies / fees / `tick_spacing` /
    /// liquidity-update marker) — the same shape as [`Self::fetch_pool_kind`]
    /// for `kind = "uniswap_v4"`, keyed by `pool_hash` instead of the numeric id.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_v4_pool_by_pool_hash(
        &self,
        pool_hash_hex: &str,
    ) -> Result<Option<crate::rows::V4PoolRow>, DbError> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {} FROM uniswap_v4_pools WHERE pool_hash = ?1",
            crate::rows::pool::V4PoolRow::SELECT_V4
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params![pool_hash_hex])?;
        match rows.next()? {
            Some(row) => Ok(Some(crate::rows::V4PoolRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// `SELECT * FROM pools WHERE address=? AND chain=?`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_pool_by_address(
        &self,
        address: Address,
        chain: i64,
    ) -> Result<Option<LiquidityPoolRow>, DbError> {
        let conn = self.lock();
        Self::fetch_pool_by_address_on_conn(&conn, address, chain)
    }

    /// The single-transaction-bound variant of [`Self::fetch_pool_by_address`]
    /// the chunk loop's per-pool in-scope lookup (read the pool
    /// row to resolve its `exchange_id` for the in-scope filter, on the chunk's
    /// single owned connection so the read + the apply share one transaction).
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_pool_by_address_on_conn(
        conn: &rusqlite::Connection,
        address: Address,
        chain: i64,
    ) -> Result<Option<LiquidityPoolRow>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, address, chain, kind, token0_id, token1_id, exchange_id \
             FROM pools WHERE address = ?1 AND chain = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![address.to_checksum(None), chain])?;
        match rows.next()? {
            Some(row) => Ok(Some(LiquidityPoolRow::from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Every pool row on `chain` whose address is one of `addresses`, as
    /// `(address, exchange_id)` pairs.
    ///
    /// The staged-state gate asks this once per chunk: a creation whose row already exists is
    /// a row the exchange's completeness marker does not claim, so the chunk's base upsert
    /// would insert it a second time and fail on `(address, chain)`'s uniqueness. The address
    /// list is batched under SQLite's variable limit, so ordinary chunk widths cost one
    /// statement and never one statement per pool.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure and [`DbError::Decode`] on a stored
    /// address no `address` column can hold.
    pub(crate) fn fetch_pool_owners_on_conn(
        conn: &rusqlite::Connection,
        chain: i64,
        addresses: &[Address],
    ) -> Result<Vec<(Address, i64)>, DbError> {
        let mut found = Vec::new();
        for chunk in addresses.chunks(SQLITE_MAX_VARIABLES - 1) {
            let placeholders = (2..=chunk.len() + 1)
                .map(|index| format!("?{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = conn.prepare(&format!(
                "SELECT address, exchange_id FROM pools WHERE chain = ?1 AND address IN ({placeholders})"
            ))?;
            let mut values = Vec::with_capacity(chunk.len() + 1);
            values.push(rusqlite::types::Value::Integer(chain));
            values.extend(
                chunk
                    .iter()
                    .map(|address| rusqlite::types::Value::Text(address.to_checksum(None))),
            );
            let mut rows = stmt.query(rusqlite::params_from_iter(values.iter()))?;
            while let Some(row) = rows.next()? {
                let stored: String = row.get(0)?;
                found.push((decode_address(&stored)?, row.get(1)?));
            }
        }
        Ok(found)
    }

    /// The `(token0, token1)` pair a pool row on `chain` was created with, read
    /// through its token rows, or `None` when no pool row sits at `address`.
    ///
    /// The bootstrap's dynamic-pool re-read validates the freshly derived identity
    /// against this stored pair before it may refresh the pool's fee columns: a pool
    /// whose on-chain truth changed fields under the same address is refused, never
    /// silently re-pointed.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure and [`DbError::Decode`] on a
    /// stored token address no `address` column can hold.
    pub(crate) fn fetch_pool_tokens_on_conn(
        conn: &rusqlite::Connection,
        address: Address,
        chain: i64,
    ) -> Result<Option<(Address, Address)>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT t0.address, t1.address \
             FROM pools p \
             JOIN erc20_tokens t0 ON t0.id = p.token0_id \
             JOIN erc20_tokens t1 ON t1.id = p.token1_id \
             WHERE p.address = ?1 AND p.chain = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![address.to_checksum(None), chain])?;
        match rows.next()? {
            Some(row) => Ok(Some((
                decode_address(&row.get::<_, String>(0)?)?,
                decode_address(&row.get::<_, String>(1)?)?,
            ))),
            None => Ok(None),
        }
    }

    /// Join the per-DEX subclass row for a `kind` discriminator + its typed
    /// row id.
    ///
    /// For V2/V3 families the id is `pools.id`; for V4 it is
    /// `managed_pools.id` (the `uniswap_v4_pools.managed_pool_id`
    /// polymorphic key). The two counters are independent, so the id's space
    /// is carried in [`PoolRowId`] and a kind/space mismatch is refused
    /// instead of querying another pool's row.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure, [`DbError::Decode`] on
    /// a malformed column, or [`DbError::Decode`] when the id space does not
    /// match the kind.
    pub fn fetch_pool_kind(
        &self,
        kind: &str,
        row_id: PoolRowId,
    ) -> Result<Option<PoolKindRow>, DbError> {
        let conn = self.lock();
        if is_lfj_kind(kind) {
            let pool_id = row_id.pools_id(kind)?;
            // A declared-but-unsupported LFJ binned pair (D8): typed so the
            // persisted identity is reachable; no tier admits it.
            let sql = format!(
                "SELECT {} FROM {} WHERE pool_id = ?1",
                LfjPoolRow::SELECT_LFJ,
                LFJ_POOLS
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params![pool_id])?;
            if let Some(row) = rows.next()? {
                return Ok(Some(PoolKindRow::Lfj(LfjPoolRow::from_row(row)?)));
            }
            Ok(None)
        } else if let Some(sub) = v2_v3_subclass_table(kind) {
            let pool_id = row_id.pools_id(kind)?;
            // V2/V3 subclass table joins on pool_id.
            if kind == "aerodrome_v2" {
                // the only V2 subclass with a `stable` column
                let sql = format!(
                    "SELECT {} FROM {} WHERE pool_id = ?1",
                    crate::rows::pool::SELECT_V2_AERODROME,
                    sub
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params![pool_id])?;
                if let Some(row) = rows.next()? {
                    return Ok(Some(PoolKindRow::V2(V2PoolRow::from_row_with_stable(row)?)));
                }
            } else if crate::schema::table::is_v2_kind(kind) {
                let sql = format!(
                    "SELECT {} FROM {} WHERE pool_id = ?1",
                    V2PoolRow::SELECT_V2,
                    sub
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params![pool_id])?;
                if let Some(row) = rows.next()? {
                    return Ok(Some(PoolKindRow::V2(V2PoolRow::from_row(row)?)));
                }
            } else {
                // V3 family
                let sql = format!(
                    "SELECT {} FROM {} WHERE pool_id = ?1",
                    V3PoolRow::SELECT_V3,
                    sub
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params![pool_id])?;
                if let Some(row) = rows.next()? {
                    return Ok(Some(PoolKindRow::V3(V3PoolRow::from_row(row)?)));
                }
            }
            Ok(None)
        } else if is_v4_kind(kind) {
            let managed_pool_id = row_id.managed_pool_id(kind)?;
            let sql = format!(
                "SELECT {} FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
                V4PoolRow::SELECT_V4
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params![managed_pool_id])?;
            if let Some(row) = rows.next()? {
                return Ok(Some(PoolKindRow::V4(V4PoolRow::from_row(row)?)));
            }
            Ok(None)
        } else {
            Err(DbError::Decode(format!("unrecognized pool kind: {kind:?}")))
        }
    }

    /// All `pools` rows for a chain.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_pools_for_chain(&self, chain: i64) -> Result<Vec<LiquidityPoolRow>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, address, chain, kind, token0_id, token1_id, exchange_id \
             FROM pools WHERE chain = ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![chain], |r| {
            LiquidityPoolRow::from_row(r).map_err(rusqlite::Error::from)
        })?;
        Ok(rows.collect::<Result<Vec<_>, rusqlite::Error>>()?)
    }

    /// The conservative family coverage anchor for `chain` + `family`, derived
    /// from per-pool cursors over that family's relevant managed subjects.
    /// Returns `None` when the family has no managed subjects or any subject
    /// is not `ready` with complete snapshot/coverage evidence; otherwise the
    /// minimum `synced_through_block`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on
    /// a malformed/negative block value.
    pub fn fetch_newest_update_block(
        &self,
        chain: i64,
        family: ExchangeFamily,
    ) -> Result<Option<i64>, DbError> {
        let conn = self.lock();
        fetch_newest_update_block_on_conn(&conn, chain, family)
    }

    /// The full three-state family anchor for `chain` + `family`: [`FamilyAnchor::Empty`]
    /// when no relevant subjects exist, [`FamilyAnchor::Proven`] with the
    /// minimum ready `synced_through_block` when every subject is complete, or
    /// [`FamilyAnchor::Unproven`] when any subject is pending/incomplete.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on
    /// a negative block value.
    pub fn fetch_family_anchor(
        &self,
        chain: i64,
        family: ExchangeFamily,
    ) -> Result<FamilyAnchor, DbError> {
        let conn = self.lock();
        family_anchor_on_conn(&conn, chain, family)
    }

    /// All `liquidity_positions` for a V3 pool (ordered by tick).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_liquidity_positions(
        &self,
        pool_id: i64,
    ) -> Result<Vec<LiquidityPositionRow>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, pool_id, tick, liquidity_net, liquidity_gross \
             FROM liquidity_positions WHERE pool_id = ?1 ORDER BY tick",
        )?;
        let rows = stmt.query_map(rusqlite::params![pool_id], |r| {
            LiquidityPositionRow::from_row(r).map_err(rusqlite::Error::from)
        })?;
        Ok(rows.collect::<Result<Vec<_>, rusqlite::Error>>()?)
    }

    /// All `managed_pool_liquidity_positions` for a V4 managed pool (by tick).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_managed_liquidity_positions(
        &self,
        managed_pool_id: i64,
    ) -> Result<Vec<ManagedPoolLiquidityPositionRow>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, managed_pool_id, tick, liquidity_net, liquidity_gross \
             FROM managed_pool_liquidity_positions WHERE managed_pool_id = ?1 ORDER BY tick",
        )?;
        let rows = stmt.query_map(rusqlite::params![managed_pool_id], |r| {
            ManagedPoolLiquidityPositionRow::from_row(r).map_err(rusqlite::Error::from)
        })?;
        Ok(rows.collect::<Result<Vec<_>, rusqlite::Error>>()?)
    }

    /// `SELECT id, chain_id, name, active, factory, deployer
    /// FROM exchanges WHERE chain_id = ? AND active = 1 ORDER BY id`.
    ///
    /// The pool-updater chunk loop's run-start discovery read: every active
    /// exchange row for a
    /// chain, ordered by `id` for deterministic dispatch order. The
    /// chunk-loop crate (`degenbot-pool-updater`) joins these rows with the
    /// static event-config map (family, event-topic, fee denominator) to build
    /// typed `ExchangeSpec`s via its `load_active_exchange_specs` — the join
    /// lives there, not here, because the family/event-topic resolution is a
    /// chunk-loop concern (the DB crate owns the row; the chunk-loop crate
    /// owns the resolved spec).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`]
    /// on a malformed column.
    pub fn fetch_active_exchanges_by_chain(
        &self,
        chain_id: i64,
    ) -> Result<Vec<crate::rows::ExchangeRow>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, chain_id, name, active, factory, deployer \
             FROM exchanges WHERE chain_id = ?1 AND active = 1 ORDER BY id",
        )?;
        let rows = stmt.query_map(rusqlite::params![chain_id], |row| {
            crate::rows::ExchangeRow::from_row(row).map_err(rusqlite::Error::from)
        })?;
        Ok(rows.collect::<Result<Vec<_>, rusqlite::Error>>()?)
    }

    /// Every chain id that has at least one active exchange, ascending.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub fn fetch_active_exchange_chain_ids(&self) -> Result<Vec<i64>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT chain_id FROM exchanges WHERE active = 1 ORDER BY chain_id",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, rusqlite::Error>>()?)
    }

    /// The chain's active exchanges' derived resume states, read inside the
    /// caller's own transaction from the same subject union and sticky-floor
    /// view every report uses.
    ///
    /// The operator-facing resume snapshot a failed pool run leaves: each active
    /// exchange's registered subject counts (including cursor-less subjects),
    /// the sticky coverage floor matching
    /// `exchange_sync_status.liquidity_coverage_floor`, and the ready-subject
    /// maximum, ordered by name so a report reads deterministically. An exchange
    /// with no registered subjects answers zero totals rather than being skipped.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`]
    /// on a malformed column.
    pub(crate) fn fetch_exchange_resume_states_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
    ) -> Result<Vec<ExchangeResumeState>, DbError> {
        let sql = format!(
            "WITH subjects AS ({}) \
             SELECT e.name, v.total_pools, v.ready_pools, v.incomplete_pools, \
                    v.missing_cursor_pools, v.liquidity_coverage_floor, \
                    (SELECT MAX(c.synced_through_block) \
                       FROM subjects s \
                       JOIN pool_sync_cursors c \
                         ON c.subject_kind = s.subject_kind \
                        AND c.subject_id = s.subject_id \
                        AND c.exchange_id = s.exchange_id \
                      WHERE s.exchange_id = e.id AND c.state = 'ready' \
                        AND c.synced_through_block IS NOT NULL) \
             FROM exchanges e \
             JOIN exchange_sync_status v ON v.exchange_id = e.id \
             WHERE e.chain_id = ?1 AND e.active = 1 \
             ORDER BY e.name",
            crate::sync::pool_sync::SUBJECT_UNION_SQL
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params![chain_id], |row| {
            let total: i64 = row.get(1)?;
            let ready: i64 = row.get(2)?;
            let incomplete: i64 = row.get(3)?;
            let missing_cursor: i64 = row.get(4)?;
            let min_synced_through: Option<i64> = row.get(5)?;
            let max_synced_through: Option<i64> = row.get(6)?;
            for value in [
                Some(total),
                Some(ready),
                Some(incomplete),
                Some(missing_cursor),
                min_synced_through,
                max_synced_through,
            ]
            .into_iter()
            .flatten()
            {
                if value < 0 {
                    return Err(rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Integer,
                        Box::new(DbError::Decode(format!(
                            "negative derived resume value {value}"
                        ))),
                    ));
                }
            }
            let count = |value: i64, name: &str| -> Result<u64, rusqlite::Error> {
                u64::try_from(value).map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Integer,
                        Box::new(DbError::Decode(format!("{name} {value} is not a count"))),
                    )
                })
            };
            Ok(ExchangeResumeState {
                name: row.get(0)?,
                total: count(total, "total")?,
                ready: count(ready, "ready")?,
                incomplete: count(incomplete, "incomplete")?,
                missing_cursor: count(missing_cursor, "missing cursor")?,
                min_synced_through,
                max_synced_through,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, rusqlite::Error>>()?)
    }

    /// Return the structural discovery-graph fingerprint for `chain_id`.
    ///
    /// This is the Rust-owned equivalent of the runner's two count/max
    /// probes. The unified `pools` table is not filtered by `kind`, and the
    /// managed-pool table is scoped through `pool_managers.chain`, preserving
    /// the Python query's behavior for future or malformed family strings.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] when either aggregate query fails.
    pub fn fetch_graph_edition(&self, chain_id: i64) -> Result<GraphEdition, DbError> {
        let conn = self.lock();
        Self::fetch_graph_edition_on_conn(&conn, chain_id)
    }

    /// The single-transaction-bound variant of [`Self::fetch_graph_edition`],
    /// for a read session's one transaction.
    ///
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_graph_edition_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
    ) -> Result<GraphEdition, DbError> {
        let (v2v3_count, v2v3_max_id) = conn.query_row(
            &format!("SELECT count(*), COALESCE(max(id), 0) FROM {POOLS} WHERE chain = ?1"),
            rusqlite::params![chain_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (v4_count, v4_max_id) = conn.query_row(
            &format!(
                "SELECT count(*), COALESCE(max({MANAGED_POOLS}.id), 0) \
                 FROM {MANAGED_POOLS} \
                 JOIN {POOL_MANAGERS} ON {POOL_MANAGERS}.id = {MANAGED_POOLS}.manager_id \
                 WHERE {POOL_MANAGERS}.chain = ?1"
            ),
            rusqlite::params![chain_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        Ok(GraphEdition {
            v2v3_count,
            v2v3_max_id,
            v4_count,
            v4_max_id,
        })
    }
}

/// Every chain-scoped pool row whose family the backrun descriptor seam cannot
/// type, as `(touched address, kind)`, read from a borrowed connection.
///
/// Two scans: the unified `pools` table (address = the pool contract) and the
/// `managed_pools` polymorphic base joined to `pool_managers` (address = the
/// pool MANAGER, the account a frame touches for a managed family). A row whose
/// `kind` is V2/V3-family or `uniswap_v4` is a supported family and does not
/// appear.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// malformed address column.
pub(crate) fn fetch_unsupported_pool_addresses_on_conn(
    conn: &rusqlite::Connection,
    chain_id: i64,
) -> Result<Vec<UnsupportedPoolAddress>, DbError> {
    let mut out = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT address, kind FROM {POOLS} WHERE chain = ?1"
        ))?;
        let mut rows = stmt.query(rusqlite::params![chain_id])?;
        while let Some(row) = rows.next()? {
            let address: String = row.get(0)?;
            let kind: String = row.get(1)?;
            if is_v2_kind(&kind) || is_v3_kind(&kind) {
                continue;
            }
            out.push(UnsupportedPoolAddress {
                address: decode_address(&address)?,
                kind,
            });
        }
    }
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT m.address, mp.kind FROM {MANAGED_POOLS} mp \
             JOIN {POOL_MANAGERS} m ON m.id = mp.manager_id WHERE m.chain = ?1"
        ))?;
        let mut rows = stmt.query(rusqlite::params![chain_id])?;
        while let Some(row) = rows.next()? {
            let address: String = row.get(0)?;
            let kind: String = row.get(1)?;
            if is_v4_kind(&kind) {
                continue;
            }
            out.push(UnsupportedPoolAddress {
                address: decode_address(&address)?,
                kind,
            });
        }
    }
    Ok(out)
}

/// The truthful family anchor for `chain` + `family`, reading
/// `pool_sync_cursors` over the family's relevant managed subjects (never the
/// legacy exchange marker): `Empty` when there are no subjects, `Proven(block)`
/// when every subject is `ready` with complete snapshot/synced evidence, and
/// `Unproven` otherwise.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// negative block value.
pub(crate) fn family_anchor_on_conn(
    conn: &rusqlite::Connection,
    chain: i64,
    family: ExchangeFamily,
) -> Result<FamilyAnchor, DbError> {
    let sql = match family {
        ExchangeFamily::V3 => format!(
            "SELECT COUNT(*), \
                    COALESCE(SUM(CASE WHEN c.state = 'ready' \
                                      AND c.snapshot_block IS NOT NULL \
                                      AND c.snapshot_hash IS NOT NULL \
                                      AND c.synced_through_block IS NOT NULL \
                                      AND c.synced_through_hash IS NOT NULL \
                                      AND c.synced_through_block >= c.snapshot_block \
                                 THEN 1 ELSE 0 END), 0), \
                    MIN(CASE WHEN c.state = 'ready' \
                              AND c.snapshot_block IS NOT NULL \
                              AND c.snapshot_hash IS NOT NULL \
                              AND c.synced_through_block IS NOT NULL \
                              AND c.synced_through_hash IS NOT NULL \
                              AND c.synced_through_block >= c.snapshot_block \
                         THEN c.synced_through_block ELSE NULL END) \
             FROM {POOLS} p \
             JOIN {EXCHANGES} e ON e.id = p.exchange_id \
             LEFT JOIN pool_sync_cursors c \
               ON c.subject_kind = 'pool' AND c.subject_id = p.id \
              AND c.exchange_id = e.id \
             WHERE e.chain_id = ?1 AND e.name LIKE ?2 ESCAPE '\\' \
               AND p.kind IN ('uniswap_v3', 'sushiswap_v3', 'pancakeswap_v3', 'aerodrome_v3')"
        ),
        ExchangeFamily::V4 => format!(
            "SELECT COUNT(*), \
                    COALESCE(SUM(CASE WHEN c.state = 'ready' \
                                      AND c.snapshot_block IS NOT NULL \
                                      AND c.snapshot_hash IS NOT NULL \
                                      AND c.synced_through_block IS NOT NULL \
                                      AND c.synced_through_hash IS NOT NULL \
                                      AND c.synced_through_block >= c.snapshot_block \
                                 THEN 1 ELSE 0 END), 0), \
                    MIN(CASE WHEN c.state = 'ready' \
                              AND c.snapshot_block IS NOT NULL \
                              AND c.snapshot_hash IS NOT NULL \
                              AND c.synced_through_block IS NOT NULL \
                              AND c.synced_through_hash IS NOT NULL \
                              AND c.synced_through_block >= c.snapshot_block \
                         THEN c.synced_through_block ELSE NULL END) \
             FROM {MANAGED_POOLS} mp \
             JOIN {POOL_MANAGERS} pm ON pm.id = mp.manager_id \
             JOIN {EXCHANGES} e ON e.id = pm.exchange_id \
             LEFT JOIN pool_sync_cursors c \
               ON c.subject_kind = 'managed_pool' AND c.subject_id = mp.id \
              AND c.exchange_id = e.id \
             WHERE e.chain_id = ?1 AND e.name LIKE ?2 ESCAPE '\\' \
               AND mp.kind = 'uniswap_v4'"
        ),
    };
    let mut stmt = conn.prepare(&sql)?;
    let (total, covered, min): (i64, i64, Option<i64>) = stmt
        .query_row(rusqlite::params![chain, family.suffix()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if total == 0 {
        return Ok(FamilyAnchor::Empty);
    }
    if covered != total {
        return Ok(FamilyAnchor::Unproven);
    }
    match min {
        Some(block) if block >= 0 => Ok(FamilyAnchor::Proven(block)),
        Some(block) => Err(DbError::Decode(format!(
            "negative derived block number {block}"
        ))),
        None => Ok(FamilyAnchor::Unproven),
    }
}

/// The `Option`-shaped legacy view of [`family_anchor_on_conn`]: `Some` only
/// for a proven family, `None` for empty or unproven. Seed composition uses
/// the three-state anchors so it can veto an unproven family.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// negative block value.
pub(crate) fn fetch_newest_update_block_on_conn(
    conn: &rusqlite::Connection,
    chain: i64,
    family: ExchangeFamily,
) -> Result<Option<i64>, DbError> {
    Ok(family_anchor_on_conn(conn, chain, family)?.proven_block())
}

/// Both exchange families' cursor anchors, read from one connection in one
/// transaction — the coherent pair a snapshot-seed decision spends, so a caller
/// cannot pair a V3 anchor from one cut with a V4 anchor from another.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// negative block value.
pub(crate) fn exchange_clocks_on_conn(
    conn: &rusqlite::Connection,
    chain: i64,
) -> Result<ExchangeClocks, DbError> {
    Ok(ExchangeClocks {
        v3: family_anchor_on_conn(conn, chain, ExchangeFamily::V3)?,
        v4: family_anchor_on_conn(conn, chain, ExchangeFamily::V4)?,
    })
}

/// Every `erc20_tokens` row for `chain_id`, ordered by `id` — the token
/// catalog's row body, taking a borrowed `&Connection` so a held read
/// transaction and a freshly-locked handle run the same statement.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// malformed address column.
pub(crate) fn fetch_tokens_for_chain_on_conn(
    conn: &rusqlite::Connection,
    chain_id: i64,
) -> Result<Vec<crate::rows::Erc20TokenRow>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, chain, address, name, symbol, decimals \
         FROM erc20_tokens WHERE chain = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map(rusqlite::params![chain_id], |row| {
        crate::rows::Erc20TokenRow::from_row(row).map_err(rusqlite::Error::from)
    })?;
    Ok(rows.collect::<Result<Vec<_>, rusqlite::Error>>()?)
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fixture::FixtureDb;
    use crate::migrate::SchemaState;
    use alloy::primitives::address;

    /// A fresh in-memory **write-capable** fixture (mirrors the `discovery` test
    /// helper — the fixture lane's exchange primitives need the writable
    /// handle).
    fn write_db() -> FixtureDb {
        let (db, state) = FixtureDb::open_in_memory_for_writes().unwrap();
        assert!(matches!(state, SchemaState::FreshStandalone { .. }));
        db
    }

    #[test]
    fn fetch_active_exchanges_by_chain_returns_only_active_rows_for_chain() {
        let db = write_db();
        let v2_factory = address!("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
        let v3_factory = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");

        let v2 = db
            .upsert_exchange(1, "uniswap_v2", v2_factory, None)
            .unwrap();
        let v3 = db
            .upsert_exchange(1, "uniswap_v3", v3_factory, None)
            .unwrap();
        // A second-chain exchange — must NOT appear in the chain=1 result.
        let _other = db
            .upsert_exchange(8453, "uniswap_v3", v3_factory, None)
            .unwrap();

        // Initially both chain-1 exchanges are inactive → empty.
        let empty = db.fetch_active_exchanges_by_chain(1).unwrap();
        assert!(empty.is_empty(), "no exchanges are active yet");

        // Activate only the V3 one.
        db.set_exchange_active(v3.id, true).unwrap();

        let only_v3 = db.fetch_active_exchanges_by_chain(1).unwrap();
        assert_eq!(only_v3.len(), 1);
        assert_eq!(only_v3[0].id, v3.id);
        assert_eq!(only_v3[0].name, "uniswap_v3");
        assert_eq!(only_v3[0].factory, v3_factory);
        assert!(only_v3[0].active);

        // Activate the V2 one too — result ordered by id (V2 inserted first).
        db.set_exchange_active(v2.id, true).unwrap();
        let both = db.fetch_active_exchanges_by_chain(1).unwrap();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].id, v2.id, "ordered by id — v2 first");
        assert_eq!(both[1].id, v3.id);
    }

    #[test]
    fn fetch_graph_edition_is_empty_and_chain_scoped() {
        let db = write_db();
        assert_eq!(db.fetch_graph_edition(1).unwrap(), GraphEdition::default());

        let pool_1 = Address::new([0x11; 20]).to_checksum(None);
        let pool_2 = Address::new([0x12; 20]).to_checksum(None);
        let manager = Address::new([0x21; 20]).to_checksum(None);
        let other_pool = Address::new([0x13; 20]).to_checksum(None);
        let other_manager = Address::new([0x22; 20]).to_checksum(None);
        {
            let conn = db.lock();
            conn.execute_batch(&format!(
                "INSERT INTO erc20_tokens (id, chain, address) VALUES
                   (1, 1, '{pool_1}'), (2, 1, '{pool_2}');
                 INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
                   (1, 1, 'chain-one', 1, '{manager}'),
                   (2, 10, 'chain-ten', 1, '{other_manager}');
                 INSERT INTO pools
                   (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
                   (2, '{pool_1}', 1, 'uniswap_v2', 1, 2, 1),
                   (7, '{pool_2}', 1, 'uniswap_v3', 1, 2, 1),
                   (100, '{other_pool}', 10, 'uniswap_v2', 1, 2, 2);
                 INSERT INTO pool_managers
                   (id, address, chain, kind, exchange_id) VALUES
                   (20, '{manager}', 1, 'uniswap_v4', 1),
                   (21, '{other_manager}', 10, 'uniswap_v4', 2);
                 INSERT INTO managed_pools (id, kind, manager_id) VALUES
                   (4, 'uniswap_v4', 20), (9, 'uniswap_v4', 20),
                   (100, 'uniswap_v4', 21);"
            ))
            .unwrap();
        }

        assert_eq!(
            db.fetch_graph_edition(1).unwrap(),
            GraphEdition {
                v2v3_count: 2,
                v2v3_max_id: 7,
                v4_count: 2,
                v4_max_id: 9,
            }
        );
        assert_eq!(
            db.fetch_graph_edition(10).unwrap(),
            GraphEdition {
                v2v3_count: 1,
                v2v3_max_id: 100,
                v4_count: 1,
                v4_max_id: 100,
            }
        );
        assert_eq!(
            db.fetch_graph_edition(999).unwrap(),
            GraphEdition::default()
        );
    }

    #[test]
    fn fetch_graph_edition_counts_foreign_kinds_like_python_probe() {
        let db = write_db();
        let token_1 = Address::new([0x11; 20]).to_checksum(None);
        let token_2 = Address::new([0x13; 20]).to_checksum(None);
        let pool = Address::new([0x12; 20]).to_checksum(None);
        let manager = Address::new([0x21; 20]).to_checksum(None);
        {
            let conn = db.lock();
            conn.execute_batch(&format!(
                "INSERT INTO erc20_tokens (id, chain, address)
                   VALUES (1, 1, '{token_1}'), (2, 1, '{token_2}');
                 INSERT INTO exchanges (id, chain_id, name, active, factory)
                   VALUES (1, 1, 'future', 1, '{manager}');
                 INSERT INTO pool_managers (id, address, chain, kind, exchange_id)
                   VALUES (1, '{manager}', 1, 'future_managed', 1);
                 INSERT INTO pools
                   (id, address, chain, kind, token0_id, token1_id, exchange_id)
                   VALUES (8, '{pool}', 1, 'future_unified', 1, 2, 1);
                 INSERT INTO managed_pools (id, kind, manager_id)
                   VALUES (9, 'future_managed', 1);"
            ))
            .unwrap();
        }

        assert_eq!(
            db.fetch_graph_edition(1).unwrap(),
            GraphEdition {
                v2v3_count: 1,
                v2v3_max_id: 8,
                v4_count: 1,
                v4_max_id: 9,
            }
        );
    }

    #[test]
    fn fetch_unsupported_pool_addresses_keeps_only_unsupported_families() {
        let db = write_db();
        let pool = Address::new([0xc1; 20]);
        let supported = Address::new([0xc2; 20]);
        let manager = Address::new([0xc3; 20]);
        let v4_manager = Address::new([0xc4; 20]);
        let t0 = Address::new([0x11; 20]).to_checksum(None);
        let t1 = Address::new([0x22; 20]).to_checksum(None);
        {
            let conn = db.lock();
            conn.execute_batch(&format!(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
                   (1, 1, '{t0}', 'T0', 'T0', 18), (2, 1, '{t1}', 'T1', 'T1', 18);
                 INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
                   (1, 1, 'test', 1, '0x0000000000000000000000000000000000000001');
                 INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
                   (901, '{pool}', 1, 'lfj_binned', 1, 2, 1),
                   (902, '{supported}', 1, 'uniswap_v2', 1, 2, 1);
                 INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id) VALUES
                   (901, '{manager}', 1, 'lfj_binned', NULL, 1),
                   (902, '{v4_manager}', 1, 'uniswap_v4', NULL, 1);
                 INSERT INTO managed_pools (id, kind, manager_id) VALUES
                   (901, 'lfj_binned', 901), (902, 'uniswap_v4', 902);",
                pool = pool.to_checksum(None),
                supported = supported.to_checksum(None),
                manager = manager.to_checksum(None),
                v4_manager = v4_manager.to_checksum(None),
            ))
            .unwrap();
        }
        let rows = fetch_unsupported_pool_addresses_on_conn(&db.lock(), 1).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r.address == pool && r.kind == "lfj_binned"),
            "a `pools`-table unsupported kind is keyed by the pool address"
        );
        assert!(
            rows.iter()
                .any(|r| r.address == manager && r.kind == "lfj_binned"),
            "a managed unsupported family is keyed by its MANAGER address"
        );
        assert!(
            !rows.iter().any(|r| r.address == supported),
            "a supported V2 pool is excluded"
        );
        assert!(
            !rows.iter().any(|r| r.address == v4_manager),
            "uniswap_v4 is excluded"
        );
        assert!(
            fetch_unsupported_pool_addresses_on_conn(&db.lock(), 8453)
                .unwrap()
                .is_empty(),
            "the scan is chain-scoped"
        );
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod derived_anchor_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    #[expect(clippy::too_many_lines)]
    fn family_anchor_is_ready_per_pool_minimum() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("derived-seed.db");
        crate::ops::create_new_database(&path).unwrap();
        let (db, _state) = DegenbotDb::open_for_writes(&path).unwrap();
        db.lock()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
                   (1, 1, '0x0000000000000000000000000000000000000001', 'T0', 'T0', 18),
                   (2, 1, '0x0000000000000000000000000000000000000002', 'T1', 'T1', 18);
                 INSERT INTO exchanges (id, chain_id, name, active, factory) VALUES
                   (1, 1, 'uniswap_v3', 1, '0x00000000000000000000000000000000000000f1'),
                   (2, 1, 'uniswap_v4', 1, '0x00000000000000000000000000000000000000f2');
                 INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) VALUES
                   (10, '0x00000000000000000000000000000000000000a1', 1, 'uniswap_v3', 1, 2, 1),
                   (11, '0x00000000000000000000000000000000000000a2', 1, 'uniswap_v3', 1, 2, 1),
                   (12, '0x00000000000000000000000000000000000000a3', 1, 'uniswap_v2', 1, 2, 1);
                 INSERT INTO pool_managers (id, address, chain, kind, exchange_id) VALUES
                   (1, '0x00000000000000000000000000000000000000b1', 1, 'uniswap_v4', 2);
                 INSERT INTO managed_pools (id, kind, manager_id) VALUES
                   (20, 'uniswap_v4', 1);
                 INSERT INTO pool_sync_cursors
                   (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash,
                    synced_through_block, synced_through_hash) VALUES
                   ('pool', 10, 1, 'ready', 100, '0x1111111111111111111111111111111111111111111111111111111111111111', 300, '0x1111111111111111111111111111111111111111111111111111111111111111'),
                   ('pool', 11, 1, 'ready', 150, '0x2222222222222222222222222222222222222222222222222222222222222222', 400, '0x2222222222222222222222222222222222222222222222222222222222222222'),
                   ('managed_pool', 20, 2, 'ready', 250, '0x3333333333333333333333333333333333333333333333333333333333333333', 250, '0x3333333333333333333333333333333333333333333333333333333333333333');",
            )
            .unwrap();
        assert_eq!(
            db.fetch_newest_update_block(1, ExchangeFamily::V3).unwrap(),
            Some(300),
            "V3 anchor is min synced coverage over ready V3 pools, ignoring V2"
        );
        assert_eq!(
            db.fetch_newest_update_block(1, ExchangeFamily::V4).unwrap(),
            Some(250),
            "V4 anchor is min synced coverage over ready managed pools"
        );
        let conn = db.lock();
        assert_eq!(
            exchange_clocks_on_conn(&conn, 1)
                .unwrap()
                .seed_block()
                .unwrap(),
            Some(250)
        );
        let resume = DegenbotDb::fetch_exchange_resume_states_on_conn(&conn, 1).unwrap();
        drop(conn);
        assert_eq!(resume.len(), 2);
        assert_eq!(resume[0].name, "uniswap_v3");
        assert_eq!(
            (
                resume[0].total,
                resume[0].ready,
                resume[0].incomplete,
                resume[0].missing_cursor
            ),
            (3, 2, 1, 1),
            "the cursor-less registered pool is counted pending and missing cursor"
        );
        assert_eq!(
            resume[0].min_synced_through, None,
            "the sticky floor is unknown while a registered subject has no cursor"
        );
        assert_eq!(resume[0].max_synced_through, Some(400));

        db.lock()
            .execute_batch(
                "UPDATE pool_sync_cursors SET state = 'pending' WHERE subject_kind = 'pool' AND subject_id = 11;",
            )
            .unwrap();
        assert_eq!(
            db.fetch_newest_update_block(1, ExchangeFamily::V3).unwrap(),
            None,
            "any pending subject makes the V3 family unproven"
        );
        {
            let conn = db.lock();
            let clocks = exchange_clocks_on_conn(&conn, 1).unwrap();
            assert_eq!(clocks.v3, FamilyAnchor::Unproven);
            assert_eq!(clocks.v4, FamilyAnchor::Proven(250));
            assert_eq!(
                clocks.seed_block().unwrap(),
                None,
                "an unproven V3 family vetoes the proven V4 seed instead of using 250"
            );
            assert!(!clocks.snapshot_proven());
        }

        db.lock()
            .execute_batch(
                "UPDATE pool_sync_cursors SET state = 'pending' WHERE subject_kind = 'managed_pool';",
            )
            .unwrap();
        {
            let conn = db.lock();
            let clocks = exchange_clocks_on_conn(&conn, 1).unwrap();
            assert_eq!(clocks.v3, FamilyAnchor::Unproven);
            assert_eq!(clocks.v4, FamilyAnchor::Unproven);
            assert_eq!(
                clocks.seed_block().unwrap(),
                None,
                "pending in both families yields the conservative cold start None"
            );
        }
        assert_eq!(
            db.fetch_newest_update_block(77, ExchangeFamily::V4)
                .unwrap(),
            None,
            "an empty chain has no family anchor"
        );
        assert_eq!(
            db.fetch_family_anchor(77, ExchangeFamily::V4).unwrap(),
            FamilyAnchor::Empty,
            "an absent family is distinct from an unproven one"
        );
    }
}
