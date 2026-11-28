//! The coherent pool-construction input one chain's read transaction sees.

use std::path::Path;

use rusqlite::Connection;

use crate::discovery_read::{fetch_discovery_rows_on_conn, DiscoveryPoolRow};
use crate::read_session::error::ScopeError;
use crate::read_session::exchange::{exchange_statuses_on, ExchangeStatuses};
use crate::read_session::tokens::{token_catalog_on, TokenCatalog};
use crate::read_session::{Observation, Observe, ReadError, ReadSession};
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::registry::RunRegistry;

/// One chain's complete construction input: the discovered candidate rows, the
/// token catalog they resolve against, and the exact status of every
/// pool-exchange scope the rows belong to.
///
/// These are one value because a builder that read them apart could construct a
/// pool from rows captured under one snapshot and judge availability against a
/// status from another. Every part comes from the same transaction, so the rows,
/// the tokens, and the statuses they are judged under are one cut.
///
/// The rows make no availability claim of their own: this is an `Observe`
/// read, and the status set is the judgment side a caller evaluates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConstructionInput {
    chain_id: i64,
    discovery: Vec<DiscoveryPoolRow>,
    tokens: TokenCatalog,
    exchanges: ExchangeStatuses,
}

impl PoolConstructionInput {
    /// The chain the rows, tokens, and statuses describe.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// Every discovered candidate pool, in the raw discovery order (V2/V3 rows
    /// ascending by `pools.id`, then V4 rows ascending by `managed_pools.id`).
    #[must_use]
    pub fn discovery(&self) -> &[DiscoveryPoolRow] {
        &self.discovery
    }

    /// The chain's token catalog.
    #[must_use]
    pub const fn tokens(&self) -> &TokenCatalog {
        &self.tokens
    }

    /// The exact status of every pool-exchange scope the rows belong to.
    #[must_use]
    pub const fn exchanges(&self) -> &ExchangeStatuses {
        &self.exchanges
    }
}

impl ReadSession<'_, Observe> {
    /// The coherent construction input of `chain_id`: the discovery rows, the
    /// token catalog, and the status of every scope in `exchange_scopes`, read
    /// in this one transaction.
    ///
    /// `exchange_scopes` is the set of pool-exchange scopes the caller will
    /// judge the rows under; each must name this session's database and
    /// `chain_id`, and the set is deduplicated and ordered deterministically.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when a scope is foreign to the session's database,
    /// is not a pool exchange, or names another chain, [`ReadError::Sync`] when
    /// a registry read or fence probe fails, and [`ReadError::Db`] when a
    /// discovery or token query fails.
    pub fn pool_construction_input(
        &self,
        chain_id: i64,
        exchange_scopes: &[ProjectionId],
    ) -> Result<PoolConstructionInput, ReadError> {
        pool_construction_input_on(
            &self.transaction,
            &self.registry,
            self.scope().database(),
            chain_id,
            exchange_scopes,
            self.observation(),
            self.now_ms,
        )
    }
}

/// The one construction-input body shared by both read classes: the row set,
/// the token catalog, and the exact status of every requested scope, all read
/// through `connection`'s one transaction.
///
/// # Errors
///
/// [`ReadError::Scope`] when a scope is foreign to `database`, is not a pool
/// exchange, or names another chain, [`ReadError::Sync`] when a registry read or
/// fence probe fails, and [`ReadError::Db`] when a discovery or token query
/// fails.
pub(crate) fn pool_construction_input_on(
    connection: &Connection,
    registry: &RunRegistry,
    database: &Path,
    chain_id: i64,
    exchange_scopes: &[ProjectionId],
    observation: Observation,
    now_ms: i64,
) -> Result<PoolConstructionInput, ReadError> {
    for scope in exchange_scopes {
        if let ProjectionFamily::PoolExchange {
            chain_id: scope_chain,
            ..
        } = scope.family()
        {
            if scope_chain != chain_id {
                return Err(ScopeError::ForeignChain {
                    chain_id,
                    scope: scope.clone(),
                }
                .into());
            }
        }
    }
    let exchanges = exchange_statuses_on(
        connection,
        registry,
        database,
        exchange_scopes,
        observation,
        now_ms,
    )?;
    let discovery = fetch_discovery_rows_on_conn(connection, chain_id)?;
    let tokens = token_catalog_on(connection, chain_id)?;
    Ok(PoolConstructionInput {
        chain_id,
        discovery,
        tokens,
        exchanges,
    })
}
