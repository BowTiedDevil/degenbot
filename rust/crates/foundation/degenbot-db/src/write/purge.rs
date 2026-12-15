//! Projection-scoped purges: one Aave V3 market's populated state, and one
//! pool exchange's.
//!
//! [`DegenbotDb::reset_aave_market_on_conn`] clears every row the updater
//! populated for ONE market and rewinds the market's `last_update_block` to a
//! cold-boot block, so the same cold-boot entry the updater takes on an empty
//! database (`bootstrap_pool_contracts` plus the chunk loop) re-populates the
//! market from scratch. Rows keyed to another market, and every table no market
//! keys (`erc20_tokens`, `pools`, `exchanges`, price data), are untouched.
//!
//! # What a purge keeps
//!
//! The purge restores the state `aave activate` seeds — the market row itself,
//! the `POOL_ADDRESS_PROVIDER` contract row, the GHO `erc20_tokens` row, and a
//! bare `aave_gho_tokens` row. Those four are the substrate the cold-boot
//! bootstrap resolves; deleting the address-provider row would leave the
//! bootstrap without its fetch anchor (`bootstrap_pool_contracts` reads the
//! `ProxyCreated` events from that address). Everything else the updater
//! populated — reserves, users, positions, per-asset and per-user configs,
//! e-mode categories, the remaining contract rows — is removed.
//!
//! # Delete order (the foreign-key argument)
//!
//! Children first, so the purge is correct on a connection that enforces
//! foreign keys as well as on this crate's default (unenforced) connections:
//!
//! 1. `aave_v3_collateral_positions` and `aave_v3_debt_positions` — reference
//!    `aave_v3_users` and `aave_v3_assets`.
//! 2. `aave_v3_user_collateral_configs` — same two parents.
//! 3. `aave_v3_asset_configs` — references `aave_v3_assets`.
//! 4. `aave_v3_users` — references `aave_v3_assets` through
//!    `isolation_mode_collateral_asset_id`.
//! 5. `aave_v3_assets` — references `aave_v3_emode_categories` through
//!    `e_mode_category_id`.
//! 6. `aave_v3_emode_categories` — references only the market row (kept).
//! 7. `aave_v3_contracts` (minus the address provider) — references only the
//!    market row (kept).
//!
//! The GHO token row is not deleted: `aave_gho_tokens` is keyed by the chain's
//! GHO `erc20_tokens` row, not by market, so the purge clears its
//! updater-populated columns back to the bare seed shape instead. The GHO token
//! is chain-unique, so this is the only market-scoped reading available.
//!
//! # The pool exchange purge
//!
//! [`DegenbotDb::reset_pool_exchange_on_conn`] clears every row ONE exchange's
//! pool probe populated and rewinds the exchange's cursor to the cold-boot pair
//! (`last_update_block` absent, `cursor_origin = 'cold_boot'`, no terminal
//! hash, and no discovery-coverage claim), so the same bootstrap the updater
//! takes over an empty database re-populates that exchange from block 1. Every
//! other exchange's pools, and the rows no exchange keys, are untouched.
//!
//! Three relations stay, because the cold boot resolves them and this door
//! cannot infer them:
//!
//! - `exchanges` — the row itself. Its `(chain_id, name, factory, deployer)`
//!   identity is the run's fetch anchor, and its cursor is what the reset
//!   rewinds.
//! - `pool_managers` — the V4 singleton. A V4 cold boot reads pool ids through
//!   that manager, and nothing in the pool rows names it again.
//! - `erc20_tokens` — chain-scoped and shared: another exchange's pools
//!   reference the same token rows, so neither deleting nor clearing them is
//!   exchange-scoped.
//!
//! # Delete order (the pool exchange)
//!
//! Children first, on the same argument:
//!
//! 1. `pool_exchange_continuous_deltas` — the frames' own evidence.
//! 2. `pool_exchange_continuous_frames` and `pool_exchange_continuous_checkpoints`
//!    — exchange-keyed.
//! 3. `exchange_scan_frontiers` — the exchange-keyed discovery/event scan
//!    frontier, so a reset restores a clean cold boot (no durable scan evidence).
//! 4. `managed_pool_liquidity_positions` — the V4 tick map, referencing
//!    `managed_pools`.
//! 5. `liquidity_positions` — the V3 tick map, referencing `pools`.
//! 6. `uniswap_v4_pools` — referencing `managed_pools`.
//! 7. every V2/V3 subclass table
//!    ([`crate::schema::table::V2_V3_SUBCLASS_TABLES`])
//!    — referencing `pools`.
//! 8. `managed_pools` — referencing `pool_managers` (kept).
//! 9. `pools` — referencing `exchanges` (kept) and `erc20_tokens` (kept).
//!
//! # Atomicity
//!
//! These functions take a borrowed [`rusqlite::Connection`]: the caller owns
//! ONE `Transaction` and commits it, so a failure part-way through leaves the
//! database byte-identical (see the `_on_conn` seam in this module's parent).
//! Both resets take exactly one projection: no door here spells a batch, or a
//! "every market" / "every exchange" selection.

