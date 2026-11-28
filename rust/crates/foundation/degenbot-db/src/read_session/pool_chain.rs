//! The read-only chain-family session (ADR-112 D3, D4; M1.7e).
//!
//! A pool read spans several pool-exchange writer scopes: one chain's V3 family
//! is many exchanges, and each of them is its own projection. No exchange id
//! names the family, and inventing one would fabricate a writer fence no updater
//! ever holds — which is why this session is scoped by chain and family rather
//! than by a [`ProjectionId`].
//!
//! The consequence is that a chain-family read has no single status to judge:
//! every exchange in the family carries its own run record. [`PoolChainReadSession`]
//! therefore carries the caller's [`Observation`] and nothing else. It is
//! observation-only inspection — no run-registry status, no
//! `RequireCurrent`/`RequireFinalized` admission, no writer acquisition, no raw
//! connection — so it cannot be handed to a writer and cannot claim a coherence
//! the family as a whole cannot prove.
//!
//! Its doors are the coherent aggregates the Python snapshot seam reads:
//! [`PoolChainReadSession::pool_snapshot`] (one pool's tick map and that pool's
//! OWN `liquidity_update_block`), [`PoolChainReadSession::chain_snapshot`] (the
//! family's newest exchange stamp and the pool membership), and
//! [`PoolChainReadSession::chain_liquidity_snapshot`] (every pool's tick map),
//! each read inside the session's one transaction. The per-pool door refuses a
//! reference whose family is not the scope's, so a V3 session never answers a V4
//! pool and the two families' rows cannot cross.
//!
//! The chain aggregate is deliberately TWO doors. Materializing every pool's
//! tick map is a full scan of the chain's liquidity rows — on mainnet the most
//! expensive read this crate offers — so a caller that only wants the family's
//! clock or its membership must not pay for it, and must not be able to read a
//! clock paired with a scan from a different cut. [`PoolChainReadSession::chain_snapshot`]
//! answers from the exchange and membership tables alone;
//! [`PoolChainReadSession::chain_liquidity_snapshot`] carries the maps with the
//! chain identity they were read for, and only that door scans.

use std::path::{Path, PathBuf};

use alloy::primitives::Address;
use rusqlite::{Connection, Transaction};

use crate::connection::DegenbotDb;
use crate::error::DbError;
use crate::maintenance::ParticipantGuard;
use crate::ops::canonical_database_path;
use crate::read::{fetch_newest_update_block_on_conn, ExchangeFamily};
use crate::read_session::error::ScopeError;
use crate::read_session::now_ms;
use crate::read_session::pools::{pool_snapshot_for_chain_on_conn, PoolRef, PoolSnapshot};
use crate::read_session::{Observation, ReadError};
use crate::snapshot::{fetch_all_liquidity_maps_on_conn, PoolKey, TickMap};
use crate::sync::error::SyncError;

/// One chain's pool family on one canonical database identity.
///
/// The family is the unit the reads are coherent over: a chain's V3 pools all
/// live in the chain-scoped V3 read shapes, and its V4 managed pools all live in
/// the manager-scoped V4 shapes. The chain and family together name every row
/// the [`PoolChainReadSession`] aggregates, and nothing narrower does: an
/// exchange id is not part of the read.
///
/// The database path is canonicalized exactly as [`ProjectionId`] canonicalizes
/// its own, so two spellings of one file (a `..` segment, a symlink alias)
/// resolve the same maintenance participation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PoolChainScope {
    database: PathBuf,
    chain_id: i64,
    family: ExchangeFamily,
}

impl PoolChainScope {
    /// The scope of one chain's pool family.
    ///
    /// # Errors
    ///
    /// [`SyncError::Db`] when the database's identity cannot be resolved.
    pub fn new(database: &Path, chain_id: i64, family: ExchangeFamily) -> Result<Self, SyncError> {
        Ok(Self {
            database: canonical_database_path(database)?,
            chain_id,
            family,
        })
    }

