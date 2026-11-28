//! The market-reset capability: ONE fenced transaction purges a market's
//! populated state and re-seeds its cold-boot substrate.
//!
//! The glossary term "Market reset" means a purged market is structurally
//! identical to a freshly activated one. This module composes the two
//! primitives that get there — the purge (`degenbot_db`'s
//! `reset_aave_market_on_conn`, which clears every row the updater populated
//! and rewinds the cursor to the bootstrap block) and the activation seam
//! (`activate_aave_market_on_conn`, which completes the surviving market row
//! and its address-provider / GHO substrate) — inside the ONE transaction the
//! capability owns.
//!
//! # The one fence
//!
//! A reset is not a run: it moves no chunk and writes no cursor advance, so the
//! capability is authorized by the exclusive global maintenance hold
//! ([`MaintenanceGuard`]) alone (ADR-111 D4, ADR-112 D5/D9). Every durable
//! participant takes a SHARED hold of that same fence before it starts — a
//! backfill run's projection writer guard, a preview diagnostic, a metadata
//! write, a read session — so the exclusive hold already excludes every active
//! participant globally, and an active market writer with it. Acquiring a
//! projection writer guard underneath would refuse itself: that guard's first
//! step IS the shared hold of this same fence.
//!
//! The returned [`MarketResetFacts`] are read back from that same transaction
//! after the writes; a constant would be a lie the moment a write changed shape.
//! The reset never runs an update: the next `aave update` cold-boots from the
//! cursor this leaves.

use std::path::Path;

use alloy::primitives::Address;
use degenbot_core::runtime::get_runtime;
use degenbot_db::maintenance::MaintenanceGuard;
use degenbot_db::{AaveMarketPurgeCount, DbError, DegenbotDb};
use degenbot_rpc::provider::AlloyProvider;
use rusqlite::Connection;

use super::activate::{
    activate_aave_market_on_conn, fetch_activation_metadata, ActivationMetadata,
    ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK,
};
use super::RunError;

/// What one market reset removed, and the facts it read back from the same
/// transaction.
#[derive(Debug, Clone)]
pub struct MarketReset {
    /// The per-relation row counts the purge removed.
    pub removed: Vec<AaveMarketPurgeCount>,
    /// The cold-boot substrate the same transaction left behind.
    pub facts: MarketResetFacts,
}

/// The facts a reset verifies by reading the transaction it just wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketResetFacts {
    /// The market row's `active` flag after the reset — read from the row, not
    /// assumed.
    pub market_activated: bool,
    /// Whether the `POOL_ADDRESS_PROVIDER` contract row is present after the
    /// reset. That row is the cold-boot bootstrap's fetch anchor.
    pub contract_row_present: bool,
    /// The cursor (`last_update_block`) the reset left — the bootstrap block on
    /// the shipped deployment, or `None` when the row carries no stamp.
    pub last_update_block: Option<u64>,
}

/// Purge `market_id` and re-seed its cold-boot substrate in ONE transaction
/// under the database's maintenance fence, returning the counts the purge
/// removed and the facts that transaction left behind.
///
/// The write handle and the maintenance hold belong to this call and to nothing
/// else: it opens them, takes them, and releases them when it returns. The
/// activation RPC — the on-chain market name plus the GHO token's metadata —
/// runs before the transaction opens, so no chain read is held across the write
/// lock.
///
/// # Errors
///
/// - [`RunError::Db`] with [`DbError::MaintenanceHeld`] when any participant
///   holds the global fence — a run of this market (or any other), a preview
///   diagnostic, a read session, a metadata write, or another maintenance
///   operation.
/// - [`RunError::MarketNotFound`] when no market row matches `market_id`,
///   raised before any RPC.
/// - [`RunError::Provider`] / [`RunError::TerminalAnchor`] /
///   [`RunError::ActivationMetadata`] on a refused activation read.
/// - [`RunError::Db`] on a query failure, or when the on-chain market name
///   resolves to a row other than `market_id` (the re-seed would otherwise
///   strand the purged market, leaving it inactive with a rewound cursor).
pub fn reset_aave_market(
    database_path: &Path,
    market_id: i64,
    pool_address_provider: &str,
    gho_token_address: &str,
    provider: &AlloyProvider,
) -> Result<MarketReset, RunError> {
    let maintenance = MaintenanceGuard::acquire(database_path)?;
    let (db, _state) = DegenbotDb::open_for_writes(maintenance.database())?;
    // A market that is not there is a typed refusal, never a purge-plan read:
    // the check runs before the transaction opens and before the activation
    // RPC, so an unknown id costs neither.
    let market = db
        .fetch_aave_market_row(market_id)?
        .ok_or(RunError::MarketNotFound(market_id))?;
    let chain_id = market.chain_id;

    let ap_address = parse_address(pool_address_provider, "pool_address_provider")?;
    let gho_address = parse_address(gho_token_address, "gho_token_address")?;
    let chain = u64::try_from(chain_id).map_err(|_| {
        RunError::Db(DbError::Decode(format!(
            "aave_v3_markets id={market_id} carries chain id {chain_id}, which is not a chain identifier"
        )))
    })?;

    let metadata = get_runtime().block_on(fetch_activation_metadata(
        provider,
        chain,
        &ap_address,
        &gho_address,
    ))?;

    let mut guard = db.lock();
    let tx = guard.transaction().map_err(DbError::from)?;
    let removed = DegenbotDb::count_aave_market_rows_on_conn(&tx, market_id)?;
    let facts = purge_and_reseed_on_conn(
        &tx,
        market_id,
        chain_id,
        pool_address_provider,
        gho_token_address,
        &metadata,
    )?;
    tx.commit().map_err(DbError::from)?;
    Ok(MarketReset { removed, facts })
}

