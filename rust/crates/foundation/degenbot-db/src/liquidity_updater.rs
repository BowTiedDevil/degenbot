//! V3/V4 DB-aware liquidity updater — the compute / persist seam.
//!
//! The write path is two explicit halves: a **compute** (`compute_*_update`
//! reconstitutes the pool's committed map and applies each
//! [`LiquidityDelta`] via
//! `apply_liquidity_mapping_update`, persisting NOTHING) and a **persist**
//! (`persist_*` writes the survivors, deletes the drained ticks, and stamps
//! `liquidity_update_block`/`liquidity_update_log_index`). Splitting them is
//! what lets the caller run the on-chain-truth gate over the computed map
//! BEFORE anything commits. There is deliberately no combined
//! compute-then-persist entry point: a caller that skips the gate would have
//! to spell the skip out.
//!
//! Over [`DegenbotDb`] +
//! [`degenbot_math::concentrated_liquidity::liquidity_mapping::apply_liquidity_mapping_update`].
//!
//! # What this is (and isn't)
//!
//! This is the **liquidity write core**: a pure row→math→row transform over
//! the DB substrate. RPC event fetch is Rust-owned
//! (`degenbot-rpc::provider::LogFetcher::fetch_logs_chunked`); the math itself
//! lives in [`degenbot-concentrated-liquidity-math`]. The standalone-Rust path
//! this enables: `DB events → compute → verify → persist → upserted DB rows`
//! without Python.
//!
//! # Decomposition across V3 + V4
//!
//! V3 + V4 share the core apply loop (reconstitute the tick map → loop events
//! calling `apply_liquidity_mapping_update` → write back); the deltas are:
//!
//! - **Row key:** V3 selects `pools.id` + `tick_spacing` from `pools`; V4
//!   selects `managed_pools.id` (= `uniswap_v4_pools.managed_pool_id`) +
//!   `tick_spacing` from `uniswap_v4_pools` joined to `pool_managers`.
//! - **Position tables:** V3 writes `liquidity_positions` (keyed `pool_id`);
//!   V4 writes `managed_pool_liquidity_positions` (keyed `managed_pool_id`).
//! - **Event decode:** V3 picks `tick_lower`/`tick_upper` from `topics[2..3]`
//!   and a Burn/Mint-aware `liquidity_delta` decode (Burn negates); V4 decodes
//!   `tick_lower`/`tick_upper`/`liquidity_delta` from the `data` blob.
//!
//! The substrate write fns ([`upsert_liquidity_positions`] etc.) are split into
//! `v3_`/`v4_` variants so each mirrors its Python callsite's exact key + table.

use hashbrown::HashMap;
use rusqlite::OptionalExtension;

use alloy::primitives::{Address, I256, U128, U256};
use degenbot_math::concentrated_liquidity::liquidity_map::{
    ChainPosition, Feeder, LiquidityDelta, LiquidityMap,
};
use degenbot_math::concentrated_liquidity::liquidity_mapping::LiquidityAtTick;

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::rows::decode::{decode_i128_net, decode_u256, encode_u256};
use crate::schema::table::v2_v3_subclass_table;
use crate::schema::table::{
    LIQUIDITY_POSITIONS, MANAGED_POOLS, MANAGED_POOL_LIQUIDITY_POSITIONS, POOLS, POOL_MANAGERS,
    UNISWAP_V4_POOLS,
};

/// A decoded pool row the updater mutates against: the `pool_id` (the rows'
/// composite-key first half) + `tick_spacing` + the optional
/// `liquidity_update_block`/`log_index` guard stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolUpdateState {
    /// V3: `pools.id`; V4: `managed_pools.id` (= `uniswap_v4_pools.managed_pool_id`).
    pub pool_id: i64,
    /// The pool's tick spacing (V3: `pools.tick_spacing`; V4: `uniswap_v4_pools.tick_spacing`).
    pub tick_spacing: i32,
    /// The last-applied event's `(block, log_index)` stamp; `None` if no event
    /// has been applied yet (the guard is skipped on the first event).
    pub last_update: Option<BlockLog>,
}

impl PoolUpdateState {
    /// The block the pool's committed DB liquidity map is exact at — its
    /// `liquidity_update_block` (the last-applied event's block), which the
    /// stamp contract names the **bulk-sync block**. Reconstituted per-tick /
    /// per-word rows carry it as their `block`; the DB schema stores no
    /// per-tick block, so this snapshot block is the real value in scope.
    ///
    /// `0` here means no liquidity has ever been persisted for the pool: the
    /// marker and the row writes share the persist transaction, so a state
    /// with no marker has no committed rows to stamp. `0` is a legal stamp
    /// (a chain can launch at genesis), never a sentinel.
    #[must_use]
    pub fn snapshot_block(&self) -> u64 {
        self.last_update.map_or(0, |last| last.block)
    }
}

/// A `(block_number, log_index)` pair — the per-pool apply-progress marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockLog {
    pub block: u64,
    pub log_index: u64,
}

/// One `uniswap_v4_pools` row's updater-state columns: `(managed_pool_id,
/// tick_spacing, liquidity_update_block, liquidity_update_log_index)`.
type V4StateColumns = (i64, i32, Option<i64>, Option<i64>);

/// The event-touched (dirty) write set of one pool's apply — the O(events)
/// shape the delta persist writes (the apply loop can only mutate each
/// event's `tick_lower`/`tick_upper` and their bitmap words, so the
/// chunk's write set is exactly the dirty keys' post-apply state, never the
/// pool's full map). Produced by
/// [`DegenbotDb::compute_v3_liquidity_delta_on_conn`] (a dirty-subset read
/// feeding the same `apply_event_loop`) or
/// [`derive_liquidity_delta_from_computed`] (the dirty projection of a full
/// computed map — the verification-armed path, which needs the FULL map for
/// the pre-commit gate and only the delta for the write).
#[derive(Debug, Clone)]
pub struct LiquidityWriteSet {
    /// V3: `pools.id`; V4: `managed_pools.id` (the 0 sentinel on a new-pool
    /// compute — the consumer resolves the real id post-upsert).
    pub pool_id: i64,
    /// The pool's tick spacing (the dirty-key derivation is spacing-keyed).
    pub tick_spacing: i32,
    /// Dirty ticks that SURVIVE post-apply (`liquidity_gross != 0`) — upserted.
    pub tick_data: HashMap<i32, LiquidityAtTick>,
    /// Dirty ticks drained to zero — deleted by key (EXACTLY these rows; the
    /// complement `NOT IN` full-map delete is NOT issued on the delta path).
    pub drained_ticks: Vec<i32>,
    /// `true` iff the FULL post-apply map is empty (the fully-drained pool):
    /// the persist then fires the explicit complement delete-all (the pinned
    /// `delete_stale_rows` empty-live semantic) instead of per-key deletes.
    /// Knowable only where the full map is (the derive path); the dirty-subset
    /// compute reads ONLY the touched keys, so it cannot see an untouched live
    /// tick and always reports `false` — a subset-empty claim there would
    /// delete rows the chunk's events never touched. Its per-key deletes stay
    /// complete by drain-implies-touch (a tick's gross only changes via an
    /// event touching it, so a fully-drained pool's every base tick is dirty
    /// and lands in `drained_ticks`).
    pub drained_pool: bool,
    /// The last-applied event's stamp (the persist's marker write).
    pub last_event: Option<BlockLog>,
}

/// The per-family row targets the delta paths read/write — V3 keys
/// `liquidity_positions` by `pool_id`; V4 keys `managed_pool_liquidity_positions`
/// by `managed_pool_id`. The read/delete/upsert shapes are identical; only the
/// table + id column differ.
struct LiquidityTables {
    positions: &'static str,
    id_col: &'static str,
}

const V3_TABLES: LiquidityTables = LiquidityTables {
    positions: LIQUIDITY_POSITIONS,
    id_col: "pool_id",
};

const V4_TABLES: LiquidityTables = LiquidityTables {
    positions: MANAGED_POOL_LIQUIDITY_POSITIONS,
    id_col: "managed_pool_id",
};

/// The post-apply, **pre-persist** in-memory liquidity state for one pool —
/// the seam the on-chain-truth verifier inspects *before* `persist_*` commits.
///
/// Produced by [`DegenbotDb::compute_v3_liquidity_update_on_conn`] /
/// [`DegenbotDb::compute_v4_liquidity_update_on_conn`] (reconstitute →
/// `apply_event_loop`, NO persist). The caller may run the on-chain-truth gate
/// over `tick_data` at `chunk_end`; on GREEN it calls
/// [`DegenbotDb::persist_v3_liquidity_update_on_conn`] /
/// [`DegenbotDb::persist_v4_liquidity_update_on_conn`].
#[derive(Debug, Clone)]
pub struct ComputedLiquidityUpdate {
    /// V3: `pools.id`; V4: `managed_pools.id`.
    pub pool_id: i64,
    /// The pool's tick spacing (passed to the on-chain bitmap word↔tick math).
    pub tick_spacing: i32,
    /// In-memory initialized ticks (gross + net) after the chunk's apply —
    /// exactly the state about to be persisted.
    pub tick_data: HashMap<i32, LiquidityAtTick>,
    /// The last-applied event's stamp (advanced by `persist_*`).
    pub last_event: Option<BlockLog>,
}

const SQLITE_MAX_VARIABLES: usize = 32_766;
/// `liquidity_positions` rows bind 4 vars each (`pool_id`, `tick`, `net`, `gross`).
const POSITION_KEYS_PER_ROW: usize = 4;

impl DegenbotDb {
    /// Load the V3 pool's updater state — `pool_id` (= `pools.id`),
    /// `tick_spacing`, + the `liquidity_update_block`/`log_index` guard stamp.
    /// Returns `Ok(None)` if no matching pool row exists.
    ///
    /// The reconstitution read: one `liquidity_pools` row by
    /// `(address, chain)`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on
    /// a malformed column.
    pub fn fetch_v3_pool_update_state(
        &self,
        chain_id: i64,
        pool_address: &str,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        let conn = self.lock();
        Self::fetch_v3_pool_update_state_on_conn(&conn, chain_id, pool_address)
    }

    /// The single-transaction-bound variant of [`Self::fetch_v3_pool_update_state`]
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_v3_pool_update_state_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
        pool_address: &str,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        // The V3 pool is polymorphic: `pools` holds the base columns (id,
        // address, chain, kind, token*_id, exchange_id) + a per-DEX subclass
        // table (`uniswap_v3_pools` / `pancakeswap_v3_pools` /
        // `sushiswap_v3_pools` / `aerodrome_v3_pools`) holds the V3-specific
        // columns (tick_spacing, liquidity_update_block, liquidity_update_log_index,
        // fee_*). The subclass table is resolved at runtime from `pools.kind`;
        // hardcoding `uniswap_v3_pools` would silently skip every fork pool.
        //
        // Two-step lookup: (1) fetch `pools.id` + `pools.kind` by (chain,
        // address), (2) resolve the subclass table via
        // `v2_v3_subclass_table(kind)` and read the V3-specific columns. Returns
        // `Ok(None)` if the base row is absent or the kind is not a V3 family
        // discriminator.
        let base_row: Option<(i64, String)> = conn
            .query_row(
                &format!(
                    "SELECT {POOLS}.id, {POOLS}.kind \
                     FROM {POOLS} \
                     WHERE {POOLS}.chain = ?1 AND {POOLS}.address = ?2 LIMIT 1"
                ),
                rusqlite::params![chain_id, pool_address],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        let Some((pool_id, kind)) = base_row else {
            return Ok(None);
        };
        let Some(subclass_table) = v2_v3_subclass_table(&kind) else {
            return Ok(None);
        };
        let row: Option<(i32, Option<i64>, Option<i64>)> = conn
            .query_row(
                &format!(
                    "SELECT tick_spacing, liquidity_update_block, \
                     liquidity_update_log_index FROM {subclass_table} \
                     WHERE pool_id = ?1 LIMIT 1"
                ),
                rusqlite::params![pool_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        let Some((tick_spacing, block, log_idx)) = row else {
            return Ok(None);
        };
        let last_update = decode_block_log(block, log_idx, &format!("pool {pool_id}"))?;
        Ok(Some(PoolUpdateState {
            pool_id,
            tick_spacing,
            last_update,
        }))
    }

    /// Load the V4 pool's updater state — `pool_id` (= `managed_pools.id`),
    /// `tick_spacing`, + the `liquidity_update_block`/`log_index` guard stamp.
    /// Returns `Ok(None)` if no matching pool row exists (joins
    /// `uniswap_v4_pools` × `managed_pools` × `pool_managers`).
    ///
    /// The reconstitution read: one `uniswap_v4_pools` row by pool hash, joined
    /// through its manager's chain (canonical text first, a mixed-case stored row
    /// through the case-insensitive retry).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on
    /// a malformed column.
    pub fn fetch_v4_pool_update_state(
        &self,
        pool_hash: &str,
        pool_manager_chain: i64,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        let conn = self.lock();
        Self::fetch_v4_pool_update_state_on_conn(&conn, pool_hash, pool_manager_chain)
    }

    /// The single-transaction-bound variant of [`Self::fetch_v4_pool_update_state`]
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_v4_pool_update_state_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        Self::fetch_v4_state_on_conn(conn, pool_hash, pool_manager_chain, None)
    }

    /// The one V4 state read both entry points share, narrowed to `manager` when one
    /// is named.
    ///
    /// The canonical `pool_hash` text runs first, so the index carries the read. A
    /// row an earlier writer stored in mixed case is reachable only through the
    /// `COLLATE NOCASE` retry, which runs solely on a miss — reading such a row as
    /// absent would drop every `ModifyLiquidity` event for that pool.
    fn fetch_v4_state_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Option<Address>,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        let row = match Self::select_v4_state_on_conn(
            conn,
            pool_hash,
            pool_manager_chain,
            manager,
            "",
        )? {
            Some(row) => Some(row),
            None => Self::select_v4_state_on_conn(
                conn,
                pool_hash,
                pool_manager_chain,
                manager,
                " COLLATE NOCASE",
            )?,
        };
        let Some((pool_id, tick_spacing, block, log_idx)) = row else {
            return Ok(None);
        };
        let last_update = decode_block_log(block, log_idx, &format!("managed pool {pool_id}"))?;
        Ok(Some(PoolUpdateState {
            pool_id,
            tick_spacing,
            last_update,
        }))
    }