    /// The canonical database file this scope reads.
    #[must_use]
    pub fn database(&self) -> &Path {
        &self.database
    }

    /// The chain whose pools this scope reads.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The pool family whose rows this scope reads.
    #[must_use]
    pub const fn family(&self) -> ExchangeFamily {
        self.family
    }
}

/// One chain-family's cheap coherent pool metadata: the newest exchange stamp
/// for the family and the pool membership, from one transaction.
///
/// These are one value because a snapshot-seed decision reads both: the stamp is
/// the block the family's aggregate clock stands at, and the membership is which
/// pools that state covers. Read as independent handles they are two facts from
/// two instants.
///
/// Neither the maps nor a per-pool update stamp appears here. The maps are the
/// bulky half and live in [`PoolChainLiquiditySnapshot`]; the per-pool stamp
/// belongs to one pool's map, and [`PoolChainReadSession::pool_snapshot`] is the
/// door that binds it. The aggregate's `newest_block` is the FAMILY clock the
/// raw newest-block read reports, never a per-pool stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolChainSnapshot {
    chain_id: i64,
    family: ExchangeFamily,
    newest_block: Option<i64>,
    pools: Vec<PoolKey>,
}

impl PoolChainSnapshot {
    /// The chain the snapshot was read for.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The family the snapshot was read for.
    #[must_use]
    pub const fn family(&self) -> ExchangeFamily {
        self.family
    }

    /// The newest `exchanges.last_update_block` across the family's
    /// exchanges, or `None` when no exchange row carries one — the raw
    /// newest-block read's own miss semantics (an empty set and a NULL stamp
    /// both answer nothing).
    #[must_use]
    pub const fn newest_block(&self) -> Option<i64> {
        self.newest_block
    }

    /// The family's pool identities, ordered deterministically: V3 pool
    /// addresses, or V4 `(pool manager, stored pool hash)` pairs.
    #[must_use]
    pub fn pools(&self) -> &[PoolKey] {
        &self.pools
    }
}

/// One chain-family's bulk liquidity read: the chain identity it was read for
/// and every pool's tick map, from one transaction.
///
/// This is the aggregate that scans. It is separate from
/// [`PoolChainSnapshot`] so a caller that wants the family's clock or its
/// membership never triggers the scan, and so a caller that does want the maps
/// cannot pair them with a stamp read from another cut: the identity travels
/// with the maps, and a session reads both inside one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolChainLiquiditySnapshot {
    chain_id: i64,
    family: ExchangeFamily,
    liquidity_maps: Vec<(PoolKey, TickMap)>,
}

impl PoolChainLiquiditySnapshot {
    /// The chain the maps were read for.
    #[must_use]
    pub const fn chain_id(&self) -> i64 {
        self.chain_id
    }

    /// The family the maps were read for.
    #[must_use]
    pub const fn family(&self) -> ExchangeFamily {
        self.family
    }

    /// Every pool carrying at least one liquidity position, with its tick map,
    /// in the raw batch-read order (V3 by address; V4 by manager then stored
    /// pool hash).
    #[must_use]
    pub fn liquidity_maps(&self) -> &[(PoolKey, TickMap)] {
        &self.liquidity_maps
    }
}

/// One closure-scoped read over one chain-family scope.
///
/// The session is created by [`DegenbotDb::observe_pool_chain`], lives for
/// exactly one closure, holds shared maintenance participation and one read
/// transaction, and hands out no connection, transaction, or guard: relational
/// reads go through the doors on this type.
///
/// It is not a [`crate::read_session::ReadSession`] and carries no policy
/// marker: a chain-family read has no single scope status to admit it against,
/// so the caller's [`Observation`] is inspection evidence only.
pub struct PoolChainReadSession<'tx> {
    transaction: Transaction<'tx>,
    _participant: ParticipantGuard,
    scope: PoolChainScope,
    observation: Observation,
    now_ms: i64,
}

