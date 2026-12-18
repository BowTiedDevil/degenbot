//! The supported-registration seam (ADR-051 D5 extension): the operator never
//! has to CREATE rows. Every supported `(chain, DEX)`
//! pair ([`RETIRED_EXCHANGES`]) and every supported Aave V3 market
//! ([`AAVE_DEPLOYMENTS`]) that is NOT found in the DB is registered
//! **inactive** by [`ensure_supported_registrations`] — the operator then
//! flips rows active with `exchange activate` / `aave activate`.
//!
//! # Where the ensure runs
//!
//! At the three write seams that define the operational lifecycle:
//!
//! 1. `database reset` — a fresh DB is born fully registered.
//! 2. `pool update` — the updater arm self-serves its exchange rows.
//! 3. `aave update` — the updater arm self-serves its market rows.
//!
//! `exchange list` / `aave position show` stay read-only; they render the
//! registered state as of the last write seam.
//!
//! An auto-registered Aave row is BARE (no `POOL_ADDRESS_PROVIDER` / GHO
//! substrate, NULL `last_update_block`); `aave activate` completes it (see
//! `degenbot_db::aave_lifecycle::AaveLifecycleWriter::activate`). An auto-registered
//! exchange row is complete by construction (registry factory/deployer
//! identity; the V4 singleton's `pool_managers` row comes with it).
//!
//! # One composition, one transaction
//!
//! The whole supported set is stated to
//! [`SupportedRegistrationWriter::register`](degenbot_db::SupportedRegistrationWriter::register)
//! as one plan, and that capability runs the existence read that gates each row,
//! the exchange and pool-manager writes, and the bare market writes inside ONE
//! transaction. This module resolves the registry identities and the chain ids
//! (those are the console's facts, and a chain id this console cannot state is
//! refused before any write) and turns the capability's report into the operator
//! lines; it opens no database handle of its own.

use degenbot_db::{
    AaveMarketRegistration, ExchangeRegistration, PoolManagerRegistration,
    SupportedRegistrationWriter, SupportedRegistrations,
};

use crate::aave::AAVE_DEPLOYMENTS;
use crate::error::CliError;
use crate::exchange::{resolve_deployment, RETIRED_EXCHANGES};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistrationReport {
    /// Newly registered `(chain, DEX)` exchange pairs.
    pub exchanges: usize,
    /// Newly registered Aave V3 markets.
    pub aave_markets: usize,
}

/// Register every supported exchange + Aave market that is not found in the
/// DB at `path`, as an inactive row. Idempotent: pass 2 registers nothing.
///
/// # Errors
///
/// [`CliError`] on a DB failure (the ensure runs INSIDE write arms, so a
/// registration failure fails the arm before any updater work).
#[expect(clippy::result_large_err)]
pub fn ensure_supported_registrations(
    path: &std::path::Path,
) -> Result<RegistrationReport, CliError> {
    let writer = SupportedRegistrationWriter::open(path)?;
    let mut exchanges = Vec::with_capacity(RETIRED_EXCHANGES.len());
    for entry in RETIRED_EXCHANGES {
        let chain = i64::try_from(entry.chain_id).map_err(|_| {
            CliError::InvalidArgument(format!("chain id {} is out of range", entry.chain_id))
        })?;
        let deployment = resolve_deployment(entry.chain_id, entry.dex_slug)?;
        exchanges.push(ExchangeRegistration {
            chain_id: chain,
            name: deployment.dex_slug,
            factory: deployment.factory,
            deployer: deployment.deployer,
            pool_manager: deployment
                .pool_manager
                .map(|manager| PoolManagerRegistration {
                    address: manager.address,
                    state_view: manager.state_view,
                }),
        });
    }

    let mut aave_markets = Vec::with_capacity(AAVE_DEPLOYMENTS.len());
    for deployment in AAVE_DEPLOYMENTS {
        let chain = i64::try_from(deployment.chain_id).map_err(|_| {
            CliError::InvalidArgument(format!("chain id {} is out of range", deployment.chain_id))
        })?;
        aave_markets.push(AaveMarketRegistration {
            chain_id: chain,
            name: deployment.market_name,
        });
    }

    let registered = writer.register(&SupportedRegistrations {
        exchanges: &exchanges,
        aave_markets: &aave_markets,
    })?;
    for entry in registered.exchanges() {
        tracing::info!(
            chain_id = entry.chain_id,
            name = %entry.name,
            "registered supported exchange (inactive)"
        );
    }
    for market in registered.aave_markets() {
        tracing::info!(
            chain_id = market.chain_id,
            name = %market.name,
            "registered supported aave market (inactive)"
        );
    }

    Ok(RegistrationReport {
        exchanges: registered.exchanges().len(),
        aave_markets: registered.aave_markets().len(),
    })
}