    /// One `uniswap_v4_pools` row read under `collation` (the empty string is the
    /// column's own collation), joined through its manager's chain.
    fn select_v4_state_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Option<Address>,
        collation: &str,
    ) -> Result<Option<V4StateColumns>, DbError> {
        let manager_filter = if manager.is_some() {
            format!(" AND {POOL_MANAGERS}.address = ?3")
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT {MANAGED_POOLS}.id, {UNISWAP_V4_POOLS}.tick_spacing, \
             {UNISWAP_V4_POOLS}.liquidity_update_block, \
             {UNISWAP_V4_POOLS}.liquidity_update_log_index \
             FROM {UNISWAP_V4_POOLS} \
             JOIN {MANAGED_POOLS} ON {MANAGED_POOLS}.id = \
             {UNISWAP_V4_POOLS}.managed_pool_id \
             JOIN {POOL_MANAGERS} ON {POOL_MANAGERS}.id = \
             {MANAGED_POOLS}.manager_id \
             WHERE {UNISWAP_V4_POOLS}.pool_hash{collation} = ?1 \
               AND {POOL_MANAGERS}.chain = ?2{manager_filter} LIMIT 1"
        );
        let mut bound: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(pool_hash.to_owned()), Box::new(pool_manager_chain)];
        if let Some(manager) = manager {
            bound.push(Box::new(manager.to_checksum(None)));
        }
        Ok(conn
            .query_row(&sql, rusqlite::params_from_iter(bound), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?)
    }

    /// The manager-qualified V4 state read used when a `PoolId` exists at more than
    /// one `PoolManager`. The ordinary chain-and-pool-hash lookup remains
    /// available to legacy single-manager callers; scoped follow uses this read.
    pub(crate) fn fetch_v4_pool_update_state_for_manager_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
    ) -> Result<Option<PoolUpdateState>, DbError> {
        Self::fetch_v4_state_on_conn(conn, pool_hash, pool_manager_chain, Some(manager))
    }

    /// Reconstitute the V3 tick-data map from the `liquidity_positions` rows
    /// for `pool_id`: produces the concentrated-liquidity-math types directly (no `U256`-bridge
    /// round-trip — `liquidity_net` is decoded as `I256`, `liquidity_gross` as
    /// low-128 `U128`).
    ///
    /// `block` is the snapshot's bulk-sync block — the block the committed
    /// map is exact at (the caller's [`PoolUpdateState::snapshot_block`]). The
    /// DB schema stores no per-tick block, so every reconstituted row
    /// is stamped with it: the stamp contract's "bulk-sync block". `0` is a
    /// legal stamp, never a sentinel.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on
    /// a malformed column.
    pub fn fetch_v3_liquidity_map(
        &self,
        pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        let conn = self.lock();
        Self::fetch_v3_liquidity_map_on_conn(&conn, pool_id, block)
    }

    /// The single-transaction-bound variant of [`Self::fetch_v3_liquidity_map`]
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_v3_liquidity_map_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        let mut tick_data: HashMap<i32, LiquidityAtTick> = HashMap::new();
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT tick, liquidity_gross, liquidity_net FROM {LIQUIDITY_POSITIONS} \
                 WHERE pool_id = ?1"
            ))?;
            let rows = stmt.query_map(rusqlite::params![pool_id], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (tick, gross_str, net_str) = r?;
                tick_data.insert(
                    tick,
                    LiquidityAtTick {
                        liquidity_gross: u256_to_u128(&decode_u256(&gross_str)?),
                        liquidity_net: decode_i128_net(&net_str)?,
                        block,
                    },
                );
            }
        }
        Ok(tick_data)
    }

    /// Reconstitute the V4 tick-data map from the
    /// `managed_pool_liquidity_positions` rows for `managed_pool_id`. Mirrors
    /// the Python V4 reconstitution.
    ///
    /// `block` is the snapshot's bulk-sync block, stamped onto every
    /// reconstituted row (see [`Self::fetch_v3_liquidity_map`]).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or [`DbError::Decode`] on
    /// a malformed column.
    pub fn fetch_v4_liquidity_map(
        &self,
        managed_pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        let conn = self.lock();
        Self::fetch_v4_liquidity_map_on_conn(&conn, managed_pool_id, block)
    }

    /// The single-transaction-bound variant of [`Self::fetch_v4_liquidity_map`]
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_v4_liquidity_map_on_conn(
        conn: &rusqlite::Connection,
        managed_pool_id: i64,
        block: u64,
    ) -> Result<HashMap<i32, LiquidityAtTick>, DbError> {
        let mut tick_data: HashMap<i32, LiquidityAtTick> = HashMap::new();
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT tick, liquidity_gross, liquidity_net FROM \
                 {MANAGED_POOL_LIQUIDITY_POSITIONS} WHERE managed_pool_id = ?1"
            ))?;
            let rows = stmt.query_map(rusqlite::params![managed_pool_id], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (tick, gross_str, net_str) = r?;
                tick_data.insert(
                    tick,
                    LiquidityAtTick {
                        liquidity_gross: u256_to_u128(&decode_u256(&gross_str)?),
                        liquidity_net: decode_i128_net(&net_str)?,
                        block,
                    },
                );
            }
        }
        Ok(tick_data)
    }

    /// The **compute** half of the V3 update (the only way in): reconstitute
    /// the pool's persisted base tick state, run `apply_event_loop`, and
    /// return the in-memory result **without persisting** — the seam the
    /// on-chain-truth verifier inspects *before* the commit. The caller runs
    /// the gate over the returned `tick_data`, then calls
    /// [`Self::persist_v3_liquidity_update_on_conn`] on GREEN (or drops the
    /// chunk's transaction on RED, leaving the prior committed state intact).
    ///
    /// Returns `Ok(None)` when the pool row is absent (a no-op).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any query failure or [`DbError::Decode`]
    /// on a malformed column.
    pub(crate) fn compute_v3_liquidity_update_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
        pool_address: &str,
        events: &[LiquidityDelta],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        let Some(state) = Self::fetch_v3_pool_update_state_on_conn(conn, chain_id, pool_address)?
        else {
            return Ok(None);
        };
        refuse_staged_ahead(&state, pool_address, events)?;
        let tick_spacing = state.tick_spacing;
        let pool_id = state.pool_id;
        let mut tick_data =
            Self::fetch_v3_liquidity_map_on_conn(conn, pool_id, state.snapshot_block())?;

        let last_event = apply_event_loop(&mut tick_data, state, events)?;

        Ok(Some(ComputedLiquidityUpdate {
            pool_id,
            tick_spacing,
            tick_data,
            last_event,
        }))
    }

    /// The **persist** half: `delete_stale` + upsert + stamp the marker.
    /// Delegates to the private `persist_v3` (byte-identical behavior).
    ///
    /// # The optional marker, and why it is not the delta door's hole
    ///
    /// `last_event` is `Option` here because a compute over ZERO events returns
    /// the unchanged full map with no stamp, and that write cannot move a pool's
    /// state: it re-upserts the rows it just read. The mutation races the V4
    /// event fold fences against are per-event, and those go through
    /// `persist_v*_liquidity_delta_on_conn`, which REFUSES a marker-free write
    /// (`DbError::UnfencedLiquidityWrite`) for every caller.
    ///
    /// This door is compiled only for this crate's tests and the `sql-ledger`
    /// lane (its `_on_conn` form is gated below), so it is not a production
    /// writer. Residual limit, stated plainly: a caller of THIS wrapper that
    /// handed it a genuinely changed map with `None` would write unfenced rows;
    /// nothing in the tree does, and the delta door is the supported seam.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any delete/upsert/stamp failure.
    #[cfg(any(test, feature = "sql-ledger"))]
    pub(crate) fn persist_v3_liquidity_update_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
        last_event: Option<BlockLog>,
    ) -> Result<(), DbError> {
        persist_v3(conn, pool_id, tick_data, last_event)
    }

    /// The **compute** half of the V4 update (V4 mirror of
    /// [`Self::compute_v3_liquidity_update_on_conn`]): reconstitute the
    /// V4 pool's base tick state + run `apply_event_loop`, returning the
    /// in-memory map **without persisting** — the pre-commit verifier seam.
    ///
    /// Returns `Ok(None)` when the managed-pool row is absent.
    ///
    /// # Panics (debug builds only)
    ///
    /// Panics if an event violates the block/log-index ordering invariant.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any query failure or [`DbError::Decode`]
    /// on a malformed column.
    pub(crate) fn compute_v4_liquidity_update_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        events: &[LiquidityDelta],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        let Some(state) =
            Self::fetch_v4_pool_update_state_on_conn(conn, pool_hash, pool_manager_chain)?
        else {
            return Ok(None);
        };
        let tick_spacing = state.tick_spacing;
        let pool_id = state.pool_id;
        let mut tick_data =
            Self::fetch_v4_liquidity_map_on_conn(conn, pool_id, state.snapshot_block())?;

        let last_event = apply_event_loop(&mut tick_data, state, events)?;

        Ok(Some(ComputedLiquidityUpdate {
            pool_id,
            tick_spacing,
            tick_data,
            last_event,
        }))
    }

    /// The manager-qualified V4 compute used when one `PoolId` exists at multiple
    /// `PoolManager`s. The legacy chain-and-pool-hash entry point is unchanged.
    pub(crate) fn compute_v4_liquidity_update_for_manager_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
        events: &[LiquidityDelta],
    ) -> Result<Option<ComputedLiquidityUpdate>, DbError> {
        let Some(state) = Self::fetch_v4_pool_update_state_for_manager_on_conn(
            conn,
            pool_hash,
            pool_manager_chain,
            manager,
        )?
        else {
            return Ok(None);
        };
        let tick_spacing = state.tick_spacing;
        let pool_id = state.pool_id;
        let mut tick_data =
            Self::fetch_v4_liquidity_map_on_conn(conn, pool_id, state.snapshot_block())?;

        let last_event = apply_event_loop(&mut tick_data, state, events)?;

        Ok(Some(ComputedLiquidityUpdate {
            pool_id,
            tick_spacing,
            tick_data,
            last_event,
        }))
    }

    /// The **persist** half (V4 mirror of
    /// [`Self::persist_v3_liquidity_update_on_conn`]). Delegates to the private
    /// `persist_v4` (byte-identical behavior).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any delete/upsert/stamp failure.
    #[cfg(any(test, feature = "sql-ledger"))]
    pub(crate) fn persist_v4_liquidity_update_on_conn(
        conn: &rusqlite::Connection,
        managed_pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
        last_event: Option<BlockLog>,
    ) -> Result<(), DbError> {
        persist_v4(conn, managed_pool_id, tick_data, last_event)
    }

    /// The **dirty-key delta compute** (V3): read ONLY the rows the
    /// chunk's events can touch (each event's `tick_lower`/`tick_upper` and
    /// their bitmap words), run the SAME [`apply_event_loop`] over that dirty
    /// subset, and return the dirty write set — survive rows + drained keys —
    /// WITHOUT persisting. The full map is neither read nor built, so this is
    /// the NO-PLAN fallback seam: a chunk-new pool whose row the chunk's own
    /// upsert just created (the empty base makes the dirty map the whole map).
    /// Every planned pool instead takes
    /// [`Self::compute_v3_liquidity_update_on_conn`] + the derive path, whose
    /// projection is what the persist writes. Because the subset cannot see
    /// untouched rows, the returned delta never claims `drained_pool` (see
    /// [`LiquidityWriteSet::drained_pool`]).
    ///
    /// Returns `Ok(None)` when the pool row is absent.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any query failure or [`DbError::Decode`]
    /// on a malformed column.
    pub(crate) fn compute_v3_liquidity_delta_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
        pool_address: &str,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        let Some(state) = Self::fetch_v3_pool_update_state_on_conn(conn, chain_id, pool_address)?
        else {
            return Ok(None);
        };
        refuse_staged_ahead(&state, pool_address, events)?;
        Ok(Some(compute_liquidity_delta_on_tables(
            conn, &V3_TABLES, state, events,
        )?))
    }

    /// The dirty-key delta compute (V4 mirror of
    /// [`Self::compute_v3_liquidity_delta_on_conn`]).
    ///
    /// Returns `Ok(None)` when the managed-pool row is absent.
    ///
    /// # Errors
    ///
    /// Same conditions as the V3 variant.
    pub(crate) fn compute_v4_liquidity_delta_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        let Some(state) =
            Self::fetch_v4_pool_update_state_on_conn(conn, pool_hash, pool_manager_chain)?
        else {
            return Ok(None);
        };
        Ok(Some(compute_liquidity_delta_on_tables(
            conn, &V4_TABLES, state, events,
        )?))
    }

    /// The manager-qualified dirty-key delta compute for a shared `PoolId`.
    pub(crate) fn compute_v4_liquidity_delta_for_manager_on_conn(
        conn: &rusqlite::Connection,
        pool_hash: &str,
        pool_manager_chain: i64,
        manager: Address,
        events: &[LiquidityDelta],
    ) -> Result<Option<LiquidityWriteSet>, DbError> {
        let Some(state) = Self::fetch_v4_pool_update_state_for_manager_on_conn(
            conn,
            pool_hash,
            pool_manager_chain,
            manager,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(compute_liquidity_delta_on_tables(
            conn, &V4_TABLES, state, events,
        )?))
    }

    /// The **delta persist** (V3): write ONLY the event-touched keys.
    /// Upsert the dirty survivors (multi-row, deterministic order — the same
    /// upserts the full-map persist uses), `DELETE` exactly the drained keys
    /// (`... AND tick IN (...)` — no complement scan), and stamp the marker.
    /// An empty post-apply map takes the EXPLICIT complement delete-all branch
    /// instead (see [`LiquidityWriteSet::drained_pool`]).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any delete/upsert/stamp failure.
    pub(crate) fn persist_v3_liquidity_delta_on_conn(
        conn: &rusqlite::Connection,
        delta: &LiquidityWriteSet,
    ) -> Result<(), DbError> {
        require_delta_marker(delta)?;
        persist_delta_tables(conn, &V3_TABLES, delta)?;
        if let Some(last) = delta.last_event {
            DegenbotDb::set_v3_liquidity_update_marker_on_conn(
                conn,
                delta.pool_id,
                last.block,
                last.log_index,
            )?;
        }
        Ok(())
    }

    /// The delta persist (V4 mirror of
    /// [`Self::persist_v3_liquidity_delta_on_conn`]).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any delete/upsert/stamp failure.
    pub(crate) fn persist_v4_liquidity_delta_on_conn(
        conn: &rusqlite::Connection,
        delta: &LiquidityWriteSet,
    ) -> Result<(), DbError> {
        require_delta_marker(delta)?;
        persist_delta_tables(conn, &V4_TABLES, delta)?;
        if let Some(last) = delta.last_event {
            DegenbotDb::set_v4_liquidity_update_marker_on_conn(
                conn,
                delta.pool_id,
                last.block,
                last.log_index,
            )?;
        }
        Ok(())
    }

    /// The **new-pool** compute half (V3): the in-memory map for a pool whose
    /// row is created by THIS chunk's `PoolCreated` upsert (no committed base
    /// state exists yet). Applies `events` to an EMPTY base map under the same
    /// `apply_event_loop` semantics, returning the map WITHOUT persisting -
    /// the pre-transaction verification seam AND the persisted map's source
    /// (the verify RPC must not hold the write lock, so the map is computed
    /// before the chunk `Transaction` opens; the apply persists the plan's
    /// delta, never a re-derivation).
    ///
    /// `pool_id` is a 0 sentinel (no row exists to key yet); the consumer
    /// verifies `tick_data`/`last_event`, never the id - the in-transaction
    /// apply resolves the real id after the upsert and keys the delta with it.
    ///
    /// # Errors
    ///
    /// [`DbError::LiquidityMap`] when an event's position is not strictly after
    /// the one before it.
    pub fn compute_v3_liquidity_update_for_new_pool(
        tick_spacing: i32,
        events: &[LiquidityDelta],
    ) -> Result<ComputedLiquidityUpdate, DbError> {
        let state = PoolUpdateState {
            pool_id: 0,
            tick_spacing,
            last_update: None,
        };
        Self::compute_liquidity_update_from_base(state, events)
    }

    /// The **new-pool** compute half (V4 mirror of
    /// [`Self::compute_v3_liquidity_update_for_new_pool`]): empty base +
    /// events, no persist, sentinel `pool_id`. The V4 event math is
    /// spacing-keyed and identical to V3's (the table target is the only
    /// difference, chosen at persist time).
    ///
    /// # Errors
    ///
    /// [`DbError::LiquidityMap`] when an event's position is not strictly after
    /// the one before it.
    pub fn compute_v4_liquidity_update_for_new_pool(
        tick_spacing: i32,
        events: &[LiquidityDelta],
    ) -> Result<ComputedLiquidityUpdate, DbError> {
        Self::compute_v3_liquidity_update_for_new_pool(tick_spacing, events)
    }

    /// The shared empty-base compute: `apply_event_loop` over an EMPTY
    /// tick/bitmap pair with the caller's synthetic state. Private - the two
    /// `compute_*_for_new_pool` fns are the public surface.
    fn compute_liquidity_update_from_base(
        state: PoolUpdateState,
        events: &[LiquidityDelta],
    ) -> Result<ComputedLiquidityUpdate, DbError> {
        let mut tick_data = HashMap::new();
        let last_event = apply_event_loop(&mut tick_data, state, events)?;
        Ok(ComputedLiquidityUpdate {
            pool_id: state.pool_id,
            tick_spacing: state.tick_spacing,
            tick_data,
            last_event,
        })
    }

    /// Set the V3 pool's `liquidity_update_block`/`liquidity_update_log_index`
    /// stamp to `(block, log_index)`.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on an UPDATE failure.
    pub fn set_v3_liquidity_update_marker(
        &self,
        pool_id: i64,
        block: u64,
        log_index: u64,
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::set_v3_liquidity_update_marker_on_conn(&conn, pool_id, block, log_index)
    }

    /// The single-transaction-bound variant of
    /// [`Self::set_v3_liquidity_update_marker`].
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn set_v3_liquidity_update_marker_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        block: u64,
        log_index: u64,
    ) -> Result<(), DbError> {
        // Resolve the per-DEX subclass table from `pools.kind` (the row was
        // guaranteed V3-family by `fetch_v3_pool_update_state_on_conn` earlier
        // in the compute→persist pipeline, but this fn is independently callable,
        // so re-derive to avoid writing to the wrong table).
        let kind: String = conn.query_row(
            &format!("SELECT kind FROM {POOLS} WHERE id = ?1"),
            rusqlite::params![pool_id],
            |r| r.get(0),
        )?;
        let subclass_table = v2_v3_subclass_table(&kind).ok_or_else(|| {
            DbError::Decode(format!(
                "pool {pool_id} has kind {kind:?}, not a V3 family discriminator"
            ))
        })?;
        let updated = conn.execute(
            &format!(
                "UPDATE {subclass_table} SET liquidity_update_block = ?1, \
                 liquidity_update_log_index = ?2 WHERE pool_id = ?3"
            ),
            rusqlite::params![
                crate::integer_column::integer_column(block)?,
                crate::integer_column::integer_column(log_index)?,
                pool_id
            ],
        )?;
        // A marker UPDATE that matches no row is not success: it is a marker
        // that was never written, which is exactly the state a commit-time
        // fence reports as "no stamped marker" while the caller believes the
        // chunk stamped one. The subclass row is the marker's home, so its
        // absence is a missing row, not a tolerance.
        if updated == 0 {
            return Err(DbError::MissingRow(format!(
                "{subclass_table} row for pool {pool_id} (the V3 marker's home)"
            )));
        }
        Ok(())
    }

    /// Read a V3 pool's committed liquidity-update marker on the caller's
    /// connection. The marker is the fence the coordinator fold re-reads
    /// inside its transaction before writing any tick row.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or
    /// [`DbError::Decode`] when the committed kind is not a V2/V3 family.
    pub(crate) fn fetch_v3_liquidity_marker_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
    ) -> Result<Option<BlockLog>, DbError> {
        let kind: Option<String> = conn
            .query_row(
                &format!("SELECT kind FROM {POOLS} WHERE id = ?1"),
                rusqlite::params![pool_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(kind) = kind else {
            return Ok(None);
        };
        let Some(subclass_table) = v2_v3_subclass_table(&kind) else {
            return Ok(None);
        };
        let row: Option<(Option<i64>, Option<i64>)> = conn
            .query_row(
                &format!(
                    "SELECT liquidity_update_block, liquidity_update_log_index FROM {subclass_table} WHERE pool_id = ?1"
                ),
                rusqlite::params![pool_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((Some(block), Some(log_index))) => Some(BlockLog {
                block: u64::try_from(block).map_err(|_| {
                    DbError::Decode(format!("pool {pool_id}'s marker block is negative"))
                })?,
                log_index: u64::try_from(log_index).map_err(|_| {
                    DbError::Decode(format!("pool {pool_id}'s marker log index is negative"))
                })?,
            }),
            _ => None,
        })
    }

    /// V4 twin of [`Self::fetch_v3_liquidity_marker_on_conn`].
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure or
    /// [`DbError::Decode`] for a negative stored marker.
    pub(crate) fn fetch_v4_liquidity_marker_on_conn(
        conn: &rusqlite::Connection,
        managed_pool_id: i64,
    ) -> Result<Option<BlockLog>, DbError> {
        let row: Option<(Option<i64>, Option<i64>)> = conn
            .query_row(
                &format!(
                    "SELECT liquidity_update_block, liquidity_update_log_index FROM {UNISWAP_V4_POOLS} WHERE managed_pool_id = ?1"
                ),
                rusqlite::params![managed_pool_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((Some(block), Some(log_index))) => Some(BlockLog {
                block: u64::try_from(block).map_err(|_| {
                    DbError::Decode(format!(
                        "managed pool {managed_pool_id}'s marker block is negative"
                    ))
                })?,
                log_index: u64::try_from(log_index).map_err(|_| {
                    DbError::Decode(format!(
                        "managed pool {managed_pool_id}'s marker log index is negative"
                    ))
                })?,
            }),
            _ => None,
        })
    }

    /// Set the V4 pool's `liquidity_update_block`/`liquidity_update_log_index`
    /// stamp (on the `uniswap_v4_pools` row, keyed by `managed_pool_id`).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on an UPDATE failure, or
    /// [`DbError::MissingRow`] when no `uniswap_v4_pools` row carries
    /// `managed_pool_id`.
    pub fn set_v4_liquidity_update_marker(
        &self,
        managed_pool_id: i64,
        block: u64,
        log_index: u64,
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::set_v4_liquidity_update_marker_on_conn(&conn, managed_pool_id, block, log_index)
    }

    /// The single-transaction-bound variant of
    /// [`Self::set_v4_liquidity_update_marker`].
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn set_v4_liquidity_update_marker_on_conn(
        conn: &rusqlite::Connection,
        managed_pool_id: i64,
        block: u64,
        log_index: u64,
    ) -> Result<(), DbError> {
        let updated = conn.execute(
            &format!(
                "UPDATE {UNISWAP_V4_POOLS} SET liquidity_update_block = ?1, \
                 liquidity_update_log_index = ?2 WHERE managed_pool_id = ?3"
            ),
            rusqlite::params![
                crate::integer_column::integer_column(block)?,
                crate::integer_column::integer_column(log_index)?,
                managed_pool_id
            ],
        )?;
        if updated == 0 {
            return Err(DbError::MissingRow(format!(
                "{UNISWAP_V4_POOLS} row for managed pool {managed_pool_id} (the V4 marker's home)"
            )));
        }
        Ok(())
    }

    /// Delete liquidity positions for ticks NOT in `live_ticks` (the V3
    /// `liquidity_positions` table, keyed by `pool_id`, restricted to the ticks
    /// this event zeroed).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a DELETE failure.
    pub fn delete_stale_v3_positions(
        &self,
        pool_id: i64,
        live_ticks: &[i32],
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::delete_stale_v3_positions_on_conn(&conn, pool_id, live_ticks)
    }

    /// The single-transaction-bound variant of [`Self::delete_stale_v3_positions`]
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn delete_stale_v3_positions_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        live_ticks: &[i32],
    ) -> Result<(), DbError> {
        delete_stale_rows(
            conn,
            LIQUIDITY_POSITIONS,
            "pool_id",
            "tick",
            pool_id,
            live_ticks,
        )
    }

    /// Delete V4 liquidity positions for ticks NOT in `live_ticks`
    /// (`managed_pool_liquidity_positions`, keyed by `managed_pool_id`).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a DELETE failure.
    pub fn delete_stale_v4_positions(
        &self,
        managed_pool_id: i64,
        live_ticks: &[i32],
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::delete_stale_v4_positions_on_conn(&conn, managed_pool_id, live_ticks)
    }

    /// The single-transaction-bound variant of [`Self::delete_stale_v4_positions`]
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn delete_stale_v4_positions_on_conn(
        conn: &rusqlite::Connection,
        managed_pool_id: i64,
        live_ticks: &[i32],
    ) -> Result<(), DbError> {
        delete_stale_rows(
            conn,
            MANAGED_POOL_LIQUIDITY_POSITIONS,
            "managed_pool_id",
            "tick",
            managed_pool_id,
            live_ticks,
        )
    }

    /// Upsert the V3 `liquidity_positions` rows for `pool_id` from the live
    /// `tick_data` map. Chunked to respect `SQLite`'s 32,766-variable limit
    /// (4 vars/row → ≤ 7,500 rows/chunk): an upsert on the position's key, so a
    /// re-apply of the same chunk is idempotent.
    ///
    /// The emitted `ON CONFLICT … DO UPDATE` carries the explicit
    /// `WHERE liquidity_positions.liquidity_net != excluded.liquidity_net OR
    /// …liquidity_gross != excluded.liquidity_gross` guard, so a conflict whose
    /// stored net and gross already match writes nothing — the same no-op skip
    /// the Python `where` performs.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any upsert failure.
    pub fn upsert_v3_liquidity_positions(
        &self,
        pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::upsert_v3_liquidity_positions_on_conn(&conn, pool_id, tick_data)
    }

    /// The single-transaction-bound variant of
    /// [`Self::upsert_v3_liquidity_positions`].
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn upsert_v3_liquidity_positions_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
    ) -> Result<(), DbError> {
        if tick_data.is_empty() {
            return Ok(());
        }
        let chunk_cap = SQLITE_MAX_VARIABLES / POSITION_KEYS_PER_ROW;
        let mut entries: Vec<(i32, &LiquidityAtTick)> =
            tick_data.iter().map(|(t, v)| (*t, v)).collect();
        // Deterministic write order: the chunk apply is replayed against
        // golden captures (ADR-068 D3/D6), so both the statement's VALUES
        // order and the autoincrement row ids it assigns must not depend on
        // hashbrown iteration order.
        entries.sort_by_key(|(t, _)| *t);
        for chunk in entries.chunks(chunk_cap) {
            let placeholders = (0..chunk.len())
                .map(|i| {
                    format!(
                        "(?{}, ?{}, ?{}, ?{})",
                        i * 4 + 1,
                        i * 4 + 2,
                        i * 4 + 3,
                        i * 4 + 4
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT INTO {LIQUIDITY_POSITIONS} (pool_id, tick, liquidity_net, \
                 liquidity_gross) VALUES {placeholders} \
                 ON CONFLICT (pool_id, tick) DO UPDATE SET \
                 liquidity_net = excluded.liquidity_net, \
                 liquidity_gross = excluded.liquidity_gross \
                 WHERE liquidity_positions.liquidity_net != excluded.liquidity_net \
                   OR liquidity_positions.liquidity_gross != excluded.liquidity_gross"
            );
            // Build owned row-value buffers first (the &dyn ToSql params outlive the loop body).
            let row_bufs: Vec<(i64, i32, String, String)> = chunk
                .iter()
                .map(|(tick, lat)| {
                    (
                        pool_id,
                        *tick,
                        lat.liquidity_net.to_string(),
                        encode_u256(&u128_to_u256(lat.liquidity_gross)),
                    )
                })
                .collect();
            let params: Vec<&dyn rusqlite::ToSql> = row_bufs
                .iter()
                .flat_map(|(pid, tick, net, gross)| [pid as &dyn rusqlite::ToSql, tick, net, gross])
                .collect();
            let rows = conn.execute(&sql, rusqlite::params_from_iter(params))?;
            debug_assert!(
                rows <= chunk.len(),
                "upsert wrote {rows} for {} rows",
                chunk.len()
            );
        }
        Ok(())
    }

    /// Upsert the V4 `managed_pool_liquidity_positions` rows for
    /// `managed_pool_id` from `tick_data`. See
    /// [`Self::upsert_v3_liquidity_positions`] for the chunking + conflict
    /// semantics (V4 differs only in the table + key column name).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any upsert failure.
    pub fn upsert_v4_liquidity_positions(
        &self,
        managed_pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::upsert_v4_liquidity_positions_on_conn(&conn, managed_pool_id, tick_data)
    }

    /// The single-transaction-bound variant of
    /// [`Self::upsert_v4_liquidity_positions`].
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn upsert_v4_liquidity_positions_on_conn(
        conn: &rusqlite::Connection,
        managed_pool_id: i64,
        tick_data: &HashMap<i32, LiquidityAtTick>,
    ) -> Result<(), DbError> {
        if tick_data.is_empty() {
            return Ok(());
        }
        let chunk_cap = SQLITE_MAX_VARIABLES / POSITION_KEYS_PER_ROW;
        // Deterministic write order (see the V3 positions upsert — golden
        // captures replay this statement, so VALUES order + row ids must be
        // stable across runs).
        let mut entries: Vec<(i32, &LiquidityAtTick)> =
            tick_data.iter().map(|(t, v)| (*t, v)).collect();
        entries.sort_by_key(|(t, _)| *t);
        for chunk in entries.chunks(chunk_cap) {
            let placeholders = (0..chunk.len())
                .map(|i| {
                    format!(
                        "(?{}, ?{}, ?{}, ?{})",
                        i * 4 + 1,
                        i * 4 + 2,
                        i * 4 + 3,
                        i * 4 + 4
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT INTO {MANAGED_POOL_LIQUIDITY_POSITIONS} (managed_pool_id, tick, \
                 liquidity_net, liquidity_gross) VALUES {placeholders} \
                 ON CONFLICT (managed_pool_id, tick) DO UPDATE SET \
                 liquidity_net = excluded.liquidity_net, \
                 liquidity_gross = excluded.liquidity_gross \
                 WHERE managed_pool_liquidity_positions.liquidity_net != excluded.liquidity_net \
                   OR managed_pool_liquidity_positions.liquidity_gross != excluded.liquidity_gross"
            );
            let row_bufs: Vec<(i64, i32, String, String)> = chunk
                .iter()
                .map(|(tick, lat)| {
                    (
                        managed_pool_id,
                        *tick,
                        lat.liquidity_net.to_string(),
                        encode_u256(&u128_to_u256(lat.liquidity_gross)),
                    )
                })
                .collect();
            let params: Vec<&dyn rusqlite::ToSql> = row_bufs
                .iter()
                .flat_map(|(pid, tick, net, gross)| [pid as &dyn rusqlite::ToSql, tick, net, gross])
                .collect();
            conn.execute(&sql, rusqlite::params_from_iter(params))?;
        }
        Ok(())
    }
}

/// The shared per-event apply loop: reconstitute the map at its stamp, hand the
/// one apply path each event's movement delta, and return the stamp the map
/// advanced to.
///
/// The map's phase guard is the ordering invariant: an event whose
/// `(block, log_index)` is not strictly after the map's stamp is refused, not
/// silently applied.
/// Refuse a chunk whose first event does not strictly follow the pool's committed
/// map stamp. `apply_event_loop` restores the map at that stamp and its permissive
/// historical phase would re-apply events the map already reflects; a stamp at or
/// after the first event is the bootstrap-staged shape (a capped bootstrap rerun
/// rebuilt the map above the marker that claims it), so the refusal is typed for the
/// driver to translate into the downgrade-gate `BootstrapStaged` refusal. A pool with
/// no stamp, or a chunk with no non-zero movement, has nothing to refuse.
fn refuse_staged_ahead(
    state: &PoolUpdateState,
    pool_address: &str,
    events: &[LiquidityDelta],
) -> Result<(), DbError> {
    let Some(last) = state.last_update else {
        return Ok(());
    };
    let Some(first) = events.iter().find(|e| e.liquidity_delta != I256::ZERO) else {
        return Ok(());
    };
    let event_block = first.position.block();
    let event_log_index = first.position.log_index().unwrap_or(0);
    if (last.block, last.log_index) >= (event_block, event_log_index) {
        return Err(DbError::StagedLiquidityMap {
            pool: pool_address.to_string(),
            stamp_block: last.block,
            stamp_log_index: last.log_index,
            event_block,
            event_log_index,
        });
    }
    Ok(())
}

fn apply_event_loop(
    tick_data: &mut HashMap<i32, LiquidityAtTick>,
    state: PoolUpdateState,
    events: &[LiquidityDelta],
) -> Result<Option<BlockLog>, DbError> {
    let stamp = state
        .last_update
        .map(|last| ChainPosition::at_log(last.block, last.log_index));
    let mut map = LiquidityMap::restored(state.tick_spacing, std::mem::take(tick_data), stamp);

    for delta in events {
        if delta.liquidity_delta == I256::ZERO {
            continue;
        }
        map.apply_canonical(delta, Feeder::Historical)?;
    }

    let stamp = map.stamp();
    *tick_data = map.into_tick_data();
    Ok(stamp.map(|position| BlockLog {
        block: position.block(),
        log_index: position.log_index().unwrap_or(0),
    }))
}

/// Refuse a delta write that states no marker.
///
/// The invariant lives HERE, on the lowest door every delta writer reaches:
/// `PoolChunkApply::persist_v3_liquidity_delta` / `persist_v4_liquidity_delta` and
/// the coordinator seam both delegate to these bodies, so no caller can mutate
/// a pool's tick rows without moving the marker the V4 event fold fences on. A
/// caller that wants a marker-free write is asking for an unfenced one, which
/// is exactly the stale-base race this fence exists to prevent.
///
/// Unconditional on purpose: its callers (`persist_v3/v4_liquidity_delta_on_conn`)
/// are the production delta seam and compile in every configuration, so gating
/// this pure function would leave them unresolved in a build without
/// `sql-ledger` — the exact cfg mismatch a `-p degenbot-db` slice hides.
///
/// # Errors
///
/// `DbError::UnfencedLiquidityWrite` when `delta.last_event` is `None`.
fn require_delta_marker(delta: &LiquidityWriteSet) -> Result<(), DbError> {
    if delta.last_event.is_none() {
        return Err(DbError::UnfencedLiquidityWrite {
            pool_id: delta.pool_id,
        });
    }
    Ok(())
}

/// The V3 persist step: delete stale positions, upsert the live ones, + stamp
/// the pool row's `liquidity_update_block`/`log_index`. accepts a borrowed
/// [`rusqlite::Connection`] so the whole persist step runs on the chunk's
/// single transaction.
#[cfg(any(test, feature = "sql-ledger"))]
fn persist_v3(
    conn: &rusqlite::Connection,
    pool_id: i64,
    tick_data: &HashMap<i32, LiquidityAtTick>,
    last_event: Option<BlockLog>,
) -> Result<(), DbError> {
    let live_ticks: Vec<i32> = tick_data.keys().copied().collect();
    DegenbotDb::delete_stale_v3_positions_on_conn(conn, pool_id, &live_ticks)?;
    DegenbotDb::upsert_v3_liquidity_positions_on_conn(conn, pool_id, tick_data)?;

    if let Some(last) = last_event {
        DegenbotDb::set_v3_liquidity_update_marker_on_conn(
            conn,
            pool_id,
            last.block,
            last.log_index,
        )?;
    }
    Ok(())
}

/// The V4 persist step (mirror of [`persist_v3`] for the V4 tables +
/// `uniswap_v4_pools` stamp). Accepts a borrowed
/// [`rusqlite::Connection`].
#[cfg(any(test, feature = "sql-ledger"))]
fn persist_v4(
    conn: &rusqlite::Connection,
    managed_pool_id: i64,
    tick_data: &HashMap<i32, LiquidityAtTick>,
    last_event: Option<BlockLog>,
) -> Result<(), DbError> {
    let live_ticks: Vec<i32> = tick_data.keys().copied().collect();
    DegenbotDb::delete_stale_v4_positions_on_conn(conn, managed_pool_id, &live_ticks)?;
    DegenbotDb::upsert_v4_liquidity_positions_on_conn(conn, managed_pool_id, tick_data)?;

    if let Some(last) = last_event {
        DegenbotDb::set_v4_liquidity_update_marker_on_conn(
            conn,
            managed_pool_id,
            last.block,
            last.log_index,
        )?;
    }
    Ok(())
}

/// Shared stale-row deleter for the V3/V4 liquidity positions.
/// Deletes every row for `id_value` whose `key_col` is NOT in `live_keys`
/// (the ticks still present in the freshly-applied `tick_data`). Binds
/// `id_value` then the live keys. Accepts a
/// borrowed [`rusqlite::Connection`] (the chunk-loop `Transaction` derefs to
/// one) so the delete runs on the chunk's single owned connection — no re-lock.
///
/// Builds the SQL internally from the table + column identifiers so the
/// `live_keys.is_empty()` branch (a fully-drained pool — every tick pruned)
/// can issue the bare `DELETE FROM {table} WHERE {id_col} = ?1` (drop ALL rows),
/// matching the Python `db_keys - helper_keys` complement-delete-all semantics
/// (helper empty → drop all). The bare form avoids the SQL syntax error of an
/// empty `NOT IN ()` placeholder list.
fn delete_stale_rows(
    conn: &rusqlite::Connection,
    table: &str,
    id_col: &str,
    key_col: &str,
    id_value: i64,
    live_keys: &[i32],
) -> Result<(), DbError> {
    if live_keys.is_empty() {
        // Fully-drained pool → no live keys → delete ALL rows for this pool.
        conn.execute(
            &format!("DELETE FROM {table} WHERE {id_col} = ?1"),
            rusqlite::params![id_value],
        )?;
        return Ok(());
    }
    // Chunk the NOT IN list across SQLite's 32,766-var limit.
    let chunk_cap = SQLITE_MAX_VARIABLES.saturating_sub(1);
    for chunk in live_keys.chunks(chunk_cap) {
        let placeholders = sql_placeholders_for(chunk.len());
        let chunk_sql = format!(
            "DELETE FROM {table} WHERE {id_col} = ?1 AND {key_col} NOT IN ({placeholders})"
        );
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        params.push(&id_value);
        for k in chunk {
            params.push(k);
        }
        conn.execute(&chunk_sql, rusqlite::params_from_iter(params))?;
    }
    Ok(())
}

/// The event-touched (dirty) tick keys for a chunk's liquidity events: the
/// `tick_lower`/`tick_upper` pairs of every NON-zero-delta event (the apply
/// loop skips zero-delta events before any mutation), sorted + deduped. The
/// delta paths' read filter and write set — O(events) keys, never O(map).
fn event_dirty_ticks(events: &[LiquidityDelta]) -> Vec<i32> {
    let mut ticks: Vec<i32> = events
        .iter()
        .filter(|event| event.liquidity_delta != I256::ZERO)
        .flat_map(|event| [event.tick_lower, event.tick_upper])
        .collect();
    ticks.sort_unstable();
    ticks.dedup();
    ticks
}

/// Read ONE table's rows for `id_value` restricted to `keys` (the delta
/// compute's dirty-subset read). Chunked across SQLite's variable limit
/// (`id_value` + the IN list); EMPTY `keys` issues NO statement and returns
/// no rows. Rows return in ascending key order.
fn fetch_rows_for_keys(
    conn: &rusqlite::Connection,
    table: &str,
    id_col: &str,
    key_col: &str,
    select_cols: &str,
    id_value: i64,
    keys: &[i32],
) -> Result<Vec<(i32, Vec<String>)>, DbError> {
    let mut out = Vec::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let chunk_cap = SQLITE_MAX_VARIABLES.saturating_sub(1);
    for chunk in keys.chunks(chunk_cap) {
        let placeholders = sql_placeholders_for(chunk.len());
        let sql = format!(
            "SELECT {key_col}, {select_cols} FROM {table} \
             WHERE {id_col} = ?1 AND {key_col} IN ({placeholders})"
        );
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        params.push(&id_value);
        for k in chunk {
            params.push(k);
        }
        let mut stmt = conn.prepare(&sql)?;
        let rest_cols = stmt.column_count().saturating_sub(1);
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
            let key: i64 = r.get(0)?;
            let rest: Vec<String> = (1..=rest_cols)
                .map(|c| r.get(c))
                .collect::<Result<_, _>>()?;
            Ok((key, rest))
        })?;
        for row in rows {
            let (key, rest) = row?;
            let key: i32 = i32::try_from(key)
                .map_err(|e| DbError::Decode(format!("{key_col} {key} out of i32 range: {e}")))?;
            out.push((key, rest));
        }
    }
    out.sort_by_key(|(k, _)| *k);
    Ok(out)
}

/// The dirty-key delta compute over one family's tables: dirty-subset read →
/// the SAME [`apply_event_loop`] → survive/drained split. `drained_pool` is
/// always `false` here: the subset cannot see an untouched live tick, so a
/// subset-empty claim would delete rows the events never touched — the
/// per-key deletes are complete by drain-implies-touch instead (see
/// [`LiquidityWriteSet::drained_pool`]).
fn compute_liquidity_delta_on_tables(
    conn: &rusqlite::Connection,
    tables: &LiquidityTables,
    state: PoolUpdateState,
    events: &[LiquidityDelta],
) -> Result<LiquidityWriteSet, DbError> {
    let dirty_ticks = event_dirty_ticks(events);

    // The dirty rows are the pool's committed map's rows (its bulk-sync block
    // is the stamp); a touched row is re-stamped by `apply_event_loop` below.
    let snapshot_block = state.snapshot_block();

    let mut tick_data: HashMap<i32, LiquidityAtTick> = HashMap::new();
    for (tick, rest) in fetch_rows_for_keys(
        conn,
        tables.positions,
        tables.id_col,
        "tick",
        "liquidity_gross, liquidity_net",
        state.pool_id,
        &dirty_ticks,
    )? {
        let [gross_str, net_str] = rest.as_slice() else {
            return Err(DbError::Decode("position row missing columns".to_string()));
        };
        let gross_str = gross_str.clone();
        let net_str = net_str.clone();
        drop(rest);
        tick_data.insert(
            tick,
            LiquidityAtTick {
                liquidity_gross: u256_to_u128(&decode_u256(&gross_str)?),
                liquidity_net: decode_i128_net(&net_str)?,
                block: snapshot_block,
            },
        );
    }

    let last_event = apply_event_loop(&mut tick_data, state, events)?;

    Ok(split_dirty_delta(
        state.pool_id,
        state.tick_spacing,
        dirty_ticks,
        &tick_data,
        false,
        last_event,
    ))
}

/// Project a FULL post-apply map onto the events' dirty keys — the
/// verification-armed path's delta (the full map feeds the pre-commit gate;
/// this projection is the persist). Sets `drained_pool` from the full map's
/// emptiness (the explicit drained-pool branch's trigger).
#[must_use]
pub fn derive_liquidity_delta_from_computed(
    computed: &ComputedLiquidityUpdate,
    events: &[LiquidityDelta],
) -> LiquidityWriteSet {
    split_dirty_delta(
        computed.pool_id,
        computed.tick_spacing,
        event_dirty_ticks(events),
        &computed.tick_data,
        computed.tick_data.is_empty(),
        computed.last_event,
    )
}

/// The survive/drained split over the post-apply tick map: a dirty tick
/// SURVIVES iff present in `tick_data` (the loop prunes zero-gross ticks —
/// presence implies gross != 0); an absent key is drained (deleted by key).
/// `drained_pool` is the caller's emptiness claim about the map it split from:
/// the derive path splits from the FULL map and knows it, the dirty-subset
/// compute splits from the touched keys only and cannot.
fn split_dirty_delta(
    pool_id: i64,
    tick_spacing: i32,
    dirty_ticks: Vec<i32>,
    tick_data: &HashMap<i32, LiquidityAtTick>,
    drained_pool: bool,
    last_event: Option<BlockLog>,
) -> LiquidityWriteSet {
    let mut survive_ticks = HashMap::new();
    let mut drained_ticks = Vec::new();
    for tick in dirty_ticks {
        match tick_data.get(&tick) {
            Some(value) => {
                survive_ticks.insert(tick, value.clone());
            }
            None => drained_ticks.push(tick),
        }
    }
    LiquidityWriteSet {
        pool_id,
        tick_spacing,
        tick_data: survive_ticks,
        drained_ticks,
        drained_pool,
        last_event,
    }
}

impl LiquidityWriteSet {
    /// Clone-with override for a chunk-new plan's sentinel `pool_id` 0: the
    /// apply keys the delta to the id its own pool upsert assigned.
    #[must_use]
    pub fn with_pool_id(&self, pool_id: i64) -> Self {
        let mut keyed = self.clone();
        keyed.pool_id = pool_id;
        keyed
    }
}

/// The delta persist's table half: the drained-pool complement delete-all
/// (explicit branch) OR the dirty upserts + per-key drained deletes.
fn persist_delta_tables(
    conn: &rusqlite::Connection,
    tables: &LiquidityTables,
    delta: &LiquidityWriteSet,
) -> Result<(), DbError> {
    if delta.drained_pool {
        // Fully-drained pool: the pinned complement semantic — empty live set
        // → DELETE ALL rows for the pool (the `delete_stale_rows` explicit
        // branch). The survive upserts below are empty maps → no statements.
        delete_stale_rows(
            conn,
            tables.positions,
            tables.id_col,
            "tick",
            delta.pool_id,
            &[],
        )?;
    }
    if tables.positions == LIQUIDITY_POSITIONS {
        DegenbotDb::upsert_v3_liquidity_positions_on_conn(conn, delta.pool_id, &delta.tick_data)?;
    } else {
        DegenbotDb::upsert_v4_liquidity_positions_on_conn(conn, delta.pool_id, &delta.tick_data)?;
    }
    if !delta.drained_pool {
        delete_keys_on_conn(
            conn,
            tables.positions,
            tables.id_col,
            "tick",
            delta.pool_id,
            &delta.drained_ticks,
        )?;
    }
    Ok(())
}

/// Delete EXACTLY the keys in `keys` for `id_value` — the delta persist's
/// drained-key delete (the complement of the full-map `delete_stale_rows`:
/// `IN`, not `NOT IN`). Empty `keys` issues NO statement. Chunked across
/// SQLite's variable limit.
fn delete_keys_on_conn(
    conn: &rusqlite::Connection,
    table: &str,
    id_col: &str,
    key_col: &str,
    id_value: i64,
    keys: &[i32],
) -> Result<(), DbError> {
    if keys.is_empty() {
        return Ok(());
    }
    let chunk_cap = SQLITE_MAX_VARIABLES.saturating_sub(1);
    for chunk in keys.chunks(chunk_cap) {
        let placeholders = sql_placeholders_for(chunk.len());
        let sql =
            format!("DELETE FROM {table} WHERE {id_col} = ?1 AND {key_col} IN ({placeholders})");
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        params.push(&id_value);
        for k in chunk {
            params.push(k);
        }
        conn.execute(&sql, rusqlite::params_from_iter(params))?;
    }
    Ok(())
}

/// Build `?, ?, ...` (n placeholders) for a SQL `IN (...)` clause.
fn sql_placeholders_for(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// Decode a `VARCHAR(78)` **signed** decimal to [`I256`] (the
/// `liquidity_net` column stores the Python `str(int)` form, including the
/// leading `-` for negative values — `IntMappedToString.process_bind_param`).
///
/// # Errors
///
/// Returns [`DbError::Decode`] if the value is not a valid signed decimal.
#[cfg(test)]
fn decode_i256(s: &str) -> Result<I256, DbError> {
    I256::from_dec_str(s.trim()).map_err(|e| DbError::Decode(format!("i256 parse of {s:?}: {e}")))
}

/// Re-encode an [`I256`] to its `VARCHAR(78)` signed-decimal form (the inverse
/// of [`decode_i256`]): `str(value)`, which carries the `-` for negatives.
#[must_use]
#[cfg(test)]
fn encode_i256(v: &I256) -> String {
    v.to_string()
}

/// Narrow a [`U256`] to its low-128-bits [`U128`] (the concentrated-liquidity-math gross-liquidity
/// type). Matches the `PyO3` wrapper's `gross_bytes[16..32]` slice: V3/V4 gross
/// liquidity fits in 128 bits, but the DB column is the full 256-bit
/// `VARCHAR(78)` form (Python arbitrary-precision `int`).
#[must_use]
fn u256_to_u128(v: &U256) -> U128 {
    let bytes = v.to_be_bytes::<32>();
    // `bytes[16..32]` is exactly 16 bytes (fixed `[u8; 32]` source), so this
    // slice→array copy is infallible — no `try_into().expect` needed.
    let mut low = [0u8; 16];
    low.copy_from_slice(&bytes[16..32]);
    U128::from_be_bytes(low)
}

/// Widen a [`U128`] back to [`U256`] (the DB write form).
#[must_use]
fn u128_to_u256(v: U128) -> U256 {
    // U128 is 16 bytes; widen to U256's 32-byte big-endian by zero-padding
    // the high 16 bytes (matches the Python `int`-round-trip: the low-128
    // gross value is stored as its decimal `str(int)`, which `decode_u256`
    // parses back to the same U256).
    let mut arr = [0u8; 32];
    arr[16..32].copy_from_slice(&v.to_be_bytes::<16>());
    U256::from_be_bytes(arr)
}

/// Decode a stored marker pair, refusing a negative column instead of
/// coercing it to the legal block/log-index zero.
fn decode_block_log(
    block: Option<i64>,
    log_index: Option<i64>,
    subject: &str,
) -> Result<Option<BlockLog>, DbError> {
    match (block, log_index) {
        (Some(block), Some(log_index)) => {
            let block = u64::try_from(block).map_err(|_| {
                DbError::Decode(format!(
                    "{subject}'s liquidity_update_block {block} is negative"
                ))
            })?;
            let log_index = u64::try_from(log_index).map_err(|_| {
                DbError::Decode(format!(
                    "{subject}'s liquidity_update_log_index {log_index} is negative"
                ))
            })?;
            Ok(Some(BlockLog { block, log_index }))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_negative_marker_is_refused_not_coerced_to_block_zero() {
        let err = decode_block_log(Some(-1), Some(0), "pool 7").unwrap_err();
        assert!(
            matches!(err, DbError::Decode(_)),
            "a corrupt negative marker must refuse, got {err:?}"
        );
    }

    #[test]
    fn i256_signed_decimal_roundtrip() {
        for v in [0, 1, -1, 12345, -12345, i64::MAX, i64::MIN] {
            let i = I256::try_from(v).unwrap();
            let s = encode_i256(&i);
            let back = decode_i256(&s).unwrap();
            assert_eq!(back, i, "roundtrip failed for {v}: s={s:?}");
            if v < 0 {
                assert!(s.starts_with('-'), "neg should start with '-': {s:?}");
            }
        }
    }

    #[test]
    fn u256_low_128_roundtrip_preserves_gross() {
        // gross is always non-negative; the low 128 bits carry the value.
        for v in [0u128, 1, 12_345, u128::from(u64::MAX), u128::MAX] {
            let u = U256::from(v);
            let narrowed = u256_to_u128(&u);
            assert_eq!(narrowed, U128::from(v));
            let widened = u128_to_u256(narrowed);
            assert_eq!(widened, u);
        }
    }

    #[test]
    fn placeholders_format() {
        assert_eq!(sql_placeholders_for(0), "");
        assert_eq!(sql_placeholders_for(1), "?");
        assert_eq!(sql_placeholders_for(3), "?, ?, ?");
    }

    // ── full-drain deletes ALL rows on empty `live_keys` ────────
    //
    // A fully-drained pool (every position burned to gross=0 → every tick
    // pruned from `tick_data`) produces empty live-key sets in
    // `persist_v3`/`persist_v4`. `delete_stale_rows` MUST issue
    // `DELETE FROM {table} WHERE {id_col} = ?1` (drop everything), matching the
    // Python `db_ticks - helper_ticks` complement-delete-all semantics (empty
    // helper → drop all); an early `Ok(())` would leave every prior row in
    // place.

    use crate::discovery::{V3PoolRowInput, V4PoolRowInput};
    use crate::fixture::FixtureDb;
    use crate::migrate::SchemaState;
    use alloy::primitives::address;

    /// A fresh in-memory write-capable fixture seeded with one V3 exchange +
    /// pool. Returns `(db, pool_id, pool_address)`.
    fn v3_db_with_pool() -> (FixtureDb, i64, String) {
        let (db, state) = FixtureDb::open_in_memory_for_writes().unwrap();
        assert!(matches!(state, SchemaState::FreshStandalone { .. }));
        let factory = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
        db.upsert_exchange(1, "uniswap_v3", factory, None).unwrap();
        let pool_address = address!("0xaAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa");
        db.upsert_v3_pools(
            1,
            "uniswap_v3",
            1,
            1_000_000,
            &[V3PoolRowInput {
                address: pool_address,
                token0_address: address!("0x1111111111111111111111111111111111111111"),
                token1_address: address!("0x2222222222222222222222222222222222222222"),
                fee: 0,
                tick_spacing: 10,
            }],
        )
        .unwrap();
        let addr_s = pool_address.to_checksum(None);
        let pool_id: i64 = {
            let conn = db.lock();
            conn.query_row(
                "SELECT id FROM pools WHERE address = ?1 AND chain = 1",
                rusqlite::params![&addr_s],
                |r| r.get(0),
            )
            .unwrap()
        };
        (db, pool_id, addr_s)
    }

    /// Seed a V3 position row directly (decimal `VARCHAR(78)` form, matching the
    /// Python `IntMappedToString` bind + the Rust decode path).
    fn seed_v3_position(db: &DegenbotDb, pool_id: i64, tick: i32, net: I256, gross: U128) {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO liquidity_positions (pool_id, tick, liquidity_net, liquidity_gross) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                pool_id,
                tick,
                encode_i256(&net),
                encode_u256(&u128_to_u256(gross))
            ],
        )
        .unwrap();
    }

    fn count_rows(db: &DegenbotDb, table: &str, id_col: &str, id_val: i64) -> i64 {
        let conn = db.lock();
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE {id_col} = ?1"),
            rusqlite::params![id_val],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Direct unit repro: an empty `live_keys` slice MUST delete every row for
    /// the pool (the "delete all" semantic); an early return deletes nothing →
    /// ghost rows.
    #[test]
    fn delete_stale_v3_empty_live_deletes_all_rows() {
        let (db, pool_id, _addr) = v3_db_with_pool();
        seed_v3_position(
            &db,
            pool_id,
            -10,
            I256::try_from(1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        seed_v3_position(
            &db,
            pool_id,
            10,
            I256::try_from(-1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        assert_eq!(
            count_rows(&db, "liquidity_positions", "pool_id", pool_id),
            2
        );

        {
            let conn = db.lock();
            DegenbotDb::delete_stale_v3_positions_on_conn(&conn, pool_id, &[]).unwrap();
        }

        assert_eq!(
            count_rows(&db, "liquidity_positions", "pool_id", pool_id),
            0,
            "empty live set must drop ALL position rows"
        );
    }

    /// End-to-end repro through the public apply flow: a Mint grows the seeded
    /// position + opens a second pair, then two Burns fully drain EVERY tick →
    /// `live_ticks`/`live_words` empty → the drained pool's tables must be empty
    /// + the marker stamped. An early return leaves the seed rows as ghosts.
    #[test]
    fn apply_v3_full_drain_empties_tables_and_stamps_marker() {
        let (db, pool_id, addr) = v3_db_with_pool();
        seed_v3_position(
            &db,
            pool_id,
            -10,
            I256::try_from(1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        seed_v3_position(
            &db,
            pool_id,
            10,
            I256::try_from(-1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        let pos = |n: i64| I256::try_from(n).unwrap();
        let events = [
            LiquidityDelta::range(ChainPosition::at_log(100, 0), -10, 10, pos(500_000)),
            // A second pair (ticks 100/110) so the partial-drain NOT IN delete
            // path is exercised before the final full drain.
            LiquidityDelta::range(ChainPosition::at_log(100, 1), 100, 110, pos(250_000)),
            // Burn the -10..10 pair back to gross=0 (pruned → dropped first).
            LiquidityDelta::range(ChainPosition::at_log(101, 0), -10, 10, pos(-1_500_000)),
            // Burn the 100..110 pair to gross=0 too → every tick pruned → empty.
            LiquidityDelta::range(ChainPosition::at_log(102, 0), 100, 110, pos(-250_000)),
        ];
        {
            let conn = db.lock();
            let computed =
                DegenbotDb::compute_v3_liquidity_update_on_conn(&conn, 1, &addr, &events)
                    .unwrap()
                    .unwrap();
            DegenbotDb::persist_v3_liquidity_update_on_conn(
                &conn,
                computed.pool_id,
                &computed.tick_data,
                computed.last_event,
            )
            .unwrap();
        }

        assert_eq!(
            count_rows(&db, "liquidity_positions", "pool_id", pool_id),
            0,
            "fully-drained pool must have NO ghost position rows"
        );
        // The marker is still stamped even on a full drain (last event wins).
        let conn = db.lock();
        let marker: (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v3_pools WHERE pool_id = ?1",
                rusqlite::params![pool_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            marker,
            (Some(102), Some(0)),
            "marker must stamp the last event"
        );
    }

    // ── V4 mirror ───────────────────────────────────────────────────────

    fn v4_db_with_pool() -> (FixtureDb, i64, String) {
        let (db, state) = FixtureDb::open_in_memory_for_writes().unwrap();
        assert!(matches!(state, SchemaState::FreshStandalone { .. }));
        let manager = address!("0xbBbBbBbbBbBbBbbBbBBBBBBBBbbbBbBbBbbBbbBb");
        db.upsert_exchange(1, "uniswap_v4", manager, None).unwrap();
        db.upsert_pool_manager(manager, 1, "uniswap_v4", None, 1)
            .unwrap();
        let pool_hash = "0x".to_string() + &"c".repeat(64);
        db.upsert_v4_pools(
            1,
            &manager.to_checksum(None),
            1_000_000,
            &[V4PoolRowInput {
                pool_hash: pool_hash.clone(),
                hooks: address!("0x0000000000000000000000000000000000000000"),
                currency0_address: address!("0x1111111111111111111111111111111111111111"),
                currency1_address: address!("0x2222222222222222222222222222222222222222"),
                fee: 0,
                tick_spacing: 10,
            }],
        )
        .unwrap();
        let managed_pool_id: i64 = {
            let conn = db.lock();
            conn.query_row(
                "SELECT managed_pool_id FROM uniswap_v4_pools WHERE pool_hash = ?1",
                rusqlite::params![&pool_hash],
                |r| r.get(0),
            )
            .unwrap()
        };
        (db, managed_pool_id, pool_hash)
    }

    fn seed_v4_position(db: &DegenbotDb, managed_pool_id: i64, tick: i32, net: I256, gross: U128) {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO managed_pool_liquidity_positions (managed_pool_id, tick, liquidity_net, liquidity_gross) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![managed_pool_id, tick, encode_i256(&net), encode_u256(&u128_to_u256(gross))],
        )
        .unwrap();
    }

    // ── the DB map fetch stamps the snapshot block ──────────────────────
    //
    // The DB schema stores no per-tick/per-word block, so the reconstitution
    // stamps every row with the caller's snapshot block (the pool's
    // `liquidity_update_block` — the stamp contract's "bulk-sync block").
    // Hardcoding `0` there silently falsifies every row.

    #[test]
    fn fetch_v3_liquidity_map_stamps_rows_with_the_snapshot_block() {
        let (db, pool_id, _addr) = v3_db_with_pool();
        seed_v3_position(
            &db,
            pool_id,
            -10,
            I256::try_from(5).unwrap(),
            U128::from(5u64),
        );
        let snapshot_block = 21_000_000u64;
        let conn = db.lock();
        let tick_data =
            DegenbotDb::fetch_v3_liquidity_map_on_conn(&conn, pool_id, snapshot_block).unwrap();

        assert_eq!(
            tick_data[&-10].block, snapshot_block,
            "reconstituted tick row must carry the snapshot block, not 0"
        );
    }

    #[test]
    fn fetch_v4_liquidity_map_stamps_rows_with_the_snapshot_block() {
        let (db, managed_pool_id, _hash) = v4_db_with_pool();
        seed_v4_position(
            &db,
            managed_pool_id,
            -10,
            I256::try_from(5).unwrap(),
            U128::from(5u64),
        );
        let snapshot_block = 21_000_000u64;
        let conn = db.lock();
        let tick_data =
            DegenbotDb::fetch_v4_liquidity_map_on_conn(&conn, managed_pool_id, snapshot_block)
                .unwrap();

        assert_eq!(
            tick_data[&-10].block, snapshot_block,
            "reconstituted tick row must carry the snapshot block, not 0"
        );
    }

    /// The internal compute path derives that block from the pool's committed
    /// marker: an untouched base row keeps the pool's `liquidity_update_block`,
    /// while an event-touched row is re-stamped with the event's block.
    #[test]
    fn compute_v3_liquidity_update_stamps_untouched_rows_with_the_committed_block() {
        let (db, pool_id, addr) = v3_db_with_pool();
        seed_v3_position(
            &db,
            pool_id,
            100,
            I256::try_from(5).unwrap(),
            U128::from(5u64),
        );
        let events = [LiquidityDelta::range(
            ChainPosition::at_log(600, 0),
            -10,
            10,
            I256::try_from(1_000).unwrap(),
        )];

        let conn = db.lock();
        // The pool's committed liquidity clock — the snapshot block its base
        // rows are exact at.
        DegenbotDb::set_v3_liquidity_update_marker_on_conn(&conn, pool_id, 555, 0).unwrap();
        let c = DegenbotDb::compute_v3_liquidity_update_on_conn(&conn, 1, &addr, &events)
            .unwrap()
            .unwrap();

        assert_eq!(
            c.tick_data[&100].block, 555,
            "untouched base row keeps the committed snapshot block, not 0"
        );
        assert_eq!(
            c.tick_data[&-10].block, 600,
            "event-touched row is re-stamped with the event block"
        );
    }

    #[test]
    fn delete_stale_v4_empty_live_deletes_all_rows() {
        let (db, managed_pool_id, _hash) = v4_db_with_pool();
        seed_v4_position(
            &db,
            managed_pool_id,
            -10,
            I256::try_from(1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        seed_v4_position(
            &db,
            managed_pool_id,
            10,
            I256::try_from(-1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        assert_eq!(
            count_rows(
                &db,
                "managed_pool_liquidity_positions",
                "managed_pool_id",
                managed_pool_id
            ),
            2
        );

        {
            let conn = db.lock();
            DegenbotDb::delete_stale_v4_positions_on_conn(&conn, managed_pool_id, &[]).unwrap();
        }

        assert_eq!(
            count_rows(
                &db,
                "managed_pool_liquidity_positions",
                "managed_pool_id",
                managed_pool_id
            ),
            0
        );
    }

    // ── The delta persist paths ────────────────────────────────────────
    //
    // The delta persist must leave the DB in EXACTLY the state the
    // full-map persist leaves: the strongest possible pin is an
    // equivalence test — both persists run on identical inputs into two
    // DBs, then every row of the table must match. Plus: the drained-key
    // delete removes EXACTLY the drained rows (untouched rows survive — the
    // wholesale property the complement delete guarantees), and
    // the dirty-subset compute agrees with the full compute on every key
    // both can see.

    /// Snapshot `(tick, net, gross)` rows for one pool, sorted.
    fn snapshot_positions(conn: &rusqlite::Connection, pool_id: i64) -> Vec<(i32, String, String)> {
        let mut stmt = conn
            .prepare(
                "SELECT tick, liquidity_net, liquidity_gross FROM liquidity_positions \
                 WHERE pool_id = ?1 ORDER BY tick",
            )
            .unwrap();
        let rows = stmt
            .query_map(rusqlite::params![pool_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    /// Seed `n` spaced positions (deterministic values).
    fn seed_v3_deep_map(db: &DegenbotDb, pool_id: i64, n: usize) {
        let mut ticks: Vec<i32> = (0..i32::try_from(n).unwrap())
            .map(|k| 1_000 + 10 * k)
            .collect();
        ticks.sort_unstable();
        let conn = db.lock();
        for (k, &tick) in ticks.iter().enumerate() {
            let net: i64 = if k % 2 == 0 { 500_000 } else { -500_000 };
            conn.execute(
                "INSERT INTO liquidity_positions (pool_id, tick, liquidity_net, liquidity_gross) \
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    pool_id,
                    tick,
                    encode_i256(&I256::try_from(net).unwrap()),
                    encode_u256(&U256::from(1_000_000u64))
                ],
            )
            .unwrap();
        }
    }

    /// The delta persist leaves the DB in exactly the state the full-map
    /// persist leaves: identical inputs → identical rows.
    #[test]
    fn delta_persist_matches_full_persist_state() {
        let (db_full, pool_id_full, addr) = v3_db_with_pool();
        let (db_delta, pool_id_delta, _addr2) = v3_db_with_pool();
        assert_eq!(pool_id_full, pool_id_delta, "same seed → same pool ids");
        for (db, pool_id) in [(&db_full, pool_id_full), (&db_delta, pool_id_delta)] {
            seed_v3_deep_map(db, pool_id, 40);
        }
        // Seeded base: ticks 1000..=1390 step 10 (40 ticks, gross 1_000_000
        // each, one bitmap word).
        let pos = |n: i64| I256::try_from(n).unwrap();
        let events = [
            // Grow an existing tick pair (dirty, survives).
            LiquidityDelta::range(ChainPosition::at_log(100, 0), 1000, 1100, pos(250_000)),
            // Mint a brand-new pair OUTSIDE the seeded range (dirty,
            // survives — the create path).
            LiquidityDelta::range(ChainPosition::at_log(100, 1), 1400, 1500, pos(50_000)),
            // Burn an existing seeded pair to zero (dirty, DRAINED — the
            // per-key delete's target; each tick's gross hits exactly 0).
            LiquidityDelta::range(ChainPosition::at_log(101, 0), 1300, 1390, pos(-1_000_000)),
        ];

        {
            let conn = db_full.lock();
            let c = DegenbotDb::compute_v3_liquidity_update_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap();
            persist_v3(&conn, c.pool_id, &c.tick_data, c.last_event).unwrap();
        }
        {
            let conn = db_delta.lock();
            let delta = DegenbotDb::compute_v3_liquidity_delta_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap();
            assert!(
                !delta.drained_pool,
                "a partial drain must not trip the drained-pool branch"
            );
            assert!(
                delta.drained_ticks.contains(&1300) && delta.drained_ticks.contains(&1390),
                "the burned pair must be the drained set"
            );
            DegenbotDb::persist_v3_liquidity_delta_on_conn(&conn, &delta).unwrap();
        }

        let (snap_full, snap_delta) = {
            let c1 = db_full.lock();
            let c2 = db_delta.lock();
            (
                snapshot_positions(&c1, pool_id_full),
                snapshot_positions(&c2, pool_id_delta),
            )
        };
        assert_eq!(
            snap_full, snap_delta,
            "delta persist must reach the full persist's exact state"
        );
        // And the untouched rows must have SURVIVED on both paths (the map
        // was deep; the events touched a few keys).
        assert_eq!(
            snap_full.len(),
            40,
            "40 seeded + 2 minted - 2 drained = 40 rows"
        );
    }

    /// The dirty-subset compute agrees with the full compute on every key
    /// the full map contains (the dirty overlay is the full map's projection
    /// restricted to the touched keys; untouched keys pass through).
    #[test]
    fn delta_compute_matches_full_compute_projection() {
        let (db, pool_id, addr) = v3_db_with_pool();
        seed_v3_deep_map(&db, pool_id, 30);
        let pos = |n: i64| I256::try_from(n).unwrap();
        let events = [
            LiquidityDelta::range(ChainPosition::at_log(100, 0), 1000, 1100, pos(125_000)),
            LiquidityDelta::range(ChainPosition::at_log(100, 1), 1160, 1200, pos(-1_000_000)),
        ];
        let (full, delta) = {
            let conn = db.lock();
            let full = DegenbotDb::compute_v3_liquidity_update_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap();
            let delta = DegenbotDb::compute_v3_liquidity_delta_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap();
            (full, delta)
        };
        // Every dirty tick the full map tracks must appear in the delta with
        // the SAME value; drained keys must match absence.
        let projected = derive_liquidity_delta_from_computed(&full, &events);
        assert_eq!(projected.tick_data, delta.tick_data);
        assert_eq!(projected.drained_ticks, delta.drained_ticks);
        assert_eq!(projected.last_event, delta.last_event);
    }

    /// The dirty-subset compute must not claim full-map emptiness: an existing
    /// pool keeps untouched live ticks while the events drain the touched pair,
    /// so the delta names only the touched keys and the untouched rows survive
    /// the persist.
    #[test]
    fn partial_drain_on_existing_pool_does_not_claim_drained_pool() {
        let (db, pool_id, addr) = v3_db_with_pool();
        let gross = U256::from(1_000_000u64);
        let net = |n: i64| encode_i256(&I256::try_from(n).unwrap());
        {
            let conn = db.lock();
            for (tick, liquidity_net) in [
                (-10, 1_000_000),
                (10, -1_000_000),
                (100, 1_000_000),
                (110, -1_000_000),
            ] {
                conn.execute(
                    "INSERT INTO liquidity_positions (pool_id, tick, liquidity_net,                      liquidity_gross) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![pool_id, tick, net(liquidity_net), encode_u256(&gross)],
                )
                .unwrap();
            }
        }
        // Burn the (-10, 10) range to zero: its two ticks are the whole dirty
        // key set, while (100, 110) stay live and untouched.
        let events = [LiquidityDelta::range(
            ChainPosition::at_log(200, 0),
            -10,
            10,
            I256::try_from(-1_000_000).unwrap(),
        )];
        {
            let conn = db.lock();
            let delta = DegenbotDb::compute_v3_liquidity_delta_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap();
            assert!(
                !delta.drained_pool,
                "a subset-empty dirty map is not a drained pool: the untouched ticks are live"
            );
            assert_eq!(
                delta.drained_ticks,
                vec![-10, 10],
                "only the touched keys drain"
            );
            assert!(
                delta.tick_data.is_empty(),
                "the dirty subset has no survivors"
            );
            DegenbotDb::persist_v3_liquidity_delta_on_conn(&conn, &delta).unwrap();
        }
        let conn = db.lock();
        assert_eq!(
            snapshot_positions(&conn, pool_id),
            vec![
                (100, net(1_000_000), encode_u256(&gross)),
                (110, net(-1_000_000), encode_u256(&gross)),
            ],
            "the untouched ticks must survive the delta persist"
        );
    }

    // ── the chunk-new (empty-base) fallback seam ───────────────────────
    //
    // A pool whose row is created by THIS chunk's `PoolCreated` upsert has no
    // committed base, so the pre-transaction PLAN compute (empty base + the
    // chunk's events, sentinel `pool_id`) and the NO-PLAN FALLBACK seam's DIRTY
    // compute (a just-upserted EMPTY row + the same events) must reach the same
    // write set. Two asymmetries are asserted per side, never equal:
    //
    // (a) the plan delta carries the sentinel `pool_id` 0 (no row existed to
    //     key yet) while the dirty compute carries the real row id — the apply
    //     keys the plan's delta to that id before persisting.
    // (b) the plan delta sets `drained_pool` from the full map's emptiness
    //     while the dirty subset always reports `false`: it reads only the
    //     touched keys, so a subset-empty map is not a drained pool. The
    //     outcomes are equivalent by drain-implies-touch (a tick's gross only
    //     moves via an event touching it, so a fully-drained pool's every base
    //     tick lands in `drained_ticks`), but the SQL differs: complement
    //     delete-all vs per-key deletes.

    /// Compare a chunk-new PLAN delta (`compute_*_liquidity_update_for_new_pool`
    /// plus `derive_liquidity_delta_from_computed`) against the fallback seam's
    /// dirty compute delta over a just-upserted EMPTY row.
    ///
    /// Spacing is asserted equal as well: the plan's spacing is the
    /// caller-supplied creation-row value while the dirty compute's is read
    /// back from the upserted row, so the pin is that both sources agree.
    fn assert_fallback_seam_delta_matches_the_plan(
        plan: &LiquidityWriteSet,
        dirty: &LiquidityWriteSet,
        real_pool_id: i64,
        expect_plan_drained_pool: bool,
    ) {
        assert_eq!(
            plan.tick_spacing, dirty.tick_spacing,
            "creation-row spacing must equal the upserted row's read-back spacing"
        );
        assert_eq!(plan.pool_id, 0, "the plan delta keeps the sentinel pool_id");
        assert_eq!(
            dirty.pool_id, real_pool_id,
            "the dirty compute resolves the real row id"
        );
        assert!(
            !dirty.drained_pool,
            "asymmetry (b): the dirty subset cannot see untouched ticks and always reports drained_pool = false"
        );
        assert_eq!(
            plan.drained_pool, expect_plan_drained_pool,
            "asymmetry (b): the plan delta sets drained_pool from the full map's emptiness"
        );
        assert_eq!(plan.tick_data, dirty.tick_data, "same survive set");
        assert_eq!(plan.drained_ticks, dirty.drained_ticks, "same drained keys");
        assert_eq!(plan.last_event, dirty.last_event, "same stamp");
    }

    /// One liquidity event; `liquidity_delta` is signed (Burn negative).
    fn ev(
        block_number: u64,
        log_index: u64,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i64,
    ) -> LiquidityDelta {
        LiquidityDelta::range(
            ChainPosition::at_log(block_number, log_index),
            tick_lower,
            tick_upper,
            I256::try_from(liquidity_delta).unwrap(),
        )
    }

    /// Chunk-new activity one chunk deep: mint two ranges, then burn one back
    /// to gross=0. The burned pair drains; the minted pair survives.
    fn chunk_new_mint_burn_events() -> Vec<LiquidityDelta> {
        vec![
            ev(100, 0, -10, 10, 1_000_000),
            ev(100, 1, 100, 110, 250_000),
            ev(101, 0, 100, 110, -250_000),
        ]
    }

    /// Two mints, both burned back to gross=0 in the SAME chunk: every tick of
    /// the chunk-new pool is pruned, so the post-apply map is empty.
    fn chunk_new_fully_drained_events() -> Vec<LiquidityDelta> {
        vec![
            ev(100, 0, -10, 10, 500_000),
            ev(100, 1, 100, 110, 250_000),
            ev(101, 0, -10, 10, -500_000),
            ev(101, 1, 100, 110, -250_000),
        ]
    }

    /// Two mints then a ZERO-delta event last: the apply loop skips it before
    /// any mutation, so it neither dirties ticks nor advances the stamp.
    fn chunk_new_zero_delta_events() -> Vec<LiquidityDelta> {
        vec![
            ev(100, 0, -10, 10, 1_000_000),
            ev(100, 1, 100, 110, 250_000),
            ev(102, 0, 200, 210, 0),
        ]
    }

    /// Chunk-new pool, mint then burn within one chunk: the empty-base plan
    /// delta equals the fallback seam's dirty compute over the just-upserted
    /// empty row — same survive ticks, same drained keys, same stamp (partial
    /// drain, so neither side trips the drained-pool branch).
    #[test]
    fn v3_chunk_new_mint_burn_fallback_seam_delta_matches_the_plan() {
        let (db, pool_id, addr) = v3_db_with_pool();
        let events = chunk_new_mint_burn_events();
        let plan = derive_liquidity_delta_from_computed(
            &DegenbotDb::compute_v3_liquidity_update_for_new_pool(10, &events)
                .expect("new-pool compute"),
            &events,
        );
        let dirty = {
            let conn = db.lock();
            DegenbotDb::compute_v3_liquidity_delta_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap()
        };
        assert_fallback_seam_delta_matches_the_plan(&plan, &dirty, pool_id, false);
        assert_eq!(
            plan.drained_ticks,
            vec![100, 110],
            "the burned pair's ticks are the drained set"
        );
    }

    /// Chunk-new pool minted and fully burned in one chunk: every tick of the
    /// row prunes, so the two deltas agree on an EMPTY survive set and name
    /// EVERY tick as drained (drain-implies-touch), while asymmetry (b) keeps
    /// `drained_pool` true only on the plan side.
    #[test]
    fn v3_chunk_new_full_drain_fallback_seam_delta_reports_drained_pool() {
        let (db, pool_id, addr) = v3_db_with_pool();
        let events = chunk_new_fully_drained_events();
        let plan = derive_liquidity_delta_from_computed(
            &DegenbotDb::compute_v3_liquidity_update_for_new_pool(10, &events)
                .expect("new-pool compute"),
            &events,
        );
        let dirty = {
            let conn = db.lock();
            DegenbotDb::compute_v3_liquidity_delta_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap()
        };
        assert_fallback_seam_delta_matches_the_plan(&plan, &dirty, pool_id, true);
        assert!(
            plan.tick_data.is_empty(),
            "a fully-drained chunk-new pool has no survive ticks"
        );
        assert_eq!(
            dirty.drained_ticks,
            vec![-10, 10, 100, 110],
            "per-key deletes must cover every tick the complement delete-all would"
        );
    }

    /// Chunk-new pool with a zero-delta event LAST: the plan compute and the
    /// fallback seam both skip it before mutating, so its ticks never enter the
    /// write set and the stamp stays at the last NON-zero event.
    #[test]
    fn v3_chunk_new_zero_delta_event_skipped_by_plan_and_fallback_seam() {
        let (db, pool_id, addr) = v3_db_with_pool();
        let events = chunk_new_zero_delta_events();
        let plan = derive_liquidity_delta_from_computed(
            &DegenbotDb::compute_v3_liquidity_update_for_new_pool(10, &events)
                .expect("new-pool compute"),
            &events,
        );
        let dirty = {
            let conn = db.lock();
            DegenbotDb::compute_v3_liquidity_delta_on_conn(&conn, 1, &addr, &events)
                .unwrap()
                .unwrap()
        };
        assert_fallback_seam_delta_matches_the_plan(&plan, &dirty, pool_id, false);
        let last_non_zero = BlockLog {
            block: 100,
            log_index: 1,
        };
        assert_eq!(
            plan.last_event,
            Some(last_non_zero),
            "a zero-delta event must not advance the stamp"
        );
        for tick in [200, 210] {
            assert!(
                !plan.tick_data.contains_key(&tick),
                "a zero-delta event must not create tick {tick}"
            );
            assert!(
                !plan.drained_ticks.contains(&tick),
                "a zero-delta event's ticks are never dirty, so never drained"
            );
        }
    }

    /// V4 mirror of the mint-then-burn case: the empty-base plan delta equals
    /// the fallback seam's dirty compute over the just-upserted empty
    /// `uniswap_v4_pools` row (the table target is chosen at persist time, the
    /// math is the V3 math).
    #[test]
    fn v4_chunk_new_mint_burn_fallback_seam_delta_matches_the_plan() {
        let (db, managed_pool_id, hash) = v4_db_with_pool();
        let events = chunk_new_mint_burn_events();
        let plan = derive_liquidity_delta_from_computed(
            &DegenbotDb::compute_v4_liquidity_update_for_new_pool(10, &events)
                .expect("new-pool compute"),
            &events,
        );
        let dirty = {
            let conn = db.lock();
            DegenbotDb::compute_v4_liquidity_delta_on_conn(&conn, &hash, 1, &events)
                .unwrap()
                .unwrap()
        };
        assert_fallback_seam_delta_matches_the_plan(&plan, &dirty, managed_pool_id, false);
        assert_eq!(plan.drained_ticks, vec![100, 110]);
    }

    /// V4 mirror of the fully-drained chunk-new pool: both deltas agree on an
    /// empty survive set and a complete drained-key set; asymmetry (b) is the
    /// only divergence.
    #[test]
    fn v4_chunk_new_full_drain_fallback_seam_delta_reports_drained_pool() {
        let (db, managed_pool_id, hash) = v4_db_with_pool();
        let events = chunk_new_fully_drained_events();
        let plan = derive_liquidity_delta_from_computed(
            &DegenbotDb::compute_v4_liquidity_update_for_new_pool(10, &events)
                .expect("new-pool compute"),
            &events,
        );
        let dirty = {
            let conn = db.lock();
            DegenbotDb::compute_v4_liquidity_delta_on_conn(&conn, &hash, 1, &events)
                .unwrap()
                .unwrap()
        };
        assert_fallback_seam_delta_matches_the_plan(&plan, &dirty, managed_pool_id, true);
        assert!(plan.tick_data.is_empty());
        assert_eq!(dirty.drained_ticks, vec![-10, 10, 100, 110]);
    }

    /// V4 mirror of the zero-delta-skip case: the skipped event leaves both
    /// write sets and both stamps at the last non-zero event.
    #[test]
    fn v4_chunk_new_zero_delta_event_skipped_by_plan_and_fallback_seam() {
        let (db, managed_pool_id, hash) = v4_db_with_pool();
        let events = chunk_new_zero_delta_events();
        let plan = derive_liquidity_delta_from_computed(
            &DegenbotDb::compute_v4_liquidity_update_for_new_pool(10, &events)
                .expect("new-pool compute"),
            &events,
        );
        let dirty = {
            let conn = db.lock();
            DegenbotDb::compute_v4_liquidity_delta_on_conn(&conn, &hash, 1, &events)
                .unwrap()
                .unwrap()
        };
        assert_fallback_seam_delta_matches_the_plan(&plan, &dirty, managed_pool_id, false);
        assert_eq!(
            plan.last_event,
            Some(BlockLog {
                block: 100,
                log_index: 1
            })
        );
        for tick in [200, 210] {
            assert!(!plan.tick_data.contains_key(&tick));
            assert!(!plan.drained_ticks.contains(&tick));
        }
    }

    #[test]
    fn apply_v4_full_drain_empties_tables_and_stamps_marker() {
        let (db, managed_pool_id, hash) = v4_db_with_pool();
        seed_v4_position(
            &db,
            managed_pool_id,
            -10,
            I256::try_from(1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        seed_v4_position(
            &db,
            managed_pool_id,
            10,
            I256::try_from(-1_000_000).unwrap(),
            U128::from(1_000_000u64),
        );
        let pos = |n: i64| I256::try_from(n).unwrap();
        let events = [
            LiquidityDelta::range(ChainPosition::at_log(200, 0), -10, 10, pos(500_000)),
            LiquidityDelta::range(ChainPosition::at_log(200, 1), 100, 110, pos(250_000)),
            LiquidityDelta::range(ChainPosition::at_log(201, 0), -10, 10, pos(-1_500_000)),
            LiquidityDelta::range(ChainPosition::at_log(202, 0), 100, 110, pos(-250_000)),
        ];
        {
            let conn = db.lock();
            let computed =
                DegenbotDb::compute_v4_liquidity_update_on_conn(&conn, &hash, 1, &events)
                    .unwrap()
                    .unwrap();
            DegenbotDb::persist_v4_liquidity_update_on_conn(
                &conn,
                computed.pool_id,
                &computed.tick_data,
                computed.last_event,
            )
            .unwrap();
        }

        assert_eq!(
            count_rows(
                &db,
                "managed_pool_liquidity_positions",
                "managed_pool_id",
                managed_pool_id
            ),
            0
        );
        let conn = db.lock();
        let marker: (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT liquidity_update_block, liquidity_update_log_index FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
                rusqlite::params![managed_pool_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(marker, (Some(202), Some(0)));
    }

    // ── a stored mixed-case identity ───────────────────────────────────

    /// A row stored with mixed-case `pool_hash` text is the same pool: the canonical
    /// read reaches it through the case-insensitive retry, so its
    /// `ModifyLiquidity` events are computed rather than silently dropped.
    #[test]
    fn mixed_case_v4_row_resolves_for_canonical_and_mixed_case_reads() {
        let (db, managed_pool_id, canonical) = v4_db_with_pool();
        let manager = address!("0xbBbBbBbbBbBbBbbBbBBBBBBBBbbbBbBbBbbBbbBb");
        let mixed = format!("0x{}", canonical.strip_prefix("0x").unwrap().to_uppercase());
        assert_ne!(mixed, canonical, "the mixed-case spelling differs as text");
        {
            let conn = db.lock();
            let updated = conn
                .execute(
                    "UPDATE uniswap_v4_pools SET pool_hash = ?1 WHERE managed_pool_id = ?2",
                    rusqlite::params![&mixed, managed_pool_id],
                )
                .unwrap();
            assert_eq!(updated, 1, "the fixture's row is the one re-spelled");
        }
        let events = chunk_new_mint_burn_events();
        let conn = db.lock();
        for lookup in [canonical.as_str(), mixed.as_str()] {
            let state = DegenbotDb::fetch_v4_pool_update_state_on_conn(&conn, lookup, 1)
                .unwrap()
                .expect("a mixed-case row is the same pool");
            assert_eq!(state.pool_id, managed_pool_id);
            assert_eq!(state.tick_spacing, 10);

            let scoped = DegenbotDb::fetch_v4_pool_update_state_for_manager_on_conn(
                &conn, lookup, 1, manager,
            )
            .unwrap()
            .expect("the manager-qualified read finds it too");
            assert_eq!(scoped.pool_id, managed_pool_id);

            let delta = DegenbotDb::compute_v4_liquidity_delta_on_conn(&conn, lookup, 1, &events)
                .unwrap()
                .expect("the event is not dropped for a mixed-case row");
            assert_eq!(delta.pool_id, managed_pool_id);
            assert!(
                !delta.tick_data.is_empty(),
                "the event's ticks are applied, not skipped"
            );

            let scoped_delta = DegenbotDb::compute_v4_liquidity_delta_for_manager_on_conn(
                &conn, lookup, 1, manager, &events,
            )
            .unwrap()
            .expect("the manager-qualified compute finds it too");
            assert_eq!(scoped_delta.tick_data, delta.tick_data);
        }
    }
}
