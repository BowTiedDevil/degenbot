//! The multi-exchange status set one read transaction sees.

use std::path::Path;

use rusqlite::Connection;

use crate::read_session::error::{ReadError, ScopeError};
use crate::read_session::status::ScopeStatus;
use crate::read_session::{read_status, Observation, Policy, ReadSession};
use crate::sync::identity::{ProjectionFamily, ProjectionId};
use crate::sync::registry::RunRegistry;

/// The exact status of every pool-exchange scope one read transaction read:
/// deduplicated, ordered by `(chain_id, exchange_id)`, and all read from this
/// session's database.
///
/// A consumer that needs construction inputs and the availability judgment
/// beside them reads this set inside the same session, so the relational rows
/// and the statuses they are judged under come from one snapshot. The set is a
/// snapshot of judgments, not an admission: it never turns an `Observe` read
/// into a `RequireCurrent` one, and each status's refusal is still the verdict
/// only the policy door can spend.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExchangeStatuses {
    statuses: Vec<ScopeStatus>,
}

impl ExchangeStatuses {
    fn new(statuses: Vec<ScopeStatus>) -> Self {
        Self { statuses }
    }

    /// The statuses in `(chain_id, exchange_id)` order.
    pub fn iter(&self) -> std::slice::Iter<'_, ScopeStatus> {
        self.statuses.iter()
    }

    /// How many scopes the set carries after deduplication.
    #[must_use]
    pub fn len(&self) -> usize {
        self.statuses.len()
    }

    /// Whether the set is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.statuses.is_empty()
    }

    /// The status of one exchange's scope, when the set covers it.
    #[must_use]
    pub fn get(&self, chain_id: i64, exchange_id: i64) -> Option<&ScopeStatus> {
        let family = ProjectionFamily::PoolExchange {
            chain_id,
            exchange_id,
        };
        self.statuses
            .iter()
            .find(|status| status.projection().family() == family)
    }

    /// The scopes the set covers, in the set's order.
    #[must_use]
    pub fn scopes(&self) -> Vec<&ProjectionId> {
        self.statuses.iter().map(ScopeStatus::projection).collect()
    }
}

impl<'a> IntoIterator for &'a ExchangeStatuses {
    type Item = &'a ScopeStatus;
    type IntoIter = std::slice::Iter<'a, ScopeStatus>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<P: Policy> ReadSession<'_, P> {
    /// The coherent multi-exchange status door: every requested pool-exchange
    /// scope's status, read in this session's one transaction.
    ///
    /// The request is deduplicated and ordered deterministically, so two
    /// spellings of the same scope set produce the same value. Each scope must
    /// be a pool exchange on this session's own database and on the same chain
    /// as its siblings; anything else refuses instead of reading a status the
    /// caller would misattribute. Each status's fence probe is a live lock
    /// taken once for that status, exactly as [`ReadSession::sync`] takes it, so
    /// the registry rows are snapshot-stable while the probes are live.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when a scope is foreign to the session's database,
    /// is not a pool exchange, or sits on another chain, and
    /// [`ReadError::Sync`] when a registry read or fence probe fails.
    pub fn exchange_statuses(
        &self,
        scopes: &[ProjectionId],
    ) -> Result<ExchangeStatuses, ReadError> {
        exchange_statuses_on(
            &self.transaction,
            &self.registry,
            self.scope().database(),
            scopes,
            self.observation(),
            self.now_ms,
        )
    }
}

/// The one multi-exchange status body shared by both read classes: the
/// dedup/order/validation pass and the per-scope status reads.
///
/// # Errors
///
/// [`ReadError::Scope`] when a scope is foreign to `database`, is not a pool
/// exchange, or sits on another chain, and [`ReadError::Sync`] when a registry
/// read or fence probe fails.
pub(crate) fn exchange_statuses_on(
    connection: &Connection,
    registry: &RunRegistry,
    database: &Path,
    scopes: &[ProjectionId],
    observation: Observation,
    now_ms: i64,
) -> Result<ExchangeStatuses, ReadError> {
    let mut requested: Vec<&ProjectionId> = Vec::with_capacity(scopes.len());
    let mut chain_id: Option<i64> = None;
    for scope in scopes {
        if scope.database() != database {
            return Err(ScopeError::ForeignDatabase {
                session: database.to_path_buf(),
                scope: scope.clone(),
            }
            .into());
        }
        let ProjectionFamily::PoolExchange {
            chain_id: scope_chain,
            ..
        } = scope.family()
        else {
            return Err(ScopeError::UnsupportedFamily {
                family: scope.family(),
            }
            .into());
        };
        match chain_id {
            None => chain_id = Some(scope_chain),
            Some(chain) if chain != scope_chain => {
                return Err(ScopeError::ForeignChain {
                    chain_id: chain,
                    scope: scope.clone(),
                }
                .into());
            }
            Some(_) => {}
        }
        if !requested.contains(&scope) {
            requested.push(scope);
        }
    }
    requested.sort_by_key(|scope| scope.family());

    let mut statuses = Vec::with_capacity(requested.len());
    for scope in requested {
        statuses.push(read_status(
            registry,
            connection,
            scope,
            observation,
            now_ms,
        )?);
    }
    Ok(ExchangeStatuses::new(statuses))
}