impl PoolChainReadSession<'_> {
    /// The scope this session reads.
    #[must_use]
    pub fn scope(&self) -> &PoolChainScope {
        &self.scope
    }

    /// The evidence the caller acquired before this session opened.
    #[must_use]
    pub fn observation(&self) -> Observation {
        self.observation
    }

    /// How old the caller's evidence is at this session's clock.
    #[must_use]
    pub fn observation_age_ms(&self) -> i64 {
        self.observation.age_ms(self.now_ms)
    }

    /// The coherent liquidity snapshot of `pool`: its tick map and its own
    /// update stamp from one transaction, both resolved against this scope's
    /// chain.
    ///
    /// `Ok(None)` when the pool is not on this scope's chain, is not in this
    /// database, or is not of the kind the reference names. A pool that exists
    /// with no initialized ticks is `Some` with an empty map. The same address
    /// (or manager/hash pair) stored on another chain never answers: the scope
    /// names one chain, and an unscoped lookup would let a pool from the other
    /// one through.
    ///
    /// # Errors
    ///
    /// [`ReadError::Scope`] when the reference's family is not this scope's
    /// (a V4 reference never reads a V3 session's rows), and [`ReadError::Db`]
    /// when a query fails or a stored column does not decode.
    pub fn pool_snapshot(&self, pool: &PoolRef) -> Result<Option<PoolSnapshot>, ReadError> {
        refuse_foreign_pool(self.scope.family(), pool)?;
        pool_snapshot_for_chain_on_conn(&self.transaction, self.scope.chain_id(), pool)
    }

    /// The scope's cheap coherent pool metadata: the family's newest exchange
    /// stamp and the pool membership, from this session's one transaction.
    ///
    /// It reads no liquidity rows at all, so it stays cheap on a chain with
    /// millions of positions and cannot be slowed by the bulk scan.
    ///
    /// A chain whose family holds no pools reads as an empty aggregate — empty
    /// membership and no stamp — which is what the raw reads answer for an
    /// unseeded chain, not a refusal.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn chain_snapshot(&self) -> Result<PoolChainSnapshot, ReadError> {
        chain_snapshot_on(&self.transaction, &self.scope)
    }

    /// The scope's bulk coherent liquidity read: every pool's tick map with the
    /// chain identity it was read for, from this session's one transaction.
    ///
    /// This is the one door that scans the chain's liquidity rows; the metadata
    /// door above never does.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when a query fails or a stored column does not decode.
    pub fn chain_liquidity_snapshot(&self) -> Result<PoolChainLiquiditySnapshot, ReadError> {
        chain_liquidity_snapshot_on(&self.transaction, &self.scope)
    }
}

