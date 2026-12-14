//! Pool discovery DB writers — the PoolCreated-event apply fns.
//!
//! Port of `cli/pool_updater_configs.py`'s `update_v2_pools` / `update_v3_pools`
//! / `update_v4_pools` `SQLAlchemy`
//! upsert loops. The Python event fetch + ABI decode + RPC fee lookup stay as
//! the shell (`stays-python`); the Rust core owns the get-or-create-token
//! escalate + the polymorphic pool-row insert + the
//! `ExchangeTable.last_update_block` stamp.
//!
//! # The polymorphic two-step insert
//!
//! V2/V3 pools use joined-table inheritance: a base `pools` row (carrying
//! `kind` + `token0_id`/`token1_id` + `exchange_id`) + a per-subclass detail
//! row (`pool_id` = the base `pools.id`, carrying the fee / tick-spacing
//! columns). [`DegenbotDb::upsert_v2_pools`] / [`upsert_v3_pools`] replicate
//! the `SQLAlchemy` `session.add(database_type(**kwargs))` trajectory as an
//! `INSERT INTO pools` → take `last_insert_rowid` → `INSERT INTO <subclass> …` pair.
//!
//! V4 pools use a separate polymorphic base (`managed_pools`, discriminator
//! `kind='uniswap_v4'`, `manager_id`) + the `uniswap_v4_pools` detail row
//! (`managed_pool_id` = the base id). [`DegenbotDb::upsert_v4_pools`]
//! resolves the `PoolManagerTable` id from the manager address (one `SELECT`)
//! then writes both tables as two multi-row `INSERT`s over the same row chunks,
//! taking each base id from `INSERT … RETURNING id` so an id is always the id its
//! own row received.
//!
//! # Address storage
//!
//! Addresses are stored EIP-55-checksummed (`Address::to_checksum(None)`),
//! matching the Python `get_checksum_address` + the read seams
//! ([`crate::read::DegenbotDb::fetch_pool_by_address`]).
//!
//! # Auto-commit (matches `liquidity_updater.rs`)
//!
//! Each `INSERT`/`UPDATE` is auto-committed by `rusqlite` on the
//! write-capable connection (the established pattern from
//! [`crate::liquidity_updater`]); no explicit `BEGIN`/`COMMIT` wrapper.

#[cfg(any(test, feature = "writer"))]
use std::collections::HashMap;

use alloy::primitives::{Address, B256};
#[cfg(any(test, feature = "writer"))]
use rusqlite::params_from_iter;
use rusqlite::{params, OptionalExtension};

use crate::connection::DegenbotDb;
use crate::error::DbError;
// Pure kind/table projection: no writer dependency, and the ungated detail-exists
// read below resolves through it, so this import must not be gated.
use crate::schema::table;

// ── row-input structs (the PyO3 seam extracts Python args into these) ──────

/// A V2 pool-row to upsert. `stable` is honored only when `kind ==
/// "aerodrome_v2"` (the sole V2 subclass with a `stable` column); `None`
/// for the other V2 families.
#[derive(Debug, Clone)]
pub struct V2PoolRowInput {
    /// The pool contract address (stored checksummed).
    pub address: Address,
    /// Token0 address (get-or-create'd into `erc20_tokens`).
    pub token0_address: Address,
    /// Token1 address.
    pub token1_address: Address,
    /// Fee for token0 swaps (the V2 `fee_token0` column).
    pub fee_token0: i64,
    /// Fee for token1 swaps (`fee_token1`).
    pub fee_token1: i64,
    /// Stable-pool flag — `Some` for Aerodrome, `None` for the rest.
    pub stable: Option<bool>,
}

/// A V3 pool-row to upsert.
#[derive(Debug, Clone)]
pub struct V3PoolRowInput {
    /// The pool contract address.
    pub address: Address,
    pub token0_address: Address,
    pub token1_address: Address,
    /// Swap fee (stored in both `fee_token0` + `fee_token1`, matching the
    /// Python `fee_token0=fee, fee_token1=fee` trajectory).
    pub fee: i64,
    /// V3 tick spacing.
    pub tick_spacing: i64,
}

/// A V4 pool-row to upsert. The `manager_id` is resolved inside
/// [`DegenbotDb::upsert_v4_pools`] from the passed `manager_address` (one
/// `SELECT` per batch), matching the Python `session.scalar(select(
/// PoolManagerTable).where(address == exchange.factory))` lookup.
#[derive(Debug, Clone)]
pub struct V4PoolRowInput {
    /// The V4 pool id as a 0x-prefixed 66-char hex string. The writer stores its
    /// canonical lowercase `B256` text.
    pub pool_hash: String,
    /// The hooks contract address.
    pub hooks: Address,
    pub currency0_address: Address,
    pub currency1_address: Address,
    /// Swap fee (stored in both `fee_currency0` + `fee_currency1`).
    pub fee: i64,
    pub tick_spacing: i64,
}

/// One textual form per V4 `PoolId`: the canonical lowercase `B256` text the
/// `pool_hash` index, the readers, and every identity comparison agree on — so a
/// mixed-case spelling arriving through a writer seam cannot split one pool
/// across two keys.
///
/// Text that is no `PoolId` is stored lowercased as given: the readers that must
/// interpret it as an identity refuse it loudly (`v4_pool_bootstrap_states`), and
/// this writer never drops a caller's row over its own spelling.
#[cfg(any(test, feature = "writer"))]
fn canonical_pool_hash(pool_hash: &str) -> String {
    pool_hash.parse::<B256>().map_or_else(
        |_| pool_hash.to_ascii_lowercase(),
        |pool_id| pool_id.to_string(),
    )
}

// ── the writer substrate ───────────────────────────────────────────────────

