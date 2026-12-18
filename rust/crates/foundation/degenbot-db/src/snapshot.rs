//! Snapshot-shaped read fns — [`LiquidityMap`] /
//! [`LiquidityAtTick`] + [`fetch_liquidity_map`] / [`fetch_liquidity_map_v4`] /
//! [`fetch_all_liquidity_maps`]. These mirror Python `DatabaseSnapshot`
//! (`src/degenbot/uniswap/{v3,v4}_snapshot.py`) so the cross-implementation
//! parity fixture asserts byte-identical results, including the
//! `VARCHAR(78)` ↔ [`U256`] boundary.
//!
//! The domain types live HERE (in `degenbot-db`, a leaf) rather than borrowing
//! `degenbot-bot`'s `TickInfo` — that would pull a `degenbot-db → degenbot-bot`
//! dependency edge (BotState/state-machine logic into a persistence leaf).
//! Consumers read them through the `TickMapDb` seam, and the bot's tick
//! assembly converts a `LiquidityMap` into its `TickInfo` map there (a 1:1
//! field copy).

use hashbrown::HashMap;

use alloy::primitives::{Address, B256, U256};
use rusqlite::Connection;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::read::{ExchangeFamily, FamilyAnchor};
use crate::rows::decode::{decode_address, decode_i128_net, decode_u256};
use crate::schema::table::is_v3_kind;

/// Per-tick (`liquidity_gross`, `liquidity_net`) pair (the value type of a batch
/// read entry). `liquidity_net` is `i128` — the on-chain width;
/// the DB stores it as a signed decimal string (`VARCHAR(78)` with a leading
/// `-` for upper ticks), which round-trips byte-identically at this width.
pub type TickMap = HashMap<i32, (U256, i128)>;

/// The liquidity state at one tick (mirrors Python `LiquidityAtTick`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiquidityAtTick {
    pub liquidity_gross: U256,
    /// On-chain int128; TEXT codec round-trips byte-identically.
    pub liquidity_net: i128,
}

/// The liquidity map for one pool — its initialized tick rows (mirrors
/// Python `LiquidityMap` `TypedDict`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiquidityMap {
    pub tick_data: HashMap<i32, LiquidityAtTick>,
}

/// The key a per-pool batch-read entry is grouped under. V3 pools are keyed by
/// address alone; V4 pools are keyed by (pool-manager address, pool-hash hex).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PoolKey {
    /// A V3 pool: keyed by its pool contract address.
    V3(Address),
    /// A V4 pool: keyed by its pool-manager address + the 0x-prefixed lowercase
    /// `pool_hash` hex string (exactly as Python's `get_all_liquidity_maps` V4
    /// keys its result dict).
    V4 {
        pool_manager: Address,
        pool_hash: String,
    },
}

