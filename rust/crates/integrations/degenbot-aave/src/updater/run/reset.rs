//! The market-reset stage: the chain metadata a reset re-seeds from, mapped
//! onto the database's lifecycle capability.
//!
//! The glossary term "Market reset" means a purged market is structurally
//! identical to a freshly activated one. The purge, the cold-boot rewind, the
//! re-seed, and the facts read back from them are ONE transaction owned by
//! [`AaveLifecycleWriter::reset`]; this stage resolves the on-chain market name
//! and the GHO token's metadata, then states them as a typed seed.
//!
//! # The one fence
//!
//! A reset is not a run: it moves no chunk and writes no cursor advance, so the
//! capability is authorized by the exclusive global maintenance hold alone
//! (ADR-111 D4, ADR-112 D5/D9). Every durable participant takes a SHARED hold of
//! that same fence before it starts — a backfill run's projection writer guard, a
//! preview diagnostic, a metadata write, a read session — so the exclusive hold
//! already excludes every active participant globally, and an active market
//! writer with it. Acquiring a projection writer guard underneath would refuse
//! itself: that guard's first step IS the shared hold of this same fence.
//!
//! The reset never runs an update: the next `aave update` cold-boots from the
//! cursor this leaves.

use std::path::Path;

use alloy::primitives::Address;
use degenbot_core::runtime::get_runtime;
use degenbot_db::aave_lifecycle::{AaveActivationSeed, AaveLifecycleWriter};
use degenbot_db::DbError;
use degenbot_rpc::provider::AlloyProvider;

use super::activate::{fetch_activation_metadata, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK};
use super::RunError;

pub use degenbot_db::aave_lifecycle::{
    AaveMarketReset as MarketReset, AaveMarketResetFacts as MarketResetFacts,
};

/// Purge `market_id` and re-seed its cold-boot substrate in ONE transaction
/// under the database's maintenance fence, returning the counts the purge
/// removed and the facts that transaction left behind.
///
/// The write handle and the maintenance hold belong to the call and to nothing
/// else: it opens them, takes them, and releases them when it returns. The
/// activation RPC — the on-chain market name plus the GHO token's metadata —
/// runs before the transaction opens, so no chain read is held across the write
/// lock. The market existence check runs before both, so an unknown id costs
/// neither a chain read nor a write.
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
    let writer = AaveLifecycleWriter::open(database_path)?;
    let market = writer
        .market_target(market_id)
        .map_err(|error| match error {
            DbError::MissingRow(_) => RunError::MarketNotFound(market_id),
            other => RunError::Db(other),
        })?;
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

    let seed = AaveActivationSeed {
        chain_id,
        market_name: &metadata.market_name,
        pool_address_provider,
        gho_token_address,
        gho_name: metadata.gho_name.as_deref(),
        gho_symbol: metadata.gho_symbol.as_deref(),
        gho_decimals: Some(metadata.gho_decimals),
        bootstrap_block: ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK,
    };
    Ok(writer.reset(market_id, &seed)?)
}

fn parse_address(raw: &str, field: &str) -> Result<Address, RunError> {
    raw.parse()
        .map_err(|_| RunError::Db(DbError::Decode(format!("invalid {field} address: {raw}"))))
}
