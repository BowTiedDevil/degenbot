//! Closure-scoped typed read sessions (ADR-112 D3, D7).
//!
//! A read session is the only way a caller acquires a coherent multi-read view:
//! it holds shared global maintenance participation and exactly one `SQLite`
//! read transaction for its whole lifetime, and its policy decides what the
//! scope must prove before any row reaches the closure.
//!
//! The three policies:
//!
//! - [`Observe`] returns coherent data and status without an availability
//!   requirement. A missing or stale run is reported in the status, never
//!   refused, and the evidence's age is displayed rather than enforced.
//! - [`RequireCurrent`] admits only a `Following` lifecycle with derived `Live`
//!   health, judged against evidence no older than
//!   [`OBSERVATION_MAX_AGE_MS`]. It reads the scope's status first inside the
//!   transaction and then validates the policy, so every refusal carries the
//!   snapshot it judged. A scope without a status refuses
//!   [`Refusal::NoStatus`]; it never downgrades to `Observe`.
//! - [`RequireFinalized`] admits only state at or below the actual finalized
//!   watermark. Its proof is two-phase: a coherent [`CursorPeek`] read inside an
//!   [`Observe`] transaction, a provider's finalized read of that peek
//!   ([`FinalityEvidence::acquire`]), and one proof transaction that re-reads
//!   the scope's status first and requires the market's committed cursor and
//!   the registry's mirror to agree on an unchanged height, hash-identical to
//!   the provider's canonical hash at that height, exactly positioned, and at
//!   or below the watermark. It requires no following run, no `Live` health,
//!   and no held writer fence, so a stopped record whose cursor is settled still
//!   proves finalized state.
//!
//! One session exposes the domain-family reads beside the policy doors: a
//! pool's liquidity snapshot ([`PoolSnapshot`]), the chain's token catalog
//! ([`TokenCatalog`]), the discovered construction input with the exact status
//! of every pool-exchange scope it belongs to ([`PoolConstructionInput`],
//! [`ExchangeStatuses`]), the path graph with its candidate-token set
//! ([`PathGraph`]), and one Aave market's read population with one of its
//! accounts' positions ([`AaveMarketSnapshot`], [`AaveAccountSnapshot`]). Each
//! is one value read in the session's one transaction, so no caller can
//! assemble a related fact pair from two snapshots.
//!
//! One read is address-keyed rather than scope-keyed: a position identity names
//! its market by the pool CONTRACT, so the market id a scope would name is what
//! the read resolves. [`AavePositionReader`] is that read-session factory —
//! one transaction over the resolved market and one account's whole read inside
//! it — so a caller that resolves a market and then refuses a stale one pays
//! for no account rows, and every row it does read comes from one cut.
//!
//! One read is deliberately outside this policy machinery: a chain-family pool
//! read spans every pool-exchange projection on a chain, so it carries no single
//! status to admit or refuse. [`PoolChainReadSession`] is that session — scoped by
//! [`PoolChainScope`] (chain + family, never a `ProjectionId`), holding the
//! caller's observation and nothing else, and exposing the two pool aggregates
//! below.
//!
//! Evidence is minted from the injected [`ObservationProvider`]'s raw facts,
//! never by a door: acquisition happens before a read transaction opens, so no
//! provider call can run inside `SQLite`.
//!
//! Policy markers have private constructors and cannot be forged, and the
//! session has no public constructor of its own, so the doors below are the
//! only way in.
//!
//! A marker outside this crate is not a policy: every associated item is
//! present here, so the remaining refusal is the seal itself.
//!
//! ```compile_fail
//! use degenbot_db::read_session::{Observation, Policy};
//!
//! struct Forged;
//!
//! impl Policy for Forged {
//!     type Admitted = ();
//!     type Evidence = Observation;
//!     const MAX_OBSERVATION_AGE_MS: Option<i64> = None;
//!
//!     fn observation(evidence: Observation) -> Observation {
//!         evidence
//!     }
//! }
//! ```
//!
//! An `Observe` session is not a `RequireCurrent` session:
//!
//! ```compile_fail
//! use degenbot_db::read_session::{Observe, ReadSession};
//!
//! fn admitted_status(session: &ReadSession<'_, Observe>) {
//!     session.current_status();
//! }
//! ```
//!
//! A `FinalizedAt` has no value and no public constructor, so a caller cannot
//! fabricate the finalized witness:
//!
//! ```compile_fail
//! use degenbot_db::read_session::FinalizedAt;
//!
//! fn forged() -> FinalizedAt {
//!     FinalizedAt
//! }
//! ```
//!
//! An `Observe` session is not a `RequireFinalized` session either:
//!
//! ```compile_fail
//! use degenbot_db::read_session::{Observe, ReadSession};
//!
//! fn admitted_proof(session: &ReadSession<'_, Observe>) {
//!     session.finalized_status();
//! }
//! ```

mod aave;
mod connector;
mod construction;
mod error;
mod exchange;
mod finalized;
mod observation;
mod path_graph;
mod peek;
mod policy;
mod pool_chain;
mod pools;
mod provider;
mod status;
mod terminal;
mod tokens;