impl DegenbotDb {
    /// The V3 [`LiquidityMap`] for `pool_address` (mirrors Python
    /// `DatabaseSnapshot.get_liquidity_map`).
    ///
    /// Selects the pool by address only ( matching the oracle, which does NOT
    /// filter by chain in `get_liquidity_map`); the pool address is taken to
    /// identify the pool within the snapshot's chain. Returns `None` if no
    /// such pool exists or it is not a V3-family kind.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_liquidity_map(
        &self,
        pool_address: Address,
    ) -> Result<Option<LiquidityMap>, DbError> {
        let conn = self.lock();
        fetch_liquidity_map_on_conn(&conn, pool_address)
    }

    /// The V4 [`LiquidityMap`] for a (pool manager, pool-hash) pair (mirrors
    /// Python `DatabaseSnapshot.get_liquidity_map`).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_liquidity_map_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<LiquidityMap>, DbError> {
        let conn = self.lock();
        fetch_liquidity_map_v4_on_conn(&conn, pool_manager, pool_id_hash)
    }

    /// The `uniswap_v3_pools.liquidity_update_block` for a pool (the block its
    /// DB liquidity map is EXACT at, i.e. the authoritative liquidity clock of
    /// a DB-seeded `Tracked` pool). The Rust `PoolBuilder` uses
    /// this to stamp a DB-seeded pool's `tick_data_block` at the DB seed block
    /// rather than the live head, so the seed/post-drain verify anchors at the
    /// block the tick data actually reflects — not the aggregate `S`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub fn fetch_liquidity_update_block(
        &self,
        pool_address: Address,
    ) -> Result<Option<i64>, DbError> {
        let conn = self.lock();
        fetch_liquidity_update_block_on_conn(&conn, pool_address)
    }

    /// V4 twin of [`Self::fetch_liquidity_update_block`].
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub fn fetch_liquidity_update_block_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<i64>, DbError> {
        let conn = self.lock();
        fetch_liquidity_update_block_v4_on_conn(&conn, pool_manager, pool_id_hash)
    }

    /// All V3 or V4 tick data for a chain as a batch (mirrors Python
    /// `DatabaseSnapshot.get_all_liquidity_maps`). V3 keyed by address; V4
    /// keyed by (pool-manager address, `pool_hash` hex). Returns one entry per
    /// pool that has at least one liquidity position.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
    pub fn fetch_all_liquidity_maps(
        &self,
        chain_id: i64,
        family: ExchangeFamily,
    ) -> Result<Vec<(PoolKey, TickMap)>, DbError> {
        let conn = self.lock();
        fetch_all_liquidity_maps_on_conn(&conn, chain_id, family)
    }

    /// Streaming variant of [`Self::fetch_all_liquidity_maps`]: invokes
    /// `on_pool(key, ticks)` once per pool as rows are consumed, instead of
    /// materializing one `Vec<(PoolKey, TickMap)>`. A single pass under one
    /// `MutexGuard`; pools arrive in the SAME order as the materialized
    /// version (V3: address order; V4: `(pm_address, pool_hash)` order). A
    /// chain with no pools invokes the callback zero times.
    ///
    /// The callback shape mirrors Python's `yield_per` streaming and avoids
    /// transient ~2× peak RSS (the materialized `Vec` + the engine `HashMap`
    /// coexisting).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`]
    /// on a malformed column.
    pub fn stream_liquidity_maps(
        &self,
        chain_id: i64,
        family: ExchangeFamily,
        on_pool: impl FnMut(PoolKey, &TickMap),
    ) -> Result<(), DbError> {
        let conn = self.lock();
        stream_liquidity_maps_on_conn(&conn, chain_id, family, on_pool)
    }
}