use rusqlite::Connection;

use super::{params, DbError, DegenbotDb, OptionalExtension};

/// The one relation a purge clears rather than empties.
const GHO_TABLE: &str = "aave_gho_tokens";

/// The market-scoped relations the purge clears, in foreign-key-safe order,
/// each with the predicate that selects its rows for `?1` = the market id.
const PURGE_STEPS: &[PurgeStep] = &[
    PurgeStep {
        table: "aave_v3_collateral_positions",
        predicate: "asset_id IN (SELECT id FROM aave_v3_assets WHERE market_id = ?1) \
                    OR user_id IN (SELECT id FROM aave_v3_users WHERE market_id = ?1)",
    },
    PurgeStep {
        table: "aave_v3_debt_positions",
        predicate: "asset_id IN (SELECT id FROM aave_v3_assets WHERE market_id = ?1) \
                    OR user_id IN (SELECT id FROM aave_v3_users WHERE market_id = ?1)",
    },
    PurgeStep {
        table: "aave_v3_user_collateral_configs",
        predicate: "asset_id IN (SELECT id FROM aave_v3_assets WHERE market_id = ?1) \
                    OR user_id IN (SELECT id FROM aave_v3_users WHERE market_id = ?1)",
    },
    PurgeStep {
        table: "aave_v3_asset_configs",
        predicate: "asset_id IN (SELECT id FROM aave_v3_assets WHERE market_id = ?1)",
    },
    PurgeStep {
        table: "aave_v3_users",
        predicate: "market_id = ?1",
    },
    PurgeStep {
        table: "aave_v3_assets",
        predicate: "market_id = ?1",
    },
    PurgeStep {
        table: "aave_v3_emode_categories",
        predicate: "market_id = ?1",
    },
    PurgeStep {
        table: "aave_v3_contracts",
        predicate: "market_id = ?1 AND name <> 'POOL_ADDRESS_PROVIDER'",
    },
];

/// One market-scoped relation and the predicate that selects its rows.
struct PurgeStep {
    table: &'static str,
    predicate: &'static str,
}

/// One relation's share of a purge: the table name and the row count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AaveMarketPurgeCount {
    /// The relation the count belongs to.
    pub table: &'static str,
    /// The rows the purge removes (or, for `aave_gho_tokens`, clears).
    pub rows: i64,
}

/// The chain row a market belongs to.
///
/// # Errors
///
/// [`DbError::MissingRow`] when no market row matches `market_id`.
fn market_chain_id(conn: &Connection, market_id: i64) -> Result<i64, DbError> {
    conn.query_row(
        "SELECT chain_id FROM aave_v3_markets WHERE id = ?1",
        params![market_id],
        |row| row.get(0),
    )
    .map_err(|err| match err {
        rusqlite::Error::QueryReturnedNoRows => {
            DbError::MissingRow(format!("aave_v3_markets id={market_id} (purge target)"))
        }
        other => DbError::Sqlite(other),
    })
}