#[cfg(test)]
mod tests;

pub use aave::{AaveAccountSnapshot, AaveMarketSnapshot, AavePositionRead, AavePositionReader};
pub use connector::ConnectorRoster;
pub use construction::PoolConstructionInput;
pub use error::{
    CursorError, CursorHashConflict, CursorSource, ReadError, Refusal, ScopeError, StaleCause,
};
pub use exchange::ExchangeStatuses;
pub use finalized::{FinalityEvidence, FinalizedAt, FinalizedProof};
pub use observation::Observation;
pub use path_graph::PathGraph;
pub use peek::CursorPeek;
pub use policy::{Observe, Policy, RequireCurrent, RequireFinalized};
pub use pool_chain::{
    PoolChainLiquiditySnapshot, PoolChainReadSession, PoolChainScope, PoolChainSnapshot,
};
pub use pools::{PoolRef, PoolSnapshot};
pub use provider::{FinalityFacts, ObservationError, ObservationFacts, ObservationProvider};
pub use status::ScopeStatus;
pub use tokens::TokenCatalog;

pub(crate) use connector::connector_roster_on;
pub(crate) use construction::pool_construction_input_on;
pub(crate) use exchange::exchange_statuses_on;
pub(crate) use path_graph::path_graph_on;
pub(crate) use pools::{held_pool_chain_unique_on_conn, held_pool_snapshot_on};
pub(crate) use tokens::token_catalog_on;

use std::marker::PhantomData;

use rusqlite::{Connection, Transaction};

use crate::connection::DegenbotDb;
use crate::maintenance::ParticipantGuard;
use crate::sync::fence::probe;
use crate::sync::identity::ProjectionId;
use crate::sync::lifecycle::Health;
use crate::sync::registry::RunRegistry;

/// The oldest evidence a [`RequireCurrent`] or [`RequireFinalized`] read
/// admits: 30 seconds. The evidence is acquired before the transaction opens
/// and judged inside it, so older evidence is refused with
/// [`ReadError::ObservationStale`] carrying the status that transaction read;
/// an [`Observe`] session reports the same age instead.
pub const OBSERVATION_MAX_AGE_MS: i64 = 30_000;

/// One closure-scoped read over one projection scope.
///
/// The session is created by [`DegenbotDb::observe`],
/// [`DegenbotDb::require_current`], or [`DegenbotDb::require_finalized`], lives
/// for exactly one closure, and hands out no connection, transaction, or guard:
/// relational reads go through the doors on this type.
pub struct ReadSession<'tx, P: Policy> {
    transaction: Transaction<'tx>,
    _participant: ParticipantGuard,
    registry: RunRegistry,
    scope: ProjectionId,
    evidence: P::Evidence,
    now_ms: i64,
    admitted: P::Admitted,
    _policy: PhantomData<P>,
}

impl<P: Policy> ReadSession<'_, P> {
    /// The scope this session reads.
    #[must_use]
    pub fn scope(&self) -> &ProjectionId {
        &self.scope
    }

    /// The evidence the door admitted this session against.
    #[must_use]
    pub fn observation(&self) -> Observation {
        P::observation(self.evidence)
    }

    /// How old the admitted evidence is at this session's clock.
    #[must_use]
    pub fn observation_age_ms(&self) -> i64 {
        self.observation().age_ms(self.now_ms)
    }

    /// The coherent sync/status door: one read of the scope's current record
    /// and the health derived from the same fence probe.
    ///
    /// The registry row is snapshot-stable inside the session's transaction, so
    /// repeated calls see the same record. The fence probe is a live file lock,
    /// not a snapshot: a second call may see the fence released, or replaced,
    /// between them and will derive its health from that. Each single status is
    /// internally coherent — its record and its probe belong to one judgment.
    ///
    /// # Errors
    ///
    /// [`ReadError::Sync`] when the registry read or the fence probe fails.
    pub fn sync(&self) -> Result<ScopeStatus, ReadError> {
        read_status(
            &self.registry,
            &self.transaction,
            &self.scope,
            self.observation(),
            self.now_ms,
        )
    }
}

impl ReadSession<'_, RequireCurrent> {
    /// The status this session was admitted under, read once inside its own
    /// transaction.
    #[must_use]
    pub fn current_status(&self) -> &ScopeStatus {
        &self.admitted
    }
}