/// The streaming batch read taking a borrowed `&Connection`: the chain-family
/// session's aggregate runs this same statement list inside its own
/// transaction, so the streamed value and the raw door's cannot drift.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// malformed column.
pub(crate) fn stream_liquidity_maps_on_conn(
    conn: &Connection,
    chain_id: i64,
    family: ExchangeFamily,
    mut on_pool: impl FnMut(PoolKey, &TickMap),
) -> Result<(), DbError> {
    match family {
        ExchangeFamily::V3 => {
            let sql = "\
                SELECT p.address, lp.tick, lp.liquidity_gross, lp.liquidity_net \
                FROM pools p \
                JOIN liquidity_positions lp ON lp.pool_id = p.id \
                WHERE p.chain = ?1 \
                  AND p.kind IN ('uniswap_v3', 'sushiswap_v3', 'pancakeswap_v3', 'aerodrome_v3') \
                ORDER BY p.address, lp.tick";
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(rusqlite::params![chain_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            let mut current_addr: Option<Address> = None;
            let mut current_ticks: TickMap = HashMap::new();
            for r in rows {
                let (addr_s, tick, gross, net) = r?;
                let addr = decode_address(&addr_s)?;
                if current_addr.is_some() && current_addr != Some(addr) {
                    if let Some(addr) = current_addr.take() {
                        on_pool(PoolKey::V3(addr), &current_ticks);
                        current_ticks.clear();
                    }
                }
                current_addr = Some(addr);
                current_ticks.insert(tick, (decode_u256(&gross)?, decode_i128_net(&net)?));
            }
            if let Some(addr) = current_addr {
                on_pool(PoolKey::V3(addr), &current_ticks);
            }
        }
        ExchangeFamily::V4 => {
            let sql = "\
                SELECT pm.address, v4.pool_hash, lp.tick, lp.liquidity_gross, lp.liquidity_net \
                FROM pool_managers pm \
                JOIN managed_pools mp ON mp.manager_id = pm.id \
                JOIN uniswap_v4_pools v4 ON v4.managed_pool_id = mp.id \
                JOIN managed_pool_liquidity_positions lp ON lp.managed_pool_id = mp.id \
                WHERE pm.chain = ?1 AND mp.kind = 'uniswap_v4' \
                ORDER BY pm.address, v4.pool_hash, lp.tick";
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(rusqlite::params![chain_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i32>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            let mut current: Option<(String, String)> = None;
            let mut current_ticks: TickMap = HashMap::new();
            for r in rows {
                let (pm_s, hash_s, tick, gross, net) = r?;
                let key = (pm_s, hash_s);
                if current.is_some() && current.as_ref() != Some(&key) {
                    if let Some((pm_s, hash_s)) = current.take() {
                        let pm = decode_address(&pm_s)?;
                        on_pool(
                            PoolKey::V4 {
                                pool_manager: pm,
                                pool_hash: hash_s,
                            },
                            &current_ticks,
                        );
                        current_ticks.clear();
                    }
                }
                current = Some(key);
                current_ticks.insert(tick, (decode_u256(&gross)?, decode_i128_net(&net)?));
            }
            if let Some((pm_s, hash_s)) = current {
                let pm = decode_address(&pm_s)?;
                on_pool(
                    PoolKey::V4 {
                        pool_manager: pm,
                        pool_hash: hash_s,
                    },
                    &current_ticks,
                );
            }
        }
    }
    Ok(())
}

/// The materialized batch read taking a borrowed `&Connection`: one
/// `Vec<(PoolKey, TickMap)>` in the streaming read's order, for the
/// chain-family session's aggregate.
///
/// # Errors
///
/// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a
/// malformed column.
pub(crate) fn fetch_all_liquidity_maps_on_conn(
    conn: &Connection,
    chain_id: i64,
    family: ExchangeFamily,
) -> Result<Vec<(PoolKey, TickMap)>, DbError> {
    let mut out: Vec<(PoolKey, TickMap)> = Vec::new();
    stream_liquidity_maps_on_conn(conn, chain_id, family, |key, ticks| {
        out.push((key, ticks.clone()));
    })?;
    Ok(out)
}

impl DegenbotDb {
    /// All V3-family pool addresses for a chain (mirrors Python
    /// `DatabaseSnapshot.get_pools` V3 — `select(UniswapV3PoolTableBase.address)`).
    ///
    /// The Python oracle does NOT filter by chain; this Rust port adds the
    /// chain filter (the snapshot is per-chain — chain-scoping is the
    /// standalone-correct shape + tightens the Python oversight). On the
    /// single-chain parity fixture the result is identical.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`]
    /// on a malformed address column.
    pub fn fetch_v3_pool_addresses(&self, chain_id: i64) -> Result<Vec<Address>, DbError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT address FROM pools WHERE chain = ?1 AND kind IN \
             ('uniswap_v3', 'sushiswap_v3', 'pancakeswap_v3', 'aerodrome_v3')",
        )?;
        let rows = stmt.query_map(rusqlite::params![chain_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for addr_s in rows {
            out.push(decode_address(&addr_s?)?);
        }
        Ok(out)
    }

    /// Same as [`Self::fetch_v3_pool_addresses`] but runs on a caller-provided
    /// `Connection` — used by the pool-updater's pre-commit full verification,
    /// which must read uncommitted writes inside the chunk's `Transaction`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub(crate) fn fetch_v3_pool_addresses_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
    ) -> Result<Vec<alloy::primitives::Address>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT address FROM pools WHERE chain = ?1 AND kind IN \
             ('uniswap_v3', 'sushiswap_v3', 'pancakeswap_v3', 'aerodrome_v3')",
        )?;
        let rows = stmt.query_map(rusqlite::params![chain_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for addr_s in rows {
            out.push(decode_address(&addr_s?)?);
        }
        Ok(out)
    }

    /// Every committed V3 `(pools.id, address)` row for one exchange and kind
    /// on `chain_id`, in id order.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`]
    /// on a malformed address column.
    pub(crate) fn fetch_v3_pool_identities_for_exchange_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
        exchange_id: i64,
        kind: &str,
    ) -> Result<Vec<(i64, alloy::primitives::Address)>, DbError> {
        let mut stmt = conn.prepare(
            "SELECT id, address FROM pools WHERE chain = ?1 AND exchange_id = ?2 AND kind = ?3 ORDER BY id",
        )?;
        let rows = stmt.query_map(rusqlite::params![chain_id, exchange_id, kind], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, addr_s) = row?;
            out.push((id, decode_address(&addr_s)?));
        }
        Ok(out)
    }

    /// All V4 `pool_hash` hex strings for a chain (mirrors Python
    /// `DatabaseSnapshot.get_pools` V4 — `select(UniswapV4PoolTable.pool_hash)`).
    ///
    /// As with [`Self::fetch_v3_pool_addresses`], adds the chain filter the
    /// Python oracle omits (per-chain snapshot + standalone-correct).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub fn fetch_v4_pool_hashes(&self, chain_id: i64) -> Result<Vec<(String, Address)>, DbError> {
        let conn = self.lock();
        Self::fetch_v4_pool_hashes_on_conn(&conn, chain_id)
    }

    /// Same as [`Self::fetch_v4_pool_hashes`] but runs on a caller-provided
    /// `Connection` — used by the pool-updater's pre-commit full verification.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub(crate) fn fetch_v4_pool_hashes_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
    ) -> Result<Vec<(String, Address)>, DbError> {
        // SELECT the PoolManager `address` alongside the pool_hash — the V4
        // full-verify needs it to call `extsload` on the right singleton, and
        // it is cleanly retrievable via the `managed_pools.manager_id` →
        // `pool_managers.address` FK already joined here. Resolving from the DB
        // (not a chunk-local in-memory map) means pools created in any earlier
        // chunk — which have a `pool_hash` row but no liquidity event in the
        // current chunk — are covered.
        let mut stmt = conn.prepare(
            "SELECT v4.pool_hash, pm.address FROM uniswap_v4_pools v4 \
             JOIN managed_pools mp ON mp.id = v4.managed_pool_id \
             JOIN pool_managers pm ON pm.id = mp.manager_id \
             WHERE pm.chain = ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![chain_id], |r| {
            let hash: String = r.get(0)?;
            let addr_str: String = r.get(1)?;
            let addr = decode_address(&addr_str)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            Ok((hash, addr))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

// === _on_conn factored read bodies + TickMapDb trait =========================
//
// The `_on_conn` bodies are extracted so every transactional reader reuses the
// SAME SQL as the per-call `DegenbotDb` reads: a held read
// (`crate::held_read::HeldRead`) freezes the DB view across `build_paths`, and
// a closure-scoped session reads its one transaction through them.

/// The chain a pool-identity lookup is restricted to: `None` is the raw door's
/// address-only spelling, `Some(chain_id)` the chain-scoped one.
///
/// A pool's address is unique only within a chain, so an address-only lookup can
/// answer for a pool on another chain that happens to share the spelling. The
/// scoped form is what a chain-family read uses; the raw doors keep the
/// unscoped semantics they always had.
type ChainFilter = Option<i64>;

/// The optional-row idiom these lookups share: a miss is `Ok(None)`, and every
/// other failure is the query's.
///
/// # Errors
///
/// The query's own error, unchanged, when it is not a miss.
fn optional_row<T>(row: rusqlite::Result<T>) -> Result<Option<T>, DbError> {
    match row {
        Ok(value) => Ok(Some(value)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Resolve a V3-family `pools` row (`id`, `kind`) by address, restricted to
/// `chain` when one is named.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
fn v3_pool_row_on_conn(
    conn: &Connection,
    chain: ChainFilter,
    pool_address: Address,
) -> Result<Option<(i64, String)>, DbError> {
    let address = pool_address.to_checksum(None);
    match chain {
        Some(chain_id) => {
            let row = conn.query_row(
                "SELECT id, kind FROM pools WHERE address = ?1 AND chain = ?2 LIMIT 1",
                rusqlite::params![address, chain_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            );
            optional_row(row)
        }
        None => {
            let mut stmt =
                conn.prepare("SELECT id, kind FROM pools WHERE address = ?1 ORDER BY id LIMIT 2")?;
            let mut rows = stmt.query(rusqlite::params![address])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            let first: (i64, String) = (row.get(0)?, row.get(1)?);
            if rows.next()?.is_some() {
                return Err(DbError::IdentityAmbiguity {
                    table: String::from("pools"),
                    id: first.0,
                    detail: format!(
                        "address {address} matches pools on multiple chains; use the chain-scoped read"
                    ),
                });
            }
            Ok(Some(first))
        }
    }
}

/// Resolve a V4 managed pool's id by (manager address, pool hash), restricted to
/// `chain` when one is named: a manager address is unique only within a chain,
/// so the scoped form adds `pm.chain` to the join.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
fn v4_managed_pool_id_on_conn(
    conn: &Connection,
    chain: ChainFilter,
    pool_manager: Address,
    pool_id_hash: B256,
) -> Result<Option<i64>, DbError> {
    let hash_hex = format!("{pool_id_hash}"); // B256 Display includes the 0x prefix
    let manager = pool_manager.to_checksum(None);
    let row = match chain {
        Some(chain_id) => conn.query_row(
            "SELECT v4.managed_pool_id \
             FROM uniswap_v4_pools v4 \
             JOIN managed_pools mp ON mp.id = v4.managed_pool_id \
             JOIN pool_managers pm ON pm.id = mp.manager_id \
             WHERE v4.pool_hash = ?1 AND pm.address = ?2 AND pm.chain = ?3",
            rusqlite::params![hash_hex, manager, chain_id],
            |r| r.get::<_, i64>(0),
        ),
        None => conn.query_row(
            "SELECT v4.managed_pool_id \
             FROM uniswap_v4_pools v4 \
             JOIN managed_pools mp ON mp.id = v4.managed_pool_id \
             JOIN pool_managers pm ON pm.id = mp.manager_id \
             WHERE v4.pool_hash = ?1 AND pm.address = ?2",
            rusqlite::params![hash_hex, manager],
            |r| r.get::<_, i64>(0),
        ),
    };
    optional_row(row)
}

/// A V3 pool's initialized-tick rows, by pool id.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
fn v3_tick_data_on_conn(
    conn: &Connection,
    pool_id: i64,
) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT tick, liquidity_gross, liquidity_net \
         FROM liquidity_positions WHERE pool_id = ?1",
    )?;
    tick_data_from_rows(&mut stmt, pool_id)
}

/// A V4 managed pool's initialized-tick rows, by managed-pool id.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
fn v4_tick_data_on_conn(
    conn: &Connection,
    managed_pool_id: i64,
) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT tick, liquidity_gross, liquidity_net \
         FROM managed_pool_liquidity_positions WHERE managed_pool_id = ?1",
    )?;
    tick_data_from_rows(&mut stmt, managed_pool_id)
}

/// Decode one family's tick rows into the map: both families store the same
/// `(tick, liquidity_gross, liquidity_net)` columns, so both read them here.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
fn tick_data_from_rows(
    stmt: &mut rusqlite::Statement<'_>,
    pool_id: i64,
) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
    let mut tick_data: HashMap<i32, LiquidityAtTick> = HashMap::new();
    let rows = stmt.query_map(rusqlite::params![pool_id], |r| {
        Ok((
            r.get::<_, i32>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for r in rows {
        let (tick, gross, net) = r?;
        tick_data.insert(
            tick,
            LiquidityAtTick {
                liquidity_gross: decode_u256(&gross)?,
                liquidity_net: decode_i128_net(&net)?,
            },
        );
    }
    Ok(tick_data)
}

/// `fetch_liquidity_map` body taking a borrowed `&Connection` (works on either
/// a freshly-locked `DegenbotDb` connection or a held read's transaction).
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
pub(crate) fn fetch_liquidity_map_on_conn(
    conn: &Connection,
    pool_address: Address,
) -> Result<Option<LiquidityMap>, DbError> {
    liquidity_map_on_conn(conn, None, pool_address)
}

/// Chain-scoped twin of [`fetch_liquidity_map_on_conn`]: the same rows, resolved
/// for `chain_id` only, so an address spelled on two chains never answers for
/// the other one.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
pub(crate) fn fetch_liquidity_map_for_chain_on_conn(
    conn: &Connection,
    chain_id: i64,
    pool_address: Address,
) -> Result<Option<LiquidityMap>, DbError> {
    liquidity_map_on_conn(conn, Some(chain_id), pool_address)
}

/// The one V3 map body both doors run.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
fn liquidity_map_on_conn(
    conn: &Connection,
    chain: ChainFilter,
    pool_address: Address,
) -> Result<Option<LiquidityMap>, DbError> {
    let Some((pool_id, kind)) = v3_pool_row_on_conn(conn, chain, pool_address)? else {
        return Ok(None);
    };
    if !is_v3_kind(&kind) {
        return Ok(None);
    }
    Ok(Some(LiquidityMap {
        tick_data: v3_tick_data_on_conn(conn, pool_id)?,
    }))
}

/// `fetch_liquidity_map_v4` body taking a borrowed `&Connection`.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
pub(crate) fn fetch_liquidity_map_v4_on_conn(
    conn: &Connection,
    pool_manager: Address,
    pool_id_hash: B256,
) -> Result<Option<LiquidityMap>, DbError> {
    v4_liquidity_map_on_conn(conn, None, pool_manager, pool_id_hash)
}

/// Chain-scoped twin of [`fetch_liquidity_map_v4_on_conn`]: the same rows,
/// resolved through a manager on `chain_id` only.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
pub(crate) fn fetch_liquidity_map_v4_for_chain_on_conn(
    conn: &Connection,
    chain_id: i64,
    pool_manager: Address,
    pool_id_hash: B256,
) -> Result<Option<LiquidityMap>, DbError> {
    v4_liquidity_map_on_conn(conn, Some(chain_id), pool_manager, pool_id_hash)
}

/// The one V4 map body both doors run.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on a malformed column.
fn v4_liquidity_map_on_conn(
    conn: &Connection,
    chain: ChainFilter,
    pool_manager: Address,
    pool_id_hash: B256,
) -> Result<Option<LiquidityMap>, DbError> {
    let Some(managed_pool_id) =
        v4_managed_pool_id_on_conn(conn, chain, pool_manager, pool_id_hash)?
    else {
        return Ok(None);
    };
    Ok(Some(LiquidityMap {
        tick_data: v4_tick_data_on_conn(conn, managed_pool_id)?,
    }))
}

/// Map a V3-family `kind` to its per-dex liquidity table. All four V3 species
/// tables share the `(pool_id, tick_spacing, liquidity_update_block, …)` shape,
/// and the liquidity clock of a `Tracked` pool lives in its OWN table: a
/// uniswap-only lookup misses a fork pool, and the seed verify then falls back
/// to head — anchoring on a block its tick data does not reflect. Returns
/// `None` for non-V3 kinds.
fn v3_kind_liquidity_table(kind: &str) -> Option<&'static str> {
    let species = crate::species::manifest().get(kind)?;
    (species.family == crate::species::Family::V3).then_some(species.table.as_str())
}

/// The V3 pool's `liquidity_update_block`, by address — the block its DB
/// liquidity map is exact at (the authoritative liquidity clock of a
/// DB-seeded `Tracked` pool). Resolves the pool id + kind from
/// `pools`, then reads the block from the pool's OWN per-dex V3 table
/// (`uniswap_v3_pools` / `pancakeswap_v3_pools` / `sushiswap_v3_pools` /
/// `aerodrome_v3_pools`).
///
/// Returns `None` if no such pool exists or it is not a V3-family kind
/// (mirrors [`fetch_liquidity_map_on_conn`]'s miss semantics).
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
pub(crate) fn fetch_liquidity_update_block_on_conn(
    conn: &Connection,
    pool_address: Address,
) -> Result<Option<i64>, DbError> {
    liquidity_update_block_on_conn(conn, None, pool_address)
}

/// Chain-scoped twin of [`fetch_liquidity_update_block_on_conn`], so the stamp and
/// the map it belongs to are resolved against the same chain.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
pub(crate) fn fetch_liquidity_update_block_for_chain_on_conn(
    conn: &Connection,
    chain_id: i64,
    pool_address: Address,
) -> Result<Option<i64>, DbError> {
    liquidity_update_block_on_conn(conn, Some(chain_id), pool_address)
}

/// The one V3 update-block body both doors run.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
fn liquidity_update_block_on_conn(
    conn: &Connection,
    chain: ChainFilter,
    pool_address: Address,
) -> Result<Option<i64>, DbError> {
    let Some((pool_id, kind)) = v3_pool_row_on_conn(conn, chain, pool_address)? else {
        return Ok(None);
    };
    let Some(table) = v3_kind_liquidity_table(&kind) else {
        // Not a V3-family pool (e.g. a V2 kind) → no V3 liquidity clock.
        return Ok(None);
    };
    // `table` comes from the static embedded species manifest via
    // `v3_kind_liquidity_table`, never operator input, so interpolating it into
    // the SQL is safe.
    let sql = format!("SELECT liquidity_update_block FROM {table} WHERE pool_id = ?1");
    let block: Option<i64> = match conn.query_row(&sql, rusqlite::params![pool_id], |r| r.get(0)) {
        Ok(b) => b,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(block)
}

/// V4 twin of [`fetch_liquidity_update_block_on_conn`] — reads the V4 row's
/// `liquidity_update_block` through the resolved managed-pool id.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
pub(crate) fn fetch_liquidity_update_block_v4_on_conn(
    conn: &Connection,
    pool_manager: Address,
    pool_id_hash: B256,
) -> Result<Option<i64>, DbError> {
    v4_update_block_on_conn(conn, None, pool_manager, pool_id_hash)
}

/// Chain-scoped twin of [`fetch_liquidity_update_block_v4_on_conn`].
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
pub(crate) fn fetch_liquidity_update_block_v4_for_chain_on_conn(
    conn: &Connection,
    chain_id: i64,
    pool_manager: Address,
    pool_id_hash: B256,
) -> Result<Option<i64>, DbError> {
    v4_update_block_on_conn(conn, Some(chain_id), pool_manager, pool_id_hash)
}

/// The one V4 update-block body both doors run.
///
/// # Errors
/// [`DbError::Sqlite`] on a query failure.
fn v4_update_block_on_conn(
    conn: &Connection,
    chain: ChainFilter,
    pool_manager: Address,
    pool_id_hash: B256,
) -> Result<Option<i64>, DbError> {
    let Some(managed_pool_id) =
        v4_managed_pool_id_on_conn(conn, chain, pool_manager, pool_id_hash)?
    else {
        return Ok(None);
    };
    let block: Option<i64> = match conn.query_row(
        "SELECT liquidity_update_block FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
        rusqlite::params![managed_pool_id],
        |r| r.get(0),
    ) {
        Ok(b) => b,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(block)
}

/// The tick-map surface the `assemble_*_tick_map` Db arm reads against.
///
/// It is a consumer seam, not a database handle: `degenbot-substrate`'s
/// `HeldTickMaps` is the production implementation, owning one tracked holder
/// of a held read so every call answers from that cut's typed `pool_snapshot`
/// door, and pool assembly's tests implement it over canned maps. No database
/// handle implements it; production drives it through `HeldTickMaps` over a
/// held read.
///
/// `fetch_family_anchor` is included so the snapshot-seed block `S` reads
/// through the same seam as the per-pool data (so `S` matches the data);
/// `fetch_newest_update_block` remains the legacy `Option` projection.
///
/// Every door answers [`DbError`]; a held-read seam whose frozen cut is closing
/// or released returns [`DbError::HeldReadClosed`] rather than relabeling the
/// refusal as a decode failure, and any other read-session refusal returns
/// [`DbError::ReadSession`].
pub trait TickMapDb: Send + Sync {
    /// The V3 [`LiquidityMap`] for `pool_address` (mirrors
    /// `DatabaseSnapshot.get_liquidity_map`).
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a query failure, [`DbError::Decode`] on a malformed
    /// column, or [`DbError::HeldReadClosed`] when the held-read cut is closing.
    fn fetch_liquidity_map(&self, pool_address: Address) -> Result<Option<LiquidityMap>, DbError>;

    /// The V4 [`LiquidityMap`] for `(pool_manager, pool_id_hash)`.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a query failure, [`DbError::Decode`] on a malformed
    /// column, or [`DbError::HeldReadClosed`] when the held-read cut is closing.
    fn fetch_liquidity_map_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<LiquidityMap>, DbError>;

    /// The conservative family coverage anchor for the chain + family,
    /// derived from per-pool ready cursors (minimum `synced_through_block`
    /// over the family's relevant managed subjects; `None` when empty or any
    /// subject is pending/unproven). Legacy exchange markers are not read.
    ///
    /// Prefer [`Self::fetch_family_anchor`] when the caller must distinguish an
    /// absent family from a non-empty unproven family; this `Option` door stays
    /// for existing callers and maps both non-proven states to `None`.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a query failure, or [`DbError::HeldReadClosed`] when
    /// the held-read cut is closing.
    fn fetch_newest_update_block(
        &self,
        chain: i64,
        family: ExchangeFamily,
    ) -> Result<Option<i64>, DbError>;

    /// The three-state family anchor over the same readiness evidence.
    ///
    /// The default is conservative: a legacy `Option` `None` can mean either
    /// an absent family or a non-empty unproven family, so it is reported as
    /// [`FamilyAnchor::Unproven`] (vetoing the seed) rather than
    /// [`FamilyAnchor::Empty`]. Implementations that can distinguish an empty
    /// family must override this method and return
    /// [`FamilyAnchor::Empty`]/`Proven`/`Unproven` explicitly. Production
    /// `HeldTickMaps` overrides it with the exact three-state cursor query.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a query failure, or [`DbError::HeldReadClosed`] when
    /// the held-read cut is closing.
    fn fetch_family_anchor(
        &self,
        chain: i64,
        family: ExchangeFamily,
    ) -> Result<FamilyAnchor, DbError> {
        Ok(self
            .fetch_newest_update_block(chain, family)?
            .map_or(FamilyAnchor::Unproven, FamilyAnchor::Proven))
    }

    /// The V3 pool's `liquidity_update_block` (the block its DB liquidity map
    /// is exact at). Used as the authoritative liquidity clock of a DB-seeded
    /// `Tracked` pool so seed verification anchors at the pool's OWN block
    /// rather than the aggregate `S`.
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a query failure, or [`DbError::HeldReadClosed`] when
    /// the held-read cut is closing.
    fn fetch_liquidity_update_block(&self, pool_address: Address) -> Result<Option<i64>, DbError>;

    /// V4 twin of [`Self::fetch_liquidity_update_block`].
    ///
    /// # Errors
    /// [`DbError::Sqlite`] on a query failure, or [`DbError::HeldReadClosed`] when
    /// the held-read cut is closing.
    fn fetch_liquidity_update_block_v4(
        &self,
        pool_manager: Address,
        pool_id_hash: B256,
    ) -> Result<Option<i64>, DbError>;
}

/// The legacy `Option`-shaped seed helper: `S = min(v3, v4)` treating `None`
/// as a family that contributes nothing. Production seed composition uses
/// [`crate::ExchangeClocks::seed_block`], which distinguishes an empty family
/// from a non-empty unproven one and vetoes the whole seed on unproven.
///
/// # Errors
///
/// [`DbError::Decode`] when a stamp is negative — `SQLite` stores block
/// numbers as signed `i64` while on-chain block numbers are non-negative, so
/// a negative stamp is invalid DB state.
pub fn seed_block(v3: Option<i64>, v4: Option<i64>) -> Result<Option<u64>, DbError> {
    let newest = match (v3, v4) {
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

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert on known-valid fixtures")]
mod tests {
    use super::*;
    use crate::fixture::FixtureDb;

    /// Regression (SP-4): the unscoped address lookup refuses an address
    /// that maps to pools on more than one chain instead of picking a row by
    /// scan order.
    #[test]
    fn unscoped_address_lookup_refuses_a_cross_chain_collision() {
        let (db, _state) = FixtureDb::open_in_memory_for_writes().expect("fixture db");
        let address = Address::repeat_byte(0xab);
        let checksummed = address.to_checksum(None);
        let conn = db.lock();
        conn.pragma_update(None, "foreign_keys", "OFF")
            .expect("disable foreign keys for raw seed");
        conn.execute(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (1, ?1, 1, 'uniswap_v3', 1, 2, 1), (2, ?1, 2, 'uniswap_v3', 1, 2, 1)",
            rusqlite::params![checksummed],
        )
        .expect("seed colliding pools");
        drop(conn);
        let error = db
            .fetch_liquidity_map(address)
            .expect_err("an ambiguous unscoped lookup must refuse");
        assert!(
            matches!(error, DbError::IdentityAmbiguity { .. }),
            "got {error:?}"
        );
    }
}