/// The chain's GHO token rows whose updater-populated columns a purge clears.
const GHO_CLEAR_PREDICATE: &str = "token_id IN (SELECT id FROM erc20_tokens WHERE chain = ?1) \
     AND (v_token_id IS NOT NULL OR v_gho_discount_rate_strategy IS NOT NULL \
          OR v_gho_discount_token IS NOT NULL)";

impl DegenbotDb {
    conn_writer! {
        /// The per-relation row counts a purge of `market_id` would remove, in
        /// [`PURGE_STEPS`] order with the GHO row last. Reads only — the `--dry-run`
        /// preview.
        ///
        /// # Errors
        ///
        /// [`DbError::MissingRow`] when no market row matches `market_id`, or
        /// [`DbError::Sqlite`] on a query failure.
        fn count_aave_market_rows, count_aave_market_rows_on_conn(
            conn: &Connection,
            market_id: i64,
        ) -> Result<Vec<AaveMarketPurgeCount>, DbError> {
            let chain_id = market_chain_id(conn, market_id)?;
            let mut counts = Vec::with_capacity(PURGE_STEPS.len() + 1);
            for step in PURGE_STEPS {
                let sql = format!(
                    "SELECT COUNT(*) FROM {} WHERE {}",
                    step.table, step.predicate
                );
                let rows: i64 = conn.query_row(&sql, params![market_id], |row| row.get(0))?;
                counts.push(AaveMarketPurgeCount {
                    table: step.table,
                    rows,
                });
            }
            let sql = format!("SELECT COUNT(*) FROM {GHO_TABLE} WHERE {GHO_CLEAR_PREDICATE}");
            let rows: i64 = conn.query_row(&sql, params![chain_id], |row| row.get(0))?;
            counts.push(AaveMarketPurgeCount {
                table: GHO_TABLE,
                rows,
            });
            Ok(counts)
        }
    }

    /// Remove every row `market_id` populated, returning the per-relation
    /// counts removed. The market row and its `aave activate` substrate stay.
    ///
    /// The caller owns the `Transaction`: on a failure part-way through, the
    /// dropped transaction reverts every statement.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no market row matches `market_id`, or
    /// [`DbError::Sqlite`] on a statement failure.
    pub(crate) fn purge_aave_market_on_conn(
        conn: &Connection,
        market_id: i64,
    ) -> Result<Vec<AaveMarketPurgeCount>, DbError> {
        let chain_id = market_chain_id(conn, market_id)?;
        let mut counts = Vec::with_capacity(PURGE_STEPS.len() + 1);
        for step in PURGE_STEPS {
            let sql = format!("DELETE FROM {} WHERE {}", step.table, step.predicate);
            let removed = conn.execute(&sql, params![market_id])?;
            counts.push(AaveMarketPurgeCount {
                table: step.table,
                rows: crate::integer_column::integer_column(removed)?,
            });
        }
        let sql = format!(
            "UPDATE {GHO_TABLE} SET v_token_id = NULL, \
             v_gho_discount_rate_strategy = NULL, v_gho_discount_token = NULL \
             WHERE {GHO_CLEAR_PREDICATE}"
        );
        let cleared = conn.execute(&sql, params![chain_id])?;
        counts.push(AaveMarketPurgeCount {
            table: GHO_TABLE,
            rows: crate::integer_column::integer_column(cleared)?,
        });
        Ok(counts)
    }

    /// Purge `market_id` and rewind it to a cold-boot cursor at
    /// `cold_boot_block`, so the market's next update run re-enters the
    /// cold-boot path (bootstrap plus the first chunk) from that block.
    ///
    /// The rewind establishes the whole cursor triple — origin `cold_boot`, no
    /// terminal hash, continuous observation cleared — not just the numeric stamp:
    /// a purged market's next run must be a usable cold boot, whatever origin the
    /// previous runs left on the row.
    ///
    /// The rewind rides the caller's purge transaction: a failure between the
    /// two steps must not leave a purged market pointing at a stale cursor.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::purge_aave_market_on_conn`].
    pub(crate) fn reset_aave_market_on_conn(
        conn: &Connection,
        market_id: i64,
        cold_boot_block: i64,
    ) -> Result<Vec<AaveMarketPurgeCount>, DbError> {
        let counts = Self::purge_aave_market_on_conn(conn, market_id)?;
        Self::set_market_cold_boot_cursor_on_conn(conn, market_id, cold_boot_block)?;
        Ok(counts)
    }
}