impl DegenbotDb {
    /// Run one [`Observe`] read session over `scope`.
    ///
    /// The closure receives the session and returns the value the door hands
    /// back once the transaction has been rolled back and the participation
    /// hold released.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when the maintenance participation or the read
    /// transaction cannot be taken, [`ReadError::Sync`] when a read inside the
    /// closure fails, and whatever the closure itself returns.
    pub fn observe<R>(
        &self,
        scope: &ProjectionId,
        observation: Observation,
        read: impl FnOnce(&ReadSession<'_, Observe>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.read_session(scope, observation, now_ms(), read)
    }

    /// Run one [`RequireCurrent`] read session over `scope`.
    ///
    /// The scope's status is read first, inside the transaction, and the
    /// closure runs only when the status admits a current read; otherwise the
    /// door returns the typed refusal carrying that status.
    ///
    /// # Errors
    ///
    /// [`ReadError::ObservationStale`] when the evidence is older than
    /// [`OBSERVATION_MAX_AGE_MS`], [`ReadError::Refused`] when the scope's
    /// status does not admit a current read, and every
    /// [`DegenbotDb::observe`] failure.
    pub fn require_current<R>(
        &self,
        scope: &ProjectionId,
        observation: Observation,
        read: impl FnOnce(&ReadSession<'_, RequireCurrent>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.read_session(scope, observation, now_ms(), read)
    }

    /// [`Self::observe`] against an explicit clock, so a test can place the
    /// evidence and the heartbeat judgment at the same instant.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::observe`].
    #[cfg(test)]
    pub(crate) fn observe_at<R>(
        &self,
        scope: &ProjectionId,
        observation: Observation,
        now_ms: i64,
        read: impl FnOnce(&ReadSession<'_, Observe>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.read_session(scope, observation, now_ms, read)
    }

    /// [`Self::require_current`] against an explicit clock.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::require_current`].
    #[cfg(test)]
    pub(crate) fn require_current_at<R>(
        &self,
        scope: &ProjectionId,
        observation: Observation,
        now_ms: i64,
        read: impl FnOnce(&ReadSession<'_, RequireCurrent>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.read_session(scope, observation, now_ms, read)
    }

    fn read_session<P: Policy, R>(
        &self,
        scope: &ProjectionId,
        evidence: P::Evidence,
        now_ms: i64,
        read: impl FnOnce(&ReadSession<'_, P>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError>
    where
        P::Admitted: Admission<P>,
    {
        let participant = ParticipantGuard::acquire(scope.database())?;
        let guard = self.conn.lock();
        let transaction = guard.unchecked_transaction()?;
        let registry = RunRegistry::new(scope.database())?;
        let admitted = P::Admitted::admit(&registry, &transaction, scope, evidence, now_ms)?;
        let session = ReadSession {
            transaction,
            _participant: participant,
            registry,
            scope: scope.clone(),
            evidence,
            now_ms,
            admitted,
            _policy: PhantomData,
        };
        let outcome = read(&session);
        drop(session);
        outcome
    }
}

/// What a door admits before it hands the session to its closure.
trait Admission<P: Policy>: Sized {
    fn admit(
        registry: &RunRegistry,
        connection: &Connection,
        scope: &ProjectionId,
        evidence: P::Evidence,
        now_ms: i64,
    ) -> Result<Self, ReadError>;
}

impl Admission<Observe> for () {
    fn admit(
        _registry: &RunRegistry,
        _connection: &Connection,
        _scope: &ProjectionId,
        _evidence: Observation,
        _now_ms: i64,
    ) -> Result<Self, ReadError> {
        Ok(())
    }
}

impl Admission<RequireCurrent> for ScopeStatus {
    fn admit(
        registry: &RunRegistry,
        connection: &Connection,
        scope: &ProjectionId,
        evidence: Observation,
        now_ms: i64,
    ) -> Result<Self, ReadError> {
        let status = read_status(registry, connection, scope, evidence, now_ms)?;
        let status = refuse_stale_evidence::<RequireCurrent>(scope, status)?;
        match status.refusal() {
            None => Ok(status),
            Some(refusal) => Err(ReadError::Refused {
                projection: scope.clone(),
                status: Box::new(status),
                refusal,
            }),
        }
    }
}

fn read_status(
    registry: &RunRegistry,
    connection: &Connection,
    scope: &ProjectionId,
    observation: Observation,
    now_ms: i64,
) -> Result<ScopeStatus, ReadError> {
    let record = registry.load_record_on(connection, scope)?;
    let fence = probe(&scope.lock_path())?;
    let health = record.as_ref().map_or(Health::NotApplicable, |record| {
        record.health(fence, Some(observation.chain_head()), now_ms)
    });
    let heartbeat_age_ms = record
        .as_ref()
        .and_then(|record| record.heartbeat_at_ms)
        .map(|heartbeat| now_ms.saturating_sub(heartbeat));
    Ok(ScopeStatus::new(
        scope.clone(),
        record,
        fence,
        health,
        heartbeat_age_ms,
        observation.age_ms(now_ms),
    ))
}

fn refuse_stale_evidence<P: Policy>(
    scope: &ProjectionId,
    status: ScopeStatus,
) -> Result<ScopeStatus, ReadError> {
    let Some(bound_ms) = P::MAX_OBSERVATION_AGE_MS else {
        return Ok(status);
    };
    let age_ms = status.observation_age_ms();
    if age_ms > bound_ms {
        return Err(ReadError::ObservationStale {
            projection: scope.clone(),
            age_ms,
            bound_ms,
            status: Box::new(status),
        });
    }
    Ok(status)
}

pub(crate) fn now_ms() -> i64 {
    match crate::integer_column::integer_column(degenbot_core::time::unix_ms()) {
        Ok(now) => now,
        Err(range) => unreachable!("a wall clock cannot leave the column domain: {range}"),
    }
}