impl DegenbotDb {
    /// Run one read-only chain-family session over `scope`.
    ///
    /// The closure receives the session and returns the value the door hands
    /// back once the transaction has been rolled back and the participation
    /// hold released. The session takes shared maintenance participation and one
    /// read transaction — the same discipline [`DegenbotDb::observe`] opens —
    /// and no provider is reachable from it, so no RPC can run inside
    /// `SQLite`.
    ///
    /// # Errors
    ///
    /// [`ReadError::Db`] when the maintenance participation or the read
    /// transaction cannot be taken, and whatever the closure itself returns.
    pub fn observe_pool_chain<R>(
        &self,
        scope: &PoolChainScope,
        observation: Observation,
        read: impl FnOnce(&PoolChainReadSession<'_>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.pool_chain_session(scope, observation, now_ms(), read)
    }

    /// [`Self::observe_pool_chain`] against an explicit clock, so a test can
    /// place the evidence's age at the instant it judges.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::observe_pool_chain`].
    #[cfg(test)]
    pub(crate) fn observe_pool_chain_at<R>(
        &self,
        scope: &PoolChainScope,
        observation: Observation,
        now_ms: i64,
        read: impl FnOnce(&PoolChainReadSession<'_>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        self.pool_chain_session(scope, observation, now_ms, read)
    }

    fn pool_chain_session<R>(
        &self,
        scope: &PoolChainScope,
        observation: Observation,
        now_ms: i64,
        read: impl FnOnce(&PoolChainReadSession<'_>) -> Result<R, ReadError>,
    ) -> Result<R, ReadError> {
        let participant = ParticipantGuard::acquire(scope.database())?;
        let guard = self.conn.lock();
        let transaction = guard.unchecked_transaction()?;
        let session = PoolChainReadSession {
            transaction,
            _participant: participant,
            scope: scope.clone(),
            observation,
            now_ms,
        };
        let outcome = read(&session);
        drop(session);
        outcome
    }
}

/// Refuse a pool reference whose family is not the session's: the two families
/// live in different tables, so answering one from the other's scope would read
/// rows the scope never named.
///
/// # Errors
///
/// [`ReadError::Scope`] carrying the mismatch.
fn refuse_foreign_pool(family: ExchangeFamily, pool: &PoolRef) -> Result<(), ReadError> {
    let matches = matches!(
        (family, pool),
        (ExchangeFamily::V3, PoolRef::V3(_)) | (ExchangeFamily::V4, PoolRef::V4 { .. })
    );
    if matches {
        return Ok(());
    }
    Err(ScopeError::PoolFamilyMismatch {
        family,
        reference: pool.clone(),
    }
    .into())
}

/// The one cheap chain-metadata body: the family's newest stamp and the pool
/// membership, through `connection`'s one transaction. It names no liquidity
/// table, so it cannot scan positions.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
pub(crate) fn chain_snapshot_on(
    connection: &Connection,
    scope: &PoolChainScope,
) -> Result<PoolChainSnapshot, ReadError> {
    let (chain_id, family) = (scope.chain_id(), scope.family());
    Ok(PoolChainSnapshot {
        chain_id,
        family,
        newest_block: fetch_newest_update_block_on_conn(connection, chain_id, family)?,
        pools: pool_membership_on_conn(connection, chain_id, family)?,
    })
}

/// The one bulk chain-liquidity body: every pool's tick map with the chain
/// identity, through `connection`'s one transaction.
///
/// # Errors
///
/// [`ReadError::Db`] when a query fails or a stored column does not decode.
pub(crate) fn chain_liquidity_snapshot_on(
    connection: &Connection,
    scope: &PoolChainScope,
) -> Result<PoolChainLiquiditySnapshot, ReadError> {
    let (chain_id, family) = (scope.chain_id(), scope.family());
    Ok(PoolChainLiquiditySnapshot {
        chain_id,
        family,
        liquidity_maps: fetch_all_liquidity_maps_on_conn(connection, chain_id, family)?,
    })
}

/// The family's pool identities, sorted so the aggregate's order is the read's,
/// never the table's: V3 by pool address, V4 by manager then stored pool hash.
///
/// # Errors
///
/// [`DbError::Decode`] when a stored address column does not decode, and
/// [`DbError::Sqlite`] when the membership query fails.
fn pool_membership_on_conn(
    connection: &Connection,
    chain_id: i64,
    family: ExchangeFamily,
) -> Result<Vec<PoolKey>, DbError> {
    match family {
        ExchangeFamily::V3 => {
            let mut addresses = DegenbotDb::fetch_v3_pool_addresses_on_conn(connection, chain_id)?;
            addresses.sort_unstable();
            Ok(addresses.into_iter().map(PoolKey::V3).collect())
        }
        ExchangeFamily::V4 => {
            let mut pairs = DegenbotDb::fetch_v4_pool_hashes_on_conn(connection, chain_id)?
                .into_iter()
                .map(|(pool_hash, pool_manager)| (pool_manager, pool_hash))
                .collect::<Vec<(Address, String)>>();
            pairs.sort_unstable();
            Ok(pairs
                .into_iter()
                .map(|(pool_manager, pool_hash)| PoolKey::V4 {
                    pool_manager,
                    pool_hash,
                })
                .collect())
        }
    }
}