/// The exchange-keyed relations select their own rows: one exchange id, no join.
const EXCHANGE_ROWS: &str = "exchange_id = ?1";

/// The child relations of `pools` select every row of a pool this exchange
/// holds.
const EXCHANGE_POOLS: &str = "pool_id IN (SELECT id FROM pools WHERE exchange_id = ?1)";

/// The child relations of `managed_pools` select every row of a V4 pool this
/// exchange's managers hold.
const EXCHANGE_MANAGED_POOLS: &str = "managed_pool_id IN (SELECT mp.id FROM managed_pools mp \
     JOIN pool_managers pm ON pm.id = mp.manager_id WHERE pm.exchange_id = ?1)";

/// `managed_pools` selects the rows of this exchange's own V4 managers.
const EXCHANGE_MANAGERS: &str =
    "manager_id IN (SELECT id FROM pool_managers WHERE exchange_id = ?1)";

/// The cold-boot triple a pool reset states: no numeric marker, no terminal
/// hash, and the bootstrap origin the run's resume resolution accepts. It
/// retires the discovery-coverage claim in the same statement: the purge removes
/// the rows that claim was about, and a standing claim would let the next run
/// report complete over the registry the purge just emptied (ADR-120 P1).
const EXCHANGE_COLD_BOOT_REWIND: &str = "\
UPDATE exchanges SET last_update_block = NULL, last_update_block_hash = NULL, \
    discovered_from_genesis = NULL, cursor_origin = ?2 WHERE id = ?1";

/// The per-exchange relations a pool purge clears, in foreign-key-safe order,
/// each with the predicate that selects its rows for `?1` = the exchange id.
///
/// The V2/V3 subclass tables are the schema's own list
/// ([`crate::schema::table::V2_V3_SUBCLASS_TABLES`]) rather than a second
/// enumeration here, so a family added to the manifest is purged by existing.
fn pool_purge_steps() -> Vec<PurgeStep> {
    let mut steps = vec![
        PurgeStep {
            table: "pool_exchange_continuous_deltas",
            predicate: EXCHANGE_ROWS,
        },
        PurgeStep {
            table: "pool_exchange_continuous_frames",
            predicate: EXCHANGE_ROWS,
        },
        PurgeStep {
            table: "pool_exchange_continuous_checkpoints",
            predicate: EXCHANGE_ROWS,
        },
        PurgeStep {
            table: "exchange_scan_frontiers",
            predicate: EXCHANGE_ROWS,
        },
        PurgeStep {
            table: "pool_sync_event_receipts",
            predicate: EXCHANGE_ROWS,
        },
        PurgeStep {
            table: "pool_sync_cursors",
            predicate: EXCHANGE_ROWS,
        },
        PurgeStep {
            table: "managed_pool_liquidity_positions",
            predicate: EXCHANGE_MANAGED_POOLS,
        },
        PurgeStep {
            table: "liquidity_positions",
            predicate: EXCHANGE_POOLS,
        },
        PurgeStep {
            table: "uniswap_v4_pools",
            predicate: EXCHANGE_MANAGED_POOLS,
        },
    ];
    steps.extend(
        crate::schema::table::V2_V3_SUBCLASS_TABLES
            .iter()
            .map(|table| PurgeStep {
                table,
                predicate: EXCHANGE_POOLS,
            }),
    );
    steps.push(PurgeStep {
        table: "managed_pools",
        predicate: EXCHANGE_MANAGERS,
    });
    steps.push(PurgeStep {
        table: "pools",
        predicate: EXCHANGE_ROWS,
    });
    steps
}

/// One relation's share of a pool exchange purge: the table name and the row
/// count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolExchangePurgeCount {
    /// The relation the count belongs to.
    pub table: &'static str,
    /// The rows the purge removes.
    pub rows: i64,
}

