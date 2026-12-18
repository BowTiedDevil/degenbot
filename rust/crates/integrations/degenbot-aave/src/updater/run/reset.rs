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
use degenbot_db::aave_lifecycle::{
    AaveActivationSeed, AaveLifecycleWriter, AaveResetClear, AaveResetError,
};
use degenbot_db::sync::ProjectionId;
use degenbot_db::DbError;
use degenbot_rpc::observation::observed_at_ms;
use degenbot_rpc::provider::AlloyProvider;

use super::activate::{fetch_activation_metadata, ETHEREUM_AAVE_V3_BOOTSTRAP_BLOCK};
use super::RunError;

pub use degenbot_db::aave_lifecycle::{
    AaveMarketReset as MarketReset, AaveMarketResetFacts as MarketResetFacts,
    AaveResetClearOutcome as MarketResetClear,
};

/// The reason the reset's acknowledgement records.
const RESET_CLEAR_REASON: &str = "aave reset";

/// Purge `market_id`, re-seed its cold-boot substrate, and acknowledge the
/// market's run record in ONE transaction under the database's maintenance
/// fence, returning the counts the purge removed, the facts that transaction
/// left behind, and the clear it wrote.
///
/// The write handle and the maintenance hold belong to the call and to nothing
/// else: it opens them, takes them, and releases them when it returns. The
/// activation RPC — the on-chain market name plus the GHO token's metadata —
/// runs before the transaction opens, so no chain read is held across the write
/// lock. The market existence check runs before both, so an unknown id costs
/// neither a chain read nor a write.
///
/// The reset is also `StopReason::ResetRequired`'s declared clear, so it reads
/// the market's run record under the same hold and states it to the transaction
/// that purges the market: the acknowledgement is written with the purge, and a
/// record that moved under the hold rolls the purge back with it. A record that
/// owes no clear (none exists, it is not an intervention, or it declares another
/// command) is reported, never silently acknowledged.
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
/// - [`RunError::Sync`] when the market's record moved under the reset.
#[expect(clippy::result_large_err)]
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

    let projection = ProjectionId::aave_market(writer.database(), market_id)?;
    let observed = writer.record(&projection)?;
    let clear = AaveResetClear {
        projection: &projection,
        expected_version: observed.map(|record| record.record_version),
        reason: RESET_CLEAR_REASON,
        now_ms: observed_at_ms(),
    };
    Ok(writer.reset(market_id, &seed, &clear)?)
}

impl From<AaveResetError> for RunError {
    fn from(error: AaveResetError) -> Self {
        match error {
            AaveResetError::Database(database) => Self::Db(database),
            AaveResetError::Coordination(coordination) => Self::Sync(coordination),
        }
    }
}

#[expect(clippy::result_large_err)]
fn parse_address(raw: &str, field: &str) -> Result<Address, RunError> {
    raw.parse()
        .map_err(|_| RunError::Db(DbError::Decode(format!("invalid {field} address: {raw}"))))
}