impl DegenbotDb {
    /// Resolve a `PoolManagerTable` row id by `(chain, address)`. Read seam
    /// for the V4 discovery upsert (the manager lookup the Python path did
    /// inline via `session.scalar(select(PoolManagerTable)…)`).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    pub fn fetch_pool_manager_id_by_address(
        &self,
        chain: i64,
        address: &str,
    ) -> Result<Option<i64>, DbError> {
        let conn = self.lock();
        Self::fetch_pool_manager_id_by_address_on_conn(&conn, chain, address)
    }

    /// The single-transaction-bound variant of
    /// [`Self::fetch_pool_manager_id_by_address`].
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    pub(crate) fn fetch_pool_manager_id_by_address_on_conn(
        conn: &rusqlite::Connection,
        chain: i64,
        address: &str,
    ) -> Result<Option<i64>, DbError> {
        Ok(conn
            .query_row(
                "SELECT id FROM pool_managers WHERE chain = ?1 AND address = ?2",
                params![chain, address],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Insert a batch of V2 pool rows (polymorphic base + subclass detail).
    ///
    /// For each [`V2PoolRowInput`]: get-or-create the two `erc20_tokens` rows,
    /// `INSERT INTO pools (address, chain, kind, token0_id, token1_id,
    /// exchange_id)` → take `last_insert_rowid` → `INSERT INTO
    /// <subclass_table> (pool_id, fee_token0, fee_token1, fee_denominator
    /// [, stable])`. The subclass table is resolved from `kind` via
    /// [`table::v2_v3_subclass_table`]; the `stable` column is included only
    /// for `kind == "aerodrome_v2"` (+ then only when the row's `stable` is
    /// `Some`).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any insert failure (e.g. a duplicate
    /// `(address, chain)` raising `SQLITE_CONSTRAINT` — matching the Python
    /// `session.add` trajectory's `IntegrityError`), or
    /// [`DbError::Decode`] if `kind` is not a known V2 family discriminator.
    #[cfg(any(test, feature = "writer"))]
    pub fn upsert_v2_pools(
        &self,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V2PoolRowInput],
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::upsert_v2_pools_on_conn(&conn, chain, kind, exchange_id, fee_denominator, rows)
    }

    /// The single-transaction-bound variant of [`Self::upsert_v2_pools`]
    /// Accepts a borrowed [`rusqlite::Connection`] (a chunk-loop
    /// `Transaction` derefs to one) so the pool-updater chunk loop can write a
    /// batch under ONE connection + ONE transaction. The token escalate uses
    /// [`Self::get_or_create_erc20_token_on_conn`] on the SAME borrowed conn —
    /// no re-lock → no `parking_lot` non-reentrant deadlock.
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn upsert_v2_pools_on_conn(
        conn: &rusqlite::Connection,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V2PoolRowInput],
    ) -> Result<(), DbError> {
        let sub = table::v2_v3_subclass_table(kind)
            .ok_or_else(|| DbError::Decode(format!("not a V2/V3 kind: {kind:?}")))?;
        if !table::is_v2_kind(kind) {
            return Err(DbError::Decode(format!("not a V2 kind: {kind:?}")));
        }
        let is_aerodrome = kind == "aerodrome_v2";
        for r in rows {
            let token0_id = Self::get_or_create_erc20_token_on_conn(
                conn,
                chain,
                &r.token0_address.to_checksum(None),
                None,
                None,
                None,
            )?;
            let token1_id = Self::get_or_create_erc20_token_on_conn(
                conn,
                chain,
                &r.token1_address.to_checksum(None),
                None,
                None,
                None,
            )?;
            conn.execute(
                "INSERT INTO pools (address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    r.address.to_checksum(None),
                    chain,
                    kind,
                    token0_id,
                    token1_id,
                    exchange_id,
                ],
            )?;
            let pool_id = conn.last_insert_rowid();
            if is_aerodrome {
                conn.execute(
                    &format!(
                        "INSERT INTO {sub} (pool_id, fee_token0, fee_token1, fee_denominator, \
                         stable) VALUES (?1, ?2, ?3, ?4, ?5)"
                    ),
                    params![
                        pool_id,
                        r.fee_token0,
                        r.fee_token1,
                        fee_denominator,
                        r.stable
                    ],
                )?;
            } else {
                conn.execute(
                    &format!(
                        "INSERT INTO {sub} (pool_id, fee_token0, fee_token1, fee_denominator) \
                         VALUES (?1, ?2, ?3, ?4)"
                    ),
                    params![pool_id, r.fee_token0, r.fee_token1, fee_denominator],
                )?;
            }
        }
        Ok(())
    }

    /// Refresh ONE existing V2 pool's fee columns (and, for an Aerodrome row, its
    /// `stable` flag) in place - the bootstrap rerun's dynamic-pool refresh. Never
    /// inserts, never touches the base row or the seeded `fee_denominator`; the
    /// caller has already validated the pool's token identity against the stored
    /// row, and writes inside the final anchored commit.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on the update failure or [`DbError::Decode`] if
    /// `kind` is not a V2 family discriminator.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn refresh_v2_pool_fees_on_conn(
        conn: &rusqlite::Connection,
        kind: &str,
        pool_id: i64,
        fee_token0: i64,
        fee_token1: i64,
        stable: Option<bool>,
    ) -> Result<(), DbError> {
        let sub = table::v2_v3_subclass_table(kind)
            .ok_or_else(|| DbError::Decode(format!("not a V2/V3 kind: {kind:?}")))?;
        if !table::is_v2_kind(kind) {
            return Err(DbError::Decode(format!("not a V2 kind: {kind:?}")));
        }
        if kind == "aerodrome_v2" {
            let stable = stable.ok_or_else(|| {
                DbError::Decode(
                    "an aerodrome_v2 fee refresh must carry its stable flag".to_string(),
                )
            })?;
            conn.execute(
                &format!(
                    "UPDATE {sub} SET fee_token0 = ?2, fee_token1 = ?3, stable = ?4 \
                     WHERE pool_id = ?1"
                ),
                params![pool_id, fee_token0, fee_token1, stable],
            )?;
        } else {
            conn.execute(
                &format!("UPDATE {sub} SET fee_token0 = ?2, fee_token1 = ?3 WHERE pool_id = ?1"),
                params![pool_id, fee_token0, fee_token1],
            )?;
        }
        Ok(())
    }

    /// Insert a batch of V3 pool rows (polymorphic base + subclass detail).
    ///
    /// For each row: get-or-create the two tokens, `INSERT INTO pools`,
    /// then `INSERT INTO <subclass_table> (pool_id, tick_spacing,
    /// fee_token0, fee_token1, fee_denominator)` — the `liquidity_update_block`
    /// / `liquidity_update_log_index` columns are left `NULL` (the defaults,
    /// matching the Python ORM `None` until the liquidity updater stamps them).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on an insert failure or
    /// [`DbError::Decode`] if `kind` is not a V3 family discriminator.
    #[cfg(any(test, feature = "writer"))]
    pub fn upsert_v3_pools(
        &self,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V3PoolRowInput],
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::upsert_v3_pools_on_conn(&conn, chain, kind, exchange_id, fee_denominator, rows)
    }

    /// The single-transaction-bound variant of [`Self::upsert_v3_pools`]
    /// See [`Self::upsert_v2_pools_on_conn`].
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn upsert_v3_pools_on_conn(
        conn: &rusqlite::Connection,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        fee_denominator: i64,
        rows: &[V3PoolRowInput],
    ) -> Result<(), DbError> {
        let sub = table::v2_v3_subclass_table(kind)
            .ok_or_else(|| DbError::Decode(format!("not a V2/V3 kind: {kind:?}")))?;
        if !table::is_v3_kind(kind) {
            return Err(DbError::Decode(format!("not a V3 kind: {kind:?}")));
        }
        for r in rows {
            let token0_id = Self::get_or_create_erc20_token_on_conn(
                conn,
                chain,
                &r.token0_address.to_checksum(None),
                None,
                None,
                None,
            )?;
            let token1_id = Self::get_or_create_erc20_token_on_conn(
                conn,
                chain,
                &r.token1_address.to_checksum(None),
                None,
                None,
                None,
            )?;
            conn.execute(
                "INSERT INTO pools (address, chain, kind, token0_id, token1_id, exchange_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    r.address.to_checksum(None),
                    chain,
                    kind,
                    token0_id,
                    token1_id,
                    exchange_id,
                ],
            )?;
            let pool_id = conn.last_insert_rowid();
            conn.execute(
                &format!(
                    "INSERT INTO {sub} (pool_id, tick_spacing, fee_token0, fee_token1, \
                     fee_denominator) VALUES (?1, ?2, ?3, ?4, ?5)"
                ),
                params![pool_id, r.tick_spacing, r.fee, r.fee, fee_denominator],
            )?;
        }
        Ok(())
    }

    /// Refresh ONE existing V3 pool's fee columns in place - the bootstrap rerun's
    /// dynamic-pool refresh. Never inserts, never touches the base row, the seeded
    /// `fee_denominator`, or the tick rows; the caller has already validated the
    /// pool's token identity against the stored row, and writes inside the final
    /// anchored commit alongside the rebuilt map.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on the update failure or [`DbError::Decode`] if
    /// `kind` is not a V3 family discriminator.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn refresh_v3_pool_fees_on_conn(
        conn: &rusqlite::Connection,
        kind: &str,
        pool_id: i64,
        fee: i64,
    ) -> Result<(), DbError> {
        let sub = table::v2_v3_subclass_table(kind)
            .ok_or_else(|| DbError::Decode(format!("not a V2/V3 kind: {kind:?}")))?;
        if !table::is_v3_kind(kind) {
            return Err(DbError::Decode(format!("not a V3 kind: {kind:?}")));
        }
        conn.execute(
            &format!("UPDATE {sub} SET fee_token0 = ?2, fee_token1 = ?3 WHERE pool_id = ?1"),
            params![pool_id, fee, fee],
        )?;
        Ok(())
    }

    /// Insert a batch of V4 pool rows (separate `managed_pools` polymorphic
    /// base + `uniswap_v4_pools` detail).
    ///
    /// Resolves the `PoolManagerTable` id from `manager_address` (one
    /// `SELECT`); returns [`DbError::Decode`] if no manager row matches (the
    /// Python path `assert manager_in_db is not None`). The rows are written in
    /// chunks: get-or-create the chunk's currency tokens, `INSERT INTO
    /// managed_pools (kind, manager_id) … RETURNING id`, then one `INSERT INTO
    /// uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id,
    /// currency1_id, fee_currency0, fee_currency1, fee_denominator,
    /// tick_spacing)` over the same chunk (the
    /// `liquidity_update_block`/`log_index` left `NULL`). Each stored
    /// `pool_hash` is the canonical lowercase `B256` text.
    ///
    /// The returned ids are the `managed_pools` ids in row order.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on an insert failure or [`DbError::Decode`]
    /// if the manager is not found or the base insert does not answer one id per
    /// row.
    #[cfg(any(test, feature = "writer"))]
    pub fn upsert_v4_pools(
        &self,
        chain: i64,
        manager_address: &str,
        fee_denominator: i64,
        rows: &[V4PoolRowInput],
    ) -> Result<Vec<i64>, DbError> {
        let conn = self.lock();
        Self::upsert_v4_pools_on_conn(&conn, chain, manager_address, fee_denominator, rows)
    }

    /// Apply the v18 step: create the identity record and backfill it from every
    /// existing V4 row, inside the caller's step transaction.
    ///
    /// A legacy file can carry ONE identity on TWO managed pools — nothing
    /// prevented that before the `UNIQUE (manager_id, pool_hash)` constraint
    /// existed — and such a file is REFUSED by name here: the check below states
    /// which identity collides and how many rows carry it, the step's transaction
    /// rolls back, and the database stays at v17. That is deliberate. An
    /// `INSERT OR IGNORE` would suppress the violation instead, silently leaving
    /// one of the pools with NO identity record: it would then be un-nameable, a
    /// later `find_or_create` would miss the lookup and mint a THIRD
    /// `managed_pools` row, and the cross-wiring this record exists to remove
    /// would come back through the migration path.
    ///
    /// The collision is a repairable input, not corruption of the new record: an
    /// operator resolves it by deciding which managed pool owns the identity and
    /// deleting (or re-pointing) the other V4 row before upgrading again.
    ///
    /// # Errors
    ///
    /// A `rusqlite` error carrying the named collision when one identity is
    /// carried by several managed pools, the step's own DDL failure, or the
    /// backfill insert's failure (which the UNIQUE constraint still raises as the
    /// backstop).
    pub(crate) fn apply_managed_pool_identities_step(
        conn: &rusqlite::Connection,
    ) -> Result<(), rusqlite::Error> {
        conn.execute_batch(crate::migrations::MANAGED_POOL_IDENTITIES_DDL)?;
        Self::backfill_managed_pool_identities(conn)
    }

    /// The v19 step: rebuild the identity record under the strict hash CHECK and
    /// re-backfill it with CANONICAL hashes (IN5VQV review B5-S2).
    ///
    /// A row whose legacy hash is not a `PoolId` is refused by name, and so is one
    /// identity carried by two managed pools — after canonicalisation, so an
    /// UPPERCASE spelling collides with its lowercase twin instead of sneaking in
    /// as a second identity.
    ///
    /// # Errors
    ///
    /// A `rusqlite` error carrying the named refusal, or the rebuild's own DDL
    /// failure.
    pub(crate) fn apply_managed_pool_identities_strict_hash_step(
        conn: &rusqlite::Connection,
    ) -> Result<(), rusqlite::Error> {
        conn.execute_batch(
            "DROP TABLE IF EXISTS managed_pool_identities;\
             CREATE TABLE IF NOT EXISTS managed_pool_identities (\n\
             \tmanaged_pool_id INTEGER NOT NULL,\n\
             \tmanager_id INTEGER NOT NULL,\n\
             \tpool_hash VARCHAR(66) NOT NULL,\n\
             \tPRIMARY KEY (managed_pool_id),\n\
             \tUNIQUE (manager_id, pool_hash),\n\
             \tFOREIGN KEY(managed_pool_id) REFERENCES managed_pools (id),\n\
             \tFOREIGN KEY(manager_id) REFERENCES pool_managers (id),\n\
             \tCHECK (length(pool_hash) = 66 AND substr(pool_hash, 1, 2) = '0x'\n\
             \t\tAND pool_hash = lower(pool_hash)\n\
             \t\tAND ltrim(substr(pool_hash, 3), '0123456789abcdef') = '')\n\
             );",
        )?;
        Self::backfill_managed_pool_identities(conn)
    }

    /// Backfill the identity record from the catalogue's V4 rows, CANONICALISING
    /// every hash and refusing anything that is not a `PoolId`.
    ///
    /// The backfill is deliberately three explicit steps rather than one
    /// `INSERT … SELECT`: the hash text a legacy row carries may be an UPPERCASE
    /// (or otherwise non-canonical) spelling that the naming lookup — which
    /// canonicalises — would never find, so the text must be normalised BEFORE it
    /// is stored; and a collision must be named rather than raised as a bare
    /// constraint failure or (worse) silently suppressed.
    ///
    /// # Errors
    ///
    /// A `rusqlite` error carrying the named refusal for a non-`PoolId` hash or a
    /// colliding canonical identity, or an insert failure.
    fn backfill_managed_pool_identities(
        conn: &rusqlite::Connection,
    ) -> Result<(), rusqlite::Error> {
        let rows: Vec<(i64, i64, String)> = {
            let mut statement = conn.prepare(
                "SELECT v4.managed_pool_id, m.manager_id, v4.pool_hash \
                 FROM uniswap_v4_pools v4 JOIN managed_pools m ON m.id = v4.managed_pool_id \
                 ORDER BY v4.managed_pool_id",
            )?;
            let collected = statement
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        };
        let mut canonical: Vec<(i64, i64, String)> = Vec::with_capacity(rows.len());
        for (managed_pool_id, manager_id, hash) in rows {
            let parsed = hash.parse::<B256>().map_err(|_| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
                    Some(format!(
                        "managed pool identity: managed pool {managed_pool_id} carries pool hash \
                         {hash:?}, which is not a PoolId (0x + 64 hex digits); the identity record \
                         cannot name it. Repair or remove that uniswap_v4_pools row and upgrade again"
                    )),
                )
            })?;
            canonical.push((managed_pool_id, manager_id, parsed.to_string()));
        }
        canonical.sort_by(|left, right| (left.1, &left.2).cmp(&(right.1, &right.2)));
        for pair in canonical.windows(2) {
            if pair[0].1 == pair[1].1 && pair[0].2 == pair[1].2 {
                let rows = canonical
                    .iter()
                    .filter(|row| row.1 == pair[0].1 && row.2 == pair[0].2)
                    .count();
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE),
                    Some(format!(
                        "managed pool identity collision: manager {} carries pool hash {} on \
                         {rows} managed pools (after canonicalisation); the identity record \
                         requires one identity per managed pool. Resolve which managed pool owns \
                         the identity (delete or re-point the other uniswap_v4_pools row) and \
                         upgrade again",
                        pair[0].1, pair[0].2
                    )),
                ));
            }
        }
        for (managed_pool_id, manager_id, hash) in canonical {
            conn.execute(
                "INSERT INTO managed_pool_identities \
                 (managed_pool_id, manager_id, pool_hash) VALUES (?1, ?2, ?3)",
                params![managed_pool_id, manager_id, hash],
            )?;
        }
        Ok(())
    }

    /// Whether a V2/V3 pool's family DETAIL row exists, resolved from `kind`
    /// through the schema's own subclass-table projection.
    ///
    /// `true` iff the pool id has a row in its family's subclass table. This is
    /// the read a creation carve-out needs: a base row NAMED at scan time whose
    /// detail never committed is a pool whose creation did not complete (or was
    /// withdrawn), and a snapshot must not be taken for it. A base-only row
    /// answers `false` here; the same row answers `true` once its detail lands.
    ///
    /// Read only — it writes nothing and needs no feature gate.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V2/V3 family discriminator (a V4
    /// kind has no `pools`-keyed subclass table), and [`DbError::Sqlite`] on a
    /// query failure.
    pub fn fetch_family_detail_exists_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        kind: &str,
    ) -> Result<bool, DbError> {
        let table_name = table::v2_v3_subclass_table(kind).ok_or_else(|| {
            DbError::Decode(format!(
                "{kind:?} is not a V2/V3 family discriminator, so pool {pool_id} has no \
                 pools-keyed subclass detail table"
            ))
        })?;
        let found: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM {table_name} WHERE pool_id = ?1"),
            params![pool_id],
            |row| row.get(0),
        )?;
        Ok(found > 0)
    }

    /// The `&self` form of [`Self::fetch_family_detail_exists_on_conn`].
    ///
    /// # Errors
    ///
    /// See [`Self::fetch_family_detail_exists_on_conn`].
    pub fn fetch_family_detail_exists(&self, pool_id: i64, kind: &str) -> Result<bool, DbError> {
        let conn = self.lock();
        Self::fetch_family_detail_exists_on_conn(&conn, pool_id, kind)
    }

    /// Find or create ONE V2/V3 pool's base `pools` row for an identity
    /// `(chain, address)`, returning `(pool_id, created)`.
    ///
    /// The identity is genuinely UNIQUE in the schema —
    /// `ix_liquidity_pool_address_chain` is a UNIQUE index on
    /// `pools (address, chain)` — so the lookup resolves WITHOUT touching any
    /// family detail table and a duplicate creation event resolves the same id
    /// instead of minting a second base row. The row is named here and its
    /// detail is written separately ([`Self::write_v2_pool_detail_on_conn`] /
    /// [`Self::write_v3_pool_detail_on_conn`]), so a creation event never needs a
    /// `MAX(pools.id) + 1` probe.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V2/V3 family discriminator, and
    /// [`DbError::Sqlite`] on any read/insert failure.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn find_or_create_pool_on_conn(
        conn: &rusqlite::Connection,
        chain: i64,
        kind: &str,
        exchange_id: i64,
        address: &str,
        token0_address: &str,
        token1_address: &str,
    ) -> Result<(i64, bool), DbError> {
        if table::v2_v3_subclass_table(kind).is_none() {
            return Err(DbError::Decode(format!("not a V2/V3 kind: {kind:?}")));
        }
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM pools WHERE chain = ?1 AND address = ?2",
                params![chain, address],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok((id, false));
        }
        let token0_id =
            Self::get_or_create_erc20_token_on_conn(conn, chain, token0_address, None, None, None)?;
        let token1_id =
            Self::get_or_create_erc20_token_on_conn(conn, chain, token1_address, None, None, None)?;
        let id: i64 = conn.query_row(
            "INSERT INTO pools (address, chain, kind, token0_id, token1_id, exchange_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
            params![address, chain, kind, token0_id, token1_id, exchange_id],
            |r| r.get(0),
        )?;
        Ok((id, true))
    }

    /// Write ONE V2 pool's subclass detail onto an already-named `pool_id`.
    ///
    /// Detail only: this door never creates a `pools` base row, so it cannot mint
    /// a second identity for a pool a creation event already named.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V2 kind, and [`DbError::Sqlite`]
    /// on any write failure.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn write_v2_pool_detail_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        kind: &str,
        fee_token0: i64,
        fee_token1: i64,
        fee_denominator: i64,
        stable: Option<bool>,
    ) -> Result<(), DbError> {
        let sub = Self::v2_detail_table(kind)?;
        if kind == "aerodrome_v2" {
            let stable = stable.ok_or_else(|| {
                DbError::Decode(
                    "an aerodrome_v2 detail row requires its stable flag: the column is NOT NULL"
                        .to_string(),
                )
            })?;
            conn.execute(
                &format!(
                    "INSERT INTO {sub} (pool_id, fee_token0, fee_token1, fee_denominator, stable) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(pool_id) DO UPDATE SET fee_token0 = excluded.fee_token0, \
                     fee_token1 = excluded.fee_token1, \
                     fee_denominator = excluded.fee_denominator, stable = excluded.stable"
                ),
                params![pool_id, fee_token0, fee_token1, fee_denominator, stable],
            )?;
        } else {
            conn.execute(
                &format!(
                    "INSERT INTO {sub} (pool_id, fee_token0, fee_token1, fee_denominator) \
                     VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(pool_id) DO UPDATE SET fee_token0 = excluded.fee_token0, \
                     fee_token1 = excluded.fee_token1, \
                     fee_denominator = excluded.fee_denominator"
                ),
                params![pool_id, fee_token0, fee_token1, fee_denominator],
            )?;
        }
        Ok(())
    }

    /// Write ONE V3 pool's subclass detail onto an already-named `pool_id`
    /// (detail only; never creates a base row).
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when `kind` is not a V3 kind, and [`DbError::Sqlite`]
    /// on any write failure.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn write_v3_pool_detail_on_conn(
        conn: &rusqlite::Connection,
        pool_id: i64,
        kind: &str,
        fee_token0: i64,
        fee_token1: i64,
        fee_denominator: i64,
        tick_spacing: i64,
    ) -> Result<(), DbError> {
        let sub = Self::v3_detail_table(kind)?;
        conn.execute(
            &format!(
                "INSERT INTO {sub} (pool_id, tick_spacing, fee_token0, fee_token1, \
                 fee_denominator) VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(pool_id) DO UPDATE SET tick_spacing = excluded.tick_spacing, \
                 fee_token0 = excluded.fee_token0, fee_token1 = excluded.fee_token1, \
                 fee_denominator = excluded.fee_denominator"
            ),
            params![
                pool_id,
                tick_spacing,
                fee_token0,
                fee_token1,
                fee_denominator
            ],
        )?;
        Ok(())
    }

    #[cfg(any(test, feature = "writer"))]
    fn v2_detail_table(kind: &str) -> Result<&'static str, DbError> {
        let sub = table::v2_v3_subclass_table(kind)
            .ok_or_else(|| DbError::Decode(format!("not a V2/V3 kind: {kind:?}")))?;
        if !table::is_v2_kind(kind) {
            return Err(DbError::Decode(format!("not a V2 kind: {kind:?}")));
        }
        Ok(sub)
    }

    #[cfg(any(test, feature = "writer"))]
    fn v3_detail_table(kind: &str) -> Result<&'static str, DbError> {
        let sub = table::v2_v3_subclass_table(kind)
            .ok_or_else(|| DbError::Decode(format!("not a V2/V3 kind: {kind:?}")))?;
        if !table::is_v3_kind(kind) {
            return Err(DbError::Decode(format!("not a V3 kind: {kind:?}")));
        }
        Ok(sub)
    }

    /// Write ONE V4 managed pool's detail row onto an already-named
    /// `managed_pool_id` (ADR-119 D6).
    ///
    /// Detail only: it never inserts `managed_pools`, so a creation event that
    /// named its row through [`Self::find_or_create_v4_managed_pool_on_conn`]
    /// cannot end up with a second base row (which an identity-blind
    /// `upsert_v4_pools` would mint, splitting the identity again — the defect
    /// this card closes).
    ///
    /// # Errors
    ///
    /// [`DbError::Sqlite`] on any write failure.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn upsert_v4_pool_detail_on_conn(
        conn: &rusqlite::Connection,
        managed_pool_id: i64,
        chain: i64,
        fee_denominator: i64,
        row: &V4PoolRowInput,
    ) -> Result<(), DbError> {
        let currency0_id = Self::get_or_create_erc20_token_on_conn(
            conn,
            chain,
            &row.currency0_address.to_checksum(None),
            None,
            None,
            None,
        )?;
        let currency1_id = Self::get_or_create_erc20_token_on_conn(
            conn,
            chain,
            &row.currency1_address.to_checksum(None),
            None,
            None,
            None,
        )?;
        conn.execute(
            "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, currency0_id, \
             currency1_id, fee_currency0, fee_currency1, fee_denominator, tick_spacing) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(managed_pool_id) DO UPDATE SET pool_hash = excluded.pool_hash, \
             hooks = excluded.hooks, currency0_id = excluded.currency0_id, \
             currency1_id = excluded.currency1_id, fee_currency0 = excluded.fee_currency0, \
             fee_currency1 = excluded.fee_currency1, \
             fee_denominator = excluded.fee_denominator, \
             tick_spacing = excluded.tick_spacing",
            params![
                managed_pool_id,
                canonical_pool_hash(&row.pool_hash),
                row.hooks.to_checksum(None),
                currency0_id,
                currency1_id,
                row.fee,
                row.fee,
                fee_denominator,
                row.tick_spacing
            ],
        )?;
        Ok(())
    }

    /// Find or create ONE V4 managed pool's base row for an identity
    /// `(chain, manager, pool_hash)`, returning `(managed_pool_id, created)`.
    ///
    /// # Why a find-or-create and not an explicit-id upsert
    ///
    /// A V4 event names its pool by `(PoolManager, PoolId)` — the identity — and
    /// the coordinator keys that pool's `Discovered` cursor and its event
    /// receipts by the row id, so the family must be able to NAME the row its own
    /// application writes before it writes. Reserving an id in the caller
    /// (`MAX(managed_pools.id) + 1`, then verify) rests on SQLite rowid
    /// allocation and on there being exactly one writer; an explicit-id upsert
    /// only moves that guess into the caller. This door allocates the id in the
    /// one place that can state it truthfully and returns it, so the caller
    /// writes detail rows and cursors for an id it already holds.
    ///
    /// The lookup is identity-keyed, so a duplicate `Initialize` for a pool the
    /// catalogue already holds returns the EXISTING id with `created == false`
    /// instead of minting a second row.
    ///
    /// # Residual (stated, not hidden)
    ///
    /// `(manager_id, pool_hash)` is not UNIQUE in the schema and the writer fence
    /// is what currently serialises two creators, so this door is atomic under
    /// the single-run discipline; racing an unfenced second writer would need a
    /// unique index — a schema change this door deliberately does not make.
    ///
    /// # Errors
    ///
    /// [`DbError::Decode`] when no `pool_managers` row exists for
    /// `(chain, manager_address)`, and [`DbError::Sqlite`] on any read/insert
    /// failure.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn find_or_create_v4_managed_pool_on_conn(
        conn: &rusqlite::Connection,
        chain: i64,
        manager_address: &str,
        pool_hash: &str,
    ) -> Result<(i64, bool), DbError> {
        let manager_id =
            Self::fetch_pool_manager_id_by_address_on_conn(conn, chain, manager_address)?
                .ok_or_else(|| {
                    DbError::Decode(format!(
                        "no pool_manager for chain {chain} address {manager_address:?}"
                    ))
                })?;
        // Parse BEFORE anything is written: a naming call that does not name a
        // real `PoolId` must not mint a base row it can never certify. The CHECK
        // on the identity table enforces the same shape, but by then the base row
        // would already exist — this refusal is what keeps that from happening.
        let identity = pool_hash
            .parse::<B256>()
            .map_err(|_| {
                DbError::Decode(format!(
                    "{pool_hash:?} is not a PoolId (0x + 64 hex digits), so it cannot name a \
                 managed pool"
                ))
            })?
            .to_string();
        // The lookup resolves through the IDENTITY record, never through the
        // detail table: the whole point of this door is to name the row before
        // its `uniswap_v4_pools` detail exists, so a detail join could only find
        // a row that was already written — and two names taken before that write
        // would mint two rows for one pool (PM probe, card IN5VQV).
        let existing: Option<i64> = conn
            .query_row(
                "SELECT managed_pool_id FROM managed_pool_identities \
                 WHERE manager_id = ?1 AND pool_hash = ?2",
                params![manager_id, identity],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok((id, false));
        }
        // One atomic identity write: the base row and its identity record land
        // together, so a later call in the SAME batch resolves the same id and no
        // reader can observe a half-named pool.
        let id: i64 = conn.query_row(
            "INSERT INTO managed_pools (kind, manager_id) VALUES ('uniswap_v4', ?1) \
             RETURNING id",
            params![manager_id],
            |r| r.get(0),
        )?;
        conn.execute(
            "INSERT INTO managed_pool_identities (managed_pool_id, manager_id, pool_hash) \
             VALUES (?1, ?2, ?3)",
            params![id, manager_id, identity],
        )?;
        Ok((id, true))
    }

    /// The `&self` form of [`Self::find_or_create_v4_managed_pool_on_conn`].
    ///
    /// # Errors
    ///
    /// Same error conditions as the `_on_conn` form.
    #[cfg(any(test, feature = "writer"))]
    pub fn find_or_create_v4_managed_pool(
        &self,
        chain: i64,
        manager_address: &str,
        pool_hash: &str,
    ) -> Result<(i64, bool), DbError> {
        // Atomic on its own: the base row and its identity record are one
        // statement pair, so the direct `&self` form must commit them together.
        // Without this transaction a CHECK/UNIQUE failure on the identity insert
        // would leave an ALREADY-COMMITTED base row with no identity — the
        // half-named state this door exists to prevent (IN5VQV review B5-C2).
        // Callers inside `pool_sync_transaction` compose with that transaction
        // instead; this wrapper owns one of its own only when called directly.
        let mut conn = self.lock();
        let transaction = conn.transaction()?;
        let outcome = Self::find_or_create_v4_managed_pool_on_conn(
            &transaction,
            chain,
            manager_address,
            pool_hash,
        )?;
        transaction.commit()?;
        Ok(outcome)
    }

    /// The single-transaction-bound variant of [`Self::upsert_v4_pools`]
    /// See [`Self::upsert_v2_pools_on_conn`].
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn upsert_v4_pools_on_conn(
        conn: &rusqlite::Connection,
        chain: i64,
        manager_address: &str,
        fee_denominator: i64,
        rows: &[V4PoolRowInput],
    ) -> Result<Vec<i64>, DbError> {
        let manager_id =
            Self::fetch_pool_manager_id_by_address_on_conn(conn, chain, manager_address)?
                .ok_or_else(|| {
                    DbError::Decode(format!(
                        "no pool_manager for chain {chain} address {manager_address:?}"
                    ))
                })?;
        let mut token_ids = HashMap::new();
        let mut token_id = |address: Address| {
            if let Some(id) = token_ids.get(&address) {
                return Ok::<i64, DbError>(*id);
            }
            let id = Self::get_or_create_erc20_token_on_conn(
                conn,
                chain,
                &address.to_checksum(None),
                None,
                None,
                None,
            )?;
            token_ids.insert(address, id);
            Ok(id)
        };
        let pool_hashes: Vec<String> = rows
            .iter()
            .map(|row| canonical_pool_hash(&row.pool_hash))
            .collect();
        // SQLite accepts 999 bind parameters: nine detail columns bound per row
        // keeps both managed-pool and detail inserts in the same 111-row chunks.
        let mut managed_ids = Vec::with_capacity(rows.len());
        for (chunk, chunk_hashes) in rows.chunks(111).zip(pool_hashes.chunks(111)) {
            let values = std::iter::repeat_n("(?1, ?2)", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            // The ids are the insert's own answer, never `last_insert_rowid` minus
            // the batch length. Require the returned ids in ascending insertion
            // order so an unexpected result shape fails instead of cross-wiring
            // a base row to another row's detail.
            let mut statement = conn.prepare_cached(&format!(
                "INSERT INTO managed_pools (kind, manager_id) VALUES {values} RETURNING id"
            ))?;
            let ids = statement
                .query_map(params!["uniswap_v4", manager_id], |r| r.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(statement);
            let consecutive = ids.windows(2).all(|pair| pair[1] == pair[0] + 1);
            if ids.len() != chunk.len() || !consecutive {
                return Err(DbError::Decode(format!(
                    "the managed_pools insert returned {} non-sequential ids for {} rows",
                    ids.len(),
                    chunk.len()
                )));
            }
            let mut detail_values = Vec::with_capacity(chunk.len() * 9);
            let mut detail_params: Vec<Box<dyn rusqlite::ToSql>> =
                Vec::with_capacity(chunk.len() * 9);
            for (offset, (r, managed_pool_id)) in chunk.iter().zip(ids.iter().copied()).enumerate()
            {
                let currency0_id = token_id(r.currency0_address)?;
                let currency1_id = token_id(r.currency1_address)?;
                let first = offset * 9 + 1;
                detail_values.push(format!(
                    "({})",
                    (first..first + 9)
                        .map(|index| format!("?{index}"))
                        .collect::<Vec<_>>()
                        .join(",")
                ));
                detail_params.extend([
                    Box::new(managed_pool_id) as Box<dyn rusqlite::ToSql>,
                    Box::new(chunk_hashes[offset].clone()),
                    Box::new(r.hooks.to_checksum(None)),
                    Box::new(currency0_id),
                    Box::new(currency1_id),
                    Box::new(r.fee),
                    Box::new(r.fee),
                    Box::new(fee_denominator),
                    Box::new(r.tick_spacing),
                ]);
            }
            conn.execute(
                &format!(
                    "INSERT INTO uniswap_v4_pools (managed_pool_id, pool_hash, hooks, \
                     currency0_id, currency1_id, fee_currency0, fee_currency1, fee_denominator, \
                     tick_spacing) VALUES {}",
                    detail_values.join(",")
                ),
                params_from_iter(detail_params),
            )?;
            // The base rows this batch just minted must be NAMEABLE afterwards:
            // an identity-blind batch row would let a later `Initialize` miss
            // the find-or-create lookup and mint a second managed pool for one
            // identity. `DO NOTHING` on the id key only — a genuine
            // `(manager_id, pool_hash)` conflict must still raise.
            for (r, id) in chunk.iter().zip(ids.iter().copied()) {
                // Only a real `PoolId` is an identity. Text that is no PoolId is
                // still KEPT (this writer never drops a caller row over its own
                // spelling) but it cannot name anything, so it gets no identity
                // record — the readers that must parse an identity refuse it
                // loudly, which is the pre-existing contract.
                if r.pool_hash.parse::<B256>().is_ok() {
                    conn.execute(
                        "INSERT INTO managed_pool_identities \
                         (managed_pool_id, manager_id, pool_hash) VALUES (?1, ?2, ?3) \
                         ON CONFLICT(managed_pool_id) DO NOTHING",
                        params![id, manager_id, canonical_pool_hash(&r.pool_hash)],
                    )?;
                }
            }
            managed_ids.extend(ids);
        }
        Ok(managed_ids)
    }

    /// Stamp an `ExchangeTable.last_update_block`. Port of the
    /// `exchange.last_update_block = working_end_block` trajectory in
    /// `cli/pool.py::pool_update` (the discovery-writer close-out stamp).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on a query failure.
    #[cfg(any(test, feature = "writer"))]
    pub fn set_exchange_last_update_block(
        &self,
        chain_id: i64,
        exchange_id: i64,
        block: i64,
    ) -> Result<(), DbError> {
        let conn = self.lock();
        Self::set_exchange_last_update_block_on_conn(&conn, chain_id, exchange_id, block)
    }

    /// The single-transaction-bound variant of
    /// [`Self::set_exchange_last_update_block`] — the chunk loop's
    /// end-of-chunk stamp, callable on the chunk's `Transaction` so the stamp
    /// commits atomically with the chunk's pool + liquidity writes (the
    /// chunk-atomicity invariant's structural fix).
    /// # Errors
    ///
    /// Same error conditions as the `&self` wrapper variant.
    #[cfg(any(test, feature = "writer"))]
    pub(crate) fn set_exchange_last_update_block_on_conn(
        conn: &rusqlite::Connection,
        chain_id: i64,
        exchange_id: i64,
        block: i64,
    ) -> Result<(), DbError> {
        conn.execute(
            "UPDATE exchanges SET last_update_block = ?1 \
             WHERE chain_id = ?2 AND id = ?3",
            params![block, chain_id, exchange_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fixture::FixtureDb;
    use crate::migrate::SchemaState;
    use alloy::primitives::address;

    /// A fresh in-memory **write-capable** fixture (the exchange primitives and
    /// the writer methods require the write handle — `query_only=on` on the read
    /// handle would refuse the `INSERT`/`UPDATE`).
    fn write_db() -> FixtureDb {
        let (db, state) = FixtureDb::open_in_memory_for_writes().unwrap();
        assert!(matches!(state, SchemaState::FreshStandalone { .. }));
        db
    }

    #[test]
    fn fetch_exchange_by_name_returns_inserted_row_and_none_when_missing() {
        let db = write_db();
        let factory = address!("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
        let inserted = db.upsert_exchange(1, "uniswap_v2", factory, None).unwrap();

        let fetched = db.fetch_exchange_by_name(1, "uniswap_v2").unwrap();
        assert_eq!(fetched, Some(inserted));

        // a missing name returns None.
        let missing = db.fetch_exchange_by_name(1, "uniswap_v3").unwrap();
        assert!(missing.is_none());

        // the lookup is scoped by chain_id — a different chain returns None
        // even for the same name.
        let cross_chain = db.fetch_exchange_by_name(8453, "uniswap_v2").unwrap();
        assert!(cross_chain.is_none());
    }

    // ── single-transaction chunk atomicity ──────────────────
    //
    // The chunk-atomicity invariant's structural proof: the `*_on_conn` write
    // variants run on ONE borrowed `Connection` (the chunk's `Transaction`),
    // so the pool writes + the `last_update_block` stamp commit together OR
    // roll back together. This test exercises both outcomes.

    #[test]
    fn on_conn_writes_commit_atomically_with_the_stamp() {
        let db = write_db();
        let factory = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
        let exchange = db.upsert_exchange(1, "uniswap_v3", factory, None).unwrap();
        assert!(exchange.last_update_block.is_none());

        let pool = V3PoolRowInput {
            address: address!("0x1111111111111111111111111111111111111111"),
            token0_address: address!("0x2222222222222222222222222222222222222222"),
            token1_address: address!("0x3333333333333333333333333333333333333333"),
            fee: 500,
            tick_spacing: 10,
        };

        // ONE transaction wraps the pool write + the stamp.
        let mut guard = db.lock();
        let tx = guard.transaction().unwrap();
        DegenbotDb::upsert_v3_pools_on_conn(
            &tx,
            1,
            "uniswap_v3",
            exchange.id,
            1_000_000,
            std::slice::from_ref(&pool),
        )
        .unwrap();
        DegenbotDb::set_exchange_last_update_block_on_conn(&tx, 1, exchange.id, 100).unwrap();
        tx.commit().unwrap();
        drop(guard);

        // Committed → both the pool row + the stamp landed.
        let fetched_pool = db.fetch_pool_by_address(pool.address, 1).unwrap();
        assert!(fetched_pool.is_some(), "pool row committed with the stamp");
        assert_eq!(fetched_pool.unwrap().exchange_id, exchange.id);
        let after = db.fetch_exchange(exchange.id).unwrap().unwrap();
        assert_eq!(
            after.last_update_block,
            Some(100),
            "stamp committed atomically"
        );
    }

    #[test]
    fn on_conn_writes_roll_back_together_when_the_transaction_is_dropped() {
        let db = write_db();
        let factory = address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
        let exchange = db.upsert_exchange(1, "uniswap_v3", factory, None).unwrap();

        // First chunk: commit a pool + stamp at block 100.
        let pool1 = V3PoolRowInput {
            address: address!("0x1111111111111111111111111111111111111111"),
            token0_address: address!("0x2222222222222222222222222222222222222222"),
            token1_address: address!("0x3333333333333333333333333333333333333333"),
            fee: 500,
            tick_spacing: 10,
        };
        {
            let mut guard = db.lock();
            let tx = guard.transaction().unwrap();
            DegenbotDb::upsert_v3_pools_on_conn(
                &tx,
                1,
                "uniswap_v3",
                exchange.id,
                1_000_000,
                std::slice::from_ref(&pool1),
            )
            .unwrap();
            DegenbotDb::set_exchange_last_update_block_on_conn(&tx, 1, exchange.id, 100).unwrap();
            tx.commit().unwrap();
        }

        // Second chunk: write a SECOND pool + advance the stamp to 200, then
        // DROP the transaction (simulating an interrupt / error before commit).
        let pool2 = V3PoolRowInput {
            address: address!("0x4444444444444444444444444444444444444444"),
            token0_address: address!("0x5555555555555555555555555555555555555555"),
            token1_address: address!("0x6666666666666666666666666666666666666666"),
            fee: 3000,
            tick_spacing: 60,
        };
        {
            let mut guard = db.lock();
            let tx = guard.transaction().unwrap();
            DegenbotDb::upsert_v3_pools_on_conn(
                &tx,
                1,
                "uniswap_v3",
                exchange.id,
                1_000_000,
                std::slice::from_ref(&pool2),
            )
            .unwrap();
            DegenbotDb::set_exchange_last_update_block_on_conn(&tx, 1, exchange.id, 200).unwrap();
            // Drop `tx` WITHOUT committing → rollback (the chunk-atomicity invariant).
            drop(tx);
        }

        // Rolled back → BOTH the second pool AND the stamp advance reverted.
        assert!(
            db.fetch_pool_by_address(pool2.address, 1)
                .unwrap()
                .is_none(),
            "rolled-back chunk's pool write must not be durable",
        );
        let after = db.fetch_exchange(exchange.id).unwrap().unwrap();
        assert_eq!(
            after.last_update_block,
            Some(100),
            "rolled-back chunk's stamp advance must not be durable (restart-safe)",
        );
        // The first chunk's pool survived.
        assert!(db
            .fetch_pool_by_address(pool1.address, 1)
            .unwrap()
            .is_some());
    }

    // ── the V4 base-id mapping ────────────────

    /// Every row's id is the id its own row received: a batch larger than the
    /// 111-row bind chunk still pairs each `pool_hash` with its own
    /// `managed_pool_id`, currencies, and tick spacing.
    #[test]
    fn upsert_v4_pools_pairs_every_row_across_the_bind_chunk_boundary() {
        let db = write_db();
        let manager = address!("0xbBbBbBbbBbBbBbbBbBBBBBBBBbbbBbBbBbbBbbBb");
        db.upsert_exchange(1, "uniswap_v4", manager, None).unwrap();
        db.upsert_pool_manager(manager, 1, "uniswap_v4", None, 1)
            .unwrap();

        let word = |tag: u64| B256::left_padding_from(&tag.to_be_bytes());
        let token = |tag: u64| Address::from_word(word(tag));
        let rows: Vec<V4PoolRowInput> = (0..230_u64)
            .map(|index| V4PoolRowInput {
                pool_hash: word(index + 1).to_string(),
                hooks: token(900_000 + index),
                currency0_address: token(2 * index + 1),
                currency1_address: token(2 * index + 2),
                fee: i64::try_from(index).unwrap() * 100,
                tick_spacing: i64::try_from(index % 50).unwrap() + 1,
            })
            .collect();

        let ids = db
            .upsert_v4_pools(1, &manager.to_checksum(None), 1_000_000, &rows)
            .unwrap();

        assert_eq!(ids.len(), rows.len(), "one id per row");
        assert_eq!(
            ids.iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            rows.len(),
            "every row received its own id"
        );

        let conn = db.lock();
        for (row, id) in rows.iter().zip(&ids) {
            let stored = conn
                .query_row(
                    "SELECT v4.pool_hash, v4.hooks, v4.tick_spacing, v4.fee_currency0, \
                            c0.address, c1.address \
                     FROM uniswap_v4_pools v4 \
                     JOIN erc20_tokens c0 ON c0.id = v4.currency0_id \
                     JOIN erc20_tokens c1 ON c1.id = v4.currency1_id \
                     WHERE v4.managed_pool_id = ?1",
                    params![id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                stored.0, row.pool_hash,
                "managed pool {id} keeps its own identity, not a neighbour's"
            );
            assert_eq!(stored.1, row.hooks.to_checksum(None));
            assert_eq!(stored.2, row.tick_spacing);
            assert_eq!(stored.3, row.fee);
            assert_eq!(stored.4, row.currency0_address.to_checksum(None));
            assert_eq!(stored.5, row.currency1_address.to_checksum(None));
        }
        let bases: i64 = conn
            .query_row("SELECT COUNT(*) FROM managed_pools", [], |r| r.get(0))
            .unwrap();
        assert_eq!(bases, i64::try_from(rows.len()).unwrap());
        let pools: i64 = conn
            .query_row("SELECT COUNT(*) FROM pools", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pools, 0, "V4 writes no V2/V3 base row");
    }

    /// One textual form per identity: a mixed-case `pool_hash` is stored as its
    /// canonical lowercase text, so the same pool cannot occupy two keys.
    #[test]
    fn upsert_v4_pools_canonicalizes_the_stored_hash() {
        let db = write_db();
        let manager = address!("0xbBbBbBbbBbBbBbbBbBBBBBBBBbbbBbBbBbbBbbBb");
        db.upsert_exchange(1, "uniswap_v4", manager, None).unwrap();
        db.upsert_pool_manager(manager, 1, "uniswap_v4", None, 1)
            .unwrap();
        assert!(
            db.upsert_v4_pools(1, &manager.to_checksum(None), 1_000_000, &[])
                .unwrap()
                .is_empty(),
            "an empty batch writes nothing and names no id"
        );

        let canonical = B256::repeat_byte(0xab).to_string();
        let mixed = format!("0x{}", canonical.strip_prefix("0x").unwrap().to_uppercase());
        assert_ne!(mixed, canonical, "the mixed-case spelling differs as text");
        let row = V4PoolRowInput {
            pool_hash: mixed,
            hooks: Address::repeat_byte(1),
            currency0_address: Address::repeat_byte(2),
            currency1_address: Address::repeat_byte(3),
            fee: 500,
            tick_spacing: 60,
        };
        let ids = db
            .upsert_v4_pools(
                1,
                &manager.to_checksum(None),
                1_000_000,
                std::slice::from_ref(&row),
            )
            .unwrap();
        let stored: String = {
            let conn = db.lock();
            conn.query_row(
                "SELECT pool_hash FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
                params![ids[0]],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            stored, canonical,
            "the writer stores the canonical identity text"
        );

        // Text that is no PoolId keeps the caller's row (this writer never drops a
        // row over its own spelling); the readers that must parse an identity are
        // where such a row fails loudly.
        let mut legacy = row;
        legacy.pool_hash = "0xnot-a-pool-id".to_string();
        let ids = db
            .upsert_v4_pools(
                1,
                &manager.to_checksum(None),
                1_000_000,
                std::slice::from_ref(&legacy),
            )
            .unwrap();
        let stored: String = {
            let conn = db.lock();
            conn.query_row(
                "SELECT pool_hash FROM uniswap_v4_pools WHERE managed_pool_id = ?1",
                params![ids[0]],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(stored, "0xnot-a-pool-id", "the text is kept, lowercased");
    }
}