impl DegenbotDb {
    conn_writer! {
        /// The per-relation row counts a purge of `exchange_id` would remove, in
        /// [`pool_purge_steps`] order. Reads only — the `--dry-run` preview.
        ///
        /// # Errors
        ///
        /// [`DbError::MissingRow`] when no exchange row matches `exchange_id`, or
        /// [`DbError::Sqlite`] on a query failure.
        fn count_pool_exchange_rows, count_pool_exchange_rows_on_conn(
            conn: &Connection,
            exchange_id: i64,
        ) -> Result<Vec<PoolExchangePurgeCount>, DbError> {
            let steps = pool_purge_steps();
            require_exchange(conn, exchange_id)?;
            let mut counts = Vec::with_capacity(steps.len());
            for step in &steps {
                let sql = format!(
                    "SELECT COUNT(*) FROM {} WHERE {}",
                    step.table, step.predicate
                );
                let rows: i64 = conn.query_row(&sql, params![exchange_id], |row| row.get(0))?;
                counts.push(PoolExchangePurgeCount {
                    table: step.table,
                    rows,
                });
            }
            Ok(counts)
        }
    }

    /// Remove every row `exchange_id` populated, returning the per-relation
    /// counts removed. The exchange row, its `pool_managers` rows, and the
    /// chain's `erc20_tokens` stay.
    ///
    /// The caller owns the `Transaction`: on a failure part-way through, the
    /// dropped transaction reverts every statement.
    ///
    /// # Errors
    ///
    /// [`DbError::MissingRow`] when no exchange row matches `exchange_id`, or
    /// [`DbError::Sqlite`] on a statement failure.
    pub(crate) fn purge_pool_exchange_on_conn(
        conn: &Connection,
        exchange_id: i64,
    ) -> Result<Vec<PoolExchangePurgeCount>, DbError> {
        let steps = pool_purge_steps();
        require_exchange(conn, exchange_id)?;
        let mut counts = Vec::with_capacity(steps.len());
        for step in &steps {
            let sql = format!("DELETE FROM {} WHERE {}", step.table, step.predicate);
            let removed = conn.execute(&sql, params![exchange_id])?;
            counts.push(PoolExchangePurgeCount {
                table: step.table,
                rows: crate::integer_column::integer_column(removed)?,
            });
        }
        Ok(counts)
    }

    /// Purge `exchange_id` and rewind it to the cold-boot cursor, so the
    /// exchange's next run re-enters the bootstrap at block 1.
    ///
    /// The rewind rides the caller's purge transaction: a failure between the two
    /// steps must not leave a purged exchange pointing at a cursor that describes
    /// rows the purge removed.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::purge_pool_exchange_on_conn`].
    pub(crate) fn reset_pool_exchange_on_conn(
        conn: &Connection,
        exchange_id: i64,
    ) -> Result<Vec<PoolExchangePurgeCount>, DbError> {
        let counts = Self::purge_pool_exchange_on_conn(conn, exchange_id)?;
        set_exchange_cold_boot_cursor_on_conn(conn, exchange_id)?;
        Ok(counts)
    }
}

/// Refuse an exchange id with no row, before any relation is counted or cleared.
///
/// # Errors
///
/// [`DbError::MissingRow`] when no exchange row matches `exchange_id`.
fn require_exchange(conn: &Connection, exchange_id: i64) -> Result<(), DbError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT id FROM exchanges WHERE id = ?1",
            params![exchange_id],
            |row| row.get(0),
        )
        .optional()?;
    match found {
        Some(_) => Ok(()),
        None => Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} (purge target)"
        ))),
    }
}

/// Establish `exchange_id`'s cold-boot cursor triple, refusing an id with no
/// row.
fn set_exchange_cold_boot_cursor_on_conn(
    conn: &Connection,
    exchange_id: i64,
) -> Result<(), DbError> {
    let updated = conn.execute(
        EXCHANGE_COLD_BOOT_REWIND,
        params![
            exchange_id,
            crate::sync::lifecycle::CursorOrigin::ColdBoot.as_str()
        ],
    )?;
    if updated == 0 {
        return Err(DbError::MissingRow(format!(
            "exchanges id={exchange_id} (cold-boot cursor)"
        )));
    }
    Ok(())
}