fn parse_address(raw: &str, field: &str) -> Result<Address, RunError> {
    raw.parse()
        .map_err(|_| RunError::Db(DbError::Decode(format!("invalid {field} address: {raw}"))))
}

/// Purge `market_id` and re-seed its cold-boot substrate on `conn`, returning
/// the facts read back from that same connection.
///
/// The purge and the re-seed run on the caller's open transaction; a failure
/// drops it and the database stays byte-identical. The re-seed keys the market
/// by its on-chain name, so a name that resolves to another row is refused
/// rather than reported as a half-reset.
fn purge_and_reseed_on_conn(
    conn: &Connection,
    market_id: i64,
    chain_id: i64,
    pool_address_provider: &str,
    gho_token_address: &str,
    metadata: &ActivationMetadata,
) -> Result<MarketResetFacts, RunError> {
    DegenbotDb::reset_aave_market_on_conn(conn, market_id, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK)?;

    let reseeded_id = activate_aave_market_on_conn(
        conn,
        chain_id,
        &metadata.market_name,
        pool_address_provider,
        gho_token_address,
        metadata.gho_name.as_deref(),
        metadata.gho_symbol.as_deref(),
        Some(metadata.gho_decimals),
        ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK,
    )?;

    if reseeded_id != market_id {
        return Err(RunError::Db(DbError::Decode(format!(
            "reset of market {market_id} re-seeded id {reseeded_id}: the on-chain name {} names another row",
            metadata.market_name
        ))));
    }

    read_reset_facts(conn, market_id)
}

/// Read the reset facts from `conn` — the same transaction the reset wrote.
///
/// # Errors
///
/// Returns [`RunError::Db`] when the market row is missing after the re-seed
/// or a read fails.
fn read_reset_facts(conn: &Connection, market_id: i64) -> Result<MarketResetFacts, RunError> {
    use rusqlite::OptionalExtension;

    let row: Option<(bool, Option<i64>)> = conn
        .query_row(
            "SELECT active, last_update_block FROM aave_v3_markets WHERE id = ?1",
            rusqlite::params![market_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(DbError::from)?;

    let (market_activated, stamp) = row.ok_or_else(|| {
        RunError::Db(DbError::MissingRow(format!(
            "aave_v3_markets id={market_id} (reset verification)"
        )))
    })?;

    let contract_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM aave_v3_contracts \
         WHERE market_id = ?1 AND name = 'POOL_ADDRESS_PROVIDER'",
            rusqlite::params![market_id],
            |r| r.get(0),
        )
        .map_err(DbError::from)?;

    let last_update_block = match stamp {
        Some(value) => Some(u64::try_from(value).map_err(|_| {
            RunError::Db(DbError::Decode(format!(
                "aave_v3_markets id={market_id} last_update_block {value} is negative"
            )))
        })?),
        None => None,
    };

    Ok(MarketResetFacts {
        market_activated,
        contract_row_present: contract_rows == 1,
        last_update_block,
    })
}
